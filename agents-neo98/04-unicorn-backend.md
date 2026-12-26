# 04 — Can Neo98 be forced onto the Unicorn backend for ALL 32-bit code on macOS?

**Short answer: yes, with one leak.** `NEO98_CPU=unicorn` is a supported, documented
runtime switch (`src/x86_cpu.cpp:181-183`, `docs/BUILDING.md:55-57`) that forces
every *process-creation* path on macOS onto Unicorn. The one place that ignores it
is saved-state loading (`src/x86_state_machine.cpp:963` hardcodes FEX for Win32
processes). A build variant `NEO98_WITH_FEX=0` drops FEX from the link entirely
(`tools/native_app.py:305`) and makes Unicorn the default — but that variant
*requires* the one-line state-load patch below, otherwise state restore fails
hard (`CpuError::Arch`).

**Recommendation: Unicorn-under-tl first.** It is the only backend Neo98 can be
switched to without recompiling, the 16-bit paths already require Unicorn on
macOS regardless (so FEX-under-tl does not avoid the Unicorn problem — it adds to
it), and Unicorn's softmmu design has no host-signal-handler conflict with tl,
unlike FEXCore's. The first thing that will actually break under tl is not W^X —
tl's stripped `mmap`/`mprotect` and stubbed `pthread_jit_write_protect_np`
accidentally make W^X a no-op in Unicorn's favour. The likely first breaks are
(1) guest `sigsetjmp/siglongjmp` in Unicorn's TCG loop-exit path, for which tl has
no emulation, and (2) `MRS/MSR NZCV` in emitted TCG/FEX code, which tl's
interpreter zeroes/ignores (`src/interp.c:110-118`). Both are small, localised
tl fixes. Expect correct-but-very-slow: minutes for a small program, tens of
minutes to hours for a desktop logon. FEX-under-tl is a deeper tl surgery
(signal-emulation protocol, `mach_vm_remap` aliasing). A native x86_64 Darwin
port of `host_native_cpu` is the only path to usable speed and the largest
Neo98-side port.

Host assumptions from the brief: Intel x86_64 macOS host; Amdora tl interprets
arm64 Mach-O guests instruction-by-instruction, no JIT (`TranslationLayer/src/`);
guest `mmap`/`mprotect` intercepted in `hostcall.c`; 1:1 host pthreads.
Neo98 sources are read-only at `/tmp/neo98`; tl sources at
`/Users/lucy/Documents/Default Project/TranslationLayer/src/`. Line numbers below
are from those trees as read.

---

## 1. The supported switch: `NEO98_CPU` + factory defaults

### 1.1 Selection logic (`src/x86_cpu.cpp:179-189`)

```cpp
CpuBackend ProcessCpuBackend()
{
    const char *wanted = getenv("NEO98_CPU");
    if (wanted && !strcmp(wanted, "unicorn")) return CpuBackend::Unicorn;
    if (wanted && !strcmp(wanted, "fex"))     return CpuBackend::Fex;
    if (wanted && !strcmp(wanted, "native"))  return CpuBackend::Native;
    return native_factory ? CpuBackend::Native : fex_factory ? CpuBackend::Fex : CpuBackend::Unicorn;
}
```

- `NEO98_CPU=unicorn` → `CpuBackend::Unicorn`, unconditionally.
- Unset/anything else → first linked factory wins: Native > Fex > Unicorn.
  On the macOS build FEX is always linked (see §1.3), so the default is FEX,
  matching `docs/BUILDING.md:55` ("Windows programs run on FEX by default.
  `NEO98_CPU=unicorn` switches to the Unicorn backend, which is slower but
  handy for comparing behavior.") and `src/x86_cpu.h:337-342`.
- `NEO98_CPU=fex`/`native` with no such factory linked does **not** fall back:
  `CreateCpu` returns `CpuError::Arch` (`src/x86_cpu.cpp:202-205`). Likewise
  Unicorn under `NEO98_NO_UNICORN` returns Arch (`:212-213`) — but that macro is
  only ever defined for the Linux x64 native build (`tools/native_app.py:361`,
  `:457-458`; `CMakeLists.txt:10`), never on macOS.
- Unicorn is not factory-registered; it is the direct fallback in `CreateCpu`
  (`src/x86_cpu.cpp:210-216` → `CreateUnicornCpu`, `src/x86_cpu_unicorn.cpp:602-609`).
  FEX registers itself via a static initializer (`tools/host_fex_cpu.cpp:2970-2973`),
  as does the ARM64 backend (`src/arm64_cpu.cpp:1684`).
- Diagnostics: `NEO98_TRACE_CPU=1` prints `engine=… purpose=…` for every
  `CreateCpu` (`src/x86_cpu.cpp:194-198`) — the obvious verification tool under tl.

`ProcessCpuBackend()` is the *only* place `NEO98_CPU` is read in the product
code (grep-verified; all other hits are tests/docs). There is no config file
for backend choice.

### 1.2 Every process-creation call site

| Path | Call site | Respects `NEO98_CPU=unicorn`? |
|---|---|---|
| Win32 process (main engine) | `src/x86_app.cpp:3823` `CreateCpu(ProcessCpuBackend(), …)`; dual-wrap only if `!Runs16Bit()` (`:3827-3828`) | **Yes.** Unicorn → `Runs16Bit()==true` (`src/x86_cpu.h:147`, only FEX returns false) → no dual engine. |
| Win16 standalone process | `src/ne_loader.cpp:1579-1580` `backend = Native ? Native : Unicorn` | Already Unicorn on macOS (n/a). |
| DOS process, first x86 module | `src/x86_dos_vm.cpp:777` (`None`) then `:873-874` same ternary in `AttachProcessor` | Already Unicorn on macOS (n/a). |
| TrueType machine | `src/truetype_machine.cpp:766` `ProcessCpuBackend()` | Yes. |
| **Saved-state load** | `src/x86_state_machine.cpp:960-963` hardcoded per process kind; Linux remap `:932-934` | **No — the leak.** Win32 kind always loads as `Fex`+pair (`:963`), Win16/DOS-UI as Unicorn (`:961-962`), regardless of env. |

So for a fresh run (the tl bring-up case: no saved state), `NEO98_CPU=unicorn`
forces **all** 32-bit execution — Win32, Win16, DOS-x86, TrueType — onto
Unicorn, with no code change and no rebuild.

### 1.3 The no-FEX build variant

`NEO98_WITH_FEX=0` at build time makes `fex_objects()` return nothing
(`tools/native_app.py:296-312`, esp. `:305`); normally on macOS
`tools/host_fex_cpu.cpp` + the patched FEXCore static libs are always linked
(`:310-312`). With FEX absent, `fex_factory` stays null and the default chain
(`x86_cpu.cpp:188`) yields Unicorn even without the env var — cf.
`tools/native_app.py:330-341` (`process_engine()` mirrors this logic) and
`:320-323` (`test_engines()` = `('fex','unicorn')` on macOS, `'unicorn'`
elsewhere non-Linux).

Caveat: the state-load leak becomes fatal in this variant — line 963 asks for
FEX, `CreateCpu(Fex)` returns Arch (`x86_cpu.cpp:204-205`), and load fails with
"a processor could not be made" (`x86_state_machine.cpp:964-968`).

### 1.4 Minimal patch to make the forcing airtight (Neo98 side)

One line, at the single selection point that bypasses the env var —
`src/x86_state_machine.cpp:963`:

```cpp
: NewProcessor("win32-process (state)", X86::CpuBackend::Fex, true);
```
→
```cpp
: NewProcessor("win32-process (state)", X86::ProcessCpuBackend(), true);
```

`pair=true` stays correct: `NewProcessor` only wraps in `CreateDualCpu` when
`!cpu->Runs16Bit()` (`:937-938`), which is false for Unicorn. No other Neo98
patch is needed to force Unicorn everywhere. (If saved states written under
FEX must load under Unicorn-only, the portable-context machinery at
`src/x86_cpu_dual.cpp:117-203` is the existing mechanism for cross-engine
register transfer; the dual wrapper is exactly how a FEX-saved context is
replayed — but that is restoration semantics, not backend selection.)

---

## 2. The 16-bit path already requires Unicorn on macOS — yes, three times over

Independent of `NEO98_CPU`, 16-bit code can never run on FEXCore:
`src/x86_cpu.h:144-147` — "FEXCore decodes every code segment as a flat 32-bit
one"; `Runs16Bit()` is false only for FEX. `docs/BUILDING.md:56-57`: "16-bit
programs always use Unicorn." Concretely:

1. **Standalone Win16 process** — hardcoded `Native ? Native : Unicorn`
   (`src/ne_loader.cpp:1579`). On macOS: Unicorn, even with `NEO98_CPU=fex`.
2. **16-bit modules hosted in a Win32 process** (printer/MCI drivers, flat
   thunks: `src/x86_win16_hosted.cpp:39-43`) — the FEX main engine is wrapped
   at creation by `CreateDualCpu` (`src/x86_app.cpp:3827-3828`), and the
   second engine is created **lazily on the first 16-bit instruction**:
   `DualCpu::Run` → `EngineFor()` (LDT code segment bit, or far-return opcode
   peeking) → `Second()` → `CreateCpu(CpuBackend::Unicorn, …)`
   (`src/x86_cpu_dual.cpp:288`, `:392-408`, `:574-582`). The second engine
   mirrors the main engine's pages via `MapHost`/`HostPointer`
   (`:211-250`, with the sync-cost rationale at `:251-257`: Unicorn rebuilds
   its region list per map change, hence lazy `Sync()`).
3. **DOS process** — starts as `CpuBackend::None`
   (`src/x86_dos_vm.cpp:777`) and gets Unicorn with its first x86 module
   (`:864-874`, same ternary; comment `:857-863` explains why Unicorn's
   copy/`MapHost` semantics are required there vs FEXCore's 16-KiB host-page
   sharing constraint).

Consequence for tl: **making Unicorn work under tl is a prerequisite for any
Neo98-on-MacOS-tl scenario that touches 16-bit code**, including in default
(FEX) mode. `NEO98_CPU=unicorn` does not add a new dependency — it removes the
second one. (The stale error string at `src/x86_win16_hosted.cpp:243-248`,
"FEXCore runs flat 32-bit code only…", is unreachable on macOS now that the
dual wrapper makes `Runs16Bit()` true; harmless.)

### What breaks first in dual mode (FEX main + Unicorn second)

`Second()` (`x86_cpu_dual.cpp:283-308`) sweeps **all 2²⁰ guest pages**
(`MirrorPages(0, Pages-1)`) and `MapHost`s every run of host bytes from the
FEX main engine's `HostPointer` (FEX direct view, `tools/host_fex_cpu.cpp:1120-1131`;
returns null for side pages / device aperture, which then fault on access —
`:235-246`). Under tl this first-16-bit-instruction moment stacks every
Unicorn-under-tl problem (§3) on top of a million-page scan in interpreted C++
and a `Carry()` register transfer with the ring-0 context dance
(`:309-361`). In unicorn-only mode none of this exists: one engine, `Runs16Bit`,
no mirroring, no `Sync()`, no second `uc_open`. This is a strong simplicity
argument for Unicorn-only as the first tl target.

---

## 3. Unicorn-under-tl: what actually happens

Unicorn here is the QEMU-TCG engine (pinned 2.1.4, `unicorn/dependencies.json:3-6`),
built patched by `tools/build_unicorn_host.py` (`-DUNICORN_ARCH=x86`,
shared lib, Release — `:37-40`; shipped in the app as `libunicorn.2.dylib`,
install-name `@rpath/...` patched at `:838-843`). Neo98's wrapper is
`src/x86_cpu_unicorn.cpp`: `uc_open(UC_ARCH_X86, UC_MODE_32)` (`:289`),
`uc_ctl_set_tcg_buffer_size(64MiB)` (`:293`, `NEO98_JIT_CACHE_BYTES`,
`src/jit_memory.h:11`), `uc_emu_start` (`:445`), all guest memory via the
`uc_mem_*` API (no host-pointer exposure: `HostPointer` returns null, `:438-439`).

Under tl, *both* layers become interpreted guest code: Neo98's arm64 C++
(including the `X86::Cpu` wrapper and all hook callbacks) runs in tl's
interpreter, and so does libunicorn's arm64 TCG translator **and the arm64
TTM code it generates into its translation buffer**. The TCG buffer is never
executed by the x86_64 host CPU — tl reads it as guest memory and interprets
it. That reframes most of the usual JIT-under-translator worries:

### 3.1 Executable memory / W^X — accidentally fine, probably the *easy* part

- TCG buffer allocation on Apple Silicon goes through `mmap` with `MAP_JIT`
  and per-thread `pthread_jit_write_protect_np` flips. Evidence inside Neo98's
  own patching: `tools/build_unicorn_host.py:373-452` (`patch_tcg_apple_jit_h`)
  patches `qemu/include/tcg/tcg-apple-jit.h` — `JIT_CALLBACK_GUARD` calls
  `pthread_jit_write_protect_np` after *every hook callback* (the comment at
  `:381-386` notes Neo98's per-block budget hook makes this one call per block),
  and `assert_executable` reads `S3_6_c15_c1_5` behind an `isb sy`.
- Under tl, guest `mmap` strips `PROT_EXEC` and `MAP_JIT` before the host
  call (`TranslationLayer/src/hostcall.c:578-579`), guest `mprotect` is a
  registry-only no-op returning success (`:598-601`), and
  `pthread_jit_write_protect_np` is stubbed to return 1 (`:607-609`). So the
  buffer lands as plain RW host pages — exactly what an interpreter needs, and
  the W^X flip machinery becomes dead code paths that harmlessly no-op.
  `pthread_jit_write_protect_supported_np` is **not** intercepted by tl; it
  resolves to the host x86 libSystem version, which returns 0 on Intel —
  `jit_write_protect()` checks support first and no-ops. Favourable.
- Residual risks in this area: (a) if Unicorn ever `MAP_FIXED`-maps the TCG
  buffer at a chosen address, tl's mmap handler rejects partial overlaps
  (`hostcall.c:580-593`) — stock QEMU TCG allocates in the clear, so this
  should not trigger; (b) guard-page tricks (the TCG buffer's last host page
  acting as a guard — cf. `src/jit_memory.h:5-6` for the test pool) degrade to
  ordinary RW pages under tl, so a TCG-buffer overrun that would fault on real
  hardware silently corrupts adjacent guest memory instead. Acceptable for
  bring-up; note it.
- Cache maintenance (`sys_icache_invalidate` / `dc cvau`/`ic ivau` sequences
  QEMU emits after generating a block): the SYS instructions hit tl's generic
  MRS/MSR/SYS no-op (`src/interp.c:110-118`), and the libkern call resolves to
  the harmless host x86 version. Irrelevant under an interpreter anyway.

### 3.2 Signals — Unicorn is the *good* citizen here

Unicorn/TCG softmmu does not install host SIGSEGV/SIGBUS handlers: guest
faults are detected by TLB checks inside translated code and reported through
`UC_HOOK_MEM_INVALID` → Neo98's `FaultCallback`
(`src/x86_cpu_unicorn.cpp:473-478`). There is no `ucontext` surgery and no
chaining contract. tl's own SIGSEGV/SIGBUS handler
(`TranslationLayer/src/memory.c:15-21`, installed on every `run_interp` entry
at `src/interp.c:71-72`) therefore stays authoritative for genuine host-side
faults in the interpreter's `memcpy`s, and Unicorn never fights it.

Contrast FEX (§4), whose entire 4 KiB-guest-page-on-16 KiB-host-page design is
a SIGSEGV-emulation protocol installed over `sigaction`
(`tools/host_fex_cpu.cpp:195-200`) that chains to the previous handler
(`:203-223`).

One Unicorn-side caveat: Neo98's wrapper deliberately avoids calling
`uc_emu_stop` from another thread because it flips W^X state
(`src/x86_cpu_unicorn.cpp:448-451`); `RequestStop` is an atomic flag polled in
gate/budget callbacks (`:458-465`). Under tl that constraint evaporates, but
the flag protocol is already safe with tl's 1:1 pthreads.

### 3.3 Break #1 (expected): guest `sigsetjmp`/`siglongjmp` in the TCG loop exit

QEMU/Unicorn exits the translate-and-run loop via `cpu_loop_exit` /
`cpu_loop_exit_restore`, which `siglongjmp`s to the buffer set up at
`uc_emu_start` entry. Neo98's own budget patch relies on exactly this
(`tools/build_unicorn_host.py:566-607`: `HELPER(neo98_tb_slow)` calls
`cpu_loop_exit`/`cpu_loop_exit_restore`, with the comment that
`cpu_loop_exit_restore` "needs the return address of this very helper").

tl has **no guest setjmp emulation**: guest `setjmp`/`sigsetjmp`/`longjmp`
fall through to generic host-call dispatch to the x86_64 host implementations
(grep of `TranslationLayer/src/` finds only tl's own internal `g_fault_jb`).
A host `setjmp` executed inside tl's trampoline saves *host* registers and a
*host* return PC into the guest `jmp_buf`; the later guest `longjmp` restores
host state into tl's hostcall frame — execution resumes in tl's dispatcher,
not at the guest `uc_emu_start` continuation, with guest registers holding
TCG-block state rather than `uc_emu_start` frame state. First budget expiry,
gate stop, or fault exit from `uc_emu_start` is where this bites. (Block/gate
stops are not rare exits — they are Neo98's normal slicing mechanism,
`SetBudgetHook`/`SetGateHook`, `src/x86_cpu_unicorn.cpp:518-577`.)

**tl-side fix (small, generic):** shadow setjmp in `hostcall.c` — intercept
`setjmp`/`_setjmp`/`sigsetjmp`/`longjmp`/`siglongjmp` by name; on setjmp,
snapshot the virtual CPU (`cpu` struct, `src/interp.c:4` / `src/tl.h:61`) plus
guest SP and the return PC (`x30`) into a table keyed by `jmp_buf` guest
address, write 0 into the guest buffer's first word as a marker, return 0 with
`pc = x30`; on longjmp, look up, restore the snapshot, set `x0 = val`.
`uc_emu_start`'s setjmp/longjmp pair lives entirely inside one interpreted
call tree on one guest thread, so no cross-`run_interp` lifetime issue arises.
This also fixes any other guest library that uses setjmp-based exits.

Note the IRIX-class subtlety: QEMU's `cpu_loop_exit_restore` longjmps with the
helper's return address to fix up PC sync (`build_unicorn_host.py:570`); with
a shadow snapshot the restored guest PC is the setjmp continuation — which is
what the C code expects — and register sync is already done by Unicorn into
`env` before the exit. Should be sound; verify empirically (§6).

### 3.4 Break #2 (expected): `MRS/MSR NZCV` in generated code

tl's interpreter turns every MRS into 0 (except TPIDR_EL0) and ignores every
MSR (`src/interp.c:110-118`; no NZCV case anywhere in `TranslationLayer/src/`).
QEMU's aarch64 TCG backend keeps guest flags in host NZCV across blocks and,
around helper calls, saves/restores them with `MRS reg, NZCV` / `MSR NZCV, reg`.
Under tl the save reads 0 and the restore is dropped, silently corrupting
x86 flags that must survive a helper call (extremely common: any
helper-implemented instruction followed by a conditional branch). FEXCore's
generated code has the same habit (§4), so this fix pays twice.

**tl-side fix (tiny):** in the MRS/MSR block (`src/interp.c:111-118`), special-
case NZCV (`D53B4200|Rt` read, `D51B4200|Rn` write): pack
`N<<31|Z<<30|C<<29|V<<28` from `cpu.N/Z/C/V` (`src/tl.h:61`) on read, unpack
on write. Also `CNTVCT_EL0`/`CNTFRQ_EL0` reads currently return 0 — benign for
Unicorn (its RDTSC patch path uses `cpu_get_tsc`, `build_unicorn_host.py:636-644`;
FEX's cycle-offset conversion multiplies by a 0 frequency and stays 0,
`tools/host_fex_cpu.cpp:82-96`) but worth returning a real
`mach_absolute_time`-derived value while in there.

### 3.5 Host-feature probing and unsupported-instruction risk

QEMU's aarch64 TCG host init probes optional features (CRC, LSE atomics, SVE…)
via sysctl/`getauxval` on the host. Under tl those calls go to the x86_64 host
(`sysctlbyname("hw.optional.armv8_crc32")` → ENOENT), so features read as
absent and TCG emits its scalar baseline — the desired failure direction.
Mandatory armv8 FP/ASIMD are baseline, not probed optionals, so `tcg` init
should proceed. The danger is the converse: anything that *does* get detected
(e.g. via a hard-coded fallback) and emits an instruction tl lacks
(`src/interp.c:1131-1133` → exit 126; CAS/LSE atomics are partially handled
at `:792+`, vector FP is caught loudly at `:1126-1129`) kills the run
mid-block. Mitigation if hit: force-probe-zero in the guest sysctl path, same
class of fix as §3.4.

### 3.6 The patched-libunicorn symbol trap (budget poisoning)

Neo98's fast paths depend on dlsym'd extensions from its *patched* libunicorn:
`uc_neo98_budget`, `uc_neo98_budget_hook`, `uc_neo98_x86_registers`
(`src/x86_cpu_unicorn.cpp:70-85`), `uc_neo98_tsc_pause`
(`src/x86_cpu.cpp:156-158`). The wrapper is written to degrade gracefully
(null budget → per-block `UC_HOOK_BLOCK` hook, `:561-577`; null registers →
`uc_reg_read/write`, `:302-307`). Under tl, guest `dlsym` is intercepted
(`hostcall.c:696-701`) and `resolve_symbol` checks the **guest** symbol table
first (`hostcall.c:68-74`), so a correctly loaded guest `libunicorn.2.dylib`
resolves to guest VAs — good. But if resolution misses the guest table, tl
returns its `host_stub` (a non-null "function returning 0", `hostcall.c:101-105`)
instead of NULL — and then `Extensions().budget_hook` is non-null,
`SetBudgetHook` reports `counted=true` (`x86_cpu_unicorn.cpp:567`), the budget
callback is registered into a stub that never calls it, and Neo98's slice
budgeting silently never fires (guest runs until a gate/stop instead — a hang,
not a crash). **Pre-flight check:** confirm the dep image's exports are
registered (`register_exports_current`, `loader.c:314-331`) and log
`dlsym uc_neo98_budget` resolution under tl before debugging anything else.
Stock (unpatched) libunicorn also works, just slower (per-block hooks through
the interpreter are brutal — see §3.8); the patched build is what the app ships.

### 3.7 Threading

One `uc_engine` per `Cpu` object, used from the thread that calls `Run` —
Neo98 guest threads are fibers on one host thread calling `Run` in slices
(`src/x86_cpu.h:99-101` hook contract), and helper threads (TrueType machine
runs nested inside a GDI call, `src/truetype_machine.cpp:762-766`) nest runs.
tl's 1:1 guest→host pthreads (`hostcall.c:623ff` `pthread_create`) preserve
the "one engine, one run at a time" invariant as long as Neo98's own
scheduling is unchanged. No extra tl work expected here. Nested `uc_emu_start`
(Unicorn inside Unicorn hooks) already occurs natively via gates; under tl it
is just deeper interpreted recursion — watch guest stack sizing
(`hostcall.c:735-747` uses 8 MiB host stacks).

### 3.8 Startup cost and throughput estimate

**Startup (per engine):** `uc_open` + 64 MiB VA reservation for the TCG buffer
(demand-zero; committed pages only as blocks are translated). ×N processes
(Win32 + Win16 + DOS-attach + TrueType, each a separate engine; dual second
engine avoided entirely in unicorn mode). VA cost is a non-issue on x86_64.

Two allocator notes: the *standalone-test* pool in `src/jit_memory.cpp`
(4 slots × 2 MiB static BSS, `src/jit_memory.h:7-9`) is guarded by
`#if !defined(__APPLE__) && !defined(__linux__)` at the call sites
(`src/x86_app.cpp:3770-3777`, `src/x86_dos_vm.cpp:868-871`) — i.e. on macOS the
host build does **not** use that pool; Apple builds allocate via mmap per
engine, which under tl is the stripped-`MAP_JIT` path of §3.1. Fine either way.

**Throughput:** no FEX-vs-Unicorn numbers are published in Neo98's docs
(`docs/BUILDING.md:55-56` only "slower but handy for comparing behavior"), and
`docs/PERFORMANCE.md` benchmarks are Linux-native. The patched-Unicorn profile
notes in `build_unicorn_host.py` give a sense of native-Unicorn cost centres
(per-block hook 8.7% of a profile, `:508-510`; exit-check helper 20%, `:465-468`;
register W^X dance 5.3%, `:662-668`; slow-store path 600M/min worst case,
`:254-257`) — i.e. even natively optimised, Unicorn is dominated by
translator/hook overhead that tl multiplies by the interpreter slowdown.

Order-of-magnitude estimate under tl (not measured — §6 says how to measure):
interp at roughly 3–20M arm64 insns/s effective (this interpreter
binary-searches the region table on every `rd_mem`/`wr_mem`,
`memory.c:125-145`); TCG emits ~4–8 arm64 insns per x86 insn plus helper
calls; Neo98's own C++ (API dispatch, hooks) is *also* interpreted. Expect
~0.3–2M x86 guest insns/s end-to-end — roughly **200–2000× slower than native
x86 execution, and ~20–100× slower than Unicorn on Apple Silicon**. Anchoring
to published native numbers: Notepad launch ≈0.06–0.12 s CPU natively
(`docs/PERFORMANCE.md:48`) → **tens of seconds to a few minutes** under tl;
first-logon ≈10 s CPU natively (`:78`) → **roughly half an hour to hours**.
Feasible for bring-up and the small `tools/test_cpu_*` fixtures; not an
interactive desktop. Startup latency to first guest instruction is dominated
by interpreted module loading/relocation, likely seconds-to-minutes per
process — budget timeouts accordingly (several Neo98 tests already set
`NEO98_HOST_DEADLINE` 25–60 s natively).

---

## 4. FEX-under-tl (the default path) — why it is *more* surgery, not less

FEXCore (`tools/host_fex_cpu.cpp`, patched per `fex/patches/`, built by
`tools/build_fex_host.py`) is the macOS default backend and would be the
performant choice on real Apple Silicon. Under tl it fights the translator's
design at every layer:

- **Signal-emulation protocol (breaks first).** FEXCore maps guest memory so
  that 16 KiB host pages carry the intersection of their four 4 KiB guest
  pages' rights, and a process-wide SIGSEGV/SIGBUS handler emulates accesses
  the 4 KiB rights allow but the host page refuses
  (`tools/host_fex_cpu.cpp:5-11`, `:598-610`, install `:195-200`, chain
  `:203-223`). Under tl the handler chain is `FEX → previous (= tl's
  fault_handler, installed at interp.c:71) → siglongjmp-or-_exit`. A fault
  *inside tl's own `memcpy`* (interpreting FEX's translated code) presents an
  x86 host `ucontext` whose PC is inside tl, not a guest arm64 PC — FEX's
  Emulate path (`:2928+`) cannot decode it, chains to tl, and tl's handler
  either longjmps into `rd_mem`'s fatal-exit branch (`memory.c:159,173`) or
  `_exit`s. tl has **no guest `sigaction` interception at all**, so proper
  routing (deliver guest signals to guest handlers with a translated
  ucontext) is a new tl subsystem, not a stub fix.
- **`mach_vm_remap` aliasing.** FEX aliases its window/direct views with
  `mach_vm_remap(VM_FLAGS_FIXED|OVERWRITE)` (`tools/host_fex_cpu.cpp:626-633`)
  and reserves ~20 GiB VA per engine (`:46-52`, `:495`). The remap goes
  through tl's generic host-call path with guest VAs (= host VAs, identity
  slide) — might partially work host-side, but `mach_task_self` ports,
  copy semantics, and overlap-vs-tl-region-registry interactions
  (`hostcall.c:580-593`) make it fragile. The 20 GiB `PROT_NONE` reservation
  itself is fine on x86_64 VA.
- **JIT W^X** — same accidental pass as Unicorn (`fex/patches/0001-darwin-host.patch:153-175`
  `MAP_JIT` + `NEO98JitWriteScope` `pthread_jit_write_protect_np`, both
  neutralised by tl's stubs), and `host_fex_cpu.cpp:531,539` flips around
  `InitCore`.
- **Feature probing by sysctl** (`:173-193`, `hw.optional.armv8_*`) reads
  absent on Intel → all-zero `HostFeatures` (except hard-coded
  `SupportsPreserveAllABI`, `HostType=Wow64`); FEXCore may refuse or fall into
  slow paths. `mrs cntfrq_el0` (`:91`) returns 0 under tl (§3.4) — benign.
- **NZCV** (§3.4) and **setjmp**: FEXCore's dispatcher returns rather than
  longjmps in the hot path, so §3.3 is less certain — but its syscall-handler
  re-entrancy (`:228-269`) and code-buffer lifetime rules assume real signals.
- And it **still needs Unicorn** for hosted 16-bit code (§2) — dual engine,
  full-page mirroring, `Sync()` churn (`x86_cpu_dual.cpp:251-257`).

Verdict: higher ceiling than Unicorn-under-tl (FEX blocks are leaner per x86
insn), but the signal protocol is a tl research project. Not the first milestone.

## 5. Native-port option (x86_64 Neo98 on Intel macOS, no tl for Neo98 itself)

`tools/host_native_cpu.cpp` runs guest x86 directly on a Linux x86_64 host —
in-process compat mode via Syscall User Dispatch + `arch_prctl` LDT/CPUID
faulting (`:58-69`, `:1617-1618` `NEO98_NATIVE_MODE=direct|ptrace`), or a
ptrace-controlled child (`:263ff`, `PTRACE_TRACEME` `:1062`). It hard-errors
off Linux (`:8-10` `#error`), and `NEO98_NO_UNICORN` is defined for exactly
this build (`tools/native_app.py:457-458`). A Darwin port means:

- Build Neo98 as x86_64 Mach-O (drop FEX — `fex_objects` already branches to
  the native provider on `native_x64`, `native_app.py:302-304`; the macOS host
  shell uses AppKit/Metal — Metal on Intel Macs is legacy but present);
- Port the *ptrace* mode (the only plausible one: Darwin has no Syscall User
  Dispatch and no `modify_ldt`; `ptrace` register access on x86_64 Darwin and
  compat-mode child execution are the open viability questions);
- Gain: Neo98's C++ runs at full native speed; guest x86 runs ptrace-paced
  (~Linux ptrace mode is the comparison point).

This bypasses tl entirely and is the only route to interactive performance,
but it is a Neo98 port (Darwin ptrace/compat-mode semantics), not a tl fix,
and its feasibility hinges on Darwin-specifics this report did not verify.
Treat as the long-term option, not the bring-up path.

## 6. Recommendation and verification plan

| Option | Neo98 change | tl change | Speed under tl | Verdict |
|---|---|---|---|---|
| **A. Unicorn-under-tl** (`NEO98_CPU=unicorn`) | none for fresh runs; 1-line state patch (§1.4) for airtightness | guest-setjmp shadow (§3.3), NZCV MRS/MSR (§3.4), verify dlsym resolution (§3.6) | very slow (§3.8) | **Do first.** Supported switch, no signal fight, 16-bit already Unicorn. |
| B. FEX-under-tl (default) | none | guest `sigaction` routing + ucontext translation, `mach_vm_remap` fidelity, NZCV; still needs A for 16-bit | slow (less than A if signal path fixed) | Second, only if A's speed is insufficient and B's signal work is scoped. |
| C. Native x86_64 Darwin port | port `host_native_cpu` ptrace mode to Darwin; x86_64 host build | none (tl unused for Neo98) | Neo98 native-speed; guest ptrace-paced | Long-term performance answer; largest Neo98-side risk. |

Bring-up sequence for A, in order:

1. Run the smallest existing Unicorn fixtures under tl with
   `NEO98_CPU=unicorn NEO98_TRACE_CPU=1` — e.g. `tools/test_cpu_bound.py`,
   `tools/test_cpu_switch.py` (both already parameterised by `NEO98_CPU`,
   `tools/test_cpu_bound.py:6`, `test_cpu_page_rights.py:7`) — and confirm via
   the trace that every `CreateCpu` logs `engine=unicorn` (any `engine=fex`
   line = state-load or dual leak).
2. Confirm `dlsym("uc_neo98_budget")` resolves to a *guest* address (§3.6)
   before interpreting any hang as a budget bug.
3. Expect failure at first `uc_emu_start` exit → implement §3.3; expect wrong
   flags after helpers → implement §3.4. Measure both stages with
   `TL_MAX_STEPS` (`tl`'s step cap) to bound runs.
4. Only then scale to a Win32 hello-world PE, then Notepad, timing against
   the §3.8 estimate. If placement of the TCG buffer via guest `mmap` shows
   up as a problem, that is the moment to revisit `MAP_FIXED` handling
   (`hostcall.c:580-593`) — not before.

**Caveats:** Unicorn's TCG internals (setjmp usage, NZCV save pattern, host
probing) are inferred from Neo98's patch scripts
(`tools/build_unicorn_host.py`) and wrapper code — the pinned Unicorn tree is
downloaded at build time (`unicorn/dependencies.json`, `tools/unicorn_dependencies.py`)
and was not present in the checkout, so §3.3–3.5 are evidence-backed
hypotheses to confirm in step 1–3, listed in expected-break order. Performance
figures in §3.8 are estimates anchored to `docs/PERFORMANCE.md`, not
measurements under tl.
