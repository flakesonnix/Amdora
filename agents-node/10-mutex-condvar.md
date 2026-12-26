# 10 — Mutex / Condvar: Darwin Layout Compatibility, Mach/Ulock Backing, Abseil Words

**Verdict up front:**

- **Public layout is arch-identical for LP64 guest vs. host.** On both
  arm64 and x86_64 macOS: `pthread_mutex_t` = **64 B, align 8**
  (`long __sig` @0, `char __opaque[56]` @8); `pthread_cond_t` =
  **48 B, align 8** (`__sig` @0, `__opaque[40]` @8); mutexattr/condattr =
  16 B; `pthread_once_t` = 16 B. Both ABIs are little-endian LP64, so even
  the byte order of every field agrees. Static-initializer signatures are
  identical 32-bit constants in both SDKs. Verified empirically (probe
  below) on this host: macOS 15.8.5 x86_64, and the arm64 object constants
  (`mov x2,#0x40` / `#0x30` / `#0x10`) in the cross-compiled guest probe.
- **The direct trampoline is correct — and must stay a trampoline.**
  Guest `pthread_mutex_*` / `pthread_cond_*` calls already fall through
  TL's generic host-call gate with the guest pointer unchanged
  (`src/tl.c`, `host_call_dispatch` intercepts only
  `pthread_create/join/detach/self/equal/exit`). That works *iff* the
  object lives at the same host VA in this process (TL's slid,
  identity-mapped model), every access to the word goes through host
  libpthread, and guest threads are 1:1 host threads. **Never
  copy-in/copy-out a mutex or condvar**: the kernel wait queues are keyed
  by the object's host address, so a copy is a second lock domain and
  loses wakeups (see §2–§3).
- **There is no futex to emulate.** Darwin has no Linux futex ABI and
  guest code never issues one. The *host* libpthread implements
  contention itself: `__ulock_wait/__ulock_wake` for eligible private
  normal mutexes (the default), `__psynch_mutexwait/__psynch_cvwait/…`
  for everything else (errorcheck/recursive, fairshare policy, priority
  protocol, process-shared, condvars paired with psynch mutexes).
  The older "Mach semaphore stored in the mutex" design is legacy;
  §2.4 covers it because old binaries/docs still assume it.
- **Abseil is a separate, guest-side world.** `absl::Mutex` has its own
  single atomic word containing flags *or a pointer to a waiter node*;
  it is not a `pthread_mutex_t`. It is safe under TL only if the whole
  guest absl copy runs interpreted (never forwarded to a host absl),
  guest atomics in the interpreter are real host atomics, and its
  per-thread nodes are 256-byte aligned at host==guest addresses.
  Those are test gates, not assumptions (§5–§6).

Assumptions grounded in current code: arm64 Mach-O guest interpreted by
TL on x86_64 macOS, guest segments mapped at a slid actual base and all
guest pointers passed to host calls numerically unchanged
(`src/tl.c:465-478`, host heap results likewise identity),
`pthread_create` intercepted 1:1 (`src/tl.c:864-903`, host `pthread_t`
values deliberately leaked to the guest as its `pthread_t`s).

---

## 1. Layout: guest arm64 vs. host x86_64

### 1.1 Public ABI (the only part guest code may rely on)

From the SDK headers (`sys/_pthread/_pthread_types.h`, LP64 branch —
arch-independent constants, no `__arm64__`/`__x86_64__` split):

| Type | Size | Align | Public fields |
|---|---|---|---|
| `pthread_mutex_t` | 64 | 8 | `long __sig` @0, `char __opaque[56]` @8 |
| `pthread_cond_t` | 48 | 8 | `long __sig` @0, `char __opaque[40]` @8 |
| `pthread_mutexattr_t` | 16 | 8 | `long __sig` @0, `__opaque[8]` @8 |
| `pthread_condattr_t` | 16 | 8 | `long __sig` @0, `__opaque[8]` @8 |
| `pthread_once_t` | 16 | 8 | `long __sig` @0, `__opaque[8]` @8 |
| `pthread_attr_t` | 64 | 8 | `long __sig` @0, `__opaque[56]` @8 |

Probe on this host (x86_64 native) prints exactly
`mutex sz=64 al=8 sigoff=0 opaqueoff=8 cond sz=48 …`; the arm64-compiled
probe embeds the same `64/48/16` constants. **So TL needs no size
translation for any of these objects** — the generic gate passing the
pointer through is layout-correct by construction.

(LP32 would differ — mutex 48 B, cond 32 B — but there is no 32-bit
guest in TL; if one ever appears, this section must be revisited.
See §4 R10.)

### 1.2 Static initializers and signatures

`PTHREAD_MUTEX_INITIALIZER` etc. expand in guest code to
`{sig, {0}}` with `sig` a 32-bit constant zero-extended into the
`long __sig` @0. Constants (`pthread/pthread_impl.h`, SDK) are the
same for both arches:

| Initializer | `__sig` low 32 bits | After first init/lock, `__sig` becomes |
|---|---|---|
| `PTHREAD_MUTEX_INITIALIZER` | `0x32AAABA7` | `'MUTX'` `0x4D555458`, or `'MUTZ'` `0x4D55545A` ("fast", normal+firstfit/fairshare) |
| `PTHREAD_ERRORCHECK_MUTEX_INITIALIZER` | `0x32AAABA1` | `'MUTX'` + type=errorcheck in opts |
| `PTHREAD_RECURSIVE_MUTEX_INITIALIZER` | `0x32AAABA2` | `'MUTX'` + type=recursive |
| `PTHREAD_FIRSTFIT_MUTEX_INITIALIZER` | `0x32AAABA3` | `'MUTZ'` |
| `PTHREAD_COND_INITIALIZER` | `0x3CB0B1BB` | `'COND'` pristine → `'CONE'` (psynch) or `'CONF'` (ulock) on first wait |
| mutexattr / condattr init | — | `'MTXA'` `0x4D545841` / `'CNDA'` `0x434E4441` |

Host libpthread accepts the whole `0x32AAABA0`-masked family
(`_PTHREAD_MUTEX_SIG_init_MASK/Cmp`) and converts init-sig → live-sig
atomically on first lock/init under the object's internal init lock.
Consequences for TL:

- A guest binary built with an older/newer SDK still initializes
  correctly against the host libpthread: the init constants have been
  stable for many releases, and byte order is LE on both sides.
- TL must **not** "pre-initialize" or sanitize guest mutex bytes.
  Zeroing the object (sig=0) is *not* a valid mutex; host calls then
  return `EINVAL` or crash by design — same as native.
- The only guest-visible field is `__sig` @0 (and zero-fill). Any guest
  code reading deeper into `__opaque` is using internal layout (§1.3)
  already fragile natively.

### 1.3 Internal layout (host libpthread only — for diagnosis, not translation)

Current open-source libpthread (`types_internal.h` in
`apple-open-source/macos/libpthread`) defines, asserted equal in size
and `__sig` offset to the public opaque types. LP64 offsets:

**`pthread_mutex_s` (64 B)**

| Off | Field | Notes |
|---:|---|---|
| 0 | `long sig` | see §1.2 |
| 8 | `_pthread_lock lock` (u32) | os_unfair_lock; serializes init/destroy only — **not** the fast lock word |
| 12 | `mtxopts` u32 | bitfield: protocol:2, type:2, pshared:2, policy:3, hold:2, misalign:1, notify:1, mutex:1, ulock:1, lock_count:16 |
| 16 | `int16 prioceiling`, `int16 priority` | @16/@18, `_pad` @20 |
| 24 | union: `ulock.uval` u32 **or** psynch `{m_tid[2] @24, m_seq[2] @32, m_mis[2] @40}` | mutually exclusive interpretations of the same 24 B |
| 48 | `_reserved[4]` | debug builds stamp `~mutex` guard + sig copies here |

**`pthread_cond_s` (48 B)**

| Off | Field | Notes |
|---:|---|---|
| 0 | `sig{val u32 @0, _pad @4}` | transitions §1.2 |
| 8 | `_pthread_lock lock` u32 | init/destroy serialization |
| 12 | flags u32 | contains `misalign`, `pshared` (do not decode — bitfield allocation is ABI-internal) |
| 16 | `pthread_mutex_t *busy` | host pointer to the paired guest mutex while a psynch wait is in flight — a full host==guest VA stored *by host code into guest memory* |
| 24 | `c_seq[3]` u32 | psynch: L/U/S sequence words; ulock: reinterpreted as `{seq u32, waiters u16, signal u16}` at `c_seq[misalign]` |
| 36 | `_reserved[3]` | |

Empirical confirmation on this host (15.8.5): after
`pthread_mutex_init` on a default mutex, `sig='MUTZ'`, opts word @12
has the ulock bit set, and locking sets **u32 @24 to a Mach-port-derived
owner value** (low 2 bits are the waiters bit; unlocked = 0). Reserved
bytes @40–63 are *not* zero after init on this build (debug
`PTHREAD_MUTEX_INIT_UNUSED` stamping: `0xff` fill + `~address` guard +
sig copies). **Lesson: byte-for-byte comparison of whole objects
host-vs-guest will always diff; compare only defined fields (§6).**

TL rules that follow:

1. TL code must never read/write `__opaque` fields except the
   fault-probing pre-touch proposed in §3 (reads only, no writes).
2. Guest code that peeks at offsets ≥8 (some hand-rolled runtimes do)
   reads *host* values: Mach port owner (ulock), 64-bit thread-id
   (psynch `m_tid`), sequence counts. Values are meaningful only to
   host libpthread. A guest "fast-path spinlock" that CASes @24 itself
   will corrupt the ulock/psynch state machine — unsupported, and it
   breaks natively too.
3. Because `cond->busy` @16 stores a raw pointer, and psynch/ulock
   kernel waits key on the host address of words @24 (mutex) /
   `c_seq` (cond), **identity mapping is a correctness requirement,
   not an optimization.** Any future out-of-process or VA-translating
   mode invalidates direct trampolining for these types entirely
   (emulate with a side table keyed by guest address instead).

### 1.4 Alignment and the misalign path

Public alignment is 8, but libpthread tolerates misaligned objects:
`MUTEX_GETSEQ_ADDR`/`GETTID_ADDR` round the nominal `m_seq`/`m_tid`
addresses *up* to 8-byte boundaries inside the object (spilling into
`m_mis` when the base is ≡4 mod 8), setting the `misalign` option bit;
condvar has the analogous `c_seq[misalign]` shift. The `__sig` store
is done as two 32-bit halves precisely so a 4-misaligned object works
(rdar://problem/21610439, in both mutex and cond init).

So: 8-aligned is the contract, 4-aligned mostly works natively, and
odd alignments are UB territory. TL should treat `<8`-aligned mutex/
cond pointers as "allowed but log once" rather than rejecting, and
must ensure the *whole* 64/48-byte object lies in accessible memory
(the align-up can touch up to +40 within the object; an object ending
exactly at a page boundary with a misaligned base is the dangerous
case — tested in §6E). Objects in packed structs or `char buf[]+1`
hacks are guest bugs that happen to work only via this spill path.

---

## 2. How host libSystem executes the call on guest memory (no futex)

### 2.1 Default private mutex: ulock

Eligibility (from libpthread source): type NORMAL, policy FIRSTFIT,
`PTHREAD_PROCESS_PRIVATE`, fast sig — i.e. the default mutex. Fast
path is a single CAS on `ulock.uval` @24: `0 → (mach_thread_self_port
& 0xFFFFFFFC)`, waiters bit = bit0. Slow path sets the waiters bit and
blocks in the kernel:

```
__ulock_wait(UL_UNFAIR_LOCK[|ULF_WAIT_ADAPTIVE_SPIN], &mutex->ulock,
             observed_state, 0)        // syscall, host VA of word @24
```

Unlock (slow) CASes back toward 0 and calls
`__ulock_wake(UL_UNFAIR_LOCK, &mutex->ulock, …)` when the waiters bit
was set. Owner-death: if the recorded port is dead, the slow path
swaps in `MACH_PORT_DEAD`-masked and retries (`EOWNERDEAD` handling),
including the "mutex used as semaphore, unlocked by another thread"
case — all inside host code, all keyed on the word @24 in guest
memory. The guest interpreter is simply suspended in the host-call
gate for the duration; the blocking happens on the real host thread
that is this guest thread's 1:1 counterpart.

### 2.2 Psynch mutexes and condvars

Everything ineligible (errorcheck/recursive type, fairshare policy via
`pthread_mutexattr_setpolicy_np` or `PTHREAD_MUTEX_DEFAULT_POLICY`
env, priority protocol/ceiling, process-shared) uses the psynch pair
`m_tid`/`m_seq`: sequence generation numbers bumped in userspace,
blocking in `__psynch_mutexwait(mutex, lgen, ugen, oldtid, opts)` /
wake via `__psynch_mutexdrop`. The kernel object is keyed by the
mutex address + sequence values passed by value in syscall arguments.

Condvars follow their paired mutex: `_pthread_cond_wait` selects
ulock-cond (`__ulock_wait2` on the `c_seq` state word,
`pthread_mutex` unlocked/relocked around it in userspace) or
psynch-cond (`__psynch_cvwait(cond, cvlsgen, ucntval, npmtx, mugen,
flags, timeout…)`, which atomically drops the paired mutex in-kernel).
First wait transitions the cond sig pristine→`'CONF'`/`'CONE'`;
**using one condvar with both a ulock mutex and a psynch mutex is a
detected fatal error in libpthread** ("Mixed ulock and psych condvar
use") — native behaviour that TL inherits for free, and a thing the
test suite must classify rather than "fix" (§6D).

Timed waits: `pthread_cond_timedwait` takes an absolute
`CLOCK_REALTIME` `timespec` (16 B LP64, `tv_sec`/`tv_nsec` int64 @0/@8
— identical layout both arches, LE). Host libpthread converts to a
relative kernel timeout internally; `pthread_cond_timedwait_relative_np`
skips the conversion. Guest passes a pointer to guest memory; host
reads it through the identity mapping. Oversized `tv_nsec` is
truncated/masked on the ulock path natively — parity is automatic.

### 2.3 Why identity mapping makes this work

Three distinct kernel mechanisms, one shared requirement:

| Mechanism | Keyed by | Stored in guest memory |
|---|---|---|
| ulock wait/wake | host VA of word @24 (mutex) / `c_seq` word (cond), hashed bucket + value compare | owner mach port (mutex), waiters/signal counts (cond) |
| psynch wait/drop | host VA of object + seq/tid values | `m_tid` (64-bit host thread-id), `m_seq` generations, `cond->busy` pointer |
| legacy Mach sem (§2.4) | Mach port name (per-task namespace) | `semaphore_t` port (32-bit name) |

In every case the *value* stream is host-generated and the *address*
stream is the host VA TL passes through. Because guest VA == host VA
in TL today, the kernel compares/waits on exactly the bytes guest
code later reads. Break the identity (future VA translation,
out-of-process interpreter, object copied to a side buffer) and each
mechanism fails differently: ulock waits on an unrelated host page
(or spins on `EFAULT`), psynch waits never match the unlocker's
address, a Mach port name is meaningless in another task. This is
the single load-bearing invariant of this document (I1, §3).

### 2.4 Legacy Mach-semaphore implementation (for old binaries)

Pre-psynch Darwin libpthread blocked contended mutexes on a Mach
semaphore created lazily (`semaphore_create(mach_task_self(),
SYNC_POLICY_FIFO, 0)`), with the port stored in the mutex's opaque
area; unlock did `semaphore_signal_all`. Condvars likewise carried a
semaphore. That era explains two things still seen in the wild:

- **Port-in-word hazards:** the stored value is a per-task port *name*.
  Same-process identity use is fine; it is never valid in another
  task, after `fork` without re-init, or copied with the object.
- **Why "just trampoline" was historically the answer:** even then,
  the port was created by whichever host code ran the lock call, in
  the same task TL runs in — so direct trampolining worked unchanged.

Current host libpthread no longer stores a semaphore port in normal
mutexes (the only port-like value is the masked owner port in the
ulock word @24, which is an *identity*, not a usable right — guest
code must never `semaphore_*`-call it). If a guest program itself
calls Mach `semaphore_create/wait/signal` (trampolined scalars/ports),
that works by the same identity argument and is out of scope here
except as a test-oracle ingredient (§6).

### 2.5 Private syscalls guest code might issue itself

Some runtimes call `__ulock_wait`, `__psynch_*`, or `os_unfair_lock`
primitives directly rather than via `pthread_mutex_*`. Those arrive
at TL as guest `svc #0x80` (BSD syscall) or as libSystem imports, with
guest addresses in registers. Under identity mapping they can in
principle pass through to the host kernel unchanged — but TL's svc
path today services only a handful of numbers (`src/tl.c` syscall
switch), and flags/errno conventions would need per-call auditing.
**Decision:** support only the public `pthread_*` surface for now;
classify direct `__ulock_*`/`__psynch_*`/`_pthread*` imports as
"unsupported, loud stub" rather than silent pass-through. The one
exception to watch: libc++ `std::mutex` on Darwin *is* a
`pthread_mutex_t` wrapper, so C++ guests stay on the public path.

---

## 3. TL integration contract

Current state (verified in `src/tl.c`): `pthread_mutex_*`,
`pthread_cond_*`, and all `*_attr_*` are **not** intercepted; they use
the generic gate (`cpu.x[0]` = guest pointer → SysV arg0). Intercepts
exist only for thread lifecycle, which leak host `pthread_t` values
as guest `pthread_t` — conveniently consistent with host libpthread
stamping host Mach ports/thread-ids into words: every lock/unlock of
a given guest thread pair runs on the same host thread, so ownership
checks (recursive/errorcheck, cond droplock) compare like with like.

**Invariants the trampoline depends on:**

- **I1 Identity:** guest VA == host VA for the full object
  (64/48/16 B), in-process, same Mach task. (§2.3)
- **I2 No copies:** the object is never memcpy'd by TL (no
  copy-in/out, no shadow mutex table). Guest `memcpy` of a live mutex
  is guest UB — but note debug libpthread stamps reserved bytes with
  `~address`, partly to *detect* copied mutexes.
- **I3 Alignment:** ≥8 expected; 4 tolerated natively via misalign
  spill (§1.4). TL must not require 16/64.
- **I4 Sole owner:** host libpthread is the only writer of
  `__opaque[8..]`. TL interceptors may read for validation/trace,
  never write (except the fault-recovery pre-touch, which must be
  reads).
- **I5 Threading 1:1:** guest thread == host thread for the whole
  lock hold. (True today; a future M:N scheduler would break ulock
  owner checks and cond cleanup handlers.)
- **I6 `pthread_t` consistency:** do not later "virtualize"
  `pthread_self`/create return values without re-auditing every
  consumer. Host libpthread ownership uses Mach port / 64-bit
  thread-id internally, *not* the guest-visible `pthread_t`, so a
  synthetic `pthread_t` could work for lock/unlock — but TL's current
  leak-host-`pthread_t` choice makes `pthread_equal`, cond cleanup,
  and absl ThreadIdentity (§5) all trivially consistent. Changing it
  is a flag-day project, not a patch.
- **I7 Writable object:** static mutexes in `__DATA` are fine; a
  mutex in a read-only segment (`__DATA_CONST`, `__const`) faults in
  host libpthread on first lock — same as native, but TL's fault
  report must name the guest PC (the gate has no guest PC armed
  during a blind host call — see validation below).
- **I8 No TL lock held across the gate:** any TL-side validation or
  registry lock must be released before calling host
  `pthread_*_lock/wait`, or a guest cond_wait will block every other
  guest thread trying to signal (self-deadlock by design).

**Recommended minimal change (validation intercept, Tier W):**
intercept `pthread_mutex_lock/trylock/unlock/init/destroy`,
`pthread_cond_wait/timedwait(_relative_np)/signal/broadcast/init/
destroy` in `host_call_dispatch` solely to (a) check non-null,
(b) pre-touch the full object through TL's existing fault-jump
memory accessors (`rd_mem` with `g_fault_armed`, so a bad pointer
becomes a guest-PC fault report instead of a host crash inside
libpthread), and (c) optionally emit `TL_TRACE_IMPORTS` lines —
then fall through to the generic gate with the original pointer.
Caveat: `in_regions()` alone is *not* a sufficient validity test
today — host-heap pointers returned to the guest are not registered
regions (`src/tl.c:73-77`), and mutexes on the guest heap are common.
Pre-touch (read 8 B chunks) covers heap/stack/static uniformly and
costs ~8 loads per call — negligible next to a syscall slow path,
measurable only on a pure fast-path CAS loop; gate it behind the
slow-path functions if profiling demands. Never hold
`g_regions_lock`/`g_imports_lock` across the pre-touch loop either
(they are leaf locks taken by other guest threads' gates).

Explicitly **not** recommended: implementing `pthread_mutex_lock`
inside TL with a host-side hash table of TL mutexes keyed by guest
address. It would work only while *every* lock of that object comes
through TL, and breaks the moment guest code, a host framework
callback, or a second TL-loaded copy touches the same memory through
host libpthread directly — split-brain locking (§4 R1). The word in
guest memory must remain the one and only lock.

---

## 4. Risk catalogue

| # | Risk | Trigger | Effect | Mitigation |
|---|---|---|---|---|
| R1 | Split lock domains | Any copy/shadow of the object, or mixed TL-table vs. direct host calls | Two "owners", lost wakeups, silent data race | I2/I4; never copy; sole-owner rule |
| R2 | Non-identity VA (future modes) | Out-of-process TL, VA translation, slide bug | Kernel waits on wrong page; `EFAULT` spin in ulock-cond loop; garbage | I1 gate: assert identity at load; re-audit before any VA-mode work |
| R3 | Bad pointer crashes host | Guest passes wild `pthread_mutex_t*` | Host SIGSEGV inside libpthread, no guest PC (gate runs with fault jump disarmed) | §3 pre-touch intercept |
| R4 | Misaligned / page-end object | Packed struct, `buf+1`, object at mapping end | Native spill path needs up to +40 B; crossing into unmapped page faults in kernel wait | §6E tests; pre-touch full object catches it |
| R5 | Process-shared objects | `PTHREAD_PROCESS_SHARED` mutex/cond in shared mmap | Forces psynch path; requires same host VA in *both* processes and MAP_SHARED backing. TL regions are private anon — cross-process guest sharing silently becomes copy-on-write | Unsupported until §6F passes; detect pshared attr and warn |
| R6 | Mixed condvar pairing | Same condvar waited on with ulock mutex, then psynch mutex (e.g. recursive) | Host `PTHREAD_INTERNAL_CRASH` aborts process | Native parity; classify in tests, do not "fix" by translating |
| R7 | Cancellation while blocked in gate | Guest `pthread_cancel` (flag-based, checked between guest insns) while thread sits in host `pthread_cond_wait` | Cancel not delivered until wait returns/signals — divergence from native host-thread cancel | Either map guest cancel to host `pthread_cancel(host_thread)` (then host cleanup handlers run — they relock the mutex in host code, correct) or document as unsupported; §6F |
| R8 | Signals during gate | Host/GNU signal delivered to a thread mid-`__ulock_wait` | EINTR is handled internally by libpthread (cond: spurious wakeup); but TL's guest-signal delivery must not re-enter the interpreter on that thread while inside host libpthread | Keep guest delivery at instruction boundaries only (existing design); §6F EINTR test |
| R9 | Owner death / unlock-by-other | Thread exits holding lock; NORMAL mutex unlocked by another thread ("as semaphore") | ulock/psynch slow paths handle natively (`EOWNERDEAD` swap) — parity | §6F tests; TL thread teardown must not touch guest mutex words |
| R10 | Version drift | Guest built with much newer SDK than host OS (or vice versa) | Init-sig family is masked/stable; but future libpthread could add fields within the 56 B opaque (that's what it's for). Size is guaranteed only per SDK contract | Layout probe (§6A) run per host OS upgrade; keep probe in CI |
| R11 | `pthread_create` attr ignored | Guest sets stack size/QoS/detach via attr (§3 of `src/tl.c` logs-and-ignores) | Thread QoS defaults affect psynch priority inheritance/ceiling behaviour subtly; stack size affects overflow point | Already known divergence; note in cond/prio tests, don't conflate with mutex layout |
| R12 | Read-only segment mutex | Static mutex placed in `__DATA_CONST` by linker optimization | Host write faults inside gate | I7; report via R3 pre-touch (read succeeds, write faults later — pre-touch must also assert writability, e.g. probe-write sig word? No: rely on native parity + document) |
| R13 | Interpreter atomicity (absl/C++ atomics) | Guest CAS/LDAR/STLR implemented as separate load/store pairs | Fast paths of guest-side locks (absl) admit two owners — silent corruption, worse than a fault | §5.3(a), §6G precondition gate before any absl verdict |
| R14 | `fork` with locked guest mutex | Guest forks (host fork) while another guest thread holds a mutex | Child inherits locked word with dead owner port/thread-id; native Darwin has the same hazard without `pthread_atfork` reset | Document; §6F fork test expects native-parity behaviour or loud unsupported |

---

## 5. Abseil synchronization: the "host word" problem

### 5.1 Anatomy (guest-side, not pthread)

`absl::Mutex` (`absl/synchronization/mutex.h/.cc`) is a single
`std::atomic<intptr_t> mu_`. Uncontended: CAS `0 → kMuWriter`.
Contended: the word becomes
`(intptr_t)PerThreadSynch* | kMuWait | (low flag bits)`, where
`PerThreadSynch` is the first member of a per-thread
`ThreadIdentity` (allocated once, never freed, reused by later
threads; `kAlignment = 256`, low 8 bits of its address guaranteed
zero so flags can overlay). `absl::CondVar` is the same trick with
`cv_`. Blocking itself is delegated to a per-thread
`PerThreadSem` → a platform `Waiter`:

- **Darwin build (the relevant one):** no futex, and Abseil
  deliberately does not define `ABSL_HAVE_SEMAPHORE_H` on Apple
  (Darwin `sem_init` is deprecated), so `waiter.h` selects
  **`PthreadWaiter`** — which embeds a real `pthread_mutex_t` +
  `pthread_cond_t` + two counters inside the `ThreadIdentity`'s
  256-byte `waiter_state`. Slow path therefore bottoms out in
  guest `pthread_cond_wait` → host gate → §2 ulock/psynch. Two
  lock domains, by design: absl word (guest atomics) for queueing,
  pthread cond (host libpthread) for sleeping.
- Thread identity on Apple: C++11 `thread_local` mode
  (`ABSL_THREAD_IDENTITY_MODE_USE_CPP11`). The identity pointer
  lives in guest TLS; the object lives in guest heap
  (`LowLevelAlloc` → host `malloc` via trampoline today).

### 5.2 What "mutex with host word" breaks

The absl word, when contended, contains a **raw pointer plus flag
bits**. That pointer is only meaningful to code that dereferences
guest==host addresses with the *same* ThreadIdentity allocation.
Failure modes, in descending order of nastiness:

**(a) Guest atomics are the foundation — precondition, not detail.**
Abseil's fast path, its spinlock bits (`kMuSpin`), `CondVar`
spinlock bit, and `PerThreadSynch::state` transitions are all plain
guest atomic CAS/load/store on `mu_`/`cv_`. Host pthread machinery
cannot rescue these: if the interpreter executes guest
CAS/LSE/exclusive sequences as non-atomic load-check-store across
multiple host threads, two guest threads both "acquire" — silent
mutual-exclusion failure. (A quick audit of `src/tl.c` finds no
LDXR/CAS/LSE decode at all today, which at least faults loudly;
the dangerous middle state is a future *plain* implementation.)
**Gate:** the §6G atomicity probe (fetch_add/CAS counters, LDAR/STLR
flag visibility) must pass with true host atomics on the identity
address before any absl result is believed.

**(b) 256-byte alignment of ThreadIdentity.** `mu_` overlays flag
bits on the low 8 bits of the `PerThreadSynch*`. If the guest
allocation path (`aligned_alloc`/`posix_memalign` trampolined to
host, or TL-emulated) returns <256 B alignment, flags corrupt the
pointer — `GetPerThreadSynch()` masking then yields a wild node and
the waiter queue (`next`/`skip` circle) walks into garbage. This is
a concrete, testable TL integration point: log/assert
`identity % 256 == 0` at first `GetOrCreateCurrentThreadIdentity`
exit in test builds (§6H).

**(c) Two absl copies, one mutex object — forbidden.** If a guest
object embedding `absl::Mutex` is ever handed to host-native absl
(e.g. a dlopened x86_64 framework whose method locks a guest-passed
`absl::Mutex*`, or TL resolving `_ZN4absl6…Mutex4LockEv` to a host
dylib by name collision), each copy has its *own* `thread_local`
identity pointer for the same host thread. Copy A enqueues its
node pointer into `mu_`; copy B masks it out and dereferences it as
*B's* `PerThreadSynch` — wrong heap, wrong waiter_state, wakeups
posted to the wrong `PthreadWaiter` condvar → lost wakeup/deadlock
or wild queue traversal. **Rule: absl synchronization objects are
guest-only opaque. Resolve guest absl symbols to guest code only;
never pass `absl::Mutex/CondVar/SpinLock` across the guest↔host
boundary; host code must not interpret `mu_`/`cv_` words.** The same
rule covers `std::mutex` in libc++ (it *is* pthread underneath, but
the C++ object's address must still be the identity address host
libpthread waits on — true today, keep it that way).

**(d) The pthread word inside absl is fine — don't "help" it.**
`PthreadWaiter`'s embedded `pthread_mutex_t`/`pthread_cond_t` are
initialized by guest absl code via the normal gate (§1–§2 apply
verbatim, including sig transitions and the relative-timedwait
path absl uses on Apple). TL pre-touch validation (§3) must not
reject these: they live in heap-allocated `ThreadIdentity`, again
emphasizing that `in_regions()` is not a validity oracle.

**(e) Deadlock detection, TSan, stacktraces — cosmetic-to-excluded.**
Abseil deadlock detection records locks-held per identity and may
call `pthread` priority helpers; cycle-clock reads
`mach_absolute_time` (host trampoline returns the host counter —
fine); `HidePtr` XOR-masking of mutex addresses in debug-event
tables is internal to whichever absl copy owns the table (another
reason for (c)). TSan-instrumented absl diverts to `__tsan_mutex_*`
runtime calls that TL does not provide for guest code — exclude
TSan builds from the supported matrix initially (§6H).

**(f) Identity lifetime vs. TL thread teardown.** Abseil identities
are intentionally leaked/reused; cleanup runs via TLS/key
destructors. TL guest threads currently have no TLS-destructor
callbacks (README: unsupported), and each guest thread is a fresh
host thread with zeroed host TLS — so a new guest thread starts
with a null C++11 thread_local identity and allocates a fresh one:
correct, just leakier. The risk to test is the converse: a
*reused host thread* (TL reuses? currently one host pthread per
guest thread, no pool) carrying a stale identity pointer. Assert
in §6H with many create/join cycles.

**(g) Variant builds.** A guest absl built with
`ABSL_FORCE_WAITER_MODE=SEM` (or an old fork selecting `SemWaiter`)
uses Darwin `sem_t` (deprecated; host libSystem allocates a Mach
semaphore behind a pointer). Identity mapping makes it work
same-process, but `sem_clockwait` does not exist on Darwin so
timeouts degrade to timed loops. Detect the waiter mode from the
guest binary's symbols/config at load (log once) rather than
assuming; `PthreadWaiter` is the only mode §6H fully qualifies.

### 5.3 Decision

Support Abseil **only as a fully guest-interpreted library**: all
`absl::Mutex/CondVar/PerThreadSem` code runs in the interpreter,
only its leaf `pthread_cond_*`/`pthread_mutex_*`/`mach_absolute_time`
calls trampoline. TL implements no absl emulation and must never
resolve absl synchronization symbols to host copies. Qualification
is by the §6G+§6H gates; until they pass, absl-heavy guests are
"expected to fault loud (atomics) or hang (lost wakeup)" — both
detectable by the watchdog in §6I, neither acceptable as done.

---

## 6. Test strategy

Oracle principle: every guest test is built twice from the same
source — x86_64 native (runs directly on this host) and arm64
(runs under `tl`, since no arm64 hardware is available here).
Compare exit codes, return codes, and deterministic counters.
Never compare raw object bytes (owner ports, thread-ids, reserved
debug stamps, priorities differ legitimately — §1.3). Timeout
every run (10 s); on hang, capture host thread stacks
(`sample <pid>` / lldb) and classify: sitting in
`__ulock_wait`/`__psynch_*wait` = kernel-blocked (logic/wakeup
bug), spinning in interpreter = atomic/queue bug, blocked in gate
entry = TL lock-order bug (I8).

### A. Layout probe (static, per host-OS upgrade — R10)

- Guest probe prints/asserts: `sizeof`/align/`offsetof(__sig)` for
  all six types (§1.1), init-sig low-32 values for all six
  initializers (§1.2).
- Runtime probe: `memcmp`-free field dump after `init` and after
  `lock` (sig, opts word, locked word @24 nonzero→0 after unlock,
  cond sig pristine→CONF/CONE after first wait) on both builds;
  assert equality of *defined* fields only.
- Acceptance: sizes/alignments/sigs identical; locked-word behaviour
  matches (ulock path for default mutex on this host).

### B. Basic pthread contention (extends `tests-src/thread_test.c`)

- Existing: static-initializer mutex, 4 threads × 5000 increments =
  exactly 20000; `pthread_equal(pthread_self())` sanity. Keep green.
- Add: heap-allocated and `mmap`'d mutexes (exercises §3 pre-touch
  beyond `in_regions`), stack mutex in worker threads, recursive
  lock/unlock of the *same* static mutex from two threads
  (semaphore-mode unlock-by-other, R9), trylock success/failure
  returns (`EBUSY`).
- Stress: 8 threads × 200k lock/increment/unlock, exact total;
  repeat 20× under `timeout`. Any lost update = R13-class bug
  (here it should be impossible — host libpthread owns the word —
  so a failure indicts the gate/thread mapping, which is the point).

### C. Condvars and time

- Producer/consumer bounded queue (16 slots): `pthread_cond_wait`
  loop, signal-per-push, broadcast-per-close; 4 producers × 4
  consumers × 50k items, exact checksum, no lost wakeup in 20 runs.
- Spurious-wakeup tolerance: predicate-loop pattern only (guest
  code under test must loop; bare single-wait guests are buggy
  guests, not TL bugs).
- `pthread_cond_timedwait`: 50 ms timeout returns `ETIMEDOUT`
  (elapsed ≥40 ms, <5 s), then relocks; signal-before-timeout
  returns 0 promptly. `pthread_cond_timedwait_relative_np` same,
  relative 50 ms (this is absl's Darwin path — §5.1).
- Long signal storm: signaller thread signals with no waiters
  (must be a no-op, not a remembered count).

### D. Types, attributes, policies

- ERRORCHECK: double-lock → `EDEADLK`; unlock unlocked → `EPERM`.
  RECURSIVE: depth-counted lock ×3, unlock ×3, then trylock by
  other thread succeeds. (Both force psynch path — proves §2.2.)
- Attr round-trips through the gate: `mutexattr_settype/setpshared/
  setprotocol`, `condattr_setpshared`, then `init` with attr;
  verify `get*` echoes. Prio-ceiling mutex (protocol=PROTECT) lock/
  unlock contended — psynch prio path smoke.
- Policy env: run guest with `PTHREAD_MUTEX_DEFAULT_POLICY=1`
  (fairshare) vs unset; both must pass B/C (different kernel path,
  same semantics). Note TL inherits env into host libpthread
  unchanged — verify the env actually reaches host init (it is read
  once at libpthread global init, before guest entry).
- Mixed-pairing condvar (R6): document native crash vs. TL crash
  parity; expected = abort with libpthread diagnostic, classified
  "known/native", not a TL regression.
- Destroy: destroy locked → `EBUSY`; destroy init-sig → 0; destroy
  then re-init then lock works.

### E. Placement and pathological pointers (§3, R3/R4)

- Alignment sweep: mutex/cond at offsets 0,4,8,…,64 inside a buffer
  (8-aligned controls; 4-offsets exercise misalign spill); lock/
  cond-wait must work or fail *identically* on native and TL.
- Object ending at last 64/48 bytes of a guest mapping; object with
  4-aligned base ending at mapping end (spill-word boundary).
- Invalid pointers: NULL, unmapped guest VA, read-only page →
  must produce TL guest-PC fault report (exit 139-class), **not** a
  host crash with no PC. This is the acceptance test for the §3
  pre-touch intercept; without the intercept this test is expected
  to fail loudly on current code — that is the justification for
  the change.
- Zeroed (never-initialized) mutex lock: record native behaviour
  (EINVAL vs. crash) and require parity-or-loud-failure.

### F. Lifecycle hazards (parity-or-unsupported, explicitly classified)

- Owner death: thread locks, `pthread_exit` without unlock; next
  locker must eventually acquire (ulock `EOWNERDEAD` swap) — or be
  classified unsupported if native also wedges.
- `pthread_kill(thread, SIGUSR1)` to a cond_wait waiter: wait
  returns spuriously per POSIX (guest predicate loop rechecks);
  no lost signal count afterwards.
- Cancel: `pthread_cancel` on a cond_wait-blocked guest thread —
  record current behaviour; acceptance is either correct cleanup
  (mutex relocked-then-released by host cleanup, §4 R7) or a
  documented unsupported with loud diagnostic. No silent hang.
- `fork` single-threaded with an unlocked initialized mutex in the
  child: lock works in child. Multithreaded fork with locked
  mutex: classify (R14).
- Process-shared (R5): file-backed `MAP_SHARED` mutex+cond,
  two TL processes producer/consumer. Expected to fail today
  (private regions); acceptance = either passes (psynch+shared
  mapping) or a load-time warning is emitted and the guest is
  classified unsupported. Silent wrong answers are the failure.

### G. Guest atomics precondition (gates §5)

Run **before** any absl verdict:

- CAS counter: 8 guest threads × 100k `__sync_fetch_and_add` /
  CAS-loop increments on one guest word → exact total.
- Flag visibility: writer `LDAR/STLR` release-store, readers spin
  `LDAPR`/`LDAR` acquire-load (bounded spin + timeout in guest);
  all readers must observe.
- Multi-word: seqlock-style generation pair @guest addr under
  contention (mirrors what psynch seq words do natively — sanity
  that the interpreter's atomicity matches the memory model our
  host libpthread assumes for *guest* words).

### H. Abseil qualification

- Minimal guest program against a pinned arm64 absl build:
  `absl::Mutex` uncontended + contended (8 threads), `CondVar`
  wait/signal/broadcast with predicate, `ReaderMutexLock` shared/
  exclusive mix, `Mutex::Await` with timeout (exercises
  `timedwait_relative_np`), `Notification` (mutex+condvar+atomic
  flag), 1e5 lock/unlock cycles across 200 create/join cycles
  (§5.2f identity reuse). Compare final counters to the x86_64
  native build of the same source.
- Instrumentation (test builds only): assert `ThreadIdentity`
  address ≡ 0 mod 256 (§5.2b); dump `mu_` transitions
  `0 → kMuWriter → (ptr|kMuWait|…) → 0` for a scripted 2-thread
  contention and confirm the stored pointer equals the waiter's
  guest identity address and lives in a guest-accessible heap.
- Upstream subset: `mutex_test`/`condvar_test` (or the specific
  cases covering timeouts, reader/writer fairness, deadlock
  detection in a debug build) built for arm64, run under TL with
  the §6I watchdog. Full upstream suite is a stretch goal, not the
  gate.
- Negative test: TL must *not* resolve guest absl mutex symbols to
  a host dylib — run with a host absl on the search path and assert
  via `TL_TRACE_IMPORTS` that resolution stayed guest-side
  (§5.2c).

### I. Soak, watchdog, regression

- 10-minute soak: B+C+H guests looped with iteration counters;
  periodic stack samples must show progress (blocked-in-wait is
  fine, identical stacks for >60 s is a hang).
- `make test` (existing suite incl. `thread_test`) green after any
  §3 intercept change; `TL_TRACE_IMPORTS=1` run shows exactly one
  line per pthread symbol (no accidental double-gating).
- CI matrix note: layout probe (A) per macOS SDK/host upgrade;
  B–D per TL release; G–H per absl version bump in test guests.

---

## References (local unless noted)

- `TranslationLayer/src/tl.c` — generic gate, `pthread_create/self/`
  `join/detach/exit` intercepts (`host_call_dispatch`), region
  registry limits (`in_regions` vs. host-heap pointers, ll. 59–87).
- `TranslationLayer/tests-src/thread_test.c` — existing static-mutex
  counter test (§6B basis).
- `TranslationLayer/agents/09-threads-signals.md` §10 — Linux-futex
  design for the (superseded-for-Darwin-guests) direction; this doc
  is its Darwin-guest counterpart.
- macOS SDK (this host): `usr/include/sys/_pthread/_pthread_types.h`
  (sizes), `usr/include/pthread/pthread_impl.h` (init signatures),
  `usr/include/pthread.h` (initializers, prototypes).
- Apple open-source `libpthread`: `src/types_internal.h` (internal
  layouts §1.3), `src/pthread_mutex.c` (ulock eligibility, psynch
  seq/tid, misalign), `src/pthread_cond.c` (ulock/psynch cond state
  machines, sig transitions).
- Abseil (upstream): `absl/synchronization/mutex.cc` (`mu_` word,
  waiter queue), `absl/synchronization/internal/waiter.h`
  (selection order), `pthread_waiter.{h,cc}` (Darwin `PthreadWaiter`),
  `absl/base/internal/thread_identity.h` (`PerThreadSynch`,
  256 B alignment, Apple TLS mode), `absl/base/config.h`
  (no `ABSL_HAVE_SEMAPHORE_H` on Apple).
- Empirical probe: `probe10.c` compiled x86_64 (native run) and
  arm64 (object inspection) on macOS 15.8.5 — sizes, init bytes,
  post-init/post-lock word values quoted in §1.1–§1.3.
