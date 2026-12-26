# 03 — libuv 1.53 (arm64) initializer path under tl

Scope: guest libuv 1.53.0, arm64 Mach-O slice (statically linked into a
Node-shaped binary, or a guest `libuv.dylib` loaded as a dependency),
running interpreted by `tl` (`src/tl.c`) on x86_64 macOS. Covers
`uv_loop_init` / `uv_default_loop` only; later lazy inits (threadpool,
spawn) are noted where they reuse the same mechanisms. Sources:
libuv v1.53.0 `src/unix/{loop,kqueue,darwin,signal,async,thread,core,pipe}.c`,
`src/uv-common.c`, `include/uv/thread.h`; tl dispatch in
`src/tl.c:host_call_dispatch` (l.817), `run_guest_fn2` (l.785),
`svc_emulate` (l.513).

## Verdict up front

`uv_loop_init` itself is expected to **succeed** under tl today: every
host call it makes is either pure guest bookkeeping, a generic
register-forwarded host call whose pointers/fds are valid by
same-process identity, a tl-special-cased `pthread_once`, or a
variadic call tl already marshals (`fcntl`/`open`/`ioctl`). The two
real breaks are both *lazy registrations that only fire later*:

1. `pthread_atfork(NULL, NULL, &uv__signal_global_reinit)` — a raw
   guest function pointer handed to host libpthread at loop-init time;
   it executes as x86_64 code in a forked child. Crashes on `fork()`.
2. `sigaction()` from `uv__signal_start` (not reached by loop-init) —
   `sa_handler = uv__signal_handler` is a guest address installed as a
   native host handler; it executes as x86_64 code on signal delivery.

`kqueue`/`kevent` need **no** special handling and have no fd
translation problem: there is exactly one kernel fd table, shared
because tl interprets the guest in-process (§4).

## 1. Correction: there is no `uv__init` on Darwin

`uv__init`/`uv__once_init` exist only in `src/win/core.c`
(`SetErrorMode`, `uv__winsock_init`, …) and are not compiled into the
arm64 Darwin slice. The Unix analogue is not one function but a set of
independent `uv_once` guards, each `typedef pthread_once_t uv_once_t`
with `UV_ONCE_INIT == PTHREAD_ONCE_INIT` (`include/uv/thread.h:127-129`),
reached at different points:

| Guard | File | First reached |
|---|---|---|
| `once` in `darwin.c` (`uv__hrtime_init_once`) | `src/unix/darwin.c` | first `uv__hrtime`, i.e. `uv__update_time` inside loop-init |
| `uv__signal_global_init_guard` | `src/unix/signal.c` | `uv__signal_global_once_init()` in loop-init |
| `kqueue_runtime_detection_guard` | `src/unix/async.c` | `uv__async_start` (EVFILT_USER builds) |
| `posix_spawn_init_once` | `src/unix/process.c` | first `uv_spawn`, not loop-init |
| threadpool guard | `src/unix/threadpool.c` | first `uv_queue_work`, not loop-init |

Anyone grepping the arm64 slice for a `uv__init` entry point will not
find one; drive the analysis off `uv_loop_init` (§3) instead.

## 2. How tl dispatches, in one paragraph

tl has no stub pages despite `src/trampoline.h` describing them: in
`src/tl.c` the loader writes the *host* function address (from
`resolve_symbol`, guest-exported symbols winning over host `dlsym`,
l.127-137) directly into guest GOT slots, and the interpreter loop
checks `import_name_for_pc(cpu.pc)` before fetching each instruction
(l.996-1006). A hit goes to `host_call_dispatch(name, fn)`, which
special-cases a short list — `pthread_once`, `qsort`, `bsearch`,
`mmap`, `atexit`/`__cxa_atexit`/`__cxa_finalize`, `exit`/`_exit`,
`objc_msgSend*`, `pthread_create/join/detach/self/equal/exit`,
`readdir`, `dlsym`, libm FP names, FP `printf` — and otherwise falls
through to a generic path: copy guest `x0..x5`, copy up to 8 stack
slots from guest `[sp]` (variadic tables included, see §4.3), call
via `tl_host_call`, write `rax` to guest `x0`, `pc := x30` (l.955-974).
`kqueue`, `kevent`, `sigaction`, `pthread_atfork`, `pipe`, `fcntl`
are **not** special-cased; they ride the generic path. There are no
signatures anywhere, so correctness rests entirely on (a) LP64 Darwin
struct layouts being arch-identical and (b) guest pointers/fds being
host pointers/fds — true here, with the callback-pointer exception
of §5.

The raw-`svc` path (`svc_emulate`: only `exit`/`read`/`write`) is
irrelevant to libuv, which calls libc wrappers, i.e. imports.

## 3. The init sequence, step by step

`uv_default_loop()` (`src/uv-common.c`) is a plain guest check of a
static pointer, then calls `uv_loop_init(&default_loop_struct)`.
`uv_loop_init` (`src/unix/loop.c`) in 1.53 runs:

| # | Step | Host calls made (guest → host) | tl handling |
|---|---|---|---|
| 1 | save `loop->data`, `memset(loop)`, `uv__calloc(1, sizeof lfields)` | `calloc` (via `uv__allocator` fn-ptrs, themselves PLT imports) | generic; returned host heap ptr is a legal guest ptr (same process) |
| 2 | `uv_mutex_init(&lfields->loop_metrics.lock)` | `pthread_mutex_init(m, NULL)` (release/NDEBUG build; debug builds add `pthread_mutexattr_init/settype/errorcheck/destroy`) | generic; host initializes the opaque `pthread_mutex_t` in guest memory — consistent because every later lock op is also a host call |
| 3 | `heap_init`, `QUEUE_INIT` ×7 | — | pure guest |
| 4 | `uv__update_time(loop)` → `uv__hrtime(UV_CLOCK_FAST)/10⁶` | `uv_once` → `pthread_once` → guest `uv__hrtime_init_once` → `mach_timebase_info(&timebase)`; then `mach_continuous_time()` | `pthread_once` **special** (§4.1 of tl dispatch — see §5 below); Mach calls generic, `&timebase` is a guest static passed through unchanged |
| 5 | `uv__platform_loop_init` → `uv__kqueue_init` | `kqueue()`; `uv__cloexec(fd,1)` → `fcntl(fd, F_SETFD, FD_CLOEXEC)`; on error `uv__close(fd)` → `close$NOCANCEL` | `kqueue` generic; `fcntl` variadic-special (fixed=2 table); `close$NOCANCEL` generic and resolvable (exact-name `dlsym` — the `$` suffix is *not* stripped by tl and the host really exports it, verified there) |
| 6 | `uv__signal_global_once_init()` | `uv_once` → `pthread_once` → guest `uv__signal_global_init`: `pthread_atfork(NULL,NULL,&uv__signal_global_reinit)`, then `uv__signal_global_reinit`: `uv__close` old lock-pipe fds (first time: none), `uv__make_pipe` → `uv_pipe` → `pipe()` + 2× `fcntl(F_SETFD)` (flags=0, so no nonblock), `uv__signal_unlock` → `write(pipefd[1], &byte, 1)` | `pthread_once` special runs the guest routine via `run_guest_handler`; `pipe`/`fcntl`/`write` generic OK; **`pthread_atfork` generic — broken (§5.2)** |
| 7 | `uv__process_init(loop)` | — on Darwin+kqueue: just `memset(&loop->child_watcher,0,…)` | pure guest. No SIGCHLD watcher is installed; child exit is `EVFILT_PROC` at spawn time |
| 8 | `uv_rwlock_init(&loop->cloexec_lock)` | `pthread_rwlock_init(rw, NULL)` | generic, opaque-object argument as in step 2; on Apple the lock is never even taken (spawn uses `POSIX_SPAWN_CLOEXEC_DEFAULT`) |
| 9 | `uv_mutex_init(&loop->wq_mutex)` | as step 2 | generic |
| 10 | `uv_async_init(loop, &loop->wq_async, uv__work_done)` → `uv__async_start` | see below | mixed, §3.1 |
| 11 | `uv__handle_unref(wq_async)`, mark internal | — | pure guest |

Failure exits unwind in reverse (`uv__signal_loop_cleanup`,
`uv__platform_loop_delete`, `uv__close(backend_fd)`,
`uv_mutex_destroy`, `uv__free(lfields)`) — all generic-path calls.

### 3.1 Step 10 in detail (`uv__async_start`, `src/unix/async.c`)

With `UV__KQUEUE_EVFILT_USER` (defined when the build SDK's
`<sys/event.h>` has `EVFILT_USER`/`NOTE_TRIGGER` — true for any modern
macOS SDK, `src/unix/internal.h`):

1. `uv_once(&kqueue_runtime_detection_guard, uv__kqueue_runtime_detection)`
   → tl-special `pthread_once` → guest routine calls:
   `kqueue()` (a *second, temporary* kqueue),
   `EV_SET` ×2 on the guest stack (`EVFILT_USER`, ident
   `0x1e7e7711`, `EV_ADD|EV_CLEAR`, then `NOTE_TRIGGER`),
   `kevent(kq, ev, 2, ev, 1, &timeout{0,0})` — changelist and
   eventlist are the **same guest buffer** — then `uv__close(kq)`.
   On Darwin this succeeds and `kqueue_evfilt_user_support` stays 1.
2. `uv__open_cloexec("/", O_RDONLY)` → `open("/", O_RDONLY|O_CLOEXEC)`
   (variadic, fixed=2; no `O_CREAT` so the absent mode arg is ignored
   by the host as well) — placeholder fd, stored as
   `loop->async_io_watcher.fd` and used as an index into
   `loop->watchers[]`.
3. `kevent(loop->backend_fd, &ev{ident=placeholder_fd, EVFILT_USER,
   EV_ADD|EV_CLEAR}, 1, NULL, 0, NULL)` — pre-registers the user
   event so a cross-thread `uv_async_send` before the first poll
   can't hit `ENOENT`.
4. `uv__io_init_start(...)` — pure guest queue/watcher bookkeeping.

Fallback (EVFILT_USER unsupported at build or runtime):
`uv__make_pipe(pipefd, UV_NONBLOCK_PIPE)` → `pipe()` + `fcntl`
cloexec ×2 + `uv__nonblock` ×2, which on Apple is
`uv__nonblock_ioctl` → `ioctl(fd, FIONBIO, &set)` (variadic,
fixed=3 in tl's table). Same conclusion either way.

## 4. kqueue/kevent identity: why generic forwarding is correct

**fd identity holds trivially.** tl is an in-process interpreter:
guest `open`/`pipe`/`kqueue`/`socket` all execute in the host
process, so guest-visible fd numbers *are* host kernel fds. Hence:

- `loop->backend_fd` (host kqueue fd, typically small but not
  necessarily 3/4/5 — tl and dlopen'd host libs hold their own fds)
  is passed back to host `kevent` verbatim and works.
- `loop->watchers[fd]` indexing, `maybe_resize` growth, and the
  `EVFILT_USER` placeholder ident (an `open("/")` fd used as a magic
  token) all rely on fd-number-as-identity, and get it for free.
- `EVFILT_PROC` idents are pids; guest pid == host pid. Same story.
- The only wrinkle: a stale/closed fd number can be observed by
  guest code that would, in a separate-process design, need a
  translation table. tl has none and needs none; do not add one.

**Pointer identity holds for the same reason.** Guest segments are
`mmap`'d into the host process at a slid base and guest heap is host
`malloc` memory; a guest stack/heap/static address *is* the host
address. So generic forwarding of `changelist`/`eventlist`/`timeout`
pointers is correct, including:

- `struct kevent` layout: LP64 Darwin both arches —
  `{uintptr_t ident; int16_t filter; uint16_t flags; uint32_t fflags;
  intptr_t data; void *udata}`, 32 bytes, identical offsets
  (verified against the host headers/libSystem on x86_64).
  `EV_SET` is a guest-side macro filling guest memory; the host
  kernel/libc reads it in place.
- `struct timespec` (two 8-byte fields) for the `kevent` timeout.
- In-place changelist==eventlist (`uv__io_poll` reuses its
  `events[1024]` stack array the same way): the host call copies in,
  kernel copies out, same address — no copy-in/copy-out emulation
  needed or wanted.
- `sigset_t` buffers for `sigfillset`/`pthread_sigmask` (§5.3):
  same LP64 Darwin layout, arch-identical.

Argument-register mapping also fits: `kevent` takes exactly 6
pointer/scalar args → `x0..x5`, tl's generic ceiling, no stack args.
`kqueue()` takes none. The first *blocking* `uv__io_poll` → `kevent`
happens in `uv_run`, not init, and blocks the host thread inside
`tl_host_call`; `EINTR` returns propagate normally to libuv's retry
loop — provided no guest-pointer signal handler is installed (§5).

### 4.1 The one variadic trap, already handled

`fcntl(fd, F_SETFD, FD_CLOEXEC)` and `ioctl(fd, FIONBIO, &set)` are
variadic in libc headers, and guest arm64 code passes the variable
args in stack slots (Darwin AAPCS). tl's `variadic_fixed` table
(`fcntl`→2, `open`/`openat`→2/3, `ioctl`→3, l.95-105) plus the
stack-remarshal at l.958-965 handle exactly this. If a future trim of
that table drops `fcntl`/`ioctl`, kqueue cloexec and pipe nonblock
silently break — keep them.

## 5. pthread_once under tl (the special case that matters)

tl intercepts `pthread_once` (l.816-829) instead of forwarding it:
under one global host mutex it reads the guest 8-byte control word,
and if `!= 2` writes `1`, runs the guest init routine with
`run_guest_handler` (a nested `run_interp` on an 8 MiB handler stack,
CPU state saved/restored around it, l.785-796), writes `2`, unlocks,
returns 0.

- **Width/protocol:** Darwin `pthread_once_t` is an LP64 `long`;
  8 bytes is right. But the `1`/`2` state machine is tl's own
  invention in guest memory, self-consistent only because *every*
  guest `pthread_once` funnels through tl. It must never be passed
  to the real host `pthread_once` (tl never does), and host code's
  own once-guards live in host memory, unaffected. libuv never reads
  the control word directly, so the divergence is invisible.
- **Serialization:** one non-recursive host mutex for *all* guards.
  Correct for libuv's three init guards (none nest a `uv_once`
  inside another — `uv__hrtime_init_once`, `uv__signal_global_init`,
  `uv__kqueue_runtime_detection` call no `uv_once`), and concurrent
  first-callers from two guest threads serialize correctly (second
  blocks, then sees `2`). Deadlock hazard: a guest init routine that
  calls `uv_once` on **any** guard re-enters `host_call_dispatch`
  and tries to re-lock the same mutex on the same thread. Real
  libpthread would also misbehave on same-guard recursion, but tl
  extends the deadlock to *different*-guard nesting. Fix, if ever
  needed: per-guard host mutex map keyed by control address, still
  held across the guest call (matching POSIX blocking semantics).
- **Return value:** always 0, which is what `uv_once` checks before
  `abort()`. A guest routine that itself faults/aborts never returns
  here — same as native.
- **Errno:** the nested guest execution can clobber host `errno`
  between the caller's failing host call and its `errno` read only
  in exotic paths; the init routines' own host calls
  (`mach_timebase_info`, `pipe`, `write`) set errno as native code
  would. Not a practical init concern (§6).

## 6. Signals: dormant at init, broken at delivery

### 6.1 What loop-init does *not* do

`uv_loop_init` installs **no** signal handler. `loop->signal_pipefd`
stays `{-1,-1}`; the pipe and watcher are created lazily by
`uv_signal_init` → `uv__signal_loop_once_init` → `uv__make_pipe(...)`
+ `uv__io_init_start` (pure bookkeeping), and a handler is registered
only at `uv_signal_start`. On Darwin the child watcher is likewise
not a signal watcher (§3 step 7). So a bare `uv_loop_init` +
`uv_run` with no `uv_signal_*` use never touches `sigaction`.

### 6.2 The `pthread_atfork` bomb (registered *by* init)

`uv__signal_global_init` (run under tl's `pthread_once` at step 6)
calls `pthread_atfork(NULL, NULL, &uv__signal_global_reinit)`.
tl has no `pthread_atfork` case, so the generic path registers the
**guest** address with host libpthread. Registration succeeds —
init appears to work. The bomb goes off if the guest ever calls
`fork()` (Node's `child_process` fork mode, UV `uv_loop_fork`
workflows): host libc's `fork` wrapper runs the child handler
natively, executing arm64 bytes as x86_64 on the host stack.

Note the inconsistency: tl *does* intercept `atexit`/`__cxa_atexit`
and stores guest handlers to run via `run_guest_handler` (l.851-853)
precisely because host code must never call guest pointers. The fix
is the same pattern: intercept `pthread_atfork`, append the three
guest fn pointers (any may be NULL) to a tl list, and in a *host*
atfork child/parent handler registered once with real
`pthread_atfork`, replay them through `run_guest_fn2` — with the
caveat that the child interpreter state after a real `fork` has
already been copied, so this needs care (tl's own locks
`g_regions_lock`/`g_imports_lock` etc. must be reset in the child;
today a plain guest `fork()` via the generic path "works" only
because nobody registered handlers and no tl lock happens to be
held across the call).

### 6.3 `sigaction` (registered by `uv_signal_start`, e.g. Node SIGINT/SIGPIPE)

`uv__signal_register_handler` builds a `struct sigaction` **in guest
memory**: `sa_mask` filled via `sigfillset`, `sa_handler =
&uv__signal_handler` (guest), `SA_RESTART` (+`SA_RESETHAND` for
one-shot), then generic-forwards `sigaction(signum, &sa, NULL)`.
Layout is not the problem (§4); the pointer domain is. On delivery
the kernel invokes the guest address natively → garbage execution,
and the carefully-correct self-pipe protocol never runs (the
handler's job is `write(loop->signal_pipefd[1], &msg)` under the
lock-pipe mutex; `uv__signal_event` on the loop thread then reads
messages and invokes `handle->signal_cb`). It *looks* installed —
`sigaction` returns 0 — so failures surface only when a signal
actually arrives, e.g. SIGINT during `uv_run`'s blocking `kevent`.

Fix sketch (same shape as the existing `qsort`/`atexit` thunks):
intercept `sigaction` when `sa_handler` is a guest address; record
`{signum → guest handler}` in tl; install a small **host** trampoline
handler that does async-signal-safe work only — e.g. writes a byte
(and signum) to a tl-owned pipe registered in the interpreter, or
sets a per-thread pending flag — and have the interpreter loop
deliver it at the next import boundary by running the guest handler
via `run_guest_fn2`, synthesizing the guest `signal_io_watcher`
readable event so libuv's own dispatch (`uv__signal_event`) still
does the per-handle fan-out. The subtlety: with a host trampoline
*replacing* libuv's handler, the message must still land in
libuv's `signal_pipefd` with a valid `uv__signal_msg_t{handle,
signum}` — the handler needs the handle list, which is guest state.
Simplest correct-enough variant: host trampoline writes
`{signum}` records to a tl pipe whose fd tl injects into…
libuv's pipe is guest-internal; tl cannot easily write its
`uv_signal_t*` messages without walking guest structures. The
pragmatic alternative used by similar layers: run the *guest*
`uv__signal_handler` itself via the interpreter at the next
boundary (it is async-signal-safe-shaped guest code: lock-pipe
read/write + pipe write), i.e. queue `{signum}` and synthesize a
host-level delivery into the interpreter, letting guest code do
everything else. Either way this is new tl machinery, not a
trampoline tweak; until it exists, `UV_HANDLE_SIGNAL` is broken
and Node's SIGINT/SIGPIPE handling with it (Node installs some
handlers via raw `signal()`/`sigaction` at startup, bypassing
libuv — same break, same fix).

Also note tl's own conflict: `run_interp` installs its
`SIGSEGV`/`SIGBUS` fault handler on every entry (l.992-993),
clobbering any guest handler for those two signals. libuv never
registers handlers for them, so this is currently harmless — but a
Node/guest handler for SIGSEGV would silently lose to tl's, and
`SA_ONSTACK` is set without a `sigaltstack` (host-stack sized by
the pthread, fine in practice).

### 6.4 What does work today

- `sigfillset`/`sigemptyset`/`sigaddset` on guest `sigset_t`:
  generic, layout-identical, in-place. ✔
- `pthread_sigmask(SIG_SETMASK, new, saved)` in
  `uv__signal_block_and_lock`: generic; it sets the *host* thread's
  mask, which is the same thread running guest code. Guest threads
  are host threads (tl `pthread_create` → `guest_thread_entry`),
  so mask inheritance at `pthread_create` matches POSIX. ✔
- Lock-pipe `read`/`write` (1-byte token mutex in
  `uv__signal_lock/unlock`): generic, guest stack buffer passed
  through; blocking `read` on the same thread that wrote the token
  mirrors native behavior (including deadlock if protocols diverge). ✔
- Default-disposition signals (no guest handler): terminate the
  host process, which *is* the guest process — exit status seen by
  the shell is signal death, as native. ✔ (modulo tl's printed
  diagnostics)

## 7. Remaining init-adjacent host calls

- `mach_timebase_info(&timebase)` / `mach_continuous_time()`:
  generic. `timebase` is a guest static; the Mach call writes it
  in place; the continuous-time return (`uint64` in `rax`) survives
  tl's `long` return plumbing. `uv__hrtime` is called on every
  `uv__update_time`, so this path is hot, not init-only. ✔
- `pthread_mutex_init` / `pthread_rwlock_init` with NULL attr, and
  the debug-only `pthread_mutexattr_*` dance: generic. The attr
  struct, when used, is guest-stack storage of host layout, filled
  and consumed only by host calls. ABI rule: opaque pthread objects
  are safe to let the host initialize in guest memory **iff** every
  accessor is also a host call — true for libuv (it never touches
  pthread internals). The one exception to watch: guest code that
  `memcpy`s or compares these objects, none in libuv init. ✔
- `__error` (Darwin's errno accessor; guest libuv does **not**
  import Linux's `__errno_location`): generic returns the host
  thread's TLS `errno` cell address. Guest reads/writes go
  straight there, consistent with host calls on the same thread
  having just set it. Each guest thread is a host thread, so
  per-thread errno isolation holds. Caveat: tl's own libc calls on
  that thread between a failing host call and the guest's errno
  read *can* clobber it — in practice the dispatch returns and the
  next guest instructions read `__error` before any other host
  call, and `import_name_for_pc`'s mutex is only taken for
  non-guest PCs. Agent 08's design wanted a guest errno cell synced
  at boundaries; reality is "works because same process/thread",
  which is more fragile but currently sound for libuv's
  check-return-then-read-errno pattern. ✔ (fragile)
- `abort()` on init failure paths (e.g. `KERN_SUCCESS !=
  mach_timebase_info`, pipe lock failures): generic → host `abort`
  → `SIGABRT` death of the shared process. Matches native libuv
  behavior; no guest cleanup would run either way. ✔
- `uv_library_shutdown` (not init, but the counterpart): runs via
  `__attribute__((destructor))` in guest code and calls
  `uv__signal_cleanup` (`close` the lock pipe) and threadpool
  cleanup. If tl routes guest exit through its own `exit` handling
  (l.854-859: drains tl's atexit list, `_exit`), the guest
  destructor runs only if the guest `exit` path reaches it — worth
  a test, not an init blocker.

## 8. What to verify (one run)

With a guest binary that only does `uv_loop_init` + `uv_run` on a
timer/socket (or Node `-e` with no signals/`child_process`):

```sh
TL_TRACE_IMPORTS=1 ./tl-run <guest>   # expect, in order:
# calloc, pthread_mutex_init, pthread_once → mach_timebase_info,
# mach_continuous_time, kqueue, fcntl, pthread_once → pthread_atfork,
# pipe, fcntl, fcntl, write, pthread_rwlock_init, pthread_mutex_init,
# pthread_once → kqueue, kevent, close$NOCANCEL, open, fcntl, kevent, …
```

Then the two negative tests, both expected to fail today:
(1) guest calls `fork()` after loop-init (child dies executing
`uv__signal_global_reinit` as x86_64); (2) guest `uv_signal_start`s
SIGINT and receives it during `uv_run` (host jumps into guest
`uv__signal_handler` bytes). Fixing either is the §6 work; neither
blocks loop-init or ordinary I/O polling.

## Summary table

| libuv init surface | tl mechanism | Status |
|---|---|---|
| `calloc`/`malloc`/`free` | generic | ✔ |
| `pthread_once` (all `uv_once` guards) | special: tl-run guest routine | ✔ (global-lock nesting caveat) |
| `mach_timebase_info`, `mach_continuous_time` | generic | ✔ |
| `kqueue()` / `backend_fd` | generic; fd identity by shared process | ✔ |
| `kevent()` (detect + EVFILT_USER register; poll in `uv_run`) | generic; pointer + struct identity | ✔ |
| `fcntl(F_SETFD/F_SETFL)`, `ioctl(FIONBIO)`, `open` | generic via variadic table | ✔ (keep table entries) |
| `pipe()`, `read`, `write` (lock/async/signal pipes) | generic | ✔ |
| `pthread_mutex_init`, `pthread_rwlock_init` (+attr debug path) | generic, guest-memory opaque objects | ✔ |
| `close$NOCANCEL` | generic, exact-name `dlsym` resolves | ✔ (verified host export exists) |
| `__error` | generic → host TLS cell | ✔ (same-process/thread caveat) |
| `pthread_atfork` (signal global init) | generic — guest fn ptr to host libpthread | ✘ fires only on `fork()` |
| `sigaction`/`signal` (`uv_signal_start`) | generic — guest handler installed natively | ✘ fires only on delivery |
| `sigfillset`, `pthread_sigmask` | generic, same thread | ✔ |
| `abort` | generic | ✔ |
