# 46 — Guest errno fidelity: TCB cell + sync policy

| | |
|---|---|
| Agent | 46/50 — errno sync (next round) |
| Owns | Spec for guest `errno` fidelity in `src/tl.c`: why host `__error` (which returns the *host* thread's TLS errno cell, clobbered by tl-internal libc calls and by nested guest calls in the window between a host call's return and the guest's `errno` read) is wrong, the guest errno cell in the tl TCB (agents-node/11 §5.4), and the complete sync policy at every host-call boundary |
| Inputs | agents-node/11-tls.md §1.4 (errno is not TLV), §3.5 (host-`__error` hazard), §5.4–5.5 (TCB layout, `___error` row, errno sync rule); agents/08 §3 (tier E for `__error`: "sync guest↔host `errno` at every trampoline/wrapper boundary"); agents-app/06 §3/§4.3–4.4/§5 (guest errno cell, preserve-vs-set matrix); current code: `src/tl.c:172,202,611,883,948,1204,1267,2290,2695`, `src/trampoline.h:118` |
| Output | This spec. No code in this document's diff. Fixtures in §6 are the acceptance gate. |

**Decision in one paragraph:** guest `errno` becomes a real guest-memory cell —
the `int` at TCB `+0x08` defined by agents-node/11 §5.4 — and `___error` is
intercepted (named-dispatch pattern, like `_tlv_bootstrap` at `src/tl.c:1002`)
to return that cell's address, never the host's. The guest cell is
*authoritative and guest-addressable*: guest code may hold the pointer for the
thread's whole life, write through it directly (crt1 zeroes it), and read it
at any later time. Host `errno` is demoted to a *transport*: it is captured
into a tl-local the instant a host call returns, committed to the guest cell
per the sync class of that call site (§3.4), and then restored to its
dispatch-entry value so tl-internal libc (`fprintf` traces, `snprintf`,
`malloc`, mutex ops) can neither destroy a pending result nor leak a spurious
one into the guest. Nested guest execution (`run_guest_fn2`) shares the cell
by default — callbacks are synchronous guest code on the same thread — except
in synthetic intercepts whose class is PRESERVE, where tl saves the cell
around the whole intercept so a tl-driven callback (a `pthread_once` routine,
a `__thread_init` function) cannot overwrite the value the outer guest code
is about to read. `svc_emulate` commits on `-1` exactly like the generic
path. No blanket guest↔host copy-in at entry: the matrix in §3.4, not a
default copy, decides preserve-vs-set per boundary.

---

## 1. The bug, verified against current code

### 1.1 Guest `errno` dereferences the host cell today

There is no `__error`/`_errno` intercept anywhere in `src/tl.c` (grep: no
match). Guest `___error` therefore resolves in `resolve_symbol`
(`src/tl.c:202`) to the host x86_64 `__error` via `dlsym`, and every guest
`errno` read goes:

```asm
bl   ___error        ; host __error: &host_thread_tls_errno
ldr  w0, [x0]        ; host TLS int, read through the interpreter
```

This *mostly* works today only by accident of the 1:1 model (guest threads
are real host pthreads, `guest_thread_entry` at `src/tl.c:2290`), so the
host cell is per-guest-thread. It breaks the moment anything on that host
thread touches libc between the failing call and the read — which is the
normal case, §1.2. agents/08 already classified `__error` tier E for exactly
this reason ("Host `__error` alone would give guest code the host TLS cell",
agents/08 §3 row 29); it was never implemented. `src/trampoline.h:118`
declares a `guest_errno_ptr` hook with a setter at `:143`; nothing calls it,
and §3.6 explains why that hook's shape (one process-wide `uint64_t *`) must
not be wired as-is when the trampoline path lands.

### 1.2 The clobber window

The guest-visible sequence for every failing libc call is:

```text
guest:  bl  open                    ──► host_call_dispatch ──► tl_host_call ──► host open() = -1, host errno = ENOENT
guest:  cmp x0,#-1 ; b.ne done                        ▲ window: ANY tl libc here rewrites host errno
guest:  bl  ___error ; ldr w0,[x0]    reads whatever the window left behind
```

Clobber sources inside the window, all present in current dispatch code:

| Site | tl libc after (or around) the host call |
|---|---|
| Generic tail, `src/tl.c:1203–1206` | Trace `fprintf` immediately before `tl_host_call` — harmless to a captured value, fatal to today's host cell if any later path traces; more importantly nothing captures `errno` at `:1204` at all, so the *first* libc call on any exit path wins. |
| `try_msgsend`, `:769,785–790,794,854–856` | Host objc-runtime lookups (`sel_registerName`, `getMethodImplementation`…) and an `snprintf` run between the guest call's args being read and `tl_host_call_fp` — any host-errno the guest had set (or a nested host call's) is rewritten before the outer call even starts. |
| `readdir` intercept, `:1140–1167` | `malloc`/`memcpy`/`strcmp`-family work *after* the host `readdir` returns, before `cpu.x[0]` is written — the returned pointer is safe, host errno is not. |
| `mmap` intercept, `:1067–1069` | `pthread_mutex_lock/unlock` inside `add_region` after the host call. |
| Synthetic failures, `:992,995,1065` | `sysctlbyname`/`mmap(MAP_FIXED)` set *host* `errno` (`ENOENT`/`ENOMEM`/`EINVAL`) and rely on the guest later reading the host cell — correct only if nothing intervenes, and nothing guarantees that. |
| `svc_emulate`, `:611–620` | `write`/`read` set host errno on `-1`; no cell is written at all (there is no guest cell), and the C flag is set from the return value only. A guest `svc` user reading `errno` afterwards reads stale host state. |

libuv and V8 check `errno` after essentially every failed syscall, so this
presents as a latent wrong-branch bug (treating `ENOENT` as `EINTR`, retrying
the wrong way, reporting the wrong error string), not a crash — the worst
failure shape to debug from a guest-side trace.

### 1.3 Nested guest calls inside the window

`run_guest_fn2` (`src/tl.c:883`) saves/restores the whole `Cpu` by `memcpy`
(`:885,891`), so registers survive a nested call — but `errno` today lives in
host TLS, which the nested execution freely rewrites through its own host
calls. tl initiates nested guest execution in the middle of servicing outer
calls at, among others: `pthread_once` handlers (`:1024`, lock held across
guest code), `qsort` comparators via the host-callback thunk
(`guest_qsort_thunk`, `:911` — host `qsort` drives guest code that may itself
make failing host calls), `bsearch` comparators (`:1043`), `__thread_init`
functions during `_tlv_bootstrap` (`:936`), and `__tlv_atexit`/`atexit`
drains (`:945,906`). In each case the nested code's last failing syscall —
or the host libc `qsort` itself uses internally — overwrites the host cell
before the outer dispatch returns to guest code that is about to read
`errno` for the outer call. Moving the cell into guest memory (§3.1) removes
the host-libc half of this; the guest-callback half needs the explicit
class decision in §3.5, because on real Darwin a comparator's errno changes
*are* visible after `qsort` returns — faithful sharing and tl-protocol
preservation are different requirements at different sites.

### 1.4 What already exists to build on

agents-node/11 §5.4 fixes the TCB layout with the errno cell at `+0x08` and
§5.5 gives the one-paragraph sync rule this spec expands into the full
policy. Current code has a down payment: `_Thread_local unsigned char
*tl_tcb_ptr` (`src/tl.c:172`), lazily `calloc`'d on first `MRS TPIDR_EL0`
(`:1267`) — but it is a host heap block, never `add_region`ed, allocated
lazily (so dep initializers running at `:2703+` before any MRS would miss
it), `+0x08` is never written, and nothing returns it from `__error`.
§3.1 replaces the lazy allocation with the eager per-thread TCB from
agents-node/11; the `_Thread_local` pointer itself is the right seam.

---

## 2. Invariants

1. **The guest cell is the only guest-visible errno.** After this change no
   guest instruction can observe host TLS errno: `__error` returns
   `tcb+0x08`, full stop. Guest code holding that pointer sees a stable
   address for the thread's lifetime.
2. **Host errno is transport, captured at the instant of return.** The first
   statement after any `tl_host_call`/`tl_host_call_fp` that touches libc
   must be the capture (§3.3). A captured value in a tl-local is immune to
   everything that follows; a value left in host errno is not.
3. **Success preserves, failure sets — per class, never by blanket copy.**
   Committing host errno on success would break every preserve-class call
   (agents-app/06 §5: `getenv` miss, dyld queries, mach getters); copying
   guest→host at entry would resurrect stale values into callees that never
   asked. §3.4's table is the policy; the generic tail's `-1` rule is one
   row of it, not the whole of it.
4. **tl-internal libc never writes the guest cell except by an explicit
   commit.** Traces, allocation, and diagnostics in dispatch may freely
   clobber *host* errno (entry snapshot restored at exit, §3.3); they touch
   the guest cell only through `TL_ERRNO_SET` at inventoried sites.
5. **Nested guest code shares the thread's cell by default.**
   `run_guest_fn2` is transparent: callbacks are same-thread guest code and
   their errno effects are guest-visible, exactly as on Darwin. PRESERVE
   intercepts opt into save/restore explicitly (§3.5) — never silently.
6. **The cell is `int` at a fixed guest VA, written as `int`.** Commits use
   `*(int *)(tcb_va + 8) = v`, never an 8-byte `wr_mem` (which would stomp
   `+0x0C`). Guest writes through the `__error` pointer (crt1's zeroing,
   `errno = 0` assignments) and tl commits are writes to the same 4 bytes,
   in program order, with no cache to invalidate — the cell is memory.

---

## 3. Design

### 3.1 Guest errno cell in the TCB

Adopt agents-node/11 §5.4/§5.6 wholesale: one 4 KiB guest TCB page per guest
thread, `+0x00` self-pointer, **`+0x08` = guest errno (`int`, init 0)**,
rest reserved zero; `TPIDR_EL0` reads return the TCB VA. This spec adds only
the errno-specific accessor and allocation tightening:

```c
/* replaces the lazy calloc at src/tl.c:1267 */
static _Thread_local unsigned char *tl_tcb_ptr = NULL;   // :172, keep
static int *tl_guest_errno(void){
    if(!tl_tcb_ptr) tl_tcb_alloc();        /* safety net only, see below */
    return (int *)(tl_tcb_ptr + 8);
}
#define TL_ERRNO_SET(v)  (*tl_guest_errno() = (int)(v))
```

- **Eager allocation at the two points agents-node/11 §5.4 names:** main
  thread in `run_mode` after binds, before the initializer loop (current
  `memset(&cpu)` at `src/tl.c:2695`; initializers run at `:2703+` and dep
  initializers may already call `__error` — the cell must exist and read 0
  before the first guest instruction), and in `guest_thread_entry` after
  `memset(&cpu)` at `:2297`, before `run_interp` at `:2302`. The lazy
  fallback in the accessor covers loader-side callbacks that run before
  either point; it must allocate the *same* guest-mapped page (with
  `add_region`), not a host `calloc` — the current `:1267` lazy path is
  deleted, and MRS simply returns the pre-allocated pointer.
- **Per-thread, never shared:** the cell lives in the owning guest thread's
  TCB; two guest threads' `__error` returns differ, one thread's are always
  identical. No lock is needed accessing it: it is touched only by its
  owning host thread (tl dispatch and guest execution on that thread). The
  1:1 host-pthread model makes the `_Thread_local` accessor correct without
  a tid-keyed table (contrast agents-app/06's `guest_errno[tid]` sketch,
  written for a loader that might not have real threads).
- **Lifetime:** allocated before first guest code, freed with the TCB at
  guest-thread exit after the `__tlv_atexit`/pthread-key drains
  (agents-node/11 §5.5 teardown, `guest_thread_entry` after `run_interp`
  returns at `:2302`, before the stack `munmap` at `:2309`), and on the main
  thread before `drain_atexit_filtered(0)`. A guest thread's cell dying with
  its TCB is correct: no surviving code may legally hold the pointer.
  Fork inherits a copy-on-write snapshot (agents-node/11 §7.5 divergence,
  accepted).

### 3.2 `__error` interception

Two registrations, both following seams that already work for
`_tlv_bootstrap`:

1. **Resolve-time:** in `resolve_symbol` (`src/tl.c:202`), alongside the
   `_tlv_bootstrap` special case at `:206–209`, special-case the errno names
   so the import cache binds a tl stub address (pc→name mapping via
   `import_name_for_pc`, `:252`) instead of the host `__error`. Mach-O
   supplies the symbol as `___error`; `resolve_symbol` strips one leading
   underscore (`:204`), so dispatch sees `__error`. Accept `__error`,
   `_error`, and the data-alias spelling `errno` (from `_errno`) defensively
   — a fixture (§6.1) prints which spelling(s) the corpus actually binds.
2. **Dispatch-time:** first-class `strcmp` row in `host_call_dispatch`
   (`src/tl.c:948`), before any generic path:

   ```c
   if(!strcmp(name,"__error") || !strcmp(name,"_error") || !strcmp(name,"errno")){
       cpu.x[0] = (uint64_t)(uintptr_t)tl_guest_errno();   // tcb_va + 8
       cpu.pc = strip_pac(cpu.x[30]); return;              // *cell untouched
   }
   ```

   `__error` itself **never modifies `*cell`** (agents-app/06 §4.3): crt1
   writes 0 through the returned pointer before `main`, and guest code
   reads/writes the cell directly thereafter. As a PRESERVE-class synthetic
   it also restores the host-entry snapshot (§3.3), though the stub path
   touches no libc and could hardly clobber anything.

   Data-form caveat: if a fixture shows a guest referencing `_errno` as a
   *data* import (GOT slot filled with a cell address rather than a function
   — not what clang emits for `errno`, which is always `(*__error())`), the
   bind must write `tcb_va+8` into the slot; the resolve-time special case
   needs a per-thread answer there, which is only possible if that bind runs
   on the owning thread after TCB allocation. Decide by fixture; do not
   build both paths speculatively.

### 3.3 Capture/restore protocol at host-call boundaries

Every site that calls host code on behalf of the guest follows one pattern.
Two snapshots, taken at different times, for two different threats:

```c
/* at dispatch entry (host_call_dispatch :948, svc_emulate, try_msgsend,
   try_printf_fp — every boundary function): */
int saved_host_errno = errno;              /* protects tl's own later logic */

/* ... host call ... */
long r = tl_host_call(fn, ...);
int captured = errno;                      /* MUST be the next statement:
                                              no fprintf/malloc/lock before */
if(r == -1) TL_ERRNO_SET(captured);        /* NEG1 class only, §3.4 */
errno = saved_host_errno;                  /* tl diagnostics start clean   */
cpu.x[0] = (uint64_t)r;
```

- `captured` is read before *any* other libc call — including the
  `TL_TRACE_IMPORTS` `fprintf` lines that currently sit adjacent to calls
  (`:1203` before, `:682,854,1197` around FP/variadic paths). Tracing moves
  after the capture, or traces use the tl-local. This ordering is the entire
  fix for §1.2's window on the transport side; the guest cell then holds the
  value in guest memory, immune to everything after.
- Restoring `errno = saved_host_errno` on exit is not about the guest (it
  can't see host errno any more) — it stops tl-internal failures in one
  dispatch from being misread as another call's result by tl code that
  checks `errno` sloppily (the `dlsym` loops in `resolve_symbol`, the
  `strerror(errno)` diagnostics at `:331,573`), and it makes synthetic
  intercepts that return early through libc-heavy bodies safe by
  construction: whatever they clobber, the exit restore undoes.
- **No guest→host sync-in at entry** (invariant 3). The one inventoried
  exception is `perror` (§3.4): translating guest errno *to* host errno for
  its message, inside a save/restore, because its whole job is reporting the
  guest's errno.
- Capture must happen even on success paths whose class is PRESERVE (one
  `int captured = errno;` is free), so a later reclassification of a symbol
  is a table edit, not a code hunt.

### 3.4 Sync policy matrix

Classes: **NEG1** = commit captured host errno iff return `== -1`;
**NULLFAIL** = commit iff return `== NULL` (pointer-returning calls whose
contract says so); **PRESERVE** = guest cell unchanged on all paths (host
snapshot still restored); **EXPLICIT** = write the named value on the stated
path, preserve otherwise; **RETURNCODE** = the return value *is* the error
number, guest cell untouched; **TRANSPARENT** = no commit, no restore of the
guest cell (nested-guest classes, §3.5). Failure detection is on the
sign-extended host return exactly as written to `cpu.x[0]`.

| Boundary (current site) | Class | Rule |
|---|---|---|
| Generic integer tail (`tl_host_call` → `cpu.x[0]`, `:1204–1206`) | NEG1, exceptions below | `r == -1` → commit captured. Success (any other `r`) preserves. |
| Generic tail, void/unknown-signature callees (`free`, destructors-as-host…) | PRESERVE | `rax` for a void callee is garbage and may be `-1` by chance; never commit. Maintain the exception list with the variadic table (`variadic_fixed`). |
| Generic tail, EOF-style `-1` returns (`getchar`/`fgetc` family) | PRESERVE | `-1` is EOF, not necessarily error; host errno after clean EOF is unspecified and committing it would *invent* an error. Error-vs-EOF is indistinguishable from `rax` alone — accept the imprecision, document it (§7.2). |
| Generic tail, NULL-returning allocators (`malloc` family, `strdup`) | NULLFAIL | `r == 0` → commit (typically `ENOMEM`, agents-app/06 §4.4). Any other NULL return (e.g. `getenv` miss) is **not** in this table and preserves — `getenv` NULL with a preset 42 is fixture §6.2. |
| FP math path (`tl_host_call_fp`, `:1182–1184`) | PRESERVE | Math functions signal via NaN/Inf, not `-1`; host domain-error `errno` (`EDOM`…) is permitted-but-not-required by POSIX. Never commit from this path (a return bit-pattern of `-1` is data). |
| Variadic printf FP path (`try_printf_fp`, `:683–685`) | NEG1 | Encoding-error return is `-1` with host errno set; commit on `-1`. |
| `objc_msgSend` fast path (`:790–791`) and signature path (`:856–865`) | PRESERVE | ObjC methods do not report errors via errno (exceptions/returns carry them). Capture + restore host snapshot around the objc-runtime lookups (`:769–787`) so runtime-internal failures leak nowhere; guest cell untouched. Nil-receiver and guest-object early returns (`:771,773`) likewise preserve. |
| `sysctlbyname` synthetic (`:981–1001`) | EXPLICIT | Replace the host-`errno` writes at `:992` (`ENOENT`), `:995` (`ENOMEM`) with `TL_ERRNO_SET(ENOENT/ENOMEM)`; success and the fall-through-to-generic path preserve/commit per their own rows. Probe misses must look like misses (agents-app/06 §4.4) — now they look like misses *in the guest cell*. |
| `mmap` synthetic (`:1049–1070`) | EXPLICIT + NEG1 | `MAP_FIXED` overlap: `TL_ERRNO_SET(EINVAL)` (replaces `:1065` host write). Host-`mmap` result `-1` → NEG1 commit captured (capture before `add_region`'s locks, `:1068`). |
| `munmap` synthetic (`:1075–1079`) | NEG1 | As today, plus capture-before-`remove_region_range`. |
| `mprotect` (:1071), `pthread_jit_write_protect_np` (:1080) | PRESERVE | Registry-only / constant returns; no host call, no commit. |
| `readdir` synthetic (`:1136–1168`) | PRESERVE | NULL is EOF *or* error from the host call alone; the dirent translation must not invent an errno. (A real error leaves the stream's error state to the guest's own `ferror` path.) |
| `NSGetExecutablePath` (:949), `dyld_*` queries (:956–971), `proc_pidpath` miss (:978) | PRESERVE | Size-out-param / presence-answers are the signal (agents-app/06 §4.1/§4.4); guest errno survives untouched, including a preset sentinel. |
| `__cxa_atexit`/`atexit` success (:1083–1084), `__cxa_finalize` (:1085), `__tlv_atexit`/`__cxa_thread_atexit` (:1006), `_tlv_bootstrap` (:1002) | PRESERVE (see §3.5 for nested-init caveat) | Synthetic success; the list-push `realloc` is the only libc risk and host-restore covers it. OOM on the push path: EXPLICIT `ENOMEM` + nonzero return is the agents-app/06 §4.2 behaviour — adopt when the push is next touched, note as follow-up (§7.3). `exit`/`_exit` (:1086–1092) are noreturn: n/a. |
| `pthread_create` (:1096), `pthread_join` (:1108), `pthread_detach` (:1123) | RETURNCODE | Return is an errno *value* (`rc` from host `pthread_create`); writing it into the cell too would be a (mostly harmless, wholly wrong) double-report. Cell preserved. `pthread_self`/`equal` (:1133–1134): PRESERVE. `pthread_once` (:1013): PRESERVE incl. nested restore, §3.5. |
| `qsort` (:1033) / `bsearch` (:1038) | TRANSPARENT | §3.5: comparator runs as same-thread guest code; its errno effects are guest-visible as on Darwin. No commit (void/`found`-pointer returns), no cell restore. |
| `dlsym` synthetic (:1169) | PRESERVE | Failure is a NULL return the guest checks directly; `dlsym`'s host errno chatter must not reach the cell. (`dlerror()` host state is host-side, as today.) |
| `perror` (generic tail, once bound) | EXPLICIT (translate) | `perror`'s job is printing the *guest's* errno: set host `errno = *tl_guest_errno()` inside save/restore around the host call, or format from the cell directly. The generic NEG1 row must not shadow this row. |
| `svc_emulate` `read`/`write` (`:616–617`) | NEG1 | `r < 0` → commit captured before setting `cpu.C`; success preserves. `SYS_exit` (:615) noreturn. Unimplemented-number default (:618): `TL_ERRNO_SET(ENOSYS)` before the existing diagnostic+`return -1` (process still exits 126 via `run_interp` `:1273` — the cell write is for the diagnostic record, not guest recovery). |
| `resolve_symbol` / loader (`:202+`) | n/a (pre-thread) | Runs before any guest thread's cell exists or while holding `g_imports_lock`; its `fprintf`/`snprintf` clobber is loader-internal and covered by §3.3's host-restore only if a boundary snapshot is active — it normally isn't. Guest cells don't exist yet; nothing to commit to. The lazy allocator (§3.1) is the guard if a loader callback ever asks. |

Value translation: **identity**. Host (x86_64) and guest (arm64) are both
Darwin libSystem; BSD errno numbers (`ENOENT`=2, `EBADF`=9, `ENOMEM`=12,
`EINVAL`=22…) come from the arch-independent `sys/errno.h` numbering, unlike
Linux where they differ per-arch. No translation table; fixture §6.5 asserts
`ENOENT` round-trips. tl-invented values (`ENOSYS` for the svc default) use
the same numbering.

### 3.5 Nested guest calls: transparent by default, PRESERVE by class

`run_guest_fn2` (`:883`) itself is **unchanged**: it already saves/restores
`Cpu`, and the guest cell — being guest memory, not a `Cpu` field — is shared
with the nested execution exactly as a real thread's errno cell is shared
with a callback. That sharing is the faithful default: a `qsort` comparator,
a signal handler, a `__thread_init` function, or an atexit/`__tlv_atexit`
destructor that fails a syscall changes the thread's errno, and code after
the callback observes it, as on Darwin.

The clobber §1.3 names is therefore *not* fixed by restoring around every
nested call — that would diverge from Darwin at every callback site. It is
fixed by class:

- **TRANSPARENT sites** (no save/restore of the guest cell): `qsort`
  comparators (`guest_qsort_thunk` `:911`), `bsearch` comparators (`:1043`),
  `__thread_init` functions (`:936`), destructor drains (`:945,906`), signal
  handlers via `run_guest_handler` (`:894`). Correctness requirement here is
  only §3.3's: if tl *also* made a host call servicing this boundary, its
  captured errno is already in a tl-local before the callback runs, and the
  class decides whether it is committed after (§3.4) — callbacks never
  destroy a captured-but-uncommitted value because uncommitted captures
  don't exist at callback time in PRESERVE/TRANSPARENT synthetics.
- **PRESERVE sites** (save/restore the guest cell around the synthetic,
  implemented as a wrapper, not by changing `run_guest_fn2`):

  ```c
  static int64_t run_guest_preserving_errno(uint64_t fn,uint64_t a0,uint64_t a1){
      int saved = *tl_guest_errno();
      int64_t r = run_guest_fn2(fn,a0,a1);
      *tl_guest_errno() = saved;
      return r;
  }
  ```

  Used inside PRESERVE-class synthetics that run guest code as a side
  effect of servicing the call: `pthread_once`'s init routine (`:1024` —
  the routine's errno scribbles are discarded; POSIX leaves post-`pthread_once`
  errno unspecified, and "unchanged from before the call" is the synthetic-
  success behaviour agents-app/06 §5 establishes for this family), and any
  future synthetic that invokes guest initializers while reporting its own
  success. `_tlv_bootstrap` is the boundary case: its init funcs are
  TRANSPARENT (§3.4 table) because bootstrap has no success/failure errno
  contract of its own — the pointer is the result — and a thread's first
  `thread_local` touch legitimately runs arbitrary guest init code whose
  errno effects a real dyld would also expose.

  Implementation note: PRESERVE synthetics save the cell **once at dispatch
  entry** (`saved_guest_errno` beside `saved_host_errno`, §3.3) and restore
  at every return — mechanically a `TL_SYNTHETIC_RETURN(x0)` macro over the
  ~15 early-return sites in `host_call_dispatch`, replacing the bare
  `cpu.pc = strip_pac(cpu.x[30]); return;` pattern. Sites that are EXPLICIT
  or RETURNCODE skip the restore by writing their value after it (order:
  restore, then explicit write, then return — or simply don't restore at
  those sites; the table in §3.4 is the checklist either way).

### 3.6 The trampoline hook (`src/trampoline.h:118`)

`TlTrampolineTable.guest_errno_ptr` is a single process-wide `uint64_t *`.
A per-guest-thread cell cannot be represented that way — wiring it would
alias every thread to whichever thread bound last. Spec: leave the field
dormant in this round; when the trampoline dispatch path lands, it must call
the same per-thread accessor (`tl_guest_errno()` on the calling host thread)
and the §3.4 classes apply unchanged. The future table's setter at `:143`
should be removed or reinterpreted as a *factory* at that time, not wired
now. The single-file `host_call_dispatch` is the only implementation site
this spec requires.

---

## 4. Alternatives considered

| Option | Verdict |
|---|---|
| **A. Guest cell in TCB + `__error` intercept + capture-at-return (§3)** | **Recommended.** Guest-addressable, pointer-stable, immune to host-libc clobber on both sides of the boundary; per-class policy matches agents-app/06's matrix. |
| B. Keep host `__error`; copy host→guest-cell only at `errno` read time | Rejected: there is no cell to copy into, the read happens in guest code via the returned pointer, and tl cannot intercept a guest `ldr`. The pointer itself must change. |
| C. Blanket guest↔host copy at every dispatch entry *and* exit | Rejected: entry copy-in resurrects stale guest values into host callees (and breaks preserve-on-success for callees that legitimately set errno internally); exit copy-out on success breaks `getenv`-miss/dyld-query preservation (agents-app/06 §5 fixtures preset 42 and demand it survives). Capture-at-return + per-class commit gets the fidelity without the collateral. |
| D. Save/restore host errno only (no guest cell) | Rejected: shrinks but does not close the window — nested guest execution and tl-libc *inside* guest-visible paths (comparators, inits, handlers) still rewrite the shared host cell between the outer return and the outer read, and a guest-held `__error` pointer would still alias host TLS that tl's own threads/events touch. The guest cell is what makes the value survive guest execution. |
| E. Errno as a hidden `Cpu` field, saved/restored by `run_guest_fn2` | Rejected: guest code holds a real pointer (`(*__error())`, crt1 zeroing, direct stores) — a hidden field is not that memory, `memcpy` save/restore of `Cpu` (`:885,891`) would silently fork the value from the pointer guest code writes through, and `[TPIDR+8]`-style direct access (§3.1) would disagree. Cell must be memory; §3.1 makes it the TCB's. |
| F. Restore guest cell around *every* `run_guest_fn2` | Rejected: diverges from Darwin at every genuine callback (comparators, handlers, inits — §3.5). Preservation is a per-class property of tl-serviced synthetics, not a property of nested execution. |

---

## 5. Risks / fixture-check items

1. **`errno`-as-data binds.** §3.2's caveat: if any corpus image binds
   `_errno` as data rather than calling `__error`, the cell address must be
   written per-thread at bind time. Probe first; clang codegen says function.
2. **Generic-tail `-1` imprecision.** The NEG1 default commits on any `-1`
   return not in the exception lists (void callees, EOF family, FP path).
   A guest function returning `-1` as data through the generic path (e.g. an
   `int` getter whose `-1` means "none", with host errno stale) would get a
   spurious commit. Mitigation is the exception table growing by fixture
   failure; the alternative (PRESERVE default + NEG1 whitelist) inverts the
   risk onto the far more common failing-syscall wrappers libuv/V8 depend on.
   Recorded here so the first such failure is recognized, not hunted.
3. **Synthetic OOM rows.** `atexit`/`__tlv_atexit`/`__cxa_thread_atexit`
   pushes currently ignore `realloc` failure paths loosely (`:874,1007`).
   agents-app/06 §4.2 wants `ENOMEM` + nonzero on failure; adopt when those
   pushes are next touched (they gain the save/restore wrapper anyway).
4. **`perror`/`strerror` guest variants.** Only `perror` is inventoried
   (§3.4). If the corpus binds a guest `strerror` expecting a *guest*
   pointer to a static string, host passthrough returns a host pointer —
   under identity mapping that is today's accepted behaviour for `getenv`
   strings (agents-app/06 §4.4) and out of scope here; the errno *argument*
   to any tl-synthesized formatting must come from the guest cell, never
   host errno.
5. **Assert-enabled builds:** `tl_guest_errno()`'s lazy fallback must not
   silently allocate a TCB on a non-guest (loader) thread and then have
   `guest_thread_entry`'s eager allocation orphan it. Fallback allocation
   sets the same `_Thread_local` pointer the eager path checks — assert
   single-allocation in debug, leak-is-fine in production.

---

## 6. Verification

Fixtures are `tests-src/` guests (arm64 cross-build, run under `tl-run`),
each asserting via the guest `__error` pointer unless noted. Fixtures 1–3
fail against the current tree (host cell / no commit); 4–8 pin the policy
corners so refactors can't silently change class decisions.

1. **Identity + init:** `__error()` called twice returns the same pointer;
   `*p = 0` as crt1 does, preset `*p = 7`, read back `7`. Second guest
   thread's pointer differs from main's.
2. **Preserve vs set (the §1.2 window):** preset `errno = 42`; `getenv`
   miss → still `42`; `open("/nonexistent", O_RDONLY)` → `-1` and
   `errno == ENOENT`; successful `open` of a real file → `errno` unchanged
   from the preset. Run the whole sequence under `TL_TRACE_IMPORTS=1` *and*
   unset: identical results. (Today the traced run is the clobber demo —
   `fprintf` in dispatch rewrites the host cell between return and read.)
3. **`svc` commit:** guest asm `svc` with `SYS_write` on fd `-1` (bad fd)
   → return `-1`, C flag set, `errno == EBADF` read via `__error` after.
   A following successful `svc` write preserves a preset sentinel.
4. **NULL-class split:** preset `42`; `getenv` miss (NULL) preserves `42`;
   forced allocation failure preserves-or-`ENOMEM` per the NULLFAIL table —
   table-reviewed, not fixture-forced (deterministic malloc failure needs
   an rlimit harness; skip if absent, the row is still in §3.4).
5. **Value identity:** failing `open` yields `ENOENT` and a failing
   `stat` yields the same numeric value from both host-native and
   `svc` paths — no translation table to drift.
6. **Nested PRESERVE:** preset `errno = 777`; call `pthread_once` whose
   routine performs a failing `open` (inner `ENOENT`). After return,
   `errno == 777` (routine's scribble discarded, §3.5). Repeat with the
   routine succeeding — still `777`.
7. **Nested TRANSPARENT:** `qsort` with a comparator whose last invocation
   fails an `open`; after `qsort` returns (void), `errno == ENOENT` —
   comparator effects guest-visible, matching Darwin. Pins §3.5 against a
   future blanket-restore regression.
8. **Thread isolation:** two guest threads each fail a distinct call
   (`ENOENT` vs `EACCES`-via-directory-`open`) and read back their own
   value after a join barrier; main thread's preset sentinel untouched by
   either. Catches any accidental process-wide cell (the §3.6 anti-pattern).

---

## 7. Open items for the implementation diff

1. Replace lazy TCB `calloc` (`src/tl.c:1267`) with eager allocation +
   `add_region` (§3.1); audit the three `memset(&cpu)` sites (`:886,2297,2695`)
   so none runs after the owning thread's TCB allocation without the
   `_Thread_local` pointer surviving (it does — separate variable — but the
   audit is one line in the diff description).
2. Convert host-errno writes at `:992,995,1065` to `TL_ERRNO_SET` (§3.4) —
   grep `errno\s*=` in `src/tl.c` after the diff: remaining hits must be
   loader diagnostics (`:331,573`, pre-guest) or entry snapshots, each
   justifiable in one line.
3. `TL_SYNTHETIC_RETURN` sweep over `host_call_dispatch` early returns
   (§3.5), with the §3.4 table as the per-site checklist; any site not in
   the table gets a row added *in this file* in the same diff.
