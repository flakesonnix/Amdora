# 25 — `kqueue`/`kevent` under `tl`: identity forwarding, `EVFILT_USER` probe, libuv loop-init

| | |
|---|---|
| Agent | 25/50 — `agents-next`, `kqueue`/`kevent` verification |
| Scope | Guest `kqueue()` / `kevent()` (6-arg form + blocking poll form) as used by libuv 1.53 loop init and `uv__io_poll`; the `EVFILT_USER` runtime-detection probe in `uv__async_start`; whether any fd/struct/filter translation is needed |
| Supersedes / extends | `agents-node/03-libuv-init.md` §3 step 5, §3.1, §4, §4.1, §8 (verdicts stand, now probe-verified under current `tl`; §3.1's second `EV_SET` is corrected in §3 below). `agents-node/18-node-syscalls.md` §3.4 (layout row) and §4.1 (`kqueue/kevent` T row) concur. Breaks that *look* like kqueue problems (`pthread_atfork`, `sigaction`) are 03 §6 — out of scope here except where noted in §5 |
| Evidence | Host x86_64, macOS 15.8.5. Layout/constant probes compiled `-arch x86_64` (native) and `-target arm64-apple-macosx13.0` (guest, run under current `./tl-run`). `EVFILT_USER` probe replicating libuv v1.53 `uv__kqueue_runtime_detection` *verbatim* (§3), pre-register + trigger + poll pattern, unregistered-trigger error, `EVFILT_PROC` registration, cloexec `fcntl`, and a two-thread trigger-wakes-blocking-poll test — all run natively and as arm64 guests under `tl` with identical results (§6). libuv v1.53.0 `src/unix/{loop,kqueue,async,darwin,internal}.c/h` read directly. Current `src/tl.c`: `variadic_fixed` ll.97–107, `host_call_dispatch` l.838, generic fall-through ll.1037–1057, `_Thread_local Cpu` l.263, `guest_thread_entry` l.2290; `src/host_call.s` (`tl_host_call` SysV marshaling) |

**Verdict up front:**

1. **`kqueue`/`kevent` need no translation, no special case, and no fd table in `tl` — and none should be added.** There is no `kqueue`/`kevent` string anywhere in `src/tl.c`: both ride the generic host-call fall-through (copy `x0..x5`, `tl_host_call`, `rax → x0`, `pc := x30`). That is correct today because there is exactly one kernel fd table and one address space (§2).
2. **`struct kevent` is byte-identical on both arches** — 32 B, same offsets — measured, not assumed (§1). `EV_SET` in guest code fills guest memory; the host kernel reads/writes it in place. Same for `struct timespec` (16 B) and every `EVFILT_*`/`EV_*`/`NOTE_*` constant libuv uses.
3. **The `EVFILT_USER` runtime probe succeeds under `tl` exactly as native** (`r=1`, `ev[0].filter=EVFILT_USER`, `ev[0].flags & EV_ERROR == 0` → `kqueue_evfilt_user_support` stays 1), including the in-place `changelist == eventlist` form libuv uses. Verified by running the replicated probe as an arm64 guest (§3, §6). Even the failure path would degrade gracefully (pipe fallback also generic-forwardable, §3.3) — it just isn't taken.
4. **Cross-thread wake works:** a second guest thread's `NOTE_TRIGGER` `kevent` wakes a thread blocked in `kevent` poll, because guest threads are host threads with per-thread interpreter state and the blocking call blocks only that host thread (§4). Probe-verified.
5. **The only `kqueue`-adjacent breaks are not kqueue breaks:** the guest `pthread_atfork` handler registered at loop-init (03 §6.2) and guest `sigaction` handlers (03 §6.3). Both fail at *delivery*, never at `kqueue`/`kevent` registration. Do not "fix" them by adding a kevent wrapper.

---

## 1. Layout and constants: identical [verified]

Measured on this host with `offsetof` probes, native x86_64 and arm64-guest-under-`tl` — same output both ways:

| Type | Size | Offsets |
|---|---|---|
| `struct kevent` | 32 | `ident`@0 (`uintptr_t`), `filter`@8 (`int16_t`), `flags`@10 (`uint16_t`), `fflags`@12 (`uint32_t`), `data`@16 (`intptr_t`), `udata`@24 (`void*`) |
| `struct timespec` | 16 | `tv_sec`@0, `tv_nsec`@8 (both `time_t`/`long`, 8 B) |

Constants libuv's Darwin path uses (host-header values, identical either arch — kernel ABI, not ELF ABI): `EVFILT_READ=-1`, `EVFILT_WRITE=-2`, `EVFILT_PROC=-5`, `EVFILT_TIMER=-7`, `EVFILT_USER=-10`; `EV_ADD=1`, `EV_ONESHOT=16`, `EV_CLEAR=32`, `EV_RECEIPT=64`, `EV_DISPATCH=128`, `EV_ERROR=16384` (0x4000, returned in `flags`); `NOTE_TRIGGER=16777216` (0x1000000, an `fflags` bit), `NOTE_EXIT=2147483648u`.

Consequences:

- No copy-in/copy-out, no field translation, no endian/width shim for the changelist/eventlist/timeout. Padding bytes (e.g. after `flags`) sit at identical positions on both arches (cf. 18 §3.4's padding caveat — whole-struct memcmp would be equally unhappy natively; libuv copies field-by-field).
- `EV_SET` needs nothing in `tl`: it is a guest-side macro that stores into the guest buffer, which is host memory (§2). The host `kevent` then consumes/produces that memory directly. The detection probe (§3) is the end-to-end proof: guest-filled structs, host-filled result, all fields read back correctly.
- Symbol names likewise match: guest imports are plain `_kqueue`/`_kevent` (seen in `TL_TRACE_IMPORTS` traces, §6), resolved by exact-name `dlsym` against host libSystem. `tl`'s only name remap is the `stat$INODE64` family (`resolve_symbol`); there is no `kqueue`/`kevent` remap and none is needed (contrast `stat`, 18 §3 — there the *plain* x86_64 name means a different struct; here plain means the same struct on both arches).

## 2. Why identity forwarding is correct (and when it would stop being)

`tl` is an in-process interpreter. Guest code runs on host threads (`_Thread_local Cpu cpu`, `tl.c:263`; `guest_thread_entry` creates a real `pthread_t` with an 8 MiB guest stack, `tl.c:2290+` — the loop thread and a trigger thread are different host threads). Guest segments are `mmap`'d into the host process at a slid base; guest heap is host `malloc` memory. Therefore:

**Fd identity.** Guest `kqueue()` returns a host kernel fd; that number *is* the guest's `loop->backend_fd`. Every later `kevent(backend_fd, …)`, `fcntl(backend_fd, F_SETFD, FD_CLOEXEC)`, `close(backend_fd)` (`uv__close` → `close$NOCANCEL`), and every `EVFILT_READ/WRITE` ident (a guest `open`/`socket`/`pipe` fd) is the same number in the one shared fd table. libuv leans on this heavily and gets it for free:

- `loop->watchers[fd]` indexing and growth (`uv__pi_resize`/`maybe_resize`) — fd used as array index.
- `uv__async_start`'s placeholder `open("/", O_RDONLY)` fd used *simultaneously* as the `EVFILT_USER` ident (a magic token, never actually read) and as the `watchers[]` slot key (§3.2).
- `EVFILT_PROC` idents are pids; guest pid == host pid == `tl` process pid. Registration of self with `NOTE_EXIT` verified `r=0` under `tl` (§6).

This is the same reason `pipe`/`socket`/`close` need no table (08, 18 §4.1). **Do not add an fd-translation table**: a table would have to be kept consistent across `fork`/`exec` emulation, `dup`, and host-libc-internal fds (dyld, `dlopen`ed host libs hold their own fds in the same table), and would only introduce mismatch opportunities. The fd numbers a guest observes *should* be the host's — including that `tl`'s own fds may make the first guest fd not be 3 (in practice probes still saw 3/4; nothing may assume specific values).

**Pointer identity.** `changelist`, `eventlist`, and `timeout` pointers in guest registers point at guest stack/heap/statics — all host-valid addresses holding the bytes the host kernel/libc will read. Generic forwarding passes them unchanged, so:

- The in-place form `kevent(kq, ev, 2, ev, 1, &timeout)` (detection probe) and `uv__io_poll`'s `kevent(backend_fd, events, nevents, events, 1024, &spec)` work: host copies changelist in, kernel copies events out, same address. No copy emulation needed or wanted.
- `udata` round-trips verbatim. libuv sets `udata=0` everywhere and dispatches on `ident`/`filter` instead, but a guest that stores a (guest==host) context pointer in `udata` also works unmodified.

**Register identity.** `kevent` takes exactly 6 scalar/pointer args → `x0..x5`, `tl`'s generic ceiling (`a[i]=cpu.x[i]`, ll.1037–1057; the non-variadic branch also appends stack slots from `[sp]` if present — not needed here). `kqueue()` takes none and returns `int` in `rax→x0`. Neither name is in `variadic_fixed` (ll.97–107) — correct, they are not variadic in libc headers either. The variadic neighbours libuv *does* use around kqueue — `fcntl(F_SETFD)` (fixed=2) and `ioctl(FIONBIO)` (fixed=3, pipe fallback) — are tabled; keep those entries (03 §4.1).

**The condition, stated once:** all of the above holds *iff* guest and host share one process. In any future out-of-process mode every item becomes copy-in/copy-out plus an fd map (08 §2) — that mode does not exist, and pre-building for it would break the working design. Flagged, not built.

## 3. The `EVFILT_USER` probe, exactly as libuv runs it

Correction to 03 §3.1: the second `EV_SET` is **not** `EV_ADD|EV_CLEAR|NOTE_TRIGGER` in `flags`. `NOTE_TRIGGER` is an `fflags` bit. Verbatim libuv v1.53.0 `src/unix/async.c:uv__kqueue_runtime_detection` (compiled in iff the build SDK's `<sys/event.h>` has `EVFILT_USER`/`NOTE_TRIGGER` — `src/unix/internal.h`, the `UV__KQUEUE_EVFILT_USER` gate; true for any modern macOS SDK):

```c
kq = kqueue();
EV_SET(ev,     0x1e7e7711, EVFILT_USER, EV_ADD|EV_CLEAR, 0,           0, 0);
EV_SET(ev + 1, 0x1e7e7711, EVFILT_USER, 0,                NOTE_TRIGGER, 0, 0);
if (kevent(kq, ev, 2, ev, 1, &timeout) < 1 ||
    ev[0].filter != EVFILT_USER ||
    ev[0].ident != 0x1e7e7711 ||
    ev[0].flags & EV_ERROR)
  kqueue_evfilt_user_support = 0;
uv__close(kq);
```

(String literal `0x1e7e7711` is `UV__KQUEUE_EVFILT_USER_IDENT`; the number is a searchable marker per the `internal.h` comment.)

Behaviour, measured (§6):

- The probe uses a **temporary throwaway kqueue**, not `loop->backend_fd`, with `changelist == eventlist == ev` (same guest stack buffer) and a zero timeout. It returns **1** (`ev[0].flags == 33 == EV_ADD|EV_CLEAR`, no `EV_ERROR`), so support stays 1. Identical result natively and under `tl`.
- The `flags`-form mistake is detectable: setting `NOTE_TRIGGER` in `flags` instead of `fflags` returns `r=0` (no event delivered) on the host kernel — a probe-copy bug, not a `tl` bug. Anyone re-deriving this probe from 03's shorthand should use the verbatim form above.
- Success criterion reads `ev[0]` fields from the same buffer after the call — under `tl` the guest reads host-written bytes at the guest address. No translation layer in between, nothing to disagree.

### 3.1 Where the probe sits in loop-init

`uv_loop_init` (`src/unix/loop.c`) → `uv__platform_loop_init` (`src/unix/darwin.c`) → `uv__kqueue_init` (`kqueue()` + `uv__cloexec` → `fcntl(F_SETFD, FD_CLOEXEC)`, `src/unix/kqueue.c`); failure closes and returns `UV__ERR(errno)`. Then step 10 `uv_async_init(wq_async)` → `uv__async_start` runs the probe once under `uv_once(&kqueue_runtime_detection_guard, …)` (tl-special `pthread_once` runs the guest routine, 03 §5 — probe itself calls only `kqueue`/`kevent`/`close`). No `uv__init` exists on Darwin (03 §1).

### 3.2 Pre-register, then trigger (the pattern the probe validates)

After a successful probe, `uv__async_start` creates the placeholder fd and **pre-registers** it on the backend kqueue — mandatory, because triggering an unregistered `EVFILT_USER` ident fails:

```
err = uv__open_cloexec("/", O_RDONLY);                 // placeholder fd == ident
EV_SET(&ev, err, EVFILT_USER, EV_ADD|EV_CLEAR, 0, 0, 0);
err = kevent(loop->backend_fd, &ev, 1, NULL, 0, NULL); // register now
```

…so a cross-thread `uv_async_send` before the first poll can't hit `ENOENT`. Measured: unregistered trigger → `-1`, `errno=ENOENT` (2), native and under `tl` alike; registered trigger → `r=0`, next poll returns that ident/`EVFILT_USER`. (`uv_async_send` `abort()`s on trigger failure — generic host `abort` kills the shared process, same as native; 03 §7.)

### 3.3 Fallback if the probe ever failed

`kqueue_evfilt_user_support=0` swaps async wakeup to `uv__make_pipe(UV_NONBLOCK_PIPE)` (`pipe` + cloexec/nonblock via `ioctl(FIONBIO)` on Apple). Both are generic-forwarded under `tl` already (variadic `ioctl` fixed=3). So a hypothetical probe failure would be a performance/behaviour degradation, not a loop-init failure — worth knowing, not worth engineering around. It does not fail (§6).

## 4. Poll path and cross-thread wake (post-init, same mechanism)

First `uv__io_poll` (`src/unix/kqueue.c`, in `uv_run`) builds a changelist of `EVFILT_READ`/`EVFILT_WRITE` (and `EVFILT_EXCEPT`+`NOTE_OOB` for `POLLPRI` on Apple, `EVFILT_VNODE` one-shot for fs-events) into a 1024-entry guest stack array with flushes at capacity, then:

```c
nfds = kevent(loop->backend_fd, events, nevents, events, ARRAY_SIZE(events),
              timeout == -1 ? NULL : &spec);
```

i.e. again in-place reuse, `NULL` timeout = block forever. Under `tl` the loop thread sits inside `tl_host_call` in the kernel wait; guest threads are separate host threads, so another thread's guest `uv_async_send` (trigger `kevent`, §3.2) wakes it. Verified with a two-thread guest probe: trigger thread `usleep`s 200 ms then triggers; main thread's 5 s-timeout poll returned `n=1, ident=<placeholder>, filter=EVFILT_USER` — byte-identical to native (§6). Timers are *not* `EVFILT_TIMER` in libuv; they are computed `spec` timeouts, so no timer-filter translation question arises.

`EINTR` handling: `uv__io_poll` asserts/retries on `nfds==-1`. A signal with a host-installed handler interrupts the host `kevent` at the syscall boundary regardless of the interpreter — *provided* delivery doesn't first detonate on a guest handler address (03 §6.3). Default-disposition signals kill the shared process, which is the guest process — correct. This is a signal-delivery gap, not a kqueue gap; a `kevent` wrapper would not fix it and must not be used as the place to try.

Cloexec note: `uv__kqueue_init`'s `fcntl(F_SETFD)` is belt-and-braces on current Darwin — the probe measured `FD_CLOEXEC` already set on a fresh `kqueue()` fd, native and under `tl`. Harmless either way; the variadic `fcntl` entry keeps it correct.

## 5. What interacts with kqueue but is not kqueue translation

| Surface | Behaviour under `tl` | Owning doc |
|---|---|---|
| `pthread_atfork(…, &uv__signal_global_reinit)` registered during loop-init (guest fn ptr → host libpthread) | Registration succeeds; detonates as x86_64 execution of arm64 bytes **only if guest forks**. `uv__io_fork` would then re-run `uv__kqueue_init`, but the atfork handler fires first | 03 §6.2 |
| `sigaction` guest handlers (`uv_signal_start`) | Installed natively; delivery jumps into guest bytes. Breaks signal wakeup of a blocking `kevent`, not `kevent` itself | 03 §6.3, 13 |
| `uv__io_fork` (`loop->backend_fd=-1; uv__kqueue_init`) | Would work by identity in the forked child copy if reached; unreachable today due to the row above | 03 §6.2 |
| `close$NOCANCEL` on init-failure unwind | Generic, exact-name `dlsym` resolves (host exports it) | 03 §3 step 5 |
| `__error` after a failing `kevent` | Host TLS cell, same thread — guest reads what the host callee set. Fragile only if `tl`-internal libc calls intervene; with `TL_TRACE_IMPORTS=1` the dispatch `fprintf` runs *after* the host call and can clobber `errno` before guest code reads it. Release libuv's poll retry does not depend on post-`kevent` `errno` (assert-only), and the probe checks return value/`EV_ERROR`, not `errno` — but keep tracing off in production runs | 03 §5, §7 |
| `EVFILT_VNODE` fs-events, `EVFILT_PROC` child watcher | Register/poll by the same identity mechanism; `EVFILT_PROC` reg verified (§6). Darwin files via FSEvents (`uv__fsevents_*`) are a separate `cf_state` path, not kevent | 03 §3 step 7 |

## 6. Verification (what was actually run)

Host: x86_64 macOS 15.8.5, CLT SDK. Each probe compiled for x86_64 (native run) and arm64 (`-target arm64-apple-macosx13.0`, run via `./tl-run`); outputs compared line-by-line (pc aside). All probes exit 0 both ways except where noted.

1. **Layout probe** (`sizeof`/`offsetof` for `kevent`, `timespec`, `timeval`): 
   `sizeof=32 ident=0 filter=8 flags=10 fflags=12 data=16 udata=24` — both arches (§1).
2. **libuv-exact detection probe** (§3 verbatim, plus §3.2 pre-register/trigger/poll, unregistered-trigger, `EVFILT_PROC` self-register):
   ```
   libuv-detect r=1 ev0.filter=-10 ev0.ident=511604497 ev0.flags=33 support=1
   backend=3 placeholder=4
   prereg r=0
   trigger r=0
   poll r=1 ident=4 filter=-10 flags=33
   unreg-trigger r=-1 errno=2 (ENOENT)
   proc-reg r=0 pid=<self>
   ```
   Identical native vs guest-under-`tl` (pid differs, as it must). `511604497 == 0x1e7e7711`.
3. **Cloexec probe:** `kqueue=3 cloexec_before=1`, `fcntl(F_SETFD,FD_CLOEXEC)=0 cloexec_after=1` — both ways.
4. **Two-thread wake probe:** trigger thread wakes main thread's blocking poll (`n=1 ident=4 filter=-10`) within its 5 s timeout — both ways.
5. **Import trace** (`TL_TRACE_IMPORTS=1`, guest probe 2):
   ```
   tl-run: import _kqueue -> host 0x…
   tl-run: import _kevent -> host 0x…
   tl-run: call kqueue(0x…,0x…,0x…,0x…) -> ret …
   tl-run: call kevent(0x3,0x10a0005d0,0x2,0x10a0005d0) -> ret …
   ```
   i.e. plain-name host resolution, generic dispatch (no "variadic host call" line for `kevent` — correct), backend fd `0x3` passed through, in-place buffer `0x10a0005d0` in both changelist and eventlist slots.

Negative control: the §3 variant with `NOTE_TRIGGER` wrongly placed in `flags` (with `EV_ADD|EV_CLEAR`) returns `r=0` natively — confirms the probe distinguishes correct from incorrect `EV_SET` usage at the kernel level, so the `r=1` above is a real signal, not a permissive pass.

## 7. Recommendation

**Change nothing in `src/tl.c` for kqueue/kevent.** Specifically:

- No `host_call_dispatch` special case for `kqueue`/`kevent` (contrast `qsort`/`pthread_once`, where guest *code pointers* cross the boundary — here only data and fds cross, by identity).
- No fd-translation table, no `struct kevent` copy/repack, no filter/flag remapping, no `$NOCANCEL` remap for the plain names libuv imports.
- Preserve the surrounding entries that loop-init actually depends on: `variadic_fixed` for `fcntl` (2) and `ioctl` (3) (03 §4.1), and exact-name resolution for `close$NOCANCEL`.
- Regression check (cheap, runs in seconds): the §6 probes 2+4 as arm64 guests under `tl-run`, plus `TL_TRACE_IMPORTS=1` expecting the §6.5 lines and *no* variadic line for `kevent`. A future `tl` change that breaks in-place `changelist==eventlist` or fd identity will fail probe 2 immediately.

The remaining libuv-init breaks (03 §6.2 `pthread_atfork`, §6.3 `sigaction`) are handler-registration problems. Fix them in the signal/atfork machinery (03's sketches), never by wrapping `kevent`.

## Summary table

| Surface | `tl` mechanism today | Status |
|---|---|---|
| `kqueue()` → `loop->backend_fd` | Generic; fd identity (one kernel table) | ✔ probe-verified |
| `kevent` register/delete (READ/WRITE/EXCEPT/VNODE/PROC) | Generic; 32 B struct + constants identical | ✔ (`EVFILT_PROC` reg verified) |
| `EVFILT_USER` detection probe (in-place, throwaway kq) | Generic; returns 1, support=1 | ✔ verbatim-probe verified |
| Placeholder-fd pre-register + `NOTE_TRIGGER` (`uv_async_send`) | Generic; unreg → `ENOENT` as native | ✔ verified |
| `uv__io_poll` blocking/in-place `kevent(events[1024])` | Generic; blocks only the loop host thread | ✔ threaded-wake verified |
| `fcntl(F_SETFD)` cloexec on backend fd | Variadic table fixed=2 | ✔ verified |
| `close`/`close$NOCANCEL` of backend fd | Generic exact-name | ✔ (03) |
| `pthread_atfork` / `sigaction` guest handlers | Generic — guest ptr to host | ✘ delivery-only (03 §6), not a kqueue issue |
