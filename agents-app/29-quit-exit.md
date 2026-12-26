# 29 — Quit & Exit: How a Guest App Terminates

**Verdict up front:**

- **Every termination source converges on one state machine and one
  teardown choke point.** Cmd-Q, the red close button, guest
  `[NSApp terminate:]`, guest C `exit()`/`_exit()`/`abort()`, return from
  guest `main`/`NSApplicationMain`, signals, and faults all end in
  `tl_teardown_and_exit(code, origin)` — never in a bare host `exit()`
  from inside a trampoline.
- **Clean GUI quit is exit 0** (or the guest's own return/`exit(n)` code
  when the guest supplies one). There is no synthetic "user quit" code.
  Agent 13 §5's table (implemented in `src/tl.c`) stays canonical for
  process status; Agent 10 §9.3's reserved 240–255 scheme is *not*
  adopted — origin is carried in diagnostics instead (§3).
- **The red close button is not quit.** It closes a window. The app
  quits only if no windows remain *and* the guest delegate opts in via
  `applicationShouldTerminateAfterLastWindowClosed:` (§5).
- **Guest `exit()` must never reach the host `exit()`.** Today it does:
  imports resolve by `dlsym` (`resolve_symbol`, `src/tl.c:104`) and the
  generic trampoline path calls the host function (`tl_host_call`,
  `src/host_call.s:39`), so guest `exit(n)` runs *host* `atexit`
  handlers, flushes *host* stdio, and dies mid-trampoline — no guest
  `atexit`, no runloop stop, no terminal restore. `exit`/`_exit`/`abort`
  are Tier-E emulations (Agent 08 §3, rows 1–3); §6 specifies the
  interposition that makes them survivable when the calling thread is
  parked inside the host runloop.
- **Killing the runloop is a three-layer problem** (§7): prevention
  (tl's `NSApplication` subclass swallows `terminate:`), capture
  (landing pads + an `exit` trap in the trampoline gate), and backstop
  (a host `atexit` handler that restores the terminal even if AppKit's
  own internal `exit()` bypasses both).
- **Terminal restore is unconditional, idempotent, and ordered last**:
  guest `atexit`/flush first (they must see the guest's terminal mode),
  then saved `termios` + signal dispositions, then `_exit(code)`
  (§8). Raw-mode guests and `SIGKILL` are the documented limits.

Assumes the sibling `agents-app` design for hosting a guest `.app`:
tl (x86_64 host) owns a real host `NSApplication` + windows, guest
arm64 AppKit objects are proxies, guest delegates are reached by
reverse trampolines into the interpreter, and `NSApplicationMain` is a
tl shim (§7.1), not the raw host symbol. Where that design is still
open, this doc pins only the termination-visible contracts.

---

## 1. Baseline: what `tl.c` does today (CLI), and why GUI breaks it

| Path today | Where | GUI problem |
|---|---|---|
| Guest `SYS_exit` → `exit((int)cpu.x[0])` | `svc_emulate`, `tl.c:451` | Host `exit()`: host atexit runs, guest atexit's don't, no teardown hook exists to run |
| Guest imports `exit`/`_exit` → host symbol via `dlsym` | `resolve_symbol` `tl.c:104`, generic dispatch `tl.c:611` | Same bypass, from inside `tl_host_call` (`host_call.s:39` `call *%r11` never returns); interpreter stack abandoned |
| Normal end: `pc==0` (LR sentinel) → `break`, return `x0 & 0xFF` | `tl.c:634`, `tl.c:1501` | Fine for `main` return; unreachable when the guest is blocked in `NSApplicationMain`'s host call |
| Memory fault → `exit(139)` | `tl.c:78, 83, 1297, 1301` | Bypasses any future teardown; must route through §9 choke point |
| Unsupported insn/bad jump → return 126; step budget → 124 | `tl.c:642, 646, 1499` | Correct codes; must still restore terminal on GUI launches |
| `pthread_exit` → host `pthread_exit` | `tl.c:575` | Correct: thread death ≠ process death; unchanged |
| Guest thread entry discards `run_interp()` result | `tl.c:1516` `(void)run_interp();` | A secondary guest thread calling `exit()` in GUI mode kills the host process by accident today; must propagate STOP (§6.3) |
| Single global `cpu` for all guest threads | `tl.c:1511` `memset(&cpu,...)` in thread entry | Exit-from-any-thread (§6) requires per-thread `CpuState` (Agents 04/09 design); MVP restriction in §6.4 until then |

Agent 20 §2.2 already states the ownership rule this doc implements:
subsystems return statuses; only the CLI/`main` decides the process
exit, and nothing calls host `exit()` on the translator's behalf except
via teardown. GUI mode makes that rule load-bearing instead of tidy.

## 2. Termination sources and guest-visible semantics

| # | Source | Guest-visible meaning (native macOS) | tl mechanism (§) |
|---|---|---|---|
| 1 | **Cmd-Q** (App menu → Quit, `terminate:` key equivalent) | Ask delegate `applicationShouldTerminate:`; Now → `applicationWillTerminate:` → process ends. Cancel → nothing happens. Later → ends only on `replyWithExit:` | Host event → tl subclass `terminate:` → §4 sequence |
| 2 | **Red close button / Cmd-W** | Close *window*, not app. `windowShouldClose:` may veto. App keeps running; Dock icon remains | §5 — never enters quit sequence unless last-window policy fires |
| 3 | **Guest `[NSApp terminate:]`** | Same sequence as Cmd-Q, asynchronous: the message returns, termination proceeds via the event queue | Proxy handler → §4; returns immediately to sender thread |
| 4 | **Guest `[NSApp stop:]`** | Stops the event loop only; `NSApplicationMain` returns. Not termination | Shim returns 0 to guest (§4.3); guest `main` then returns normally |
| 5 | **Guest C `exit(n)`** | Deps: `__cxa_atexit` dtors + guest `atexit` LIFO, flush stdio, then `_exit`. Never returns. `quick_exit`: `at_quick_exit` only. `_exit(n)`: immediate | Tier-E interposition, landing pad (§6) |
| 6 | **Guest `abort()`** | `SIGABRT` death (shell: 134 / `WIFSIGNALED`) | Capture like §6, then re-raise (§3) |
| 7 | **Guest `main` returns / falls off `NSApplicationMain`** | Process ends with that value | Existing `pc==0` sentinel path (`tl.c:1501`), value preserved |
| 8 | **SIGINT/SIGTERM/SIGHUP to tl** | Signal death of the process | Handler records request → §4 steps if possible → restore → re-raise (§3.2) |
| 9 | **Guest fault during run/termination** (e.g. delegate `applicationShouldTerminate:` segfaults) | Crash | Fault path supersedes quit; codes per §3; diagnostic names guest PC |
| 10 | **Force Quit / SIGKILL** | Uncatchable | Nothing can run; §8.4 states the terminal consequence honestly |

The one rule that makes the table implementable: **sources 1, 3, and
the last-window case of 2 are the same request** (`tl_request_termination`)
and are asked of the guest delegate exactly once, however many arrive
concurrently (§4.1).

## 3. Exit codes `tl` returns

### 3.1 Canonical table (GUI launches change nothing here)

Per Agent 13 §5 and `README.md:31` ("Exit code is the guest's exit
code"), extended with the GUI rows:

| Process status | Meaning | Origin values (§3.3) |
|---|---|---|
| Guest code `n & 0xFF`, verbatim | Guest `main`/`NSApplicationMain` returned `n`, or guest `exit(n)`/`_exit(n)`/`SYS_exit(n)` | `GUEST_MAIN_RETURN`, `GUEST_EXIT_CALL`, `GUEST__EXIT`, `SYS_EXIT` |
| `0` | Clean quit: Cmd-Q approved, guest `[NSApp terminate:]` approved, last-window quit approved, guest `[NSApp stop:]` then `main` returns 0 — all indistinguishable from guest returning 0, by design | `HOST_QUIT_CMDQ`, `GUEST_TERMINATE`, `HOST_LAST_WINDOW` |
| `2` | Usage error (bad tl args/env) — before any guest runs | `TL_USAGE` |
| `124` | `TL_MAX_STEPS` exceeded (`tl.c:642`) | `TL_MAX_STEPS` |
| `126` | Binary present but unusable: bad format/arch, load failure, unsupported insn, bad jump (`tl.c:646, 1499`) | `TL_LOAD`, `TL_UNSUPPORTED` |
| `127` | Binary not found | `TL_NOT_FOUND` |
| `139` / `132` | Guest `SIGSEGV` / `SIGILL` fault (current `tl.c:78` behaviour: 128+sig) | `GUEST_FAULT` |
| `1` | Internal translator error | `TL_INTERNAL` |
| Signal death | Guest `abort()`, guest signal death, or signal delivered to tl (§3.2): reset disposition, re-raise; parent sees `WIFSIGNALED`. Fallback `128+sig` only if re-raise is impossible | `GUEST_ABORT`, `GUEST_SIGNAL`, `HOST_SIGNAL` |

Notes pinned by this doc:

- **Codes >255**: POSIX `waitpid` only ever shows the low 8 bits.
  `tl.c` is currently inconsistent (`svc_emulate` passes the raw int to
  host `exit()` at `tl.c:451`; `run_interp` masks `& 0xFF` at
  `tl.c:1501`). Fix: mask once, at the §9 choke point, and if the full
  guest code exceeded 255 emit one diagnostic line with the exact
  value (`tl-run: guest exit code 300 reported as 44`). Agent 10
  §9.3's clamping diagnostics are adopted; its 240–255 reservation is
  not — a guest `exit(243)` is exit 243.
- **Ambiguity is handled by origin, not by codes.** Guest exit 139 and
  a guest segfault both surface as 139 (as today). Every termination
  prints exactly one stderr line (Agent 13 §6 format):
  `tl-run: exit origin=<ORIGIN> code=<n> guest-pc=0x…` so scripts
  disambiguate without reserving numbers.
- **Launched via LaunchServices** (`open Foo.app`): the code is
  discarded by LaunchServices; the user-visible signal is the Dock
  icon disappearing, i.e. tl's process actually exiting. Teardown must
  therefore always end in process exit (§9), never in "runloop stopped
  but process lingers."

### 3.2 Signals delivered to tl itself

- `SIGINT` (Ctrl-C from the launching terminal), `SIGTERM`, `SIGHUP`:
  the handler (async-signal-safe work only, §8.3) records a termination
  request and wakes the runloop/interpreter. If the guest delegate is
  consulted, `applicationShouldTerminate:` + `applicationWillTerminate:`
  still run (orderly), but the final status is **signal death**: after
  teardown, restore the original disposition saved at startup, reset
  to `SIG_DFL`, and `raise(sig)` (fallback `_exit(128+sig)`). Rationale:
  the parent sent a signal; reporting `WIFSIGNALED` is truthful
  (Agent 13 §5, Agent 10 §9.4) and a clean-0 would lie to scripts.
- If a guest `SIGINT` handler is registered, delivery to the guest at
  a block boundary (Agent 09 §7.5) takes precedence in Phase 2; MVP
  treats host signals as process-level per above. Either way the
  terminal is restored before re-raise — including re-enabling `ISIG`
  so the shell's own Ctrl-C handling works (§8).
- `SIGKILL`/`SIGSTOP`: uncatchable, no teardown possible (§8.4).

### 3.3 Origin enum (diagnostics + tests, never guest-visible)

```c
typedef enum TlExitOrigin {
    TL_EXIT_NONE = 0,
    TL_EXIT_GUEST_MAIN_RETURN,   /* pc==0 sentinel, x0 = code        */
    TL_EXIT_GUEST_EXIT_CALL,     /* guest exit()/quick_exit()        */
    TL_EXIT_GUEST__EXIT,         /* guest _exit()/_Exit(), svc SYS_exit */
    TL_EXIT_GUEST_ABORT,         /* guest abort() -> SIGABRT death   */
    TL_EXIT_GUEST_TERMINATE,     /* guest [NSApp terminate:]         */
    TL_EXIT_HOST_QUIT_CMDQ,      /* Cmd-Q / App-menu Quit            */
    TL_EXIT_HOST_LAST_WINDOW,    /* red-close policy quit            */
    TL_EXIT_HOST_EXIT_CAPTURED,  /* host exit(n) caught in gate (§7.2) */
    TL_EXIT_HOST_SIGNAL,         /* SIGINT/SIGTERM/SIGHUP to tl      */
    TL_EXIT_GUEST_FAULT, TL_EXIT_TL_MAX_STEPS, TL_EXIT_TL_LOAD,
    TL_EXIT_TL_UNSUPPORTED, TL_EXIT_TL_INTERNAL, TL_EXIT_TL_USAGE,
} TlExitOrigin;
```

## 4. The quit sequence (Cmd-Q, `[NSApp terminate:]`, last-window)

### 4.1 One state machine, first request wins

```c
typedef enum { TL_RUNNING, TL_ASKING, TL_TERMINATING_LATER,
               TL_EXITING, TL_TEARDOWN_DONE } TlRunState;

typedef struct TlExitState {
    _Atomic int      state;      /* RUNNING -> ASKING -> EXITING -> DONE */
    _Atomic int      origin;     /* TlExitOrigin of the winning request  */
    _Atomic int      code;       /* published BEFORE the CAS below       */
    _Atomic int      stop_interp;/* interpreter loop-top poll (§7.3)     */
    _Atomic int      restored;   /* terminal restore ran (§8)            */
} TlExitState;
```

`tl_request_termination(origin, code)`:
`atomic_store(code)` → `CAS(state, RUNNING, ASKING)`; winner proceeds
to §4.2, losers (Cmd-Q racing guest `exit(9)`, double Cmd-Q) return
immediately. Code/origin are published before the CAS so the winner's
values are never overwritten by a loser that loses late. Teardown,
terminal restore, and the `WillTerminate` delivery each run **once**,
guarded by their own atomic transitions.

### 4.2 Steps

1. **Ask.** Forward `applicationShouldTerminate:` to the guest delegate
   (reverse trampoline; if the guest main thread is parked in the
   `NSApplicationMain` shim waiting on the runloop, wake it — the ask
   runs as a nested interpreter activation on that thread's `CpuState`,
   or on the runloop thread re-entering the interpreter, per the
   sibling threading design; the state machine above is identical
   either way).
   - `NSTerminationNow` → step 2.
   - `NSTerminationCancel` → `state = RUNNING`, log
     (`tl-run: quit cancelled by delegate`), done. No synthetic code,
     no second ask until a new request arrives.
   - `NSTerminationLater` → `state = TERMINATING_LATER`; quit pends on
     guest `replyWithExit:` (bridged). Native macOS has no timeout;
     tl adds none, but logs once at ask time. If the guest faults or
     calls `exit()` while Later is pending, that path supersedes
     (§10) — pending quit is discarded, origin records the winner.
   - No guest delegate / delegate doesn't implement it → Now. (tl's
     own host delegate shim is never the decider for guest policy.)
2. **Notify.** Deliver `applicationWillTerminate:` to the guest
   delegate and post `NSApplicationWillTerminateNotification` to host
   observers *that tl itself registered*. Guest code still runs here;
   a guest `exit(n)` inside `applicationWillTerminate:` is legal and
   wins with code `n` (origin `GUEST_EXIT_CALL`) — matching native
   behaviour, where `exit()` inside the notification also wins.
3. **Stop the runloop and wake the interpreter** (§7.3). Approved quit
   with no guest `exit()` call: the `NSApplicationMain` shim returns 0
   into the guest (typical guest `main` is `return NSApplicationMain(...)`,
   so `x0=0` at the `pc==0` sentinel → exit 0 via the existing path).
4. **Teardown** (§9): guest `atexit` runs only on the paths where the
   guest itself is exiting (step 3 fall-through to `main` return runs
   the guest libc's own exit machinery as guest code — tl does not
   re-run it; the `exit()`-call path runs it in §6.2). Then §8 restore,
   then `_exit(code & 0xFF)` or normal `return` from tl `main`.

### 4.3 `[NSApp stop:]` is not quit

Guest `stop:` → shim stops the host runloop and returns 0; the guest
may then do cleanup in `main` and return its own code (step 7,
§2). tl must not convert stop into termination, and must not let a
stopped runloop be restarted by a later stray event: after stop, the
shim marks `runloop_done` and subsequent guest `CFRunLoopRun` calls
return immediately with `kCFRunLoopRunFinished`-equivalent semantics
per the shim's contract.

## 5. Red close button ≠ quit

- Host window close (red button, Cmd-W, guest `[window close]`) →
  `windowShouldClose:` bridged to the guest window delegate. Veto →
  window stays open, **nothing else happens** (no ask, no state change).
- Approved → window closes/orders out; guest `windowDidBecomeKey:` /
  resign-key etc. notifications are the sibling event-dispatch doc's
  concern. **The runloop keeps running.** A document app with no
  windows is still a live app (Dock icon, Cmd-Q, File→Open).
- **Only then** check the last-window policy: if no visible windows
  remain, ask `applicationShouldTerminateAfterLastWindowClosed:`.
  Default (unimplemented) is **NO** — tl must not invent a quit the
  guest didn't ask for. YES → enter §4.2 step 1 (the
  `applicationShouldTerminate:` ask still happens, as natively).
- Cmd-Q remains available and unaffected throughout: with zero
  windows it still reaches §4 step 1.

Failure mode this prevents: treating "last window closed" as implicit
quit makes every multi-window/document app unusable under tl and
diverges from native behaviour for the common default case.

## 6. Guest `exit()` / `_exit()` / `abort()` from the interpreter

### 6.1 Interposition (Tier E, never host symbols)

In `host_call_dispatch` (`tl.c:535`, alongside the existing
`pthread_*` interpositions at `tl.c:536–581`), before generic dispatch:

```c
if (!strcmp(name,"exit") || !strcmp(name,"quick_exit")) {
    tl_guest_exit_request(cpu.x[0], /*run_atexit=*/1, name);
    /* never returns to guest */
}
if (!strcmp(name,"_exit") || !strcmp(name,"_Exit")) {
    tl_guest_exit_request(cpu.x[0], /*run_atexit=*/0, name);
}
if (!strcmp(name,"abort")) tl_guest_abort_request();
```

And in `svc_emulate` (`tl.c:451`), raw-syscall guests route through the
same function instead of `::exit`:

```c
case 1: tl_guest_exit_request((int)cpu.x[0], /*run_atexit=*/0, "SYS_exit"); /* svc */
```

Rules:

- The resolver must never bind these names to the host `exit`/`_exit`/
  `abort` symbols, even as a fallback. An unresolved-weak path does not
  apply: these are always tl wrappers.
- The trampoline entries for `NSApplicationMain`, `-[NSApplication run]`,
  `CFRunLoopRun*`, and `dispatch_main` get a new flag,
  `TL_FLAG_RUNLOOP_BLOCKING`; entries for `exit`-family names get
  `TL_FLAG_NEVER_RETURNS` (proposed `trampoline.h` additions, following
  the existing `TL_FLAG_*` pattern at `trampoline.h:90–95`). Both flags
  require a landing pad (§6.3).
- `pthread_exit` is untouched (`tl.c:575`): thread termination rides
  the host thread exit and never enters this section.

### 6.2 `tl_guest_exit_request(code, run_atexit, how)`

Callable from any guest thread; runs on the **calling** thread:

1. Publish `code`/`origin`; CAS `RUNNING|ASKING|TERMINATING_LATER →
   EXITING`. Loser: if already `EXITING`, just proceed to step 4 longjmp
   with the winner's code (a second guest `exit()` during teardown is
   a no-op that must not hang).
2. If `run_atexit`: flush guest-visible streams via the guest `FILE*`
   table (Agent 08/20 mapping — host `fflush` on the mapped host
   streams, **not** host `exit`'s flush), then run guest `atexit` /
   `__cxa_atexit` handlers **LIFO by re-entering the interpreter** for
   each handler (handler = guest PC, LR = sentinel). A fault inside a
   handler switches origin to `GUEST_FAULT` (§10) — natively a crash in
   `atexit` is a crash.
   `_exit`/`SYS_exit` skip this step entirely (that is their contract).
3. Set `stop_interp = 1` (every other guest thread stops at its next
   loop-top check, §7.3) and wake/stop the host runloop (§7.3) —
   *unless* the calling thread is itself the runloop owner nested
   inside a callback, in which case deferred stop is recorded and the
   longjmp in step 4 abandons the AppKit frames directly (§7.2).
4. **Terminate this thread's interpreter invocation by `siglongjmp` to
   its landing pad** (§6.3), which returns `STOP_GUEST_EXIT`
   (Agent 04 §1.1/§5.2 already names this outcome:
   `HostCallResult.guest_exit`). This function never returns to the
   guest or to the host callee.

### 6.3 Landing pads — amending the gate contract

`trampoline.h:223–224` currently documents: *"It never returns if
host_fn exits, aborts, or longjmps past it."* That sentence becomes
the mechanism instead of the accident:

- Before dispatching any `TL_FLAG_RUNLOOP_BLOCKING` or
  `TL_FLAG_NEVER_RETURNS` import (and, cheaply, before every dispatch
  in GUI mode), the interpreter arms a per-thread pad, following the
  existing fault-pad pattern (`g_fault_jb`, `tl.c:50–55`):

```c
if (sigsetjmp(ctx->exit_jb, 1) != 0) {
    /* landed from tl_guest_exit_request or captured host exit (§7.2) */
    return STOP_GUEST_EXIT;      /* ctx->exit_code / origin published */
}
ctx->exit_armed = 1;
r = tl_host_call_gate(fn, cpu, entry);   /* host_call.s successors    */
ctx->exit_armed = 0;
```

- Pads nest: dispatch saves/restores the previous pad around the call
  (callback re-entry §4.2 step 1 pushes a new pad; inner exit lands in
  the inner pad, unwinds to the innermost `run_interp`, which
  propagates `STOP_GUEST_EXIT` outward through the re-entry stack —
  each level checks `exit_state` and converts to the same stop).
- Discipline (non-negotiable): `siglongjmp` is only ever executed by
  the thread that owns the pad, only toward its own `run_interp`
  frame, and only when teardown is already decided. Frames abandoned
  by the jump (AppKit runloop frames, gate frames in `host_call.s`)
  are never resumed; their autorelease pools are deliberately **not**
  drained — draining could re-enter guest code during death. The
  process is exiting; leaked host frames are fine, resumed ones are not.
- If `exit_armed == 0` when a captured exit fires (host `exit` from an
  unflagged import): the trap records code+origin, restores the
  terminal (§8, safe in this normal context), flushes host stdio, and
  `_exit(code & 0xFF)` directly. Degraded but bounded; log loudly
  (`origin=HOST_EXIT_CAPTURED armed=0`) because it means a flag is missing.

### 6.4 Threading prerequisite / MVP restriction

`tl_guest_exit_request` from a secondary guest thread requires
per-thread `CpuState` (Agent 04/09). Until `tl.c`'s single global
`cpu` (`tl.c:1511`) is split, GUI MVP restricts honored `exit()` calls
to the guest main thread; a secondary-thread `exit()` records the
request, stops the runloop, and the handlers flush/atexit run on the
main thread at its landing pad (deviation logged once; code and
`_exit` immediacy are still honored). `guest_thread_entry` must stop
discarding the result (`tl.c:1516`): `STOP_GUEST_EXIT` propagates to
the coordinator instead of returning a retval. After guest `fork()`
(host fork via trampoline), the child resets `TlExitState` to
`RUNNING` (atfork child handler) — the child's exit must not consult
the parent's recorded code.

## 7. Killing the runloop; host `exit()` inside a trampoline

The hard case: the guest main thread is parked deep inside a host call
(`NSApplicationMain` shim → `[NSApp run]` → CFRunLoop) on its host
stack. Turning "the app should die" into "the process dies cleanly"
has three layers, in priority order.

### 7.1 Prevention — tl's `NSApplication` subclass owns `terminate:`

- tl installs its own host `NSApplication` **subclass** and overrides
  `-terminate:` to call `tl_request_termination(TL_EXIT_HOST_QUIT_CMDQ, 0)`
  and **not** call `super`. Cmd-Q/App-menu Quit then never reach
  AppKit's built-in termination path (the one that ends in libc
  `exit()`), so the runloop unwinds through §4.2 step 3 instead.
- The guest's `[NSApp terminate:]` never reaches the host object at
  all: the NSApp **proxy** handler (§2 source 3) calls the same
  `tl_request_termination` function and returns immediately (native
  `terminate:` is asynchronous; senders must not block, and a guest
  action handler calling it on the runloop thread must return to
  AppKit normally).
- The `NSApplicationMain` import binds to the tl shim
  (`tl_guest_NSApplicationMain`), which: checks `exit_state` before
  entering the loop (exit-before-start race below), runs the host
  loop, and on return synthesizes the guest return value (`x0 = 0`
  for tl-initiated quit/stop). Raw host `NSApplicationMain` is never
  bound for guests.

### 7.2 Capture — when host `exit(n)` fires inside the gate anyway

If any host framework called through a trampoline invokes libc
`exit(n)` from within `tl_host_call`/`tl_host_call_fp`
(`host_call.s:39, 96` — both `call *%r11` sites), control never
returns to the interpreter. Two sub-cases, handled differently:

- **tl-linked `exit` trap (capture):** tl wraps its own call sites so
  that an `exit` originating in tl's gate path lands on the §6.3 pad.
  Honest limitation, stated plainly: dyld two-level namespacing means
  AppKit's own reference to libSystem `exit` will generally **not**
  interpose to an executable-defined symbol. The trap is therefore a
  guarantee only for exits through tl-controlled wrappers, not for
  AppKit internals. Do not build the design on interposition working.
- **AppKit-internal exit (backstop):** if AppKit exits on its own
  (a path §7.1 failed to intercept), libc `exit()` runs tl's registered
  host `atexit` handler (§8.2), which restores the terminal and flushes
  diagnostics before dying. Guest `atexit`/`applicationWillTerminate:`
  may be skipped on this degraded path only; the status is still 0 for
  a clean quit (AppKit's code), and `TL_TRACE_IMPORTS`/startup logging
  must make the degradation visible (`origin=HOST_EXIT_CAPTURED` is
  unattainable here — instead the atexit backstop prints
  `tl-run: host exit bypassed teardown; terminal restored` to stderr
  before exit). Any occurrence in testing is a §7.1 bug to fix, not a
  supported mode.

Capture logging is mandatory in the capture sub-case:
`tl-run: captured host exit(<n>) at guest pc=0x… -> teardown`.

### 7.3 Stopping the runloop and the interpreter (the actual kill)

Used by §4.2 step 3 and §6.2 step 3. Thread cases:

| Caller context | Kill procedure |
|---|---|
| Interpreter thread ≠ runloop owner (guest `exit()` on a secondary thread; coordinator-initiated quit) | (1) `stop_interp = 1` (polled at loop top / block boundary, Agent 04 §1.1). (2) Schedule stop **on the runloop thread**: `CFRunLoopPerformBlock(rl, kCFRunLoopCommonModes, ^{ CFRunLoopStop(rl); })` then `CFRunLoopWakeUp(rl)` — `PerformBlock`/`WakeUp` are the thread-safe primitives; bare `CFRunLoopStop` from a foreign thread without wakeup can sleep through a Mach-port wait. (3) Wake the guest thread parked in the shim (condition/semaphore signal) so its blocked wait returns and checks `exit_state`. (4) `[NSApp stop:]` alone is **not** used: it stops event draining without terminating and leaves `NSApplicationMain` semantics ambiguous (§4.3 reserves it for guest `stop:`). |
| Calling thread **is** the runloop owner, nested in a guest callback (guest `exit()` inside an action/delegate method) | Cannot return into AppKit (`exit()` never returns natively either). §6.2 step 4: self-`siglongjmp` over the AppKit + gate frames to the §6.3 pad. Live CFRunLoop objects remain owned by the coordinator struct, so a later `CFRunLoopStop`+`WakeUp` is still safe (and harmless) during teardown. |
| Exit requested before the runloop starts (guest `exit()` races shim entry) | Shim checks `state != RUNNING` under the exit-state lock immediately before entering the loop, and again the requester checks a `loop_started` flag after publishing: either the shim sees the flag and returns at once, or the requester sees `loop_started` and performs the PerformBlock stop. No window where both miss each other. |
| Guest thread blocked in a non-runloop host call (`pthread_join`, `read`, semaphore) at teardown | Not woken by runloop stops. §9 joins joinable guest threads with a bounded grace (100 ms), then abandons them — native `exit()` does not wait for threads either. Detached threads are abandoned immediately. Count abandoned threads in the exit diagnostic. |

Never do: `siglongjmp` another thread's stack (UB); call
`[NSApp terminate:]` from a non-main thread (AppKit threading rules —
PerformBlock instead); call host `exit()` from any wrapper "to be
sure" (defeats §6.2/§8 ordering); `CFRunLoopStop` without `WakeUp`.

## 8. Restoring the terminal (and signals)

### 8.1 What is saved, where

In `run_mode` (`tl.c:1529`), before the guest's first instruction and
before any host UI appears:

- If `isatty(STDIN_FILENO)`: `tcgetattr(0, &saved_termios)`, mark valid;
  else try fd 1/2 (same device normally), else mark invalid (Finder/
  LaunchServices launch — restore becomes a no-op, correctly).
- Original dispositions for `SIGINT SIGTERM SIGHUP SIGQUIT SIGPIPE`
  via `sigaction` query (save, then install tl handlers). `SIGSEGV`/
  `SIGBUS` fault handling (`tl.c:631–632`) is separate and untouched.

Why tl's problem at all: guest and host share fds 0/1/2, and a guest
`tcsetattr` raw-mode call (TUI-in-GUI, input handling) mutates the
*shared tty*, which outlives tl in the user's shell. GUI launches from
a terminal (`tl-run Foo.app/...`) hit this exactly like CLI launches.
tl itself does not set raw mode in GUI mode (AppKit owns events);
restore exists for guest-applied modes and for symmetry with CLI mode.

### 8.2 The restore function and its ordering

Single idempotent function, `atomic_exchange(&restored, 1)` guard:

```c
static void tl_restore_terminal(void) {
    if (saved_valid && !atomic_exchange(&g_exit.restored, 1)) {
        /* TCSANOW, never TCSAFLUSH: flush would discard the user's
           type-ahead input queued for the shell. */
        tcsetattr(saved_fd, TCSANOW, &saved_termios);
    }
    /* restore saved signal dispositions here too (idempotent) */
}
```

Call order inside teardown (§9) is normative:

1. Stop interpreter + runloop (§7.3). Guest threads quiesce.
2. Guest `atexit`/stream-flush (§6.2 step 2) — handlers must observe
   the terminal still in guest mode, as natively.
3. `tl_restore_terminal()` — canonical mode, echo and `ISIG` back, so
   the shell prompt and Ctrl-C behave normally after tl exits.
4. Host stdio flush (`fflush(NULL)`), single exit diagnostic line.
5. `_exit(code & 0xFF)` (or re-raise, §3.2) from the §9 choke point.

Backstops calling the same function: a host `atexit` handler registered
at startup (covers the §7.2 AppKit-internal-exit degraded path — libc
`exit()` runs it), and returning normally from tl `main` (CRT runs it).
`_exit` paths skip host atexit, which is why step 3 is explicit at the
choke point rather than entrusted to the backstop.

### 8.3 Signal-handler discipline

Handlers for §3.2 signals do **only**: set a `volatile sig_atomic_t`
request flag, and `CFRunLoopWakeUp`/semaphore-post if those objects
were pre-created (both are async-signal-safe enough for this use;
`CFRunLoopPerformBlock` is *not* called from the handler). The flag is
consumed in normal context by the runloop/interpreter poll, which
then runs §9. `tcsetattr` is async-signal-safe but is deliberately not
called in the handler: a handler-time restore followed by handler-time
`_exit(128+sig)` exists only as the last-resort path if the poll never
runs (documented compromise, same shape as `fault_handler`'s
`_exit(128+sig)` at `tl.c:54`).

### 8.4 Guest `tcsetattr` shadowing; suspend; SIGKILL limit

- **Wrap `tcsetattr`/`tcgetattr` (Tier W) in GUI mode**: apply to the
  host fd as today, but record the shadow termios per fd. Restore uses
  the *startup* saved value (§8.1), while the shadow enables correct
  suspend/resume: on `SIGTSTP`, restore startup termios, reset
  `SIGTSTP` to default, re-raise (job stops with a sane tty); on
  `SIGCONT`, re-apply the shadow. Without the shadow, a resumed raw-mode
  guest sits in canonical mode — acceptable MVP degradation if logged,
  wrong if silent.
- **`SIGKILL`/Force Quit**: no handler can run; a tty left raw stays
  raw until the shell resets it (most shells reset on prompt receipt).
  This is identical to a native app killed with SIGKILL and is
  documented, not engineered around. GUI mode minimizes exposure: tl
  never sets raw mode itself (§8.1).

## 9. Teardown choke point (integration sketch)

```c
/* run_mode / guest_thread_entry / main converge here (tl.c:1529, 1605) */
static int tl_teardown_and_exit(void)   /* runs exactly once */
{
    tl_stop_runloop_and_interp();       /* §7.3                    */
    tl_join_guest_threads_bounded();    /* §7.3 last row; log count */
    tl_restore_terminal();              /* §8.2 steps 3-4 (incl. flush) */
    fprintf(stderr, "tl-run: exit origin=%s code=%d …\n", …);
    if (origin == HOST_SIGNAL || origin == GUEST_ABORT || origin == GUEST_SIGNAL)
        tl_reraise(origin_signal);      /* §3.2; _exit(128+sig) fallback */
    _exit(code & 0xFF);                 /* never host exit() here */
    return code;                        /* unreachable; for return-from-main builds */
}
```

Wiring changes vs today, minimal diff surface:

- `run_interp` returns a struct/status incl. `STOP_GUEST_EXIT` +
  code/origin instead of bare int (`tl.c:1501` becomes the
  `GUEST_MAIN_RETURN` producer; `tl.c:642/646/1499` set origins
  `TL_MAX_STEPS`/`TL_UNSUPPORTED` instead of returning naked codes;
  fault exits `tl.c:78,83,1297,1301` call teardown instead of
  `exit(139)`).
- `guest_thread_entry` (`tl.c:1516`) propagates `STOP_GUEST_EXIT` to
  the coordinator (`tl_request_termination` winner path) instead of
  `(void)run_interp()`.
- `svc_emulate` (`tl.c:451`) and `host_call_dispatch` (`tl.c:535`)
  gain the §6.1 interpositions; `resolve_symbol` refuses host binding
  for the §6.1 names.
- `main` (`tl.c:1605`) returns `tl_teardown_and_exit()`'s code only on
  paths that did not `_exit`/re-raise (info/imports modes unchanged).

## 10. Failure & race matrix

| Situation | Result |
|---|---|
| Cmd-Q approved, no guest `exit()` | §4.2 → shim returns 0 → guest `main` returns → exit `0`, terminal restored |
| Cmd-Q vetoed (Cancel) | App keeps running; state back to `RUNNING`; later Cmd-Q re-asks |
| Cmd-Q Later, guest never replies | App stays in `TERMINATING_LATER` (native semantics); no timeout kill; log line at ask time only |
| Later pending, then guest `exit(4)` | Exit path wins, code `4`, origin `GUEST_EXIT_CALL`; pending quit discarded |
| Red button, `windowShouldClose:` veto | Window stays; no quit machinery engaged |
| Red button closes last window, policy NO (default) | App keeps running windowless; Cmd-Q still works |
| Red button closes last window, policy YES, delegate approves | §4.2 → exit `0` |
| Guest `[NSApp terminate:]` from action handler | Proxy returns immediately; §4.2 proceeds async; handler returns into AppKit normally |
| Guest `exit(3)` inside runloop callback | atexit LIFO + flush ran on calling thread; self-longjmp over AppKit frames (§7.2); tl exits `3`; runloop stopped by coordinator; terminal restored. No hang |
| Guest `_exit(7)` on secondary thread while main parked in runloop | §6.4/§7.3 row 1: record, wake, stop; main lands `STOP_GUEST_EXIT`; exit `7`; **no** atexit ran |
| Guest faults inside `applicationShouldTerminate:` | Origin `GUEST_FAULT`, code `139` (`SIGSEGV`), terminal restored, diagnostic carries guest PC of the delegate fault — quit does not complete |
| Guest faults inside an `atexit` handler during §6.2 | Origin superseded by `GUEST_FAULT` (139/132); remaining handlers skipped (native crash semantics) |
| Cmd-Q races guest `exit(9)` | First CAS wins (§4.1); single teardown; code is winner's (`0` or `9`); repeated-race test (§11) asserts no hang/crash in 100 iterations |
| Host AppKit internal `exit(0)` bypasses §7.1 | Degraded path (§7.2): host atexit backstop restores terminal, status `0`, loud stderr line; treated as a bug in tests |
| SIGTERM to tl, delegate approves | WillTerminate runs, teardown, terminal restored, then re-raise SIGTERM (shell sees 143) |
| SIGKILL / Force Quit | No teardown possible; §8.4 documented limit |
| Double Cmd-Q / terminate: during TERMINATING_LATER | Subsequent requests are no-ops (state ≠ RUNNING); delegate is not asked twice |

## 11. Acceptance tests

1. **terminate:** — fixture app with a button/message that sends
   `[NSApp terminate:]`; guest `applicationWillTerminate:` writes a
   marker. Assert: marker present, tl exit `0`, process gone < 1 s.
2. **Cmd-Q veto then approve** — delegate returns Cancel on first ask,
   Now on second (test hook). Drive two Cmd-Qs (AppleScript/
   accessibility or synthesized host event). Assert: alive after
   first, exit `0` after second, ask-count == 2.
3. **Later/replyWithExit:** — delegate returns `NSTerminationLater`,
   replies YES after 200 ms. Assert: app alive during the window,
   exits `0` after reply; and the never-reply variant stays alive
   (killed by test harness) with no teardown side effects.
4. **Red close ≠ quit** — single-window app, policy NO: close window,
   assert process alive and runloop responsive (Cmd-Q then exits 0).
   Policy YES variant: exits `0` on close. `windowShouldClose:` veto
   variant: window remains.
5. **Guest `exit(3)` from runloop callback** — action handler calls
   `exit(3)`; `atexit` handler (registered in `main`) writes LIFO-order
   markers; buffered `printf` without newline must appear (flush
   proof). Assert: markers in reverse registration order, output
   present, tl exit `3`, no hang.
6. **`_exit(7)` from secondary thread** — main parked in runloop;
   worker thread `_exit(7)`. Assert: exit `7` within timeout, atexit
   markers **absent**.
7. **`abort()`** — assert parent sees `WIFSIGNALED/SIGABRT` (shell
   134), terminal restored (test 9's check).
8. **Captured host exit** — test-only host shim that calls the tl
   `exit` trap with `5` from inside a flagged trampoline call. Assert:
   trace line `captured host exit(5)`, exit `5`, teardown ran.
9. **Terminal restore under a pty** — harness snapshots `termios`
   (canonical+echo+ISIG), guest sets raw mode via `tcsetattr`, then
   Cmd-Q. Assert after exit: termios byte-equal to snapshot; typed-ahead
   input queued before exit is **not** discarded (TCSANOW, §8.2); repeat
   for `exit()` and fault exits.
10. **Race hammer** — 100 iterations: Cmd-Q and guest-thread `exit(9)`
    fired simultaneously. Assert each run: single exit line, code ∈
    {0, 9}, no hang/crash, terminal restored.
11. **Fault during quit** — delegate segfaults in
    `applicationShouldTerminate:`. Assert: exit `139`, diagnostic
    guest PC inside the delegate, terminal restored.
12. **Regression** — Agent 13 codes unchanged for `.app` paths:
    missing binary `127`, garbage Mach-O `126`, usage `2`,
    `TL_MAX_STEPS` runaway guest `124`; CLI fixtures (`hello` etc.)
    byte-identical stdout and codes.

## 12. Prerequisites & open questions

- **Per-thread `CpuState`** (Agents 04/09) gates §6.4's unrestricted
  exit-from-any-thread; until then the MVP restriction there applies.
- **Reverse-trampoline delegate delivery** (sibling doc) must support
  calling guest `applicationShouldTerminate:` while the guest main
  thread is parked in the shim — §4.2 step 1 assumes it; if callbacks
  can only run on the runloop thread, the ask executes during event
  dispatch and the state machine is unchanged.
- **Thread that owns the host runloop**: §7.3's table covers both
  models (coordinator main thread vs guest-main-as-runloop-owner).
  The sibling threading doc must pick one; termination then deletes
  the inapplicable rows. The `exit_state`-before-`loop_started` race
  protocol (§7.3 row 3) is required in either model.
- **Broker-process alternative** (Agent 17 §6.3): if the host runloop
  moves to a separate helper process, §7.1 prevention is replaced by
  broker-death detection and §7.2's backstop becomes the primary path.
  §§3–6, 8–10 survive unchanged; only the runloop-kill mechanics move.
- **Unimplemented**: guest `SIGINT` handler delivery (Phase 2,
  Agent 09 §7.5); `quick_exit` handler list is honored (§2 row 5) but
  shares §6.2's machinery, not yet distinguished in `tl.c` dispatch.
