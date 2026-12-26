# 15 — Abseil dependencies of `libnode`: init-time host interactions & `tl` compatibility

| | |
|---|---|
| Agent | 15/20 — `agents-node`, Abseil (`libabsl_*`) under `tl` |
| Scope | `synchronization`, `spinlock_wait` (+ Mach waits), time-zone loading from `/usr/share/zoneinfo`, `low_level_hash` |
| Evidence | `src/tl.c` as of the Node-bottle bring-up commits (`cb7819c` et al.); upstream Abseil sources for the Darwin configuration; throwaway arm64 probes run under the stock `tl` and under a scratch build (see §7) |
| Output | Compatibility verdict per surface, the exact `tl` mechanism responsible, and the smallest fixes |

**Verdict up front:**

1. **Abseil's own dylib initializers are nearly inert.** Almost everything in
   `libabsl_synchronization`, `libabsl_spinlock_wait`, `libabsl_time` and
   `libabsl_hash` is `ABSL_CONST_INIT` / constant-initialized (spinlock words,
   `once_flag`s, hash seed = address of a static). Loading the ~dozens of
   split `libabsl_*.dylib`s that Homebrew's `node` has linked since 26.9
   (`--shared-abseil`) performs essentially no host I/O in `__mod_init_func`.
   All interesting host interaction is **lazy, on first use** — which, during
   bring-up, usually means inside a *consumer's* global constructor
   (`libnode`/V8 static registries, `flat_hash_map`s, profiling locks), so
   failures surface attributed to that consumer's initializer, not Abseil's.
2. **Blocker 1 (synchronization + spinlock): guest atomics are not decoded.**
   `std::atomic` CAS / acquire-release sequences compile (Apple clang,
   `arm64-apple-macosx13`) to LSE instructions (`CASAL`, `LDADDAL`, …) and
   `LDAR`/`STLR`. `tl.c` has no decode for any of them → `unsupported
   instruction … exit 126` on the first `absl::call_once`, `SpinLock`
   acquisition, or `Mutex` spin. Verified with probes (§7).
3. **Blocker 2 (everything, incl. Mach waits and zoneinfo `open`): the
   `&~1` host-pointer mask.** At `src/tl.c:1003` the host-import dispatch
   calls `(void*)(cpu.pc & ~1ULL)`. That is a PAC-strip habit applied to
   *host* addresses, whose bit 0 is a real address bit: many libSystem
   syscall/Mach-trap stubs in the dyld shared cache sit at odd VAs
   (`_open …249`, `_mach_timebase_info …e43`, `_semaphore_wait …14f`,
   `___stack_chk_fail …2bd`). Executing `addr-1` gives garbage returns
   (e.g. `open` "returns 0") or SIGSEGV/SIGILL (139/132). Verified: removing
   the mask in a scratch build makes the Mach-trap and zoneinfo probes pass
   (42). One-line fix.
4. **Blocker 3 (`low_level_hash`): AES-NEON instructions are not decoded.**
   The arm64 crypto build of Abseil's hash (`AESE`/`AESD`/`AESMC`/`AESIMC`
   via `vaeseq_u8` etc.) hits `unsupported instruction 4e284820 (aese) →
   exit 126` for inputs ≥33 bytes. Verified with a probe. The scalar
   fallback path needs no host interaction at all.
5. **Not blockers:** Mach waits themselves, pthread-condvar waiting,
   `sched_yield`/`nanosleep` spin delays, entropy, and zoneinfo file
   loading all work in `tl`'s in-process model once (2) is fixed — ports,
   `FILE*`s, fds and guest-memory pthread objects are literally host
   objects because guest and host share one address space and one kernel.
   Zone-load failure is benign by design (falls back to UTC).

---

## 1. What "init" means for the Abseil dylibs under `tl`

`tl` runs guest initializers in two places (`src/tl.c:2250–2271`): first all
dependency initializers in BFS discovery order, then the main image's —
each with the `Cpu` state saved/restored and the run aborted (126) if an
initializer faults or returns to a non-zero PC.

For Abseil specifically, that phase is close to a no-op in every dylib:

| Dylib | Static initialization | Host calls at load |
|---|---|---|
| `libabsl_synchronization` | `SpinLock` words zero/const; `once_flag`s const; thread-identity freelist pointer null | none |
| `libabsl_spinlock_wait` | `delay_rand` atomic zero | none |
| `libabsl_time` | leaked `std::mutex*` + `unordered_map*` for the zone cache are null until first load; `TimeState` (for the cycle-clock path) zero | none (see §3.3 for the Apple exception) |
| `libabsl_hash` / `…_low_level_hash` | `MixingHashState::kSeed` is *the address of a static* (`reinterpret_cast<uintptr_t>(&kSeed)`) | none — no entropy read, no syscall |
| `libabsl_base` (spinlock, `call_once`, sysinfo) | `once_flag`s const | none |

The host interactions that matter are all behind `call_once` / first-use
gates in `libabsl_base` + `libabsl_synchronization`, e.g.:

- `base_internal::NumCPUs()` → `LowLevelCallOnce` → `std::thread::hardware_concurrency()` (host libc++ → `sysctlbyname("hw.logicalcpu")`-family).
- `SetCurrentThreadIdentity` → `call_once` → `pthread_key_create` + `pthread_setspecific` (POSIX mode) or the `thread_local holder` (Apple/C++11 mode, §2.2).
- `LowLevelAlloc::DefaultArena` (used for `ThreadIdentity` objects) → `sysconf(_SC_PAGESIZE)`, then `mmap` in 64 KiB chunks.
- Zone cache insertion → leaked `std::mutex` (`pthread_mutex_*` underneath, via host libc++).
- Random seeding (`libabsl_random`, if a consumer pulls it in) → `getentropy` on Apple platforms.

All of these arrive at `tl` as ordinary host imports (libSystem/libc++
resolved by `resolve_symbol`, `src/tl.c:123–153`: guest symbols first, then
host `libSystem.B.dylib`, then `RTLD_DEFAULT` + guest-lib handles, then a
return-0 stub). The sections below judge each surface against that
machinery. Line numbers refer to the current `src/tl.c`.

---

## 2. `synchronization` — `Mutex`, `CondVar`, `Notification`, `call_once`

### 2.1 What it does on Darwin

- `absl::Mutex` is built on `base_internal::SpinLock` (an `atomic<uint32_t>`
  lock word) plus a per-thread `Waiter`. Fast path: CAS the lock word.
  Contended path: register as waiter with that thread's `ThreadIdentity`,
  then block in the waiter.
- Waiter backend selection (`synchronization/internal/waiter.h`): futex is
  Linux-only (`ABSL_INTERNAL_HAVE_FUTEX` requires `__linux__`/`__BIONIC__`);
  the semaphore waiter requires `ABSL_HAVE_SEMAPHORE_H`, which Abseil does
  not enable for Apple. **Darwin therefore uses `PthreadWaiter`**:
  `pthread_mutex_init`/`pthread_cond_init` on fields embedded in the
  `ThreadIdentity`'s `PerThreadSynch`, `pthread_cond_wait` /
  `pthread_cond_timedwait` to sleep, `pthread_cond_signal`/`broadcast` to
  wake. (Verify on the bottle with `nm`/`otool -Iv` on the arm64 slice of
  `libabsl_synchronization.dylib` — expect `pthread_cond_*`, no
  `syscall(SYS_futex)`, no `sem_*`.)
- `ThreadIdentity` creation (`create_thread_identity.cc`) allocates from
  `LowLevelAlloc` (arena `mmap`s, §2.3), attaches via
  `pthread_setspecific`-or-`thread_local` (see §2.2), and is recycled
  through a `SpinLock`-guarded freelist with a `pthread_key` destructor as
  reclaimer.
- `absl::call_once` is header-inline on top of `SpinLockWait` state machine
  (control word `0 → kOnceRunning → kOnceDone`); the first caller runs the
  init function, others spin in `SpinLockDelay`. `LowLevelCallOnce` is the
  same with `SCHEDULE_KERNEL_ONLY`.

### 2.2 The `thread_local` caveat (Apple mode)

On `__APPLE__`, `ABSL_THREAD_IDENTITY_MODE` is `USE_CPP11`:
`thread_identity_ptr` is a genuine C++ `thread_local` (plus a
`thread_local unique_ptr` holder whose destructor reclaims the identity).
`tl` has **no guest-TLS implementation**: no TPIDR_EL0 emulation (the
`MRS` handler at `src/tl.c:1026–1027` ignores the instruction and leaves
the destination register *stale* — the comment says "reads as 0", the code
does not write it), and no `__tls_get_addr`/TLV intercept in
`host_call_dispatch`. Any guest `thread_local` access (Abseil's identity
pointer, `GetCachedTID`'s cache, V8's own TLS) therefore depends on how the
compiler spelled the access for the *initial-exec/static* TLS model in a
dylib — typically `__tls_get_addr` TLV descriptors bound to host
`__tls_get_addr`, which will happily build a *host* TLS block for a guest
descriptor whose fields it does not recognize.

This has not been probed to ground truth for the bottle yet; treat it as
**open risk #1** (§8). It does not affect the main-thread/load path before
the first contended lock, and the non-Apple POSIX_SETSPECIFIC mode would
avoid it entirely — but the bottle is a default Apple build.

### 2.3 `tl` compatibility, item by item

| Interaction | `tl` path | Verdict |
|---|---|---|
| Lock-word CAS / `atomic` ops in guest code (spin fast path, `call_once`, freelist) | interpreter decode | **BLOCKED** — `CASAL`/`LDADDAL`/`STLR`… unde­coded → 126 (§5.1, §7) |
| `pthread_mutex_*` / `pthread_cond_*` on the `PthreadWaiter` fields (embedded in guest heap memory) | generic host call (`src/tl.c:954–975`): guest VA == host VA, object bytes are a real host `pthread_mutex_t`/`pthread_cond_t` | **Works** (in-process identity). Timed waits block the interpreting host thread — correct under the 1:1 guest-thread↔host-pthread model (`pthread_create` intercept, `src/tl.c:864–875`) |
| `pthread_key_create/setspecific/getspecific` | generic host calls; key integer stored in guest `.data`, value is a guest pointer in host TLS | **Works** in-process; only reachable if the bottle uses POSIX_SETSPECIFIC mode |
| `pthread_once` | **intercepted** (`src/tl.c:818–829`): reads/writes the control word as a `uint64_t` (`1`=running, `2`=done) running the guest init fn via the re-entrant interpreter | **Mostly works, semantically divergent**: Abseil's own `call_once` does *not* use `pthread_once`, but guest libc++ `std::call_once` does, and host libc++ internal `pthread_once` users would bypass `tl` on the same word. Darwin `pthread_once_t` state values happen to match the intercept's convention, so keep watching for mixed callers |
| `LowLevelAlloc` arena growth: `mmap(NULL, 64K…, PROT_READ\|PROT_WRITE, MAP_PRIVATE\|MAP_ANON, -1, 0)` | **intercepted** (`src/tl.c:846–850`): registers the returned range as a guest region so the interpreter will fetch/read it without faulting | **Works** — this intercept is exactly what `ThreadIdentity` arenas need. (The async-signal-safe arena uses `DirectMmap`, which on non-Linux is plain `mmap()` — same intercept. There is no raw-`svc` path to worry about; `svc_emulate` at `src/tl.c:513–522` only handles `SYS_exit/write/read`, and Abseil's Darwin build never issues raw `svc`) |
| `sysconf(_SC_PAGESIZE)` (arena ctor) | generic host call | Works (subject to §5.2 odd-address bug) |
| `std::mutex` for the zone cache, `std::thread::hardware_concurrency` | host libc++ (guest's libc++ imports resolve to the host's, `is_system_libname` at `src/tl.c:2115–2117`) | Works natively inside the host call; the objects are guest `std::mutex` bytes wrapping host `pthread_mutex_t` |

**Net:** once guest atomics exist (§5.1), `synchronization` needs no
Abseil-specific shim in `tl`: the design already marshals `pthread_create`
to real host threads precisely so that condvar waits block the right host
thread. The one structural hazard is a *spin* in `SpinLockDelay` (next
section) burning the single interpreter thread at init time — harmless
single-threaded, a latency issue only.

---

## 3. `spinlock_wait` delays and Mach waits

### 3.1 The spin loop itself

`libabsl_spinlock_wait` provides `SpinLockWait(transitions[])` (CAS the
lock word through a state table) and the weak `AbslInternalSpinLockDelay` /
`AbslInternalSpinLockWake` extension points. On POSIX (file
`spinlock_posix.inc`, which is what the Darwin build compiles) the delay
is:

- loop 0: nothing;
- loop 1: `sched_yield()`;
- loop ≥2: `nanosleep({0, SpinLockSuggestedDelayNS(loop)})` — 128 µs
  doubling to ~2–4 ms, randomized by a private LCG (`delay_rand`, no host
  input);
- `SpinLockWake` default: **no-op** (waiters always wake eventually by
  timeout-polling).

So the expected host surface per delay is `sched_yield` or `nanosleep`
with a `timespec*` in guest memory — both plain generic host calls,
verdict **works** (modulo §5.2). This polling design is actually friendly
to `tl`: a blocked `absl::call_once` waiter re-checks the control word
every ≤4 ms without needing any wakeup plumbing through the interpreter.

The CAS that drives the loop is the §5.1 blocker, not the delay.

### 3.2 Mach waits — what actually appears, and the odd-address trap

Upstream `spinlock_posix.inc` contains **no Mach calls at all**. Mach
surface enters an Abseil consumer binary from three other directions, and
the doc was asked about "spinlock_wait mach waits" for the bottle, so all
three are covered — check the bottle's actual imports first
(`otool -Iv`/`llvm-objdump` on each `libabsl_*.dylib` arm64 slice, grep
`mach_|semaphore_`):

1. **Clock reads under `CycleClock`** (`libabsl_base`): on Apple,
   `ABSL_USE_UNSCALED_CYCLECLOCK` defaults **off**
   (`unscaledcycleclock_config.h`), so `CycleClock::Now()` is
   `std::chrono::steady_clock` and `GetCurrentTimeNanos()` uses the
   `<chrono>` system-clock path (`get_current_time_chrono.inc`). No
   `CNTVCT_EL0` read, no `mach_absolute_time` from Abseil itself. (If a
   bottle ever set `ABSL_USE_UNSCALED_CYCLECLOCK=1`, `Now()` becomes
   `mrs …, cntvct_el0` and `Frequency()` reads `cntfrq_el0` — both hit
   `tl`'s MRS no-op at `src/tl.c:1026–1027`, leaving the destination
   register stale rather than zero: wrong-but-monotonic-ish timings, not
   a crash. Latent risk only.)
2. **Host libc underneath the calls above**: `pthread_cond_timedwait`,
   `clock_gettime`, `nanosleep` all bottom out in Mach traps/semaphores
   *inside* host libSystem — invisible to `tl` and correct by construction.
3. **Direct `mach_*` imports** in some `libabsl_*` dylib of the bottle
   (e.g. a `time`/`sysinfo`-adjacent TU importing `mach_absolute_time`,
   `mach_timebase_info`, `mach_wait_until`, or `semaphore_create/wait/
   signal/destroy`, `mach_task_self`). These are imported symbols, so they
   go through `resolve_symbol` → host `libSystem.B.dylib` `dlsym`
   (verified present on the host: all of `mach_absolute_time`,
   `mach_timebase_info`, `mach_wait_until`, `semaphore_create`,
   `semaphore_wait`, `semaphore_timedwait`, `semaphore_signal`,
   `mach_task_self`).

**The catch is purely `tl`'s dispatch, not Mach semantics.** Probes (§7):

| Probe | Stock `tl` | After removing `&~1` (scratch build) |
|---|---|---|
| `mach_absolute_time()` | 42 (even-shared-cache address `…6eae`) | 42 |
| `mach_wait_until(now+Δ)` | 42 (even, `…6c0c`) | 42 |
| `mach_timebase_info(&tb)` (odd `…6e43`) | **139 SIGSEGV** in host call | 42 |
| `semaphore_create(mach_task_self(),…)` + `signal` + `wait` (wait stub odd `…14f`) | **132 SIGILL** inside `semaphore_wait` | 42 |
| Full sequence incl. `semaphore_timedwait(sem, {0,1ms})` by-value struct + `destroy` | 139 | **42** |

Why odd addresses execute at all once unmasked: these libSystem entries
are tiny packed trap stubs in the shared cache (a `mov $trap, %eax;
syscall; ret` sequence need not be 16-byte aligned), so bit 0 is load-bearing.
Masking it runs the *previous* stub's tail — hence crash-or-garbage
depending on the preceding bytes, which is exactly the reported
"host funcptr+1 branch" crash shape from the Node bring-up.

Semantics once dispatched correctly — all fine **in-process**:

- `mach_timebase_info(ptr)`: writes two `uint32_t`s to guest stack/memory — a host VA, writable.
- `mach_wait_until(deadline)`: blocks the interpreting host thread until the deadline — correct 1:1 behavior; a spinlock delay rewritten this way would just sleep.
- `semaphore_*` with `mach_task_self()` (itself a host trap returning the *host process's* task port, `0x203` in the probe): port numbers are integers stored in guest words and handed back to host calls of the same process — consistent. This is the one Mach surface that would **break** under any future out-of-process mode (ports are per-task); note it, don't fix it now.
- `semaphore_timedwait(sem, mach_timespec_t)` by value: AAPCS64 passes the 8-byte struct in `x1`, SysV x86_64 expects `tv_sec`/`tv_nsec` split across `rsi`/`rdx`… in practice the probe's timed wait returned `KERN_TIMED_OUT` as expected — the generic marshaler's register shuffle happens to match for this 2-word case. Treat larger by-value Mach structs with suspicion, none are expected here.

### 3.3 `sleep`-family in `libabsl_time`

`absl::SleepFor` → `nanosleep` loop on `EINTR` (weak-symbol overridable);
`KernelTimeout` absolute deadlines → `pthread_cond_timedwait` in the
waiter. Both are generic host calls and work; `EINTR` is faithfully
propagated since host signals act on the host thread running the
interpreter, same as native.

---

## 4. Time-zone loading from `/usr/share/zoneinfo` (guest paths)

### 4.1 When it happens

Not at dylib load. `absl::LoadTimeZone(name)` / `LocalTimeZone()` →
`cctz::time_zone::Impl::LoadTimeZone` (cache check under a leaked
`std::mutex`, load outside the lock, insert; failures are **not** cached,
successes are) → `TimeZoneInfo::Load(name)`:

- `UTC` and `Fixed/UTC±hh:mm` names are synthesized in memory — **no I/O**.
- `"localtime"` is mapped by `absl::LoadTimeZone` to the libc local zone:
  on POSIX that reads the `TZ` environment variable, else resolves the
  `/etc/localtime` symlink (host: → `/var/db/timezone/zoneinfo/<Zone>`),
  else falls back to loading `/etc/localtime` as an absolute TZif path.
- Everything else goes through the default `zone_info_source_factory`,
  whose fallback tries `FileZoneInfoSource`, then the Android and Fuchsia
  sources (their `Open`s probe `/apex/…`, `/config/data/tzdata/…` etc. —
  on macOS these are just three-plus failed `open()`s, harmless).

### 4.2 `FileZoneInfoSource::Open` — the guest-path surface

For a non-absolute name (and no `file:` prefix):

```
path = (getenv("TZDIR") non-empty ? TZDIR : "/usr/share/zoneinfo") + "/" + name
fd   = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC)   // recent Abseil
fp   = fdopen(fd, "rb")                                 // Apple skips fstat (Required-Reason scanner)
… fread / fseek / fclose via stdio …
```

`SafePath()` rejects `..`/`.`/empty components before that, so Abseil
itself never traverses out of the zoneinfo root. The name→path mapping is
pure string work in guest code; the only host interactions are
`getenv("TZDIR")`, `open`, `fdopen`, `fread`, `fseek`, `fclose` (plus
`readlink("/etc/localtime")` on the local-zone path).

### 4.3 `tl` compatibility

| Interaction | Mechanism in `tl` | Verdict |
|---|---|---|
| `getenv("TZDIR")` | generic host call returns a *host* `environ` string pointer. `tl` also copies the environment onto the guest stack at startup (`src/tl.c:2225–2226`), but the host function's return is used as-is | **Works** — same process, same environment values; the pointer is a host VA the interpreter can read (the `CHECK_MEM` fast path warns but dereferences host pointers anyway, `src/tl.c:73–87`) |
| `open("/usr/share/zoneinfo/<Zone>", O_RDONLY\|O_NONBLOCK\|O_CLOEXEC)` | variadic intercept table (`src/tl.c:98`, `open` fixed=2): mode taken from stack slot 0 (garbage-but-unused without `O_CREAT`), flags pass through — both archs share Darwin flag values | **Works after §5.2 fix.** Stock `tl`: `_open` resolves to odd `…249`, the `&~1` mask makes it return garbage (probe: `open` "succeeded" returning 0, subsequent `read` hit stdin) → zone load silently fails → UTC. Fixed build: probe reads `TZif` magic from `America/New_York`, `fopen`/`fread` `Europe/Berlin`, and `readlink("/etc/localtime")` all pass |
| `/usr/share/zoneinfo` itself | host symlink → `/var/db/timezone/zoneinfo` (verified on the host; real TZif files present, e.g. `America/New_York`, `UTC`) | **Works — no path translation exists or is needed.** `tl` has no guest filesystem namespace; guest paths *are* host paths (same kernel, same process). A bottle-relative or `TZDIR`-pointed path only works if it exists on the host |
| `fdopen/fread/fseek/fclose` on the resulting `FILE*` | generic host calls; `FILE*` is a host pointer the guest stores in a `unique_ptr` and hands back | **Works in-process.** stdio buffers allocate via host `malloc` — returned pointers are host heap, which the interpreter dereferences directly; region registration is not required for data (only for *executing* from a range, cf. the `mmap` intercept) |
| Load failure (missing dir, bad TZif, leap-second file, `TZDIR` pointing at a bottle path) | `Load` returns false → `absl` substitutes UTC | **Benign, silent.** No crash path. Wrong-zone output is the only symptom — watch `TL_TRACE_IMPORTS=1` output for `open("/usr/share/zoneinfo/…")` returning `-1` |

Note there is deliberately **no `tl`-side zoneinfo shim to build**: do not
add path remapping for `/usr/share/zoneinfo` — on a real macOS host the
guest path resolves through the host symlink exactly as it would natively.

---

## 5. Cross-cutting blockers (the fixes, in priority order)

### 5.1 Guest atomics are not decoded — implement the LSE + exclusive subset

Evidence:

```
tl-run: unsupported instruction 88ebfd4c at pc=… (casal w11, w12, [x10])   exit 126
tl-run: unsupported instruction 889ffd0a at pc=… (stlr  w10, [x8])          exit 126
```

`src/tl.c` contains no handling for load/store-exclusive, acquire/release,
or LSE atomic classes (grep for `LDXR/STXR/CAS/LDAR/STLR/LDADD` finds
nothing; the classes fall through every decode arm to `undef:`, line 1883).
This blocks, in order of first appearance during Node bring-up:
`absl::call_once`/`LowLevelCallOnce` (every lazy Abseil init), `SpinLock`
(any `Mutex`, time-zone map, identity freelist), V8's own `std::atomic`
locks, and libc++'s internal atomic users in guest code.

Smallest correct implementation:

- Classes needed for Apple-clang arm64 output: **LSE atomics**
  (`CAS*`, `SWP*`, `LDADD*`, `LDCLR/SET/EOR/SMAX/SMIN/UMAX/UMIN*`, sizes
  8/16/32/64, all acquire/release variants, return-old in `Rs`) and
  **acquire/release loads/stores** (`LDAR*`, `STLR*`, incl. byte/halfword),
  plus the **LL/SC fallback** (`LDXR/STXR/LDXR/LDAXR/STLXR` and the
  pair forms) in case any bottle dylib was compiled without LSE.
- Execute each as a host atomic on the guest word: the guest address is a
  host VA, and the word is naturally aligned, so `__atomic_compare_exchange_n`
  / `__atomic_exchange_n` / `__atomic_fetch_{add,and,or,xor}` /
  `__atomic_load/store_n` with `__ATOMIC_SEQ_CST` on `(void*)(uintptr_t)addr`
  gives real hardware atomicity across guest threads (each guest thread is
  a host thread running this interpreter). Seq-cst everywhere is the safe
  v1 choice; per-instruction ordering relaxations can come later.
  Do **not** emulate exclusives with a load-then-store pair — with real
  host threads that races.
- Memory-ordering note: the interpreter already executes one guest
  instruction at a time per thread; host atomics make the *word* updates
  atomic, seq-cst makes the ordering conservative. Data races that are UB
  in guest code stay UB — fine.

### 5.2 Remove the `&~1` mask on host-import dispatch (`src/tl.c:1003`)

```c
/* now: */  host_call_dispatch(imp, … (void*)(uintptr_t)(cpu.pc & ~1ULL));
/* fix: */  host_call_dispatch(imp, … canonical registered fn for imp);
```

Bit 0 of a *host* function pointer returned by `dlsym` is a real address
bit (packed shared-cache trap stubs at odd VAs are common: `_open`,
`mach_timebase_info`, `semaphore_wait`, `___stack_chk_fail` in probes).
PAC-stripping belongs on *guest* pointers, which `strip_pac()` already
handles (and which are instruction-aligned anyway). Verified in a scratch
build (repo untouched): Mach-trap, semaphore, and zoneinfo probes go from
139/132/garbage-0 to a clean 42. This is also the most likely explanation
of the outstanding "host funcptr+1" initializer crash from `cb7819c` —
re-test the Node bottle immediately after this change.

Nuance for whoever lands it: keep bit-0-insensitive *lookup* (a guest
branch target may arrive as `fn|1` — tagged — while the registered `fn`
itself may be odd), but call the **canonical registered function pointer**
looked up for the matched import, never `cpu.pc & ~1`. The two cases are
indistinguishable from `cpu.pc` alone; the import table is the source of
truth.

### 5.3 Implement the four AES-NEON instructions for `low_level_hash`

See §6. `AESE/AESD/AESMC/AESIMC` on 128-bit vectors (`0x4E28xxxx` class),
byte-wise GF(2⁸) operations — ~60 lines of scalar code in the existing
three-same arm (`src/tl.c:1268`), no host call involved.

### 5.4 (Latent, cheap) `MRS` destination on the ignore path

`src/tl.c:1026–1027` advances PC without writing `Rt`. Either zero it or,
better, special-case the reads Abseil-adjacent code can plausibly make —
`cntvct_el0` (host `mach_absolute_time()` scaled by a fixed `cntfrq`),
`cntfrq_el0` (= 24 MHz is wrong on Apple; prefer a high constant if ever
reached), `tpidr_el0` (guest TLS — needs a real design, §2.2). Not needed
for the default Apple Abseil configuration; listed so the stale-register
behavior is a conscious choice, not a surprise.

---

## 6. `low_level_hash`

### 6.1 What it is

`absl/hash/internal/low_level_hash.cc` (newer Abseil: `hash.cc`) implements
`LowLevelHashImpl`/`MixingHashState` — the engine under `absl::Hash` and
the `raw_hash_set` tables V8/Node use everywhere. Two facts dominate the
`tl` story:

- **Seed:** `Seed()` is just `reinterpret_cast<uintptr_t>(&kSeed)` — the
  *address* of a static, exploiting ASLR. No `getrandom`, no
  `/dev/urandom`, no `arc4random` (those belong to `absl/random` seeding,
  a separate first-use path; on Apple it uses `getentropy`, which `tl`
  reaches as a generic host import and which works subject to §5.2).
  Under `tl`'s slid guest mapping the seed address differs from a native
  run — irrelevant: hash values are only compared against tables built in
  the same process with the same seed.
- **Body:** at compile time, if the target has ARM crypto extensions
  (`__ARM_FEATURE_CRYPTO`, true for Apple-silicon clang targets), the
  ≥33-byte mixing path is the AES-NEON implementation:
  `vld1q_u8` loads, `vsetq_lane_u64` state setup, then per round
  `vaeseq_u8`/`vaesdq_u8` (AESE/AESD), `vaesmcq_u8` (AESMC), and final
  `vgetq_lane_u64` extraction. ≤32-byte inputs use scalar
  `UnalignedLoad64`+mix (CityHash fallback in old builds) — no exotic
  instructions. Software prefetch (`__builtin_prefetch` → `PRFM`) is
  already harmless under `tl`: it decodes through the load path with the
  destination discarded (probe passes).

### 6.2 `tl` compatibility

| Aspect | Verdict |
|---|---|
| Seed / initialization | **No host interaction; works.** Nothing to intercept. |
| ≤32-byte keys, scalar path | **Works today** (plain loads/arithmetic; `vld1`/`INS`-style lane ops used by the AES setup are in `tl`'s implemented NEON subset) |
| ≥33-byte keys, AES path | **BLOCKED** — `AESE` (`4e284820`) → `unsupported instruction … exit 126`. Probe-verified (§7). This will fire inside the first consumer global ctor that inserts a long string into an `absl::flat_hash_map`/`raw_hash_set` (V8 string tables, Node env registries), i.e. during `libnode` init, not Abseil load |
| Correctness bar for the fix | Values need only be *self-consistent within the process* (same code builds and probes the tables), but implement the real AES round functions anyway — they are short,standard, and testable against known vectors; a wrong-but-deterministic mix would silently pass in-process tests and poison any persisted/cross-checked hashes |

The fix lives entirely in the ASIMD three-same decoder
(`src/tl.c:1268–1354`): recognize the AES opcodes (`U=0`, `size=00`,
opc fields for AESE/AESD/AESMC/AESIMC), operate byte-wise on the 128-bit
`get_v128`/`set_v128` values. No new host calls, no state.

---

## 7. Verification probes (all throwaway; repo untouched)

Arm64 guests built with
`clang -target arm64-apple-macosx13.0`, run with `./tl-run <probe>`
(exit code = guest `main` return unless `tl` aborts):

| Probe | Exercises | Stock `tl` | Scratch `tl` with §5.2 only |
|---|---|---:|---:|
| `cas.c` — `__sync_bool_compare_and_swap` + `fetch_and_add` | `CASAL` (`88ebfd4c`), `LDADDAL` — the `SpinLock`/`call_once` fast path | **126** `unsupported instruction` | 126 (needs §5.1) |
| `ldar.c` — `atomic_load/store` acquire/release | `STLR` (`889ffd0a`) | **126** | 126 (needs §5.1) |
| `aes.c` — `vaeseq_u8` + `vaesmcq_u8` | `AESE 4e284820`, `AESMC 4e286800` — `low_level_hash` AES path | **126** `unsupported instruction` | 126 (needs §5.3) |
| `mach2.c` — `mach_absolute_time()` | even-address Mach trap | 42 | 42 |
| `mach4.c` — `mach_wait_until(t+Δ)` | Mach timed wait | 42 | 42 |
| `mach1.c` — `mach_timebase_info(&tb)` | odd-address Mach trap (`…e43`) | **139** SIGSEGV in host call | 42 |
| `mach3.c` — `semaphore_create/signal/wait` with `mach_task_self()` | Mach semaphore round-trip (wait stub odd `…14f`) | **132** SIGILL in `semaphore_wait` | 42 |
| `mach.c` — timebase + `mach_wait_until` + semaphore create/signal/wait/`timedwait`(struct by value)/destroy | full Mach-wait surface | 139 | 42 |
| `tz.c` — `open("/usr/share/zoneinfo/America/New_York", O_RDONLY\|O_NONBLOCK\|O_CLOEXEC)` + read `TZif`; `fopen`/`fread` `Europe/Berlin`; `readlink("/etc/localtime")` | Abseil `FileZoneInfoSource` + local-zone path | 22/60 (`_open` at odd `…249` returns garbage 0; `read` then hits stdin) | **42** |

Host-side facts verified on this machine (x86_64, macOS 15): libSystem
exports every `mach_*`/`semaphore_*` symbol named above;
`/usr/share/zoneinfo → /var/db/timezone/zoneinfo` with real TZif files;
`/etc/localtime → /var/db/timezone/zoneinfo/Europe/Berlin`.

Suggested bottle-side checks (no `tl` build needed):

```sh
# imports of the actual bottle dylibs (arm64 slice):
for d in "$PREFIX"/lib/libabsl_{synchronization,spinlock_wait,time,hash,low_level_hash}*.dylib; do
  echo "== $d"; llvm-objdump -d --triple=arm64 "$d" | grep -c "aese\|aesd\|aesmc" || true
  otool -Iv "$d" | grep -E "mach_|semaphore|pthread_cond|clock_gettime|getentropy|syscall" || true
done
TL_TRACE_IMPORTS=1 TL_DEBUG_INITS=1 ./tl-run <node> --version   # watch for odd-address crashes & zoneinfo opens
```

---

## 8. Risks / open questions

1. **Guest `thread_local` (Apple C++11 thread-identity mode)** — §2.2.
   If the bottle's `libabsl_synchronization` uses `USE_CPP11`, the first
   contended `Mutex` lock touches a guest `thread_local` through
   `__tls_get_addr`/TPIDR paths that `tl` does not implement. Probe with a
   guest `thread_local int` + `std::thread` test before assuming; the fix
   (per-guest-thread TLS blocks keyed off the `ThreadCtx`, intercepting
   `__tls_get_addr`) is a subsystem of its own — see `agents/09-threads-signals.md`
   §5 for the shape it takes in the design docs.
2. **`pthread_once` intercept vs. mixed callers** — §2.3. `tl`'s
   emulation assumes it owns every `pthread_once` on a given control word.
   Host libc++ (running natively inside a host call) calling
   `pthread_once` on a guest word would bypass it and disagree with words
   `tl` has already flipped to `1`/`2`. Watch for hangs at init.
3. **Bottle build flags are assumed, not inspected.** `ABSL_USE_UNSCALED_CYCLECLOCK`,
   `ABSL_FORCE_WAITER_MODE`, `ABSL_THREAD_IDENTITY_MODE`, and the AES path
   are all compile-time switches. The verdicts above use the upstream
   Apple defaults; §7's `otool`/`llvm-objdump` sweep on the actual bottle
   dylibs should confirm: `pthread_cond_*` present / no `SYS_futex`
   `syscall`, presence of `aese` in `libabsl_hash`/`low_level_hash`, and
   the exact `mach_*`/`semaphore_*` import list per dylib.
4. **Out-of-process future:** Mach ports, host `FILE*`s, host `pthread_t`s
   written into guest memory, and `getenv` pointers are all host-process
   handles. Everything in this doc works *because* `tl` is in-process
   (identity-mapped guest memory, generic host calls). Any move to a
   helper-process architecture invalidates §2.3/§3.2/§4.3 wholesale.
5. **Spin-delay busywork:** with `SpinLockWake` a no-op, contended
   `call_once` waiters poll through `nanosleep` — fine at init, but under
   the interpreter's ~10–50× slowdown a contended spin early in `libnode`
   init can look like a hang. `TL_TRACE_IMPORTS=1` distinguishes it
   (`nanosleep` stream) from a deadlock.

---

*End of agent 15. Only this file was written.*
