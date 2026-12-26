# 09 — Threads & Signals

Status: **Design**. MVP is **single-threaded** (main guest thread only);
every structure below is built for N threads so Phase 1 does not break ABI.
Owner area: guest thread lifecycle, TLS, stacks, host→guest signal faults,
guest `setjmp`/`longjmp` emulation.

Scope decisions (assumptions, stated once):

- Host: macOS / Apple Silicon (`arm64`), host threads are native pthreads.
  Guest: x86_64 Linux ELF executed by our interpreter (block dispatch loop).
- Guest threads map **1:1 onto host pthreads** in Phase 1+. No M:N scheduler.
- MVP: `pthread_create` is intercepted and returns `EAGAIN` (see §2). All
  other paths (TLS, stacks, fault reporting) are implemented for the main
  thread and *shaped* for N.
- GCD/libdispatch is **deferred entirely** (§9).

---

## 1. Principles

1. **Guest state never lives in host registers across a boundary.** The
   authoritative guest register file, guest `rsp`, and guest FS base live in
   a heap-allocated `ThreadContext`. The interpreter loads/stores them per
   block; host `rsp`/`lr`/`x19…` are private to the interpreter.
2. **Host TLS ≠ guest TLS.** Host `__thread` holds *our* per-host-thread
   pointer. Guest `%fs:` is emulated memory. Confusing the two is the #1 bug
   source in this subsystem (§5).
3. **Synchronous host faults are safety nets, not the mechanism.** Wherever
   the interpreter dereferences guest memory it first checks the guest
   mapping registry (soft-MMU). Host `SIGSEGV`/`SIGILL` handling (§7) exists
   for the cases that slip through and must always report the *guest* PC.
4. **Never mix jump buffers.** Host `sigsetjmp` (fault landing pad) and guest
   `jmp_buf` are different universes (§8). They must never be passed across
   the boundary in either direction.
5. **Intercept at the guest-libc boundary, emulate in the host.** We do not
   run the guest's `pthread_create` implementation (it issues `clone` into a
   kernel we don't have). We provide its semantics ourselves (§4).

---

## 2. MVP roadmap

| Capability | MVP (single-thread) | Phase 1 (N threads) | Phase 2 |
|---|---|---|---|
| Main thread + guest stack + auxv | ✅ | ✅ | ✅ |
| `pthread_create` / trampoline | ❌ returns `EAGAIN`, logged | ✅ 1:1 trampoline | `clone3`, cancel |
| Per-thread guest stacks + guards | ✅ main only | ✅ attr-aware | growable stacks |
| Guest TLS (static, `PT_TLS`) | ✅ main only | ✅ per-thread copy | `DTV`/`dlopen` dynamic TLS |
| Guest `errno` via TLS slot | ✅ | ✅ per-thread | — |
| Guest `pthread_key_*` / destructors | ⚠️ stub `ENOTSUP` | ✅ | ordering/cancel dtors |
| Host fault → guest-PC report | ✅ | ✅ | guest signal delivery |
| Guest signal handlers/`sigaltstack` | ⚠️ registry stub, fatal-on-delivery | ⚠️ queued, delivered at insn boundary | full frame/restorer |
| Guest `setjmp`/`longjmp` | ✅ emulated (§8) | ✅ | mixed guest-asm longjmp audit |
| Futex-backed sync primitives | ⚠️ single-thread fast paths | ✅ via syscall layer (§10) | robust futexes |
| GCD/libdispatch | ❌ deferred | ❌ deferred | Darwin-personality only (§9) |
| `fork` from multithreaded guest | n/a (single) | ⚠️ child = 1 thread, reset | `pthread_atfork` hooks |

`EAGAIN` in MVP is deliberate and loud (diagnostic + counter), never a silent
fake-success: a guest that ignores the return value and uses the uninitialised
`thread` handle will fault deterministically at first use, which is preferable
to corrupt "virtual" concurrency.

---

## 3. Thread model

```
host pthread ──1:1── GuestThread
                       ├─ ThreadContext (heap, host-TLS reachable)
                       ├─ guest register file (authoritative copy)
                       ├─ guest stack region (mmap, guard page below)
                       ├─ guest TLS block (guest_tp → guest TCB)
                       └─ guest signal state (pending/blocked masks)
```

### 3.1 `ThreadContext` (proposed `include/tl_threads.h`, not created by this doc)

```c
typedef struct ThreadContext {
    pthread_t        host_thread;
    uint64_t         guest_tid;          /* gettid() value seen by guest   */
    guest_addr_t     guest_pthread_t;    /* value returned by pthread_self */
    guest_addr_t     guest_tp;           /* emulated %fs:0 base            */
    GuestRegs        regs;               /* rax…r15, rip, rsp (authoritative) */
    GuestStack       stack;              /* §6                               */
    GuestTLS         tls;                /* §5                               */
    sigsetjmp_buf_t  host_fault_jmp;     /* HOST ONLY — §7.4, never guest-visible */
    FaultRecord      fault;              /* preallocated, §7.3             */
    uint64_t         pending_signals;    /* guest bitmask                  */
    uint64_t         blocked_signals;    /* guest bitmask                  */
    ThreadState      state;              /* NEW→RUNNING→EXITING→EXITED→JOINED */
    guest_addr_t     exit_value;         /* guest retval stored for join   */
    int              detached;
} ThreadContext;
```

- One `ThreadContext` per guest thread, allocated on the host heap (never on
  a guest or host stack, never exposed to guest code except the deliberately
  guest-visible `guest_pthread_t`/`guest_tp` *addresses*).
- Reachable from any host thread via a single host `__thread ThreadContext *tl_self`
  (fast TPIDR_EL0 read — also safe to touch in a signal handler, §7).
- Registry: fixed table `ThreadContext *tl_threads[TL_MAX_THREADS]` guarded by
  one host mutex; slot 0 is main. MVP preallocates the table with
  `TL_MAX_THREADS ≥ 2` even though only slot 0 is creatable — hooks, not hacks.
- `guest_tid`: allocate from a host atomic counter starting above the host PID
  space mismatch… note guest `gettid()` ≠ host TID on macOS (Mach ports); the
  syscall layer must translate, never leak host IDs to the guest.

---

## 4. `pthread_create` and the guest start routine

### 4.1 Interception points (in preference order)

1. **Guest libc symbol interposition** — `pthread_create(pthread_t*, attr*, start, arg)`
   resolved through the normal PLT/symbol-hook path used by other libc
   functions. This is the MVP/Phase-1 path: we bypass guest `clone` machinery
   entirely and apply POSIX semantics ourselves.
2. **`clone`/`clone3` syscall emulation** (fallback, Phase 1) — a guest (e.g.
   musl's internal `pthread_create`, or direct `clone` users) that reaches the
   syscall layer without crossing (1). The syscall handler extracts
   `fn`/`arg`/`stack` from the guest register/stack layout per `clone` ABI
   and funnels into the same internal `tl_thread_create()` core. Flag-gated:
   if both paths ever fire for one creation, that is a bug — assert/log.
3. There is **no** path where guest code runs its own thread-startup asm on a
   host thread. Guest `clone` child-stack conventions are emulated, not executed.

### 4.2 Guest ABI at the boundary

x86_64 SysV: `rdi=thread*`, `rsi=attr*`, `rdx=start_routine`, `rcx=arg`,
returns `int` in `rax` (errno-style: `0`, `EAGAIN`, `ENOMEM`, `EINVAL`,
`EPERM` — **not** `-1`+`errno`). The interceptor:

1. Validates `thread*` writable in guest memory; `start_routine` inside a
   guest executable mapping. Failures return the POSIX code, create nothing.
2. Reads the **host-side mirror** of `attr` (§4.5) — never parses the guest's
   opaque `pthread_attr_t` layout directly (glibc/musl/Bionic layouts differ).
3. Allocates `ThreadContext`, guest stack (§6), guest TLS copy (§5.3), and a
   heap `StartRequest{ start_routine, arg, ctx }`. The request **must** be
   heap-owned: `arg` and the request must outlive the creating thread doing
   anything else (classic lifetime race if taken by reference).
4. Creates the host pthread with the trampoline (§4.3). On host failure,
   unwinds *all* allocations and returns `EAGAIN`/`ENOMEM` — no partial thread.
5. Writes the new `guest_pthread_t` to `*thread*` **only on success**.

### 4.3 Host trampoline → guest entry

```c
static void *tl_guest_thread_trampoline(void *host_arg) {
    StartRequest *req = host_arg;
    ThreadContext *ctx = req->ctx;
    tl_self = ctx;                                   /* host TLS (§5.1)      */
    ctx->regs.rip = req->start_routine;              /* guest entry          */
    ctx->regs.rsp = guest_stack_top(ctx) - 8;        /* pretend retaddr slot */
    *(guest_addr_t *)(guest_stack_top(ctx) - 8) = TL_THREAD_EXIT_SENTINEL;
    ctx->regs.rdi = req->arg;
    ctx->guest_tp = tls_template_copy(ctx);          /* §5.3, fresh copy     */
    /* all other guest regs zero except rsp/rip/rdi; FPU/MXCSR defaults hook */
    tl_dispatch_loop(ctx);                           /* returns on sentinel  */
    /* guest start_routine returned: rax = retval */
    ctx->exit_value = ctx->regs.rax;
    tls_run_destructors(ctx);                        /* §5.5                 */
    tl_self = NULL;
    return (void *)(uintptr_t)ctx->exit_value;       /* host side only        */
}
```

Entry invariants the interpreter must establish before the first fetched guest
instruction (checklist — test each):

- `rsp ≡ 8 (mod 16)` at entry (SysV: `rsp ≡ 0` just before the `call`, return
  address pushed → 8). Misalignment breaks guest SSE locals silently.
- `[rsp] == TL_THREAD_EXIT_SENTINEL`, a reserved guest VA in a page that
  contains **no** executable guest code. The dispatch loop checks
  `rip == sentinel` *before fetch* — sentinel handling must not depend on
  page contents (no reliance on `hlt`/`ud2` bytes being present).
- `rdi = arg` exactly as passed; `arg` ownership transfers to the new thread.
- `guest_tp` set, `%fs:` accesses resolve via §5.2 from instruction 1.
- Signal mask inherited from creator; pending set cleared (POSIX).
- Host stack is a *separate* allocation sized for interpreter depth (§6.3) —
  never alias it with the guest stack.
- Dispatch loop is **iterative across guest blocks** (tail-chained), so host
  stack depth is O(1) in guest call depth. Any recursive helper in the
  interpreter reintroduces host-stack growth — audit in review.

### 4.4 Exit paths

| Guest action | Semantics |
|---|---|
| `ret` to sentinel | `rax` = exit value; run TLS dtors; state→`EXITED` |
| `pthread_exit(v)` | same as above with `v`; intercepted, never returns to guest |
| `exit` syscall / `return` from `main` | **this thread only** in Linux `exit` semantics… but guest glibc `exit()` flushes stdio then `exit_group`. Interceptor distinguishes: raw `exit` syscall from a secondary thread = thread termination; glibc `exit()`/`exit_group` = process termination. Document per-libc in the syscall table. |
| `exit_group` syscall | process-wide: mark all threads, tear down, `exit(guest_status)` on host |
| Host fault (§7) | `EXITED` never reached; process-fatal path in MVP |

`pthread_join` copies `exit_value` to `*retval` (if non-NULL) after the host
`pthread_join` completes, then frees stack/TLS/`ThreadContext` and frees the
registry slot. `pthread_detach` sets the flag; joinable→detached races are
resolved by `state` transitions under the registry lock (no double-free, no
use-after-free of `ctx` while the trampoline still writes `exit_value` —
the `StartRequest`/`ctx` outlive the host thread via the registry ref).

`pthread_self` returns `ctx->guest_pthread_t` (guest TCB address, §5).
`pthread_equal` compares those values. `pthread_once`, `sched_yield`:
straightforward host-backed implementations; `pthread_cancel` is Phase-2
stubbed `ENOTSUP` (cancellation points in interpreted code are a project of
their own).

### 4.5 `pthread_attr_t` mirroring

Guest attr structs are libc-private and mutually incompatible. Strategy:
**intercept the setters** (`pthread_attr_setstacksize`, `…_setdetachstate`,
`…_setstack`, `…_setguardsize`, …) against a host-side mirror struct keyed by
the guest attr address, and read only the mirror in `pthread_create`.
Defaults when `attr == NULL` or no mirror exists: 8 MiB stack, joinable,
guard size = platform page round-up. `setstackaddr` (caller-supplied stack)
is honoured in Phase 1 by *not* freeing memory we do not own; MVP logs and
uses our own stack (documented divergence).

---

## 5. TLS

### 5.1 Two unrelated things both called "TLS"

| | Host TLS | Guest TLS |
|---|---|---|
| Mechanism | `__thread ThreadContext *tl_self` | Emulated `%fs:` segment |
| Contents | Our `ThreadContext*` | Guest `errno`, guest libc TCB, `__thread` vars |
| Lifetime | Host pthread lifetime | Guest thread lifetime |
| Guest-visible? | **Never** | Yes — addresses are guest memory |

### 5.2 Emulating `%fs:`

Apple Silicon has no FS/GS base to hijack (and macOS reserves TPIDR_EL0 for
its own pthreads) — so guest FS is **purely emulated**:

- The interpreter decoder resolves every `%fs:offset` operand to
  `ctx->guest_tp + offset`, bounds-checked against the guest TLS block span
  via the mapping registry. A wild FS offset is a guest segfault (§7), never
  a host dereference.
- `arch_prctl(ARCH_SET_FS, addr)` / `ARCH_GET_FS`: update/read
  `ctx->guest_tp` only. **Never** call the host equivalent.
- i386 `set_thread_area` (if i386 guest ever supported): same rule, `GDT`→`guest_tp`.
- `guest_tp` points at the guest TCB: on x86_64 Linux glibc `*(void**)%fs:0`
  is the TCB self-pointer, and `pthread_t` values are TCB addresses. musl and
  Bionic differ in TCB layout — the loader's TLS template (§5.3), not our
  struct, defines the bytes; we only guarantee `guest_pthread_t == guest_tp`
  where the guest libc expects it, verified per-libc-profile in tests.

### 5.3 Allocation

- **Main thread (MVP):** loader builds the static TLS block from `PT_TLS`
  (template + `.tbss` zero-fill), `guest_tp` = block base as the guest libc
  profile requires. This must happen before `__libc_start_main`/entry runs.
- **Secondary (Phase 1):** copy template bytes into a fresh allocation,
  zero the bss tail, point `guest_tp` at the copy. Template source is the
  *loader's* template, not the main thread's (possibly mutated) copy.
- **Dynamic TLS** (`DTV`, `__tls_get_addr` for `dlopen`ed modules): deferred.
  MVP/Phase-1 stub returns a diagnostic fault rather than a wrong address.
  Hook: `tl_tls_get_dynamic(ctx, module, offset)` → `ENOTSUP` today.

### 5.4 `errno`

Guest `errno` is a guest-TLS `int` (address from `__errno_location()`).
Host `errno` is interpreter-private. Rules:

- Syscall/libc emulation writes the translated guest errno to the *guest*
  slot (`ctx->guest_tp + errno_offset(libc_profile)`) on failure, `0`/untouched
  on success per POSIX.
- Interpreter code must save/restore host `errno` around any host call whose
  result it inspects later — host errno is scratch, never state.
- Fault path (§7) writes guest `errno = EFAULT` where the fault is a guest
  memory error surfaced as a return value instead of a signal (Phase 2).

### 5.5 Keys and destructors (hook; Phase 1)

`pthread_key_create/setspecific/getspecific` operate on a per-thread array in
guest TCB memory (guest-visible), mirrored by a host array in `ThreadContext`
for destructor iteration on exit: repeat passes while any slot cleared its
value, max `PTHREAD_DESTRUCTOR_ITERATIONS`. MVP: `pthread_getspecific` on the
main thread's statically-zeroed array works trivially; creation returns
`ENOTSUP` with a counter. Cancellation-time destructors: Phase 2 with cancel.

---

## 6. Stacks per thread

### 6.1 Layout (secondary threads)

```
high addr ┌─────────────────────────┐
          │ guest stack top (rsp)   │  rsp ≡ 8 (mod 16) after sentinel push
          │      grows down ↓       │
          │                         │
low addr  ├─────────────────────────┤
          │ guard page(s) PROT_NONE │  §6.4 overflow detection
          └─────────────────────────┘
```

- Allocation: `mmap(NULL, round_up(size, page)+guard, PROT_READ|PROT_WRITE,
  MAP_PRIVATE|MAP_ANONYMOUS|MAP_NORESERVE)`, then `mprotect` the bottom
  `guard` bytes (≥16 KiB, page-rounded) to `PROT_NONE`. On macOS the mapping
  is lazily committed by the VM system; do not `memset` the fresh stack.
- Default size 8 MiB (matches typical `ulimit -s`); attr `stacksize` honoured
  with a floor of 64 KiB and a sanity ceiling (log + clamp, never trust guest input).
- 128-byte SysV red zone below `rsp` is guest-convention only — the interpreter
  must not itself write into `rsp-128 … rsp` except as guest instructions do.
- Caller-supplied stack (`attr_setstack`): Phase 1 uses it read-only,
  never `munmap`s it, validates alignment/writability via the registry.

### 6.2 Main thread stack

Loader-owned, same guard discipline, but the top carries the SysV initial
process layout: `argc, argv[], NULL, envp[], NULL, auxv[]` at the initial
`rsp`. Stack splitting (arg strings at very top) is the loader agent's
contract; this doc only requires: guard page present, `rsp` 16-byte aligned
at `_start`, and the region registered in the mapping table as guest-writable
non-executable.

### 6.3 Host stack ≠ guest stack

The interpreter runs on the host pthread stack; interpreted guest pushes go to
the guest stack allocation. These must be different memory with different
sizes: host pthread created with `pthread_attr_setstacksize` ≥ 8 MiB in
Phase 1 (interpreter C recursion per block) regardless of guest stack size.
A guest stack overflow must never present as host stack exhaustion and vice
versa — §6.4 distinguishes them by fault address.

### 6.4 Overflow

Fault address inside the current thread's guard bytes → classification
`STACK_OVERFLOW` (§7.2): report guest PC, guest `rsp`, limit; MVP exits the
process with the diagnostic (guest `SIGSEGV` delivery with `SA_ONSTACK`
recovery is Phase 2). No auto-grow in MVP/Phase 1 (fixed `mmap` size stated
in the log line — silent growth masks infinite-recursion bugs).

---

## 7. Signal handling

### 7.1 Host handler installation (once, main thread, before guest entry)

Install with `sigaction(SA_SIGINFO)` for `SIGSEGV, SIGILL, SIGBUS, SIGFPE,
SIGTRAP, SIGABRT, SIGSYS`. Synchronous signals are **not** masked in any
thread (a blocked synchronous fault is undefined behaviour). Async signals
(`SIGINT` etc.) are blocked in secondary host threads; MVP default action:
terminate guest process with the conventional `128+sig` status, logged.
`SIGPIPE`: ignore host-side; guest-visible behaviour is the syscall layer's
(`EPIPE` + guest `SIGPIPE` in Phase 2), never an accidental host death.

The handler body is restricted to async-signal-safe operations only:
read `tl_self` (host TLS), fill the preallocated `ctx->fault`, `siglongjmp`
to the landing pad (§7.4). **No** allocation, locking, logging, or guest-memory
access in the handler. All formatting happens after landing.

### 7.2 Fault classification — the heart of this doc

On landing, classify (in order):

1. `guest_pc == TL_THREAD_EXIT_SENTINEL` → not a fault (normal thread exit).
2. Fault address ∈ current thread's stack guard bytes → `STACK_OVERFLOW`.
3. Fault address ∈ a registered guest mapping → genuine **guest** fault:
   the guest dereferenced unmapped/wrong-permission memory, or fetched from
   non-executable memory. This is the expected `SIGSEGV` case (null deref,
   wild pointer, bad call target).
4. Fault address ∈ no guest mapping → **host interpreter bug** (bad host
   pointer arithmetic, block-cache corruption). Still report guest PC (last
   good value in `ctx`), plus host PC/backtrace — the guest PC is the only
   useful locator the user has.
5. `SIGILL` specialisation: guest PC at a guest `ud2`/illegal opcode ∈ guest
   mapping → guest `SIGILL` (or unimplemented-instruction report naming the
   opcode bytes at `guest_pc`); host `ud2`/`__builtin_trap` site (arm64 host)
   reached with `guest_pc` elsewhere → interpreter bug, same reporting.
   Interpreter-detected unknown opcodes should record a fault and jump to the
   landing pad directly — do **not** actually raise `SIGILL` and rely on the
   host to catch our own trap (self-raising hides the distinction in case 4/5).

Mapping-registry lookup in the *handler* is forbidden (locks); classification
uses only `ctx` fields and the fault address, all pre-declared.

### 7.3 Reporting format (required fields, one block, stderr)

```
[tl:fault] kind=guest-segv sig=11 guest_pc=0x… guest_rsp=0x… fault_addr=0x…
           host_pc=0x… block=0x… guest_bytes=<16 bytes at guest_pc> tid=…
```

`guest_pc` is `ctx->regs.rip` as of the last completed guest instruction —
the interpreter must update it eagerly per block so it is never stale by more
than one block. A fault report without `guest_pc` is a bug in this subsystem.

### 7.4 Landing pad

Per thread, before entering `tl_dispatch_loop`:

```c
if (sigsetjmp(ctx->host_fault_jmp, 1) != 0) { /* landed from handler */
    report_and_exit(ctx);                      /* §7.2/7.3, then fatal   */
}
tl_dispatch_loop(ctx);
```

MVP policy after landing: log (§7.3), then terminate the guest process
(`139` for `SIGSEGV`, `132` for `SIGILL`, i.e. `128+sig`, unless the host
harness overrides). Phase 2 replaces "terminate" with guest-signal delivery
(§7.5) when a handler is registered. Re-entrancy: a fault while already in
`report_and_exit` (flag in `ctx`) → dump minimal record and `_exit(128+sig)`.

An optional per-thread host altstack (`sigaltstack`, 64 KiB) with
`SA_ONSTACK` is a Phase-1 hook so the handler survives host-stack exhaustion
from interpreter recursion; MVP notes it as designed-but-off.

### 7.5 Guest signal delivery (Phase 2 design, MVP stubs)

Guest `rt_sigaction`/`rt_sigprocmask`/`sigaltstack` syscalls update a
per-thread **registry** — the guest handler address is never installed as a
host handler (host frame ABI ≠ guest frame ABI; the handler must run as guest
code through the interpreter):

- Delivery point: top of the dispatch loop, between guest instructions, when
  `pending & ~blocked != 0`. Never mid-block, never from the host handler.
- Frame construction on the guest stack: `ucontext`-style guest frame +
  restorer = a second sentinel (`TL_SIGRETURN_SENTINEL`); `sigreturn`
  syscall emulation restores guest regs/mask from the frame and resumes.
- `SA_ONSTACK` selects the guest altstack if registered.
- Synchronous guest signals (`SIGSEGV` from §7.2 case 3) honour the same
  path; with no guest handler, default action = process termination with the
  §7.3 report (which is exactly the MVP behaviour — Phase 2 is additive).

MVP registry keeps the structs and counters (`deliveries_deferred`) so Phase 2
is wiring, not redesign. Linux→Darwin signal *number* mapping lives in the
syscall layer; this subsystem works in guest numbers internally and translates
only at the host-signal edge.

### 7.6 Syscall surface owned/hooked here

`clone, clone3, set_tid_address, arch_prctl, set_thread_area, futex (§10),
rt_sigaction, rt_sigprocmask, rt_sigpending, rt_sigsuspend, sigaltstack,
sched_yield, gettid, exit (thread) vs exit_group (process)`. Everything else
`threading-adjacent` (`getcpu`, `set_robust_list`) → stub `ENOSYS` + counter
in MVP, never silent 0.

---

## 8. `setjmp`/`longjmp` incompatibility

### 8.1 Why they are incompatible

| | Guest (x86_64 glibc/musl) `jmp_buf` | Host (arm64 macOS) `jmp_buf` |
|---|---|---|
| Saved regs | `rbx, rbp, r12–r15, rsp, rip` | `x19–x28, sp, lr` (+ FP regs) |
| Pointer encoding | glibc *mangles* `rsp`/`rip` with a TLS pointer guard | opaque, different scheme |
| Stack it restores | guest stack allocation | host pthread stack |
| Signal mask (`sigsetjmp`) | guest mask field | host mask |

Passing either buffer to the other's implementation restores garbage registers
onto the wrong stack — immediate crash at best, silent corruption at worst.

### 8.2 Rules (MUST / MUST NOT)

- **MUST NOT** pass a guest `jmp_buf*` to host `longjmp`/`siglongjmp`, nor a
  host `jmp_buf*` to guest code, in either direction, ever.
- **MUST** implement guest `setjmp, _setjmp, sigsetjmp, __sigsetjmp, longjmp,
  siglongjmp` (all versioned-symbol variants) as interpreter-level emulations
  (§8.3) operating purely on the guest register file.
- The host fault landing pad (§7.4) is a *separate* host `sigsetjmp_buf` in
  `ThreadContext`, invisibly namespaced from anything guest-facing.
- Interpreter-internal error handling uses return codes / the §7.4 pad only —
  never a guest-visible longjmp (missed-jump = corrupted guest state).

### 8.3 Guest emulation design

On intercepted `setjmp`-family entry, snapshot a **host-side**
`GuestJmpBuf{ GuestRegs saved; guest_addr_t jb_addr; uint64_t saved_mask (sigsetjmp);
libc_profile_id }` stored in a host table keyed by the guest `jmp_buf` address
(guest buffer contents are *also* written in the guest libc's expected layout
where the profile is known, for guests that inspect/manipulate fields directly —
best-effort, logged when profile unknown). On intercepted `longjmp`:

1. Look up snapshot by guest `jmp_buf` address; missing → fatal diagnostic
   (§7.3-shaped, kind=`bad-longjmp`) — this catches host/guest buffer mix-ups.
2. Restore `ctx->regs` from snapshot; set the value-register (`rax` at the
   `setjmp` return site) to `longjmp`'s `val` (0 → 1, per C standard).
3. `rip := snapshot.rip` (the instruction after the intercepted `setjmp` call),
   `rsp := snapshot.rsp`; for `siglongjmp`, also restore `blocked_signals`.
4. Resume the dispatch loop. No host stack unwind occurs — host frames between
   the two guest points simply return normally through the trampoline/dispatch
   loop, which is precisely why this is safe.

### 8.4 Caveats

- **Pure guest-asm setjmp/longjmp pairs** (both sides guest machine code)
  work unchanged: they save/restore the guest register file through guest
  memory. The danger is only *mixed* pairs (guest asm + intercepted libc, or
  C++ EH/`_Unwind` crossing the boundary), so: versioned-symbol interception
  must be all-or-nothing per libc profile — audit the symbol list, don't
  discover misses in the field.
- glibc pointer mangling means a guest buffer written by *real* guest glibc
  code (if any path executes it) won't match our plain snapshot. Mitigation:
  the interception table must win over guest PLT resolution for every
  `jmp_buf` symbol; a mangled buffer reaching `longjmp` lookup fails loudly
  (§8.3 step 1) instead of corrupting state.
- `longjmp` out of a guest signal handler (Phase 2) additionally restores the
  mask snapshot — same table, `sigsetjmp` flag on the entry.

---

## 9. GCD / libdispatch — deferred

**Decision: no GCD in the translation core, MVP or Phase 1.**

- The Linux guest has no dispatch types, blocks, or Mach semantics to map
  onto; exposing `dispatch_*` would leak host (arm64/objc-block) ABI into
  x86_64 guest code. Guest concurrency is expressed with pthreads/futexes,
  which §4/§10 cover.
- If a future guest personality is a Darwin binary, GCD belongs to *that*
  personality layer (its own block/clang-runtime ABI), not here.
- Implementation: host code in this subsystem uses pthreads only
  (`pthread_once` for one-time init — never `dispatch_once`, and never any
  dispatch call from a signal handler or trampoline). No `dispatch_*` symbols
  are registered in the guest interposition table; a guest import of one
  surfaces as an unresolved-symbol diagnostic, which is the correct failure.
- Hook left behind: the thread-creation core takes a `ThreadStartFn` +
  policy enum (`TL_THREAD_POLICY_PTHREAD_1TO1` today). A future
  `…_DISPATCH_POOL` policy could be added behind that seam without touching
  callers — adding the enum value later is the whole design commitment now.

---

## 10. Synchronisation boundary (futex)

Guest `pthread_mutex/cond/rwlock` fast paths run in guest libc; contended
paths bottom out in the `futex` syscall. Ownership: the **syscall layer**
implements `futex` ops on host primitives (ppoll-style wait on a host
mutex/cond or mach semaphore) keyed by guest address; this subsystem owns
only the per-thread context that futex waits need:

- `futex` entered with `tl_self` set, guest `tid` translated (§3.1), and the
  wait released promptly on thread exit/process teardown (no orphan waiters).
- MVP single-thread: futex fast paths + `FUTEX_WAIT` that would block return
  `EAGAIN`-style diagnostics instead of deadlocking against ourselves.
- Robust-futex owner-death (`FUTEX_LOCK_PI`, `set_robust_list`): Phase-2 hook,
  stub `ENOSYS` now. Deadlock detection across guest threads: Phase 2.

Interpreter-level concurrency hooks (for Phase 1, designed now): block cache
and mapping registry must be safe for concurrent dispatch (lock or RCU —
owner's choice documented there); MVP runs them under one global lock, which
is acceptable *only* while `TL_MAX_THREADS` creatable == 1.

---

## 11. Testing / acceptance

MVP (must all pass):

- [ ] Null-deref guest program → §7.3 report with correct `guest_pc`, exit 139.
- [ ] Guest `ud2` / execution of data → report names bytes at `guest_pc`, exit 132.
- [ ] Guest infinite recursion → `STACK_OVERFLOW` classification (not host crash).
- [ ] Guest `setjmp`/`longjmp` across nested calls, `val==0→1`, `sigsetjmp` mask restore.
- [ ] `pthread_create` → `EAGAIN` + counter incremented, process otherwise healthy.
- [ ] `%fs:-offset` `errno` read/write per-thread (main); `arch_prctl(SET_FS)` round-trip.
- [ ] Host-bug injection (deliberate bad host deref in a test hook) → classified
      host bug, still prints last guest PC.

Phase 1 (gate for flipping `TL_ALLOW_SECONDARY_THREADS`):

- [ ] N-thread create/join sum test (e.g. 8×100k increments, exact total), detach test.
- [ ] Per-thread `errno` isolation under contention; TLS `__thread` var isolation.
- [ ] `pthread_exit` value delivery; return-to-sentinel path coverage.
- [ ] Contended futex mutex stress (guest libc mutexes, no missed wakeups).
- [ ] `fork` in single-threaded guest still works; multithreaded `fork` resets to 1 thread.

---

## 12. Risks / open questions

1. **libc profile drift** — attr/TLS/`pthread_t` layouts differ (glibc/musl/
   Bionic, versioned symbols). Owner: loader/syscall agents to pin profiles;
   this doc's mirrors (§4.5, §5.2) are the mitigation, profiles are the risk.
2. **`clone` vs `pthread_create` double-creation** if a guest libc bypasses
   interposition (§4.1). Needs a syscall-layer audit against each supported libc.
3. **Interpreter recursion** reintroducing host-stack growth (§4.3/§6.3) —
   keep the dispatch loop iterative; measure host stack in stress tests.
4. **`siglongjmp` landing pad vs Phase-2 guest delivery** — §7.5 must reuse,
   not replace, §7.4 classification, or fault reports will regress.
5. **Robust mutexes / `FUTEX_LOCK_PI`** (§10) — owner-death semantics may force
   host-primitive choices that constrain the futex design; raise before Phase 1.
6. **macOS signal quirks** — `SIGKILL`/`SIGSTOP` uncatchable, Mach exception
   ports intercept some faults before POSIX signals on some configs; verify
   §7.1 delivery empirically on the target macOS version (test, don't assume).

---

## Appendix — symbol/syscall inventory (status today)

Legend: ✅ MVP · ⚠️ stub/hook · ❌ deferred · 🔜 Phase-1

| Surface | Status | § |
|---|---|---|
| `pthread_self/equal/once`, `sched_yield` | ✅ main thread | 4.4 |
| `pthread_create/join/detach/exit` | ⚠️ `EAGAIN` MVP → 🔜 | 4 |
| `pthread_attr_*` setters/getters | ⚠️ mirror, defaults | 4.5 |
| `pthread_key_*/getspecific/setspecific` | ⚠️ read-only main → 🔜 | 5.5 |
| `pthread_cancel/testcancel` | ❌ `ENOTSUP` | 4.4 |
| `setjmp/longjmp/sigsetjmp/siglongjmp` (+variants) | ✅ emulated | 8 |
| `clone/clone3`, `set_tid_address`, `gettid` | ⚠️ stub → 🔜 funnel | 4.1, 7.6 |
| `arch_prctl(SET_FS/GET_FS)`, `set_thread_area` | ✅ guest-only | 5.2 |
| `rt_sigaction/rt_sigprocmask/sigaltstack/…` | ⚠️ registry only | 7.5 |
| `futex` | ⚠️ fast-path, syscall-owned | 10 |
| `exit` vs `exit_group` | ✅ distinguished | 4.4 |
| `dispatch_*` (any) | ❌ never registered | 9 |

Proposed files (design only — **this document creates none of them**):
`include/tl_threads.h`, `src/threads.c` (create/trampoline/registry),
`src/tls.c`, `src/signals.c` (handler/classify/report), `src/guest_jmp.c`.
