# 09 — Neo98 host concurrency on macOS under tl (threads, fibers, signals, GCD, helpers)

Scope: Neo98 at `/tmp/neo98` (read-only) built the macOS way — `tools/native_app.py:build_host`
(`neo98_host.cpp`, `src/fiber_aarch64.S`, see §2), run as an **arm64 guest under tl today**
(tl on Intel x86_64 host). tl anchors are in
`/Users/lucy/Documents/Default Project/TranslationLayer/src/{hostcall.c,interp.c,memory.c,loader.c,tl.h}`.
All "zero hits" claims are grep-verified over `src/` + the mac-linked `tools/host_*` files
(`native_app.py:273-312,754-799` lists them: menu/setup/seamless/scroll-watch/dock/pasteboard/
game-menu/state-window/devices-mac/mic `.mm`, `host_metal.mm`, `host_arm64_cpu.cpp`,
`host_fex_cpu.cpp`, `host_dos_vm.cpp`, `neo98_host.cpp`, plus header-only `host_net/ethernet/
comm/update/game_machine/single/state.h` included by `neo98_host.cpp:22-58`).
Scratch greps: `/tmp/neo98-a09/{pthread_all,sync,signals,tls,forkexec,mac_conc}.txt`.

**Headline:** Neo98's own concurrency model is *fibers on one OS thread*, not pthreads.
That model survives tl (guest asm is interpreted). The things that break are the places where
Neo98 (or its guest libraries) hand a **guest function pointer to host code** — host `sigaction`,
host libdispatch blocks, host libc++ `std::thread` trampolines, host `pthread_key_*` destructors —
because tl forwards those to the host verbatim and the host then jumps to a guest VA as x86_64.
tl intercepts by name only: `pthread_create/join/detach/self/equal/exit`, `pthread_once`,
`__call_once`, `_tlv_bootstrap`, `__cxa_thread_atexit` (`hostcall.c:513-662`); everything else
falls through to the generic host call (`hostcall.c:731`).

## 1. Verdict table

| Mechanism in Neo98 (mac build) | Under tl today | Stage |
|---|---|---|
| Host fibers (`fiber_aarch64.S` + `fiber.cpp`) for Win32 threads | **Works** (interpreted guest asm); FPCSR loses state | startup ✓ |
| Win32 guest fibers (`CreateFiber`…) | **Works** — pure guest-register swap, no host asm | any ✓ |
| `pthread_create` direct, `pthread_attr_*` | Neo98: **none** (attr ignored by tl, harmless here) | — |
| `std::thread` (DOS VM, DNS lookups) | **Crashes at thread start** (host libc++ trampoline → guest lambda) | later |
| `std::mutex/condition_variable/atomic`, header templates | **Works** (forwarded / guest-executed) | ✓ |
| POSIX `sem_*`, direct `pthread_cond/mutex/key/once` in Neo98 code | **None used** (grep: zero) | — |
| `pthread_key_*` + dtors | Neo98 code: none. Guest libs (SDL etc.): **deferred crash at thread exit** | later |
| `thread_local` / `__thread` | Neo98: 4 sites, `__thread`: **none**. Works for POD/C++ via TLV+dtor drain | ✓ (caveats §6) |
| FEX backend `SIGSEGV/SIGBUS` handler | **Clobbers tl fault handler; fault translation dead** | **blocks 1st Win32 process (default backend)** |
| `signal(SIGUSR1/2,HUP)` host flags | Registration harmless; **delivery jumps to guest VA → host crash** | later (on delivery) |
| `ExitTrace` sigactions (debug env only) | Clobbers tl handlers at exit; delivery crash | exit only |
| GCD `dispatch_async(main)`, queues, sources | **Guest blocks invoked host-side → crash**; setup assistant `[NSApp run]` worse | **blocks fresh-setup path**; else later |
| Spawn *host* tools (python, hdiutil, printer) | **Works** via forwarding (strings readable pre-exec) | ✓ |
| Spawn *guest* binaries (self-`execv` restart, dock helper, game machine) | **Fails** — arm64 exec on Intel host | later (restart/game/setup-end) |
| `fork()` (game machine only), `vfork` | none/`vfork` zero; fork forwarded, child exec fails | later |
| Hypervisor arm64 machine (`hv_vm_create`) | **Unsupported on Intel host** | ARM64-apps only |

## 2. Fibers — which asm, and why it runs under tl

Build selection (the question asked): `tools/native_app.py:76-81`

```python
def native_x64(): return sys.platform == 'linux' and platform.machine() == 'x86_64'
def fiber_source(): return ROOT / ('src/fiber_x86_64.S' if native_x64() else 'src/fiber_aarch64.S')
```

So **macOS always links `fiber_aarch64.S`**; `fiber_x86_64.S` is Linux-x64 only
(also `CMakeLists.txt:28,36` test targets; `CMakeLists.txt:3-5` refuses non-Linux builds).
`build_host` puts it first in the runtime objects (`native_app.py:754-757,387-390`).

`src/fiber_aarch64.S:9-50` — `neo98_switch_context`: saves x19–x30, `sp`, d8–d15, `fpcr/fpsr`
into a 24-word context, loads the target's, `ret`; `neo98_fiber_entry`: `mov x0,x19; bl neo98_fiber_run; brk #0`.
`src/fiber.cpp:21-44` `Fiber::Start`: `malloc` stack (default 4 MiB, ASAN 16 MiB —
`fiber.h:24-28`), seeds `words[0]=this` (x19), `words[11]=&neo98_fiber_entry` (LR),
`words[12]=stacktop` (SP), `words[22/23]=fpcr/fpsr` via inline asm (`fiber.cpp:40-42`
`mrs fpcr/fpsr` on arm64; `stmxcsr/fnstcw` on x86_64, `:35-39`).
`Resume/Yield` (`fiber.cpp:46-72`) call `neo98_switch_context(&caller,&callee)`;
ASAN builds wrap with `__sanitizer_start/finish_switch_fiber` (`:52-71`) — release host
(`FAST_FLAGS=-O2`, `native_app.py:455,678`) has no ASAN, tests do (see §9-G11).

**Under tl this is guest arm64 code, so it is interpreted instruction by instruction.** Every
instruction it uses is implemented: STP/LDP pairs (`interp.c:710` SIMD pair, `:729` GP pair),
`mov sp` via register ops, `ret` (`interp.c:167-174`, PAC-stripped), `bl` (`:134`),
`mrs/msr` (`:110-118`), `brk` → interp returns 126 (`:121`, the unreachable
`__builtin_trap()` at `fiber.cpp:81`). Two losses, neither fatal:

- **FPSCR is not preserved.** tl `MRS` returns 0 for everything except `TPIDR_EL0`
  (`interp.c:111-116`) and `MSR` is ignored (`:117-118`). So a fiber starts with
  `fpcr=fpsr=0` (words were seeded 0, and every switch re-zeroes them) — rounding-mode /
  FPSR state set by guest code via `msr` silently vanishes at each switch. Neo98's *Win32*
  guest FPU state lives in the emulated CPU context, not here; the host rounding mode only
  matters for host-side float in gates. Cosmetic for startup.
- **`mrs cntfrq_el0`** (`host_fex_cpu.cpp:91`) similarly reads 0 → FEX cycle counter 0.
  FEX-only, moot with Unicorn (§7).

This host `Fiber` is Neo98's scheduler, **not** Win32 fibers: each Win32 guest thread is a
host fiber started at `x86_threads.cpp:685-694` (created threads) and `x86_app.cpp:4015-4027`
(main thread), on a `malloc`'d 4 MiB host stack (`fiber.h:27`); a thread that waits in a gate
calls `t.fiber->Yield()` (`x86_app.cpp:4641-4643`), the scheduler `Resume()`s it
(`x86_app.cpp:4917`). Stacks have no guard page (noted `x86_app.cpp:5605`) — overflow corrupts
the guest heap the same way natively; not a tl regression. `Fiber::SavedFrame`
(`fiber.h:59-63`, words[10/11] = fp/LR) is read from guest memory by the state-chain
diagnostics — still valid, the context struct is guest data.

**Win32 guest fibers are a separate, purely emulated mechanism** and need no host asm at all:
`src/win98_fibers.h:88-110` `Switch()` swaps EBX/EDI/ESI/EBP/ESP/EIP and TIB fields in guest
memory; `Create` seeds a guest stack frame (`x86_kernel_fibers_debug.inc:49-72,85-94`).
Under tl these are ordinary guest-register writes in the interpreter — works identically.

**Conclusion:** the mac build's asm is the guest-arch variant, so tl *can* run it (contrast:
the Linux `fiber_x86_64.S:8-40` SysV switch could not). Host fibers are not a startup blocker.

## 3. `pthread_create` and attributes

Neo98's own mac code contains **no direct `pthread_create`** and **no `pthread_attr_*` anywhere**
(grep over `src/`+`tools/`: only hit is the Linux-x64 interceptor in
`tools/host_native_cpu.cpp:114-124`, not in the mac link — `native_app.py:302-304`).
tl's intercept (`hostcall.c:623-634`) ignores `attr` (warns under trace, `:625`), creates the
host thread with `pthread_create(&ht,NULL,guest_thread_entry,ctx)` (`:630`), writes the *host*
`pthread_t` into guest memory (`:632`), and gives each guest thread an 8 MiB mmap'd guest stack
with a guard page (`guest_thread_entry`, `hostcall.c:737-743`); `pthread_join/detach/self/equal/
exit` are host passthroughs (`:635-662`).

Consequences for Neo98:

- Nothing in Neo98 asks for a stack size, detach state, or scheduling class via attr, so the
  ignored attr is **not a Neo98 blocker**. The 8 MiB guest stack is larger than Neo98's 4 MiB
  fiber stacks; Win32 thread stacks are emulated guest memory anyway.
- Indirect callers do use attr/`std::thread`: guest-loaded libraries (SDL2, Unicorn, FEXCore,
  DOSBox core are non-system dylibs → loaded as guests, `loader.c:451-452,509`) calling
  `pthread_create` by name go through the intercept and work 1:1, except any requested stack
  size is silently dropped — a guest thread needing >8 MiB (or a specific guard behavior)
  would fault the interpreter (`memory.c:159,173` → `exit(139)`), not deliver SEH.
- **`std::thread` is the exception.** `std::thread` lives in libc++, which tl treats as a
  *system* library and forwards to the host (`loader.c:452`). Neo98 uses it at
  `tools/host_dos_vm.cpp:729` (DOS VM loop thread, member `:1621`),
  `tools/host_net.h:461` (DNS lookup, detached `:471`), `tools/host_ethernet.h:110`
  (detached `:129`). The guest calls the *host* `std::thread` ctor inside a `tl_host_call`;
  host libc++ does its own host `pthread_create` with its `__thread_proxy`, then invokes the
  application's functor — a **guest function pointer — on the host thread**. That jumps to a
  guest VA executing arm64 bytes as x86_64 → SIGSEGV/SIGILL → tl `fault_handler`
  (`memory.c:15-21`, not armed there) → `_exit(128+sig)`. So: DOS sessions and DNS lookups
  crash at thread start under tl. The Win98/Explorer startup path never reaches these.
  (Header-template code such as a `condition_variable` predicate stays guest-executed and is
  fine; only host-side trampolines that *call back* into guest code break this way.)
- `pthread_once` / `std::call_once`: Neo98 code uses neither directly, but guest libc++
  `__call_once` and C `pthread_once` are intercepted (`hostcall.c:524-559`, shadow state +
  `run_guest_fn2` on an 8 MiB handler stack `:390-399`) — works.

## 4. Mutexes, condition variables, semaphores, atomics

No direct `pthread_mutex_*` / `pthread_cond_*` / `sem_*` in Neo98's mac code (grep zero;
the only `pthread_mutex_lock` hits are the Linux `host_state_alloc_linux.cpp`).
What it uses is C++ `<mutex>/<condition_variable>/<atomic>`:

- `host_arm64_cpu.cpp`: `std::mutex lock` (`:77`), `processors_changed` condvar (`:91`),
  `wait_for(2s)` at shutdown (`:270`), `notify_all` (`:245`).
- `host_dos_vm.cpp`: many `std::mutex` (`lock/state_lock/midi_lock/voodoo_lock`,
  `:1490-1675`), `voodoo_room` condvar (`:1613`) waited on the DOS thread with 20 ms timeouts
  (`:1603,1609`) — correctly a separate OS thread.
- `host_net.h/host_ethernet.h/host_comm.h/host_metal.mm`: `std::mutex`+`lock_guard` throughout
  (`host_comm.h:79-217`, `host_metal.mm:1614,1638,2682`).
- `std::atomic`: `render_profile.h:21-22`, `sound.h:249-250`, `host_arm64_cpu.cpp:93,530,533`,
  `host_dos_vm.cpp:62-67,1501-1624`.

Under tl: libc++/libSystem are host-forwarded, and Darwin `pthread_mutex_t`/`pthread_cond_t`
layouts are identical guest/host, with guest memory directly addressable by the host call.
A lock/unlock is just host code touching guest bytes — works. A condvar wait blocks the
guest thread's host thread inside `tl_host_call` — works **provided the waiter is a real
guest pthread** (DOS thread, §3 caveat aside). It would deadlock the whole machine if called
from a Neo98 *fiber* (all fibers share the one host thread the scheduler runs on); Neo98's
design avoids that by yielding at guest waits before any host blocking
(`x86_app.cpp:4637-4643`), and the two condvar waits above are on non-fiber threads.
POSIX semaphores: unused by Neo98 (Win32 semaphores are emulated, `src/x86_semaphore.cpp`).
Guest atomics are emulated by the interpreter with a global lock + host seq-cst ops
(`interp.c:791-944`, exclusives at `:815-863`, CAS/AMO `:883-944`) — safe for the DOS/Sound
threads that share atomics with the fiber thread.

## 5. `pthread_key_*`

Neo98's own code: **zero** uses of `pthread_key_create/getspecific/setspecific/delete`
(grep-verified). tl today: **no intercept** — calls fall through to the generic host call
(`hostcall.c:731`), registering a guest VA as a host libpthread destructor in the *host* key
pool shared with libSystem/Foundation. At host-thread exit libpthread calls that VA as x86_64
→ deferred crash, and guest-visible key numbers collide with host libraries' keys.
Spec exists, not implemented: `TranslationLayer/agents-next/07-pthread-keys-impl.md:12-24`
(also its `pthread_exit` rewrite note: tl's current `pthread_exit` is a bare host call,
`hostcall.c:662`, bypassing tl's TLV drain at `:749`).

Impact on Neo98 is indirect but real: its guest libraries use keys internally — SDL2's TLS
thread-id storage, libc++ internals, `getaddrinfo` helpers, DOSBox/Unicorn/FEX internals.
Any such destructor fires at the exit of a tl guest thread (SDL audio thread, DNS threads…)
→ host crash far from the cause. It does not block process start (no key is *created* by
Neo98 code at startup; creation is harmless — only thread-exit delivery kills).
Classify: **later**, blocks clean thread teardown of guest-library threads; fix is agent-07.

## 6. TLS: `thread_local`, `__thread`, TPIDR

Neo98 mac-relevant `thread_local` sites (guest code):
`tools/host_arm64_cpu.cpp:249` (`thread_local Processor processor`),
`tools/host_fex_cpu.cpp:87,101` (FEX only), `src/opengl_context.cpp:1243`
(thread_local vectors), `src/render_profile.h:57` (thread_local PRNG).
`__thread` keyword: **zero** in Neo98 non-test code. tl's bootstrap is a POD-era
implementation that now also runs initializers and drains dtors:
`tl_tlv_bootstrap_impl` (`hostcall.c:425-449`, per-host-thread blocks, init funcs via
`run_guest_fn2:447`), `__tlv_atexit/__cxa_thread_atexit` recorded (`:517-522`), drained at
guest-thread exit (`:749`) — so C++ `thread_local` objects in guest pthreads work today.

Caveats:

- All Neo98 *fibers* share one host thread, hence one tl TLV blockset / one fake TCB
  (`interp.c:114`, `TPIDR_EL0` → calloc'd 4 KiB). That is identical to native macOS (fibers
  share OS-thread TLS), and Neo98 already compensates where it matters: FEX saves/restores
  its `thread_local FexCpu *running` around runs (`host_fex_cpu.cpp:1841-1936`), the ARM64
  `Processor` asserts single ownership (`host_arm64_cpu.cpp:314-319`).
- A `thread_local` touched from a host-created thread (§3 `std::thread` bypass) gets a host
  TLV block whose guest dtors tl never drains — moot, that thread crashes earlier.
- `errno`: host-forwarded `__error` gives host-thread errno; per-guest-thread for real
  pthreads, shared across fibers — again as native.

## 7. Signals

Neo98 installs host signals in four places; tl records **none** of them
(no `signal/sigaction/sigprocmask/pthread_sigmask/sigaltstack` intercept; spec:
`agents-next/08-signals-mvp.md:36-44`). tl's own handler is installed on every
`run_interp` entry (`interp.c:71-72`, `memory.c:15-21`: armed → `siglongjmp`, else
`_exit(128+sig)`). Any guest `sigaction` is forwarded verbatim with a guest VA.

**(a) FEX backend — blocks the first Win32 process with the default backend.**
`tools/host_fex_cpu.cpp:195-200` (`GlobalInit`, called at `:494` on first `FexCpu`):
`sigaction(SIGSEGV/SIGBUS, SignalHandler)` chaining the previous disposition
(`Chain:203-223`). Backend choice: `src/x86_cpu.cpp:179-188` defaults to FEX whenever the
factory is linked (mac host always links it, `native_app.py:296-312`); `NEO98_CPU=unicorn`
opts out (`:182-183`; `native_app.py:330-341`). The design is inseparable from running FEX
JIT output natively: `OnFault` (`:2770-2925`) reads the faulting `ucontext_t`
(`uc_mcontext->__ss.__pc`, ESR `:2772-2773`), emulates the guest instruction, and rewrites
`__pc` to `GuestSignal_SIGSEGV` (`:2830,2923`); `SignalHandler:2928-2955` dispatches by
fault address across live CPUs. Under tl none of this can occur: FEX's JIT buffer is guest
memory executed by the *interpreter* (tl strips `PROT_EXEC` on `mmap` `hostcall.c:578`,
`mprotect` is a no-op `:598-601`, `pthread_jit_write_protect_np` faked `:607-608` vs
`host_fex_cpu.cpp:531,539`), and guest-memory faults are caught by tl's `rd_mem/wr_mem`
(`memory.c:153-177`) — they never become host SIGSEGVs for FEX to translate, so Win32 SEH
from FEX-served faults is dead. Worse, the forwarded `sigaction` **replaces tl's fault
handler host-side** until the next `run_interp` entry reinstalls it (`interp.c:71-72`);
in the window between, a real host fault jumps into guest bytes. Net: with the default
backend, starting the first x86 process is the failure point. **Workaround available:**
`NEO98_CPU=unicorn` (Unicorn needs no host signals; its faults arrive via callback).
Linux-only signal machinery excluded from the mac build: `host_direct_cpu.inc:81-435`,
`host_native_cpu.cpp:1057-1060,1431-1441` (native backend + `sigaltstack`).

**(b) Host diagnostics — delivery crashes, registration harmless.**
`neo98_host.cpp:197-207` handlers set `volatile sig_atomic_t` flags; installed at
`:3058-3060` (`SIGUSR1` dump, `SIGUSR2` crash report, `SIGHUP` quit; `SIGINT/SIGTERM` are
left to SDL per `:203-204`). Forwarded `signal()` installs guest VAs as host handlers:
nothing happens until the signal arrives, then the host jumps to guest code → crash instead
of the flag being seen by the main loop (`neo98_host.cpp:3058-3060` region). Test harnesses
that `kill -USR1` diagnostics or close a tty (HUP) hit this; normal startup does not.
`HostState::ExitTrace` (`host_state.h:126-142`, env-gated `:128`, called at
`neo98_host.cpp:6955` on the exit path) installs guest-lambda handlers for
SIGBUS/SEGV/ABRT/ILL/TRAP — same delivery crash, and it clobbers tl's fault handler during
teardown. `SO_NOSIGPIPE` sockopts (`host_net.h:112-114`, `host_ethernet.h:83-85`,
`host_comm.h:258-259`) need no handler and work.

**(c) Guest SEH/exceptions** for the Unicorn backend do not use host signals at all
(CPU-backend fault callbacks, `src/x86_fault_exceptions.inc`) — unaffected by tl's
missing signal registry except through (a).

## 8. GCD / dispatch, AppKit runloops

Grep: no `dispatch_*` in tl at all — forwarded verbatim to host libdispatch, whose worker
threads would invoke **guest blocks** (block literal `invoke` pointers in guest memory) as
x86_64. Neo98's mac GCD uses:

- `tools/host_setup.mm:344,681-688,917`: `dispatch_async(main_queue)` for assistant UI
  updates (file-handle readability handler block `:678-684`, `NSTask` termination handler
  `:685-689`). The assistant then runs `[NSApp run]` (`:922`) — a host AppKit runloop inside
  a `tl_host_call` that never returns to the interpreter while waiting, and whose delegate /
  block callbacks are guest code invoked host-side.
- `tools/host_devices/macos.mm:111-158`: serial `dispatch_queue_create("neo98.camera")`
  (`:154`) as the `AVCaptureVideoDataOutput` delegate queue; `dispatch_sync(queue,^{})`
  drain (`:116`); `dispatch_async(global)` for eject (`:225`); `dispatch_async(main)` for
  location permission (`:305`).
- `tools/host_dock_helper.mm:127-136,151-152`: `dispatch_source` READ on the channel fd →
  main queue, `dispatch_after` — but this is a *separate helper binary*
  (`native_app.py:912-925`), spawned per guest program (§9); as a guest binary under tl it
  would hit the same block-invocation crash even if spawned.

The main host loop avoids `[NSApplication run]` and drains events manually
(`host_menu.mm:440-449` `nextEventMatchingMask` + `SDL_PumpEvents`), so ordinary Explorer
startup does not need GCD. But the **fresh-install setup assistant path does**: it runs before
the machine starts (`neo98_host.cpp:1798` → `HostSetup::RunAssistant`, re-exec at `:1815`).
With a prebuilt drive C: the assistant is skipped and GCD is later-feature only
(camera, eject, location, dock helper). Spec for the tl side exists:
`agents-next/37-gcd-mainqueue.md` (not implemented).

## 9. fork / vfork / exec / helper processes

No `vfork` anywhere in Neo98. `fork()` only in `tools/host_game_machine.h:788,794`
(double-fork daemonize, then `execve:804`; `Become` execs directly `:829`) — included by the
mac host (`neo98_host.cpp:32`) but only for game-machine launches. tl has **no**
fork/vfork/posix_spawn/exec intercept (only variadic arg-count table entries for
`execl/execle/execlp`, `hostcall.c:11`, then generic forwarding; raw `svc` syscalls handled:
exit/read/write only, `interp.c:49-53`). A forwarded host `fork()` duplicates the tl process
with interpreter state copied and all other guest threads gone; children then `execve` a
guest (arm64) path on the Intel host → `ENOEXEC`, `_exit(127)` path. Game-machine spawn is
therefore broken later (it is not reached in a plain Explorer start).

Spawn sites split cleanly by *target*:

**Host tools — work.** The child is a real host binary; guest `argv`/strings sit in shared
memory readable by the pre-exec child. `tools/host_update.h:253-287` `posix_spawn` of
`Python()` (`:63`, system python3) with `POSIX_SPAWN_CLOEXEC_DEFAULT` on Apple (`:274-279`);
`tools/host_menu.mm:1007-1022` `NSTask` → `/usr/bin/hdiutil` (`:1008`);
`tools/host_setup.mm:658-698` `NSTask` → setup python (launch works; its termination/
readability *blocks* don't, §8); `tools/printer_port_host.h:100-108` `posix_spawnp` printing
pipeline (included via `neo98_host.cpp:58`). `waitpid` loops (`host_update.h:288-295`,
`host_game_machine.h:566-569`, `host_dock.mm:220,262`) forward generically.

**Guest binaries — fail on this host.** Self-restart `execv(restart_program, …)` at
`neo98_host.cpp:1815` (after setup), `:2499` (failed state load), `:6942` (reboot/restart;
lock kept across exec via `host_single.h:16,133` + `KeepAcrossExec` at `:6938`);
update-restart `execv` `host_update.h:357`; dock helper `posix_spawn` of the per-program
`.app` bundle executable `host_dock.mm:283-305` (graceful: spawn failure just leaves
`helper.pid=0`, `:294-302`); game-machine `execve` above. All exec an arm64 binary as a
native process on x86_64 → exec fails, features degrade (no reboot-in-place, no dock icons,
no game machines, no self-update) but the initial start is unaffected except the
post-setup re-exec at `:1815` (setup path, §8).

## 10. Hypervisor (ARM64 guest apps) — concurrency footnote

`tools/host_arm64_cpu.cpp` is mac-only (`native_app.py:215-226`, `-framework Hypervisor`):
`thread_local Processor` (`:249`), `hv_vcpu_run` blocking the calling thread (`:793`),
cross-thread `hv_vcpus_exit` + condvar wait at shutdown (`:265-270`). Under tl the guest
calls the *host* Hypervisor framework on an Intel Mac: `hv_vm_create` (`:120`) cannot create
an arm64 VM → failure path `:125-126,288`. Only reached for ARM64 SDK guest apps, never for
Win32 startup. Later/unsupported.

## 11. Gap list

### Blocks startup

- **G1. Default FEX backend (blocks first Win32 process).**
  `host_fex_cpu.cpp:195-200` sigaction clobbers tl's fault handler (`interp.c:71-72`);
  fault translation (`OnFault:2770-2925`, `__pc` rewrite `:2830,2923`) can never fire under
  the interpreter (`memory.c:153-177`, `hostcall.c:578,598-608`). Workaround today:
  `NEO98_CPU=unicorn` (`x86_cpu.cpp:182-183`), which needs no host signals. Host window
  itself launches fine; Explorer start is where it bites.
- **G2. Fresh-setup assistant (blocks startup only when the wizard runs).**
  `[NSApp run]` host-side (`host_setup.mm:922`) + guest blocks via `dispatch_async`
  (`:344,681-688,917`) + `NSTask` handler blocks (`:678-689`): host code invokes guest
  blocks/delegates → crash. Skipped entirely with a prebuilt drive C:
  (`neo98_host.cpp:1798-1815` shows the assistant-then-re-exec flow). tl-side specs:
  `agents-next/37-gcd-mainqueue.md`, `08-signals-mvp.md` (neither implemented).

### Blocks later

- **G3. `std::thread` host-trampoline bypass** — DOS VM thread (`host_dos_vm.cpp:729`),
  DNS threads (`host_net.h:461`, `host_ethernet.h:110`) crash at start: host libc++
  thread proxy calls the guest functor (`loader.c:451-452` system-lib forwarding).
- **G4. `pthread_key_*` not virtualized** — Neo98 code uses none; guest libraries' key
  destructors (SDL etc.) run as x86_64 at guest-thread exit → deferred crash; key numbers
  shared with host pool. Fix spec: `agents-next/07-pthread-keys-impl.md:12-24`;
  tl `pthread_exit` bare host call (`hostcall.c:662`) also skips the TLV drain (`:749`).
- **G5. Signal delivery crashes** — `SIGUSR1/USR2/HUP` flags (`neo98_host.cpp:3058-3060`)
  and any guest-library `sigaction` (SDL et al.) install guest VAs host-side; delivery →
  jump to guest bytes → `_exit(128+sig)` (`memory.c:19`). `ExitTrace` (`host_state.h:137-141`,
  called `neo98_host.cpp:6955`) additionally clobbers tl's SIGSEGV/SIGBUS handler at exit.
  Fix spec: `agents-next/08-signals-mvp.md`.
- **G6. GCD blocks** — camera queue/devices (`host_devices/macos.mm:111-158,225,305`),
  dock-helper source/after (`host_dock_helper.mm:127-152`): host libdispatch invokes guest
  blocks host-side → crash. Ordinary main loop (manual `nextEventMatchingMask` drain,
  `host_menu.mm:440-449`) does not need it.
- **G7. Guest-binary spawn** — self-restart `execv` (`neo98_host.cpp:1815,2499,6942`,
  `host_update.h:357`), dock helper `posix_spawn` (`host_dock.mm:283-305`, degrades
  gracefully), game-machine fork+`execve` (`host_game_machine.h:788-829`): arm64 exec on
  Intel host fails. Host-tool spawns (python/hdiutil/printer) work (§9).
- **G8. Hypervisor arm64 apps unsupported** — `hv_vm_create` (`host_arm64_cpu.cpp:120`)
  on Intel host; only ARM64 SDK guests affected.
- **G9. Fiber FPSCR loss** — `mrs/msr fpcr/fpsr` zeroed by tl (`interp.c:110-118`) at every
  `neo98_switch_context` (`fiber_aarch64.S:23-25,38-40`, seeded `fiber.cpp:41-42`):
  host rounding-mode/FPSR state resets per switch. No startup effect; audit if any gate
  depends on host FP environment.
- **G10. Attr/stacksize silently dropped** — tl ignores `pthread_attr` (`hostcall.c:625,630`)
  and caps guest pthread stacks at 8 MiB (`:737-743`). Neo98 itself requests neither;
  guest libraries with large-stack threads could fault the interpreter (`memory.c:159,173`).
- **G11. Sanitized builds** — ASAN fiber switching (`fiber.cpp:52-71`,
  `__sanitizer_*_switch_fiber`) and ASAN runtime thread creation are guest-code paths with
  their own handlers; untested under tl, release (`-O2`, no ASAN) path preferred.
  Related verified-positive: `pthread_jit_write_protect_np` faked success
  (`hostcall.c:607-608`) matches FEX's needs at `host_fex_cpu.cpp:531,539` — but see G1.

### Verified not blockers (closed)

- Host fibers use the **aarch64** asm on mac (`native_app.py:80-81`); all its instructions
  are implemented by the interpreter (§2). Win32 guest fibers need no asm (§2).
- Neo98 uses **no** direct `pthread_create`, `pthread_attr_*`, `pthread_key_*`,
  `pthread_once`, POSIX semaphores, or `__thread` in its own mac code (grep zero, §3-6);
  `pthread_once/__call_once/_tlv_bootstrap/__cxa_thread_atexit` are intercepted by tl
  (`hostcall.c:513-559`) and `thread_local` dtors drain at guest-thread exit (`:749`).
- `std::mutex/condition_variable/atomic` in Neo98's mac files are host-forwardable or
  guest-template code (§4); `pthread_main_np` passthrough (`host_pasteboard.mm:14`) is
  correct under the 1:1 model (guest main thread == host main thread).
