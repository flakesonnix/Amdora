# 03 — How Neo98 uses FEX on macOS, and whether FEX JIT can run under Amdora tl

**Verdict: FEX JIT cannot work under tl on this Intel x86_64 host, in any
configuration Neo98 ships.** There are three independent fatal reasons, any
one of which suffices:

1. **Native execution is impossible.** FEXCore's whole design is "emit
   AArch64 machine code into executable pages and jump to it"
   (`ctx->ExecuteThread(thread)`, `/tmp/neo98/tools/host_fex_cpu.cpp:1876`).
   The host CPU is x86_64; AArch64 bytes are not x86 code. tl additionally
   strips `PROT_EXEC` and `MAP_JIT` from every guest `mmap`
   (`TranslationLayer/src/hostcall.c:578-579`), so the pages could not be
   executed natively even if the bytes were x86.
2. **The fault-driven memory model never fires.** FEXCore/Neo98 keep guest
   page rights as *host* page protections and repair allowed-but-host-refused
   accesses in a `SIGSEGV`/`SIGBUS` handler that rewrites the `ucontext`
   (`host_fex_cpu.cpp:195-200,722-747,2770-2955`). Under tl, guest
   `mprotect` is a no-op that returns success (`hostcall.c:598-601`), guest
   memory access is `memcpy` checked only against a lo/hi region registry
   with no protection field (`src/tl.h:45-47`, `src/memory.c:125-177`), and
   tl installs *its own* `SIGSEGV`/`SIGBUS` handler on every interpreter
   entry, overwriting the guest's (`src/interp.c:71-72`).
3. **System-register semantics are silently zeroed.** FEX-generated code and
   `host_fex_cpu.cpp` read/write `NZCV`, `FPCR`, `CNTVCT_EL0`, `CNTFRQ_EL0`
   (`host_fex_cpu.cpp:91,1329-1332`; NZCV holds live guest flags across
   blocks, `/tmp/neo98/fex/patches/0002-neo98-guest.patch:701`). tl's
   interpreter returns 0 for every `MRS` except a fake `TPIDR_EL0`, and
   ignores every `MSR` (`src/interp.c:110-118`).

The only way FEX-generated code could run under tl at all is *recursive
interpretation* — tl's interpreter decoding the AArch64 bytes FEX emits, as
if they were ordinary guest code. That is not a supported mode anywhere in
Neo98's FEX build (the VIXL simulator is explicitly built `OFF`,
`tools/build_fex_host.py:51`), and it still breaks on (2) and (3) above plus
several ISA-coverage gaps. It would also be triple emulation
(x86 → AArch64-JIT → interpreted) at a small fraction of Unicorn-under-tl
speed.

**Recommendation: run the Unicorn backend under tl**
(`NEO98_CPU=unicorn` is a supported, documented runtime switch). See §6 for
the caveats (saved-state restore hardcodes FEX; the interpreted-arm64
libunicorn path needs the small tl fixes catalogued in
`agents-neo98/04-unicorn-backend.md`).

Host assumptions from the brief: Intel x86_64 macOS host; tl is a pure
AArch64 interpreter for arm64 Mach-O guests, no JIT, 1:1 host pthreads.
Neo98 sources read-only at `/tmp/neo98`; tl sources at
`TranslationLayer/src/`. Line numbers are from those trees as read.

---

## 1. How Neo98 instantiates and selects FEX

### 1.1 Build/link: FEXCore is statically linked into the macOS host, always

- `tools/build_fex_host.py:3-16` downloads the pinned FEX revision
  (`fex/dependencies.json`: FEX-Emu `e2f973fe…`, 2026-09-22), applies
  `fex/patches/*.patch` (`0001-darwin-host` … `0018-x87-crt-intrinsic-precision`)
  in order, and builds only the FEXCore static libraries
  (`build_fex_host.py:38-43`: `libFEXCore.a`, `libFEXCore_Base.a`,
  `libJemallocDummy.a`, fmt, xxhash, softfloat-3e, cephes, tiny-json).
- CMake arguments that matter here (`build_fex_host.py:46-57`):
  `-DENABLE_VIXL_SIMULATOR=OFF` and `-DENABLE_VIXL_DISASSEMBLER=OFF` (`:51`),
  `-DTUNE_CPU=apple-m1` (`:53`), `-DENABLE_FEX_ALLOCATOR=OFF` (`:50`),
  `-DENABLE_LTO=OFF` (`:56`), plus the Darwin compat headers
  (`-idirafter fex/darwin-compat -include …/fex_darwin_prelude.h`, `:47`).
- `tools/native_app.py:296-312` (`fex_objects`) compiles
  `tools/host_fex_cpu.cpp` against those libraries and links it into every
  macOS host/runner, **unless** `NEO98_WITH_FEX=0` is set at *build* time
  (`native_app.py:305`). On non-Darwin it returns `[]` (`:305`); on Linux
  x86_64 it links the native backend instead (`:302-304`).
- The FEX patch set is what makes upstream FEXCore (Linux/Windows-only) work
  on Darwin at all: `0001-darwin-host.patch:9-13` whitelists
  `CMAKE_SYSTEM_NAME STREQUAL "Darwin"`, `:24-31` skips the Linux-only
  `Source/` frontend and AppConfig, and the `fex/darwin-compat/` shims
  (`fex_darwin_syscall.h`, prelude, `linux/futex.h`, …) map Linux syscalls
  FEXCore issues onto libSystem calls (see §2.7).

### 1.2 Registration: one factory, registered by a static initializer

`tools/host_fex_cpu.cpp:2970-2973`:

```cpp
struct Registration { Registration() { RegisterCpuBackend(CpuBackend::Fex, CreateFexCpu); } } registration;
```

`RegisterCpuBackend` stores it in `fex_factory` (`src/x86_cpu.cpp:162-178`).
`CreateFexCpu` (`host_fex_cpu.cpp:2957-2968`) does `new FexCpu; made->Open()`.
Linking `host_fex_cpu.cpp` into a binary is therefore sufficient to make FEX
the default backend (see §1.3); there is no other opt-in.

### 1.3 Selection: `NEO98_CPU` env var, factory precedence, hardwired call sites

`src/x86_cpu.cpp:179-189` (`ProcessCpuBackend`):

```cpp
const char *wanted = getenv("NEO98_CPU");
if (wanted && !strcmp(wanted, "unicorn")) return CpuBackend::Unicorn;
if (wanted && !strcmp(wanted, "fex"))     return CpuBackend::Fex;
if (wanted && !strcmp(wanted, "native"))  return CpuBackend::Native;
return native_factory ? CpuBackend::Native : fex_factory ? CpuBackend::Fex : CpuBackend::Unicorn;
```

- Unset/garbage → first linked factory: Native > **Fex** > Unicorn. On the
  macOS build FEX is always linked, so the default 32-bit engine is FEX.
  This matches the docs: "Windows programs run on FEX by default.
  `NEO98_CPU=unicorn` switches to the Unicorn backend"
  (`docs/BUILDING.md:55-57`), `src/x86_cpu.h:337-342`, and
  `tools/native_app.py:330-341` (`process_engine()` mirrors the same logic
  for test tooling).
- `NEO98_CPU=unicorn` is honoured unconditionally at runtime
  (`x86_cpu.cpp:182-183`); `NEO98_CPU=fex` with no FEX factory linked returns
  `CpuError::Arch`, it does not fall back (`x86_cpu.cpp:204-205`).
- `NEO98_WITH_FEX=0` is **build-time only** (`native_app.py:305,339`): it
  omits `host_fex_cpu.cpp` + FEXCore from the link, after which
  `fex_factory` is null and the default becomes Unicorn.

Call sites that create FEX processors (all via `CreateCpu(ProcessCpuBackend(), …)`
unless noted):

| Site | Purpose |
|---|---|
| `src/x86_app.cpp:3823` | every Win32 process (`"win32-process"`); wrapped in `CreateDualCpu` at `:3828` because FEX cannot run 16-bit code (`x86_cpu.h:144-147`) |
| `src/truetype_machine.cpp:766` | the TrueType driver machine — a nested second processor run inside a GDI call (`:765-766`) |
| `src/x86_state_machine.cpp:963` | **saved-state restore hardcodes `CpuBackend::Fex`** for Win32 processes (`NewProcessor("win32-process (state)", …Fex…)`) — ignores `NEO98_CPU` |
| `src/x86_state_machine.cpp:1258` | saved-state restore of the TrueType machine hardcodes Fex |
| `src/x86_state_machine.cpp:1114` | DOS-UI validation processor: Fex iff the saved part is a TrueType part |

Sites that deliberately avoid FEX: Win16 processes always use Unicorn
(`src/ne_loader.cpp:1579`, `src/x86_cpu.h:339-341`), DOS processes start with
`CpuBackend::None` and get Unicorn with their first x86 module
(`x86_cpu.h:340-341`), and the DOS VM address space likewise forces Unicorn
(`src/x86_dos_vm.cpp:873`, per grep).

`Open()` (`host_fex_cpu.cpp:492-596`) is where one `FexCpu` comes alive:
`GlobalInit()` (`:127-201`, config + feature detection + signal handlers),
the 20 GiB guest-window reservation (`:495-496`), side tables (`:504-529`),
`pthread_jit_write_protect_np(0)` … `CreateNewContext`/`InitCore`/
`CreateThread` … `(1)` (`:531-539`), then wiring of `GuestMemBase`, code-view
and lookup callbacks (`:543-557`), the call-return stack (`:560-568`), the
initial flat code segment (`:571-581`), and registration in the global
`live[]` array the signal handler scans (`:589-595`, max 64 cpus, `:98-101`).

---

## 2. What FEX needs from the host process

### 2.1 Executable memory and the W^X toggle

FEXCore's allocator is patched for Apple silicon in
`/tmp/neo98/fex/patches/0001-darwin-host.patch:152-176`:

```c
#define NEO98_MAP_JIT(Execute) ((Execute) ? MAP_JIT : 0)   // __APPLE__ only
// VirtualAlloc(Size, Execute=true):
mmap(nullptr, Size, PROT_READ|PROT_WRITE|PROT_EXEC,
     MAP_PRIVATE|MAP_ANONYMOUS|NEO98_MAP_JIT(Execute), -1, 0)
```

(`0002-neo98-guest.patch:1780-1788` only adds a `MAP_FAILED → nullptr`
wrapper.) Every JIT code buffer, the dispatcher, and the fallback helpers
live in such mappings. Writing them requires the per-thread toggle:

```cpp
struct NEO98JitWriteScope {   // 0001-darwin-host.patch:171-176
  static inline thread_local unsigned Depth = 0;
  NEO98JitWriteScope() { if (Depth++ == 0) pthread_jit_write_protect_np(0); }
  ~NEO98JitWriteScope() { if (--Depth == 0) pthread_jit_write_protect_np(1); }
};
```

Used in `CompileBlock` (`0001:68-71`), `ExitFunctionLink` (`0001:96-98`,
block linking rewrites already-emitted code), `ContextImpl::ClearCodeCache`
(`0009-neo98-jit-stats.patch:41`), and from the embedder in
`InvalidateRange`/`ClearCode` (`host_fex_cpu.cpp:1091,1116`) and around
`InitCore`/`CreateThread` (`:531,539`). `VirtualProtect` is a plain
`::mprotect` (`0002:1805-1808`), but on `MAP_JIT` memory Apple refuses
`mprotect`, so the tail-guard page each code buffer ends with is instead a
`PROT_NONE` host page mapped over the tail of an over-reservation
(`0002:1810-1857`, `VirtualAllocWithTailGuard`). `MADV_DONTNEED` does not
zero on Darwin, so `VirtualDontNeed` memsets first (`0002:1796-1804`);
transparent huge pages are stubbed out (`0001:184-191`).

### 2.2 The guest-memory window (the part unique to Neo98's embedding)

Upstream FEX assumes guest memory is the host process's own mappings.
Neo98 instead gives FEX a private 4 GiB guest address space inside a
~20.5 GiB host reservation (`host_fex_cpu.cpp:46-54`):

```
ReservationBytes = 2^34 (direct view offset) + 2^32 (window) + 2×64 KiB guards
window = reservation + 64 KiB;  read/write-ok tables at +4 GiB/+8 GiB
```

- The reservation is `mmap(PROT_NONE, MAP_NORESERVE)` (`:495-496`); the two
  1-byte-per-page permission tables *inside* the window are `MAP_FIXED`
  RW mappings (`:504-507`); a dozen side tables (`pages`, `host_backed`,
  `checked`, `drops`, `host_prot`, `write_reported`, `has_side`, `emul`, …)
  are ordinary RW anonymous mappings (`:508-529`).
- Guest pages are backed in **two aliased views**: the *window* view
  (what translated code addresses via `GuestMemBase`, `state.GuestMemBase =
  window` at `:543`, patched FEX adds the base to every guest address,
  `0002-neo98-guest`) and the *direct* view at +16 GiB, always RW, used by
  the host side (decode, `Read`/`Write`, fault emulation). Aliasing is done
  with `mach_vm_remap(VM_FLAGS_FIXED|VM_FLAGS_OVERWRITE)`
  (`host_fex_cpu.cpp:626-633`, `Alias`), used by `BackPrivate` (`:635-650`)
  and `BackShared` (`:651-661`, for `MapHost` pages shared between
  processes — the DOS VM, shared sections, the TrueType machine).
  `Release` re-maps both views `PROT_NONE` (`:662-669`).
- **Rights are enforced by host page protection on the window view.**
  Host pages are 16 KiB on Apple Silicon (`host_page_bits` from
  `getpagesize()`, `:133`); a host page carries the intersection of its four
  4 KiB guest pages' rights (`HostProt`, `:686-707`), applied with
  `mprotect(WindowHost(h), …)` in `ApplyHost` (`:722-747`, mprotect at
  `:745`). The direct view is forced back to RW after aliasing (`:642,656`).
  Pages that are code-but-writable, write-watched, or mixed private/shared
  (side pages, `:678-684,793-815`) are made `PROT_NONE`/`PROT_READ` on
  purpose so the *next access faults* and the handler can drop translations
  or emulate the access (`BeforeGuestWrite`, `:2191-2217`).
- The FEX call-return stack (guest `CALL`/`RET` shadow stack) is a
  `PROT_NONE` mapping with only the middle `mprotect`ed RW, guard pages on
  both sides (`:560-568`); running off either end is a *normal* event the
  signal handler repairs by resetting x25 (see §2.3). The patch
  `0012-callret-demand-zero` exists because this stack relies on demand-zero
  anonymous pages.

### 2.3 Signal handlers: SIGSEGV/SIGBUS, ucontext surgery, instruction emulation

`GlobalInit` installs one handler for both signals and saves the previous
handlers for chaining (`host_fex_cpu.cpp:195-200`, storage `:102`):

```cpp
action.sa_sigaction = SignalHandler; action.sa_flags = SA_SIGINFO;
sigaction(SIGSEGV, &action, &previous_segv);
sigaction(SIGBUS,  &action, &previous_bus);
```

`Chain` (`:203-223`) re-invokes the previous handler, or restores `SIG_DFL`
and returns so the fault re-raises, for faults that are not FEX's.

`SignalHandler` (`:2928-2955`) then:

1. scans `live[]` for the `FexCpu` whose reservation contains the fault
   address;
2. if the fault is in a call-return stack, resets `uc->__ss.__x[25]` to the
   stack middle and returns (`:2939-2943`) — guest code switching stacks
   does this routinely;
3. otherwise calls `OnFault(address, uc)` (`:2770-2925`).

`OnFault` is the heart of the embedding. It reads the interrupted thread's
native registers from the Darwin arm64 `ucontext_t`
(`uc->uc_mcontext->__ss.__pc/__es`, `:2772-2773`; `__es.__esr` bit 6 =
write, DFSC `0x21` = unaligned, `:2774-2777`; general/NEON registers via
`Machine` at `:2253-2274`), checks `ctx->IsAddressInCodeBuffer(thread, pc)`
(`:2782`), fetches the faulting AArch64 instruction *from the host PC*,
and **emulates it in software** (`Emulate`, `:2310-2766`: unsigned/unscaled/
pre-post-indexed and register-offset loads/stores, vector forms, PRFM,
exclusives/atomics/AMO) against the guest-page rights table, advancing
`__pc += 4` on success (`:2348,2764`). Special cases:

- a store that drops the translation it is executing in (self-modifying
  code) restarts the guest instruction from its guest RIP via
  `NEO98Exit = 4` and `__pc = frame->Pointers.GuestSignal_SIGSEGV` (the
  dispatcher guard, `:2809-2831`);
- a genuinely refused access sets `fault_error`, restores the guest RIP
  with `RestoreRIPFromHostPC`, and redirects `__pc` to the same dispatcher
  guard so `ExecuteThread` returns (`EnableExitOnHLT`, `:2916-2924`);
- repeated write faults promote the host page to "checked" blocks that
  verify their own guest bytes (SMC), patches `0013`–`0015`.

Separately, FEXCore itself uses *generated* traps: the dispatcher contains
guard code (`GuestSignal_SIGSEGV` etc.) and `Trap()` (`:2019-2063`) handles
`FAULT_SIGILL` (e.g. describing `BOUND` for Delphi/Pascal code, `:2026-2042`)
and generated page-fault/GP traps (`:2050-2062`) reported through
`SynchronousFaultData`. The embedder's `Signals final : FEXCore::SignalDelegator`
(`:270-272`) is an empty stub — guest *Linux* signal delegation is unused;
all fault handling is the `sigaction` above. **No `SIGILL` handler is
installed by Neo98** (only SEGV/BUS, `:199-200`); `SIGILL` appears only as
FEXCore-internal generated-trap data (`0011-integer-divide-zero.patch:6-13`
maps the constants).

### 2.4 CPU feature detection

Neo98 constructs `FEXCore::HostFeatures` itself (`host_fex_cpu.cpp:104,173-193`)
and passes it to `CreateNewContext` (`:532`), bypassing FEXCore's own
detection. Fields are set from `sysctlbyname("hw.optional.…")` via the
`Feature()` helper (`:106-111`): CRC32, FEAT_LSE (atomics), LRCPC, LRCPC2,
AES, SHA256, PMULL, FlagM/FlagM2, FRINTTS, DotProd, FCMA, CSSC, RPRES, AFP,
I8MM (`:175-190`), plus hardcoded `DCacheLineLog2 = 6`, `SupportsPreserveAllABI = 1`,
`HostType = Wow64`, and a fake `CPUMIDRs = {0x610F0000}` (`:174,191-193`).
`SupportsCPUIndexInTPIDRRO` is *not* set, so RDTSCP's TID is constant 0
(patch `0006-cycle-counter-offset.patch:44-51`). No `machdep.cpu.features`
query exists in the Neo98 FEX path. `getpagesize()` sets `host_page_bits`
(`:133`) — 14 on Apple Silicon — which also gates the 16 KiB
`ImageDataPageSize()` optimization (`:430`).

The generated code then uses those features: e.g. LSE atomics only if
`SupportsAtomics` (`0002:518-598`), CRC32-based SMC checks (`0002:242-248`),
`mrs cntvct_el0` for RDTSC minus the embedder's pause offset
(`0006:28-31`, offset computed from `mrs cntfrq_el0` in
`host_fex_cpu.cpp:91`).

### 2.5 Threads, fibers, and the FPCR/NZCV contract

- One FEX `Context` + one FEX thread per `X86::Cpu` (`:281-284,532-538`).
  Neo98 Win32 threads are *fibers on one host thread*
  (`CONFIG_TSOENABLED/VECTORTSOENABLED/MEMCPYSETTSOENABLED = "0"`,
  `:156-160`; `ARCHITECTURE.md:54-57`), so FEX needs no cross-thread memory
  model. Thread register state is saved/restored through `CpuContext`
  (`host_fex_cpu.cpp:1611-1671`).
- `Run()` (`:1833-1942`) calls `ctx->ExecuteThread(thread)` (`:1876`) and
  loops over exit reasons: budget (1), host stop (2), x87 precision switch
  (3), SMC restart (4). Hooks (gate/range, interrupt, ports) are served
  *inside* `ExecuteThread` via the HLE syscall handler (§2.7), and a fiber
  may yield with a `Run` still open on the stack — `DetachFrame`/
  `AttachFrame` (`:2074-2109`) therefore snapshot the FEX frame state.
  TrueType-machine runs nest inside another processor's syscall handler
  (`:1842-1856`), saving/restoring the host `FPCR` around the nest with
  inline `mrs/msr fpcr` (`:1853,1935`); x87 rounding is pushed to the host
  `FPCR` the same way (`SetHostRounding`, `:1329-1332`).
- `RequestStop` from another thread pokes `NEO98Budget = -1` atomically
  (`:2116-2120`); the budget is checked by generated code at block heads.
  Code-cache synchronisation uses spinlocks on atomic words
  (`0001:41-42`) and the code-invalidation mutex around unlinking blocks
  (`host_fex_cpu.cpp:1091-1094`).

### 2.6 Hashing and code caches

- **Disk cache: not used on Darwin, by construction.** Upstream
  `CodeCache::FinalizeCodePages` remaps a staged file mapping into the code
  window with `mremap(MREMAP_FIXED|MREMAP_DONTUNMATCH…)`; the Darwin patch
  stubs it to `ENOSYS` with the comment "the disk code cache is not used in
  the spike" (`0001-darwin-host.patch:50-56`). What remains is purely
  in-memory: L1/L2 lookup caches (`CONFIG_DISABLEL2CACHE = "0"`,
  `host_fex_cpu.cpp:171`; L1 hash patched in `0016-l1-guest-page-hash`),
  shared code buffers allocated via `VirtualAlloc(Execute)` (§2.1), and
  xxhash/fmt/softfloat statically linked (`build_fex_host.py:39-42`).
  `WantsDiskCachePatching` survives only as a CRC-patching branch in SMC
  checks (`0002:244-247`).
- `FEXCore::Config::Load()` (`host_fex_cpu.cpp:136-137`) may read a config
  file/`FEX_*` env at startup; Neo98 then overrides the keys it cares about
  (`:139-171`: `IS64BIT_MODE=0`, multiblock, `MAXINST=300`, SMC mode, TSO
  off, x87 reduced precision, L2 on) and reads its own `NEO98_FEX_*` env
  vars (`MULTIBLOCK`, `MAXINST`, `SMC`, `X87`, `DEBUG`, `STATS`, …).

### 2.7 Syscalls: three distinct layers, only one of them is the kernel

1. **Guest x86 → embedder (HLE).** Translated code that hits a gate
   address, the `until` address, `IN`/`OUT`, or `INT 2Eh` exits through
   FEXCore's syscall path into Neo98's `Syscalls::HandleSyscall`
   (`host_fex_cpu.cpp:228-249,1676-1789`). No host syscall is issued; the
   handler runs as an ordinary host (here: guest-of-tl) function call from
   generated code, with guest registers in the FEX `CPUState`. The handler
   also answers `QueryGuestExecutableRange`/`MarkGuestExecutableRange`/
   `InvalidateGuestCodeRange` (`:250-268`) — it is how FEX learns a guest
   page became code and must be write-protected (§2.2).
2. **FEXCore itself → host (libSystem).** `mmap`/`munmap`/`mprotect`/
   `madvise`, `pthread_jit_write_protect_np`, `pthread_sigmask`,
   `pthread_threadid_np`, `os_sync_wait_on_address*` (the futex shim,
   `fex/darwin-compat/fex_darwin_syscall.h:34-56`), `sysctlbyname`,
   `getpagesize`, `clock_gettime` (`host_fex_cpu.cpp:1805-1807`) — all
   ordinary libSystem calls from FEXCore/host_fex code. Linux-only names
   are macro-shimmed at build time (`#define syscall fex_darwin_syscall`,
   `fex_darwin_syscall.h:74`; `SYS_rt_sigprocmask` → `pthread_sigmask`,
   `SYS_gettid` → `pthread_threadid_np`, `:57-68`). One raw `svc 0`
   (Linux `getcpu`) in generated code is patched out on Apple
   (`0001:110-115`: store 0 instead).
3. **Raw kernel traps from generated/host code:** essentially none in the
   Neo98 configuration — that is the point of layers 1–2. `fork`/`vfork`/
   `exec` are not used by FEXCore-as-embedded here (no occurrence in
   `host_fex_cpu.cpp` or the patches); process creation is Neo98's own
   `Application` logic, which never forks a FEX context.

### 2.8 Entitlements

`MAP_JIT` + writable/executable pages on Apple silicon require the host
process to carry `com.apple.security.cs.allow-jit` (and, for the unsigned
pages FEXCore allocates, `allow-unsigned-executable-memory`). Neo98.app is
sealed with exactly that (`tools/arm64_hypervisor.entitlements:5-6`,
applied in `tools/mac_app.py:424-438`, codesign at `:434-435`). This is a
property of the *host process* — under tl it would be tl's process that
needs it, and tl strips `MAP_JIT` anyway (§3).

---

## 3. What tl does today (the other side of the contract)

tl is a **same-address-space** translator: guest virtual addresses *are*
host pointers into mappings tl created in its own (x86_64) process
(`src/memory.c:147-149` comment; guest image segments mapped at their
slide-adjusted host addresses, `src/loader.c:258-273`). Consequently there
are two completely different ways guest code reaches the kernel:

- **Interpreter-executed guest code** (`src/interp.c`): every AArch64
  instruction is decoded in software. Memory access goes through
  `rd_mem`/`wr_mem` (`src/memory.c:153-177`), which binary-search the
  region registry (`in_regions`, `memory.c:125-145`) and `memcpy` —
  **protection is never checked for in-region addresses**; the registry
  entries are bare `{lo, hi}` (`src/tl.h:45-47`). Faults are only handled
  for *out-of-region* pointers, via a per-thread `sigsetjmp` armed around
  the memcpy (`memory.c:11-21,159-161`).
- **Host calls** (`src/hostcall.c`, `src/host_call.s`): when the
  interpreter's PC leaves guest regions and matches a registered import
  (`interp.c:75-92`), `host_call_dispatch` either handles the call itself
  or falls through to `tl_host_call` (`hostcall.c:729-733`), whose SysV
  trampoline executes the *native x86_64 libSystem function* in-process
  (`src/host_call.s:17-39`, `call *%r11` at `:39`). Imports are resolved by
  `dlopen("/usr/lib/libSystem.B.dylib")` + `dlsym` on the **host**
  (`hostcall.c:60-99`), with a stub returning 0 for unresolved symbols
  (`:101-105`). Because guest pointers are host VAs, most such calls
  (file I/O, malloc, `clock_gettime`, SDL, …) work unchanged.

The specific interceptions that collide with §2:

| tl behaviour | Anchor |
|---|---|
| guest `mmap`: strip `PROT_EXEC` (bit 4) and `MAP_JIT` (0x800), forward to host `mmap`, register region; `MAP_FIXED` that overlaps-but-is-not-contained in an existing region is refused `EINVAL` | `hostcall.c:576-597` (`:578-579` strips, `:580-593` guard, `:594-595` forward+register) |
| guest `munmap`: forwarded to host, registry range removed on success | `hostcall.c:602-606` |
| guest `mprotect`: **registry-only no-op, always returns 0**, host pages stay RW | `hostcall.c:598-601` |
| guest `pthread_jit_write_protect_np`: **ignored, returns 1** | `hostcall.c:607-609` |
| guest `sysctlbyname`: spoofs a few names (`hw.machine`→`"arm64"`, `hw.optional.arm64/neon/floatingpoint`→1, `hw.cputype`→`0x0100000C`), returns `ENOENT` for `hw.optional.sse*/avx*`, `machdep.cpu.*`, `kern.crypto.*`; **everything else falls through to the real host (Intel) sysctlbyname** | `hostcall.c:492-512` |
| `run_interp` installs tl's `fault_handler` for `SIGSEGV`+`SIGBUS` (`SA_SIGINFO\|SA_ONSTACK`, no altstack is ever registered) on **every** entry, discarding any previous handler | `interp.c:71-72`; handler `memory.c:15-21` (`siglongjmp` if armed, else `_exit(128+sig)`) |
| guest `sigaction`/`signal`/`sigaltstack`/`pthread_sigmask`: **no interception** — forwarded as ordinary host calls with guest-VA handler pointers and guest structs, then overwritten by the next `run_interp` entry anyway | absence in `hostcall.c` (generic fallthrough `:729-733`) |
| `MRS` returns 0 (except `TPIDR_EL0` → a fake zeroed TCB block), `MSR`/`SYS` ignored — this also swallows `DC/IC` cache ops | `interp.c:110-118` |
| raw `SVC` (macOS BSD trap): only `SYS_exit`, `SYS_read`, `SYS_write` implemented; anything else aborts the run with 126 | `interp.c:45-54,120` |
| unsupported instruction → run aborts (126); `BRK`/`HLT` likewise | `interp.c:121-122,1131-1133` |
| guest `pthread_create` → real host pthread running `guest_thread_entry` with its own fresh 8 MiB guest stack; `pthread_attr` ignored; `pthread_self` returns the host `pthread_t` | `hostcall.c:623-634,660,735-758` |
| loader maps image segments RW then `mprotect`s them to their real segment protections (**including `PROT_EXEC` on the x86 host**) — the one place real host protections are applied; interpreter writes to such pages fault in `memcpy` and hit tl's handler | `loader.c:25,269-273,362,370` |
| guest environment is copied onto the guest stack; the host `environ` is untouched, so host `getenv` (used e.g. by `ProcessCpuBackend`) sees tl's own environment | `main.c:126-144` |
| `src/vm.h` describes a designed guest-VM window with per-region protections and fault classification (`vm.h:1-8,138-143`) but is **not built** — `Makefile.am:4` compiles only `memory/loader/interp/hostcall/main.c` | `Makefile.am:4` |

Note the asymmetry: `madvise`, `mincore`, `mach_vm_remap`, `vm_protect`,
`sysctl`, `fork`/`exec*` are *not* intercepted at all and go to the host
libSystem as native calls with guest (= host) pointers. For `mach_vm_remap`
that means the host kernel really does alias tl's allocations — mechanically
workable, but tl's region registry is never told (§4, row 7).

---

## 4. Requirement table

Severity: **FATAL** = blocks FEX-under-tl outright; **HIGH** = wrong
semantics/crash on paths FEX uses routinely; **MED** = degraded or
fragile; **LOW** = works or moot under tl.

| # | FEX need (Neo98 anchor) | tl behaviour today (anchor) | Gap / severity |
|---|---|---|---|
| 1 | **Execute generated AArch64 code natively.** `ExecuteThread` jumps from the dispatcher to block entry points in code buffers (`host_fex_cpu.cpp:1876`); code buffers are `PROT_READ\|WRITE\|EXEC` + `MAP_JIT` (`0001:156-167`) | Host is x86_64; tl strips `PROT_EXEC`+`MAP_JIT` from guest `mmap` (`hostcall.c:578-579`). AArch64 bytes in an x86 page are not valid x86 code | **FATAL** — native execution is impossible on this host regardless of tl. The only interpreted path is §5 |
| 2 | **W^X toggle while writing code**: `NEO98JitWriteScope` → `pthread_jit_write_protect_np(0/1)` around compile/link/invalidate (`0001:171-176`; `host_fex_cpu.cpp:531,539,1091,1116`) | Guest call is a no-op returning 1 (`hostcall.c:607-609`); pages stay RW forever | **HIGH** for native semantics (toggle lost); conveniently harmless for the recursive-interpretation thought experiment — writes succeed as data stores |
| 3 | **20 GiB `PROT_NONE` reservation + `MAP_FIXED` sub-mappings** for window, direct view, tables (`host_fex_cpu.cpp:46-54,495-525`); tail guards `PROT_NONE` MAP_FIXED (`0002:1825-1838`) | Forwarded to host `mmap` (20 GiB VA reservation works on x86_64); tl's MAP_FIXED guard allows sub-maps contained in the registered reservation (`hostcall.c:580-593,595`) | **LOW** — this part actually works. Guard pages are real host `PROT_NONE`, but interpreted accesses to them go through `memcpy` in-region (`memory.c:157,171`) and would kill the process instead of faulting into guest code (see row 5) |
| 4 | **Per-page host protection as the rights mechanism**: `mprotect` window pages `PROT_NONE/READ/RW` per `ApplyHost` (`:722-747`), direct view RW (`:642,656`), callret guards (`:561-564`) | Guest `mprotect` is a no-op returning 0 (`hostcall.c:598-601`); registry has no prot field (`tl.h:46`); `rd_mem`/`wr_mem` never check rights (`memory.c:153-177`) | **HIGH** — guest rights are unenforced and, critically, the *faults FEX's design depends on are never generated*: allowed-but-host-refused accesses are never emulated, refused accesses silently succeed, SMC write-protection never triggers |
| 5 | **SIGSEGV/SIGBUS handler + ucontext rewrite + faulting-instruction emulation** (`:195-200,2253-2274,2310-2766,2770-2955`), chained to previous handler (`:203-223`) | tl overwrites both signals on every `run_interp` entry (`interp.c:71-72`); its handler `siglongjmp`s only when armed around an out-of-region memcpy, else `_exit(128+sig)` (`memory.c:15-21`). Guest `sigaction` is forwarded verbatim with a guest-VA handler pointer into the *x86* kernel, whose `ucontext_t` layout differs from the arm64 one FEX's `Machine` reads | **FATAL** — FEX's handler is clobbered before it can ever run; if it somehow ran, it would decode an x86 ucontext as arm64. The entire checked-access/SMC/write-watch machinery (§2.2–2.3) is dead code under tl |
| 6 | **Generated traps**: dispatcher guards, `GuestSignal_SIGSEGV` redirects, `Trap()` for SIGILL/GP/PF (`:2019-2063,2830,2923`); exit via `ret` not `hlt` when `ExitOnHLT` (`0002:298-309`) | No trap delivery to guest code exists; `BRK`/`HLT` abort the run (`interp.c:121-122`); the `ExitOnHLT` patch at least avoids literal `hlt`/`brk` in the dispatcher | **HIGH** — guest-visible trap semantics (injected #PF/#GP/#UD, single-step) cannot be delivered; FEX's `Trap()` paths become unreachable or wrong |
| 7 | **`mach_vm_remap` aliasing** window↔direct and shared `MapHost` pages (`:626-633,651-661`) | Not intercepted: generic host call (`hostcall.c:731`) to the x86_64 libSystem trap stub. Host VA identity makes it mechanically work on tl's allocations, but tl's registry is not updated for the aliasing | **MED** — likely works at the kernel level for pages tl allocated; fragile (registry/code-region bookkeeping in tl sees only the original `mmap`, `hostcall.c:595`) |
| 8 | **CPU feature detection** via `hw.optional.arm.FEAT_*` sysctls (`:106-111,175-191`) | tl spoofs 4 names and ENOENTs `machdep.cpu.*`/`sse`/`avx`; all `hw.optional.arm.*` fall through to the Intel host's real `sysctlbyname` → `ENOENT` → all features false (`hostcall.c:492-512`) | **LOW (benevolent)** — FEX generates conservative code (no LSE/AES/SHA/CRC/PMULL instructions), which happens to suit tl's interpreter. `machdep.cpu.features` is never queried by this path |
| 9 | **16 KiB host pages** on Apple Silicon (`host_page_bits=14`, `:133`; `ImageDataPageSize()=16384`, `:430`) | `getpagesize()` forwarded → 4096 on Intel → `host_page_bits=12`, `PerHost()=1`, image-data relaxation disabled (`x86_cpu.cpp:34`) | **MED** — logic falls back correctly (guest page = host page actually simplifies §2.2), but performance features and the 16 KiB assumptions in side-page code are degraded; combined with row 4's missing faults, mixed-page handling is moot anyway |
| 10 | **System registers**: `mrs cntfrq_el0` (`:91`), `mrs/msr fpcr` (`:1330-1332,1853,1935`), `mrs cntvct_el0` in generated RDTSC (`0006:30`), **NZCV live across blocks/callbacks** (`0002:701`) | `MRS`→0 (except fake `TPIDR_EL0`), `MSR` ignored (`interp.c:110-118`) | **HIGH** — RDTSC reads a frozen 0 (timing loops in guest code can hang); x87 rounding never reaches `FPCR`; NZCV spill/restore around host callbacks stores/loads 0, corrupting guest flags exactly at gate/syscall exits |
| 11 | **Threads/fibers**: one host thread per guest thread, fiber yields inside `Run`, `DetachFrame` (`:156-160,2074-2109`); `thread_local` state in FEXCore (`NEO98JitWriteScope::Depth`, `running` at `:101`) | 1:1 host pthreads with per-thread guest stacks (`hostcall.c:623-634,735-758`); `TPIDR_EL0` is a per-thread fake block (`interp.c:114`), TLV via tl's bootstrap (`hostcall.c:425-449`). Model matches (fibers are guest code, interpreted consistently) | **MED** — shape is right; TLS is emulated, `pthread_attr` ignored (`hostcall.c:625`), and nested `Run` re-entrancy (`:1842-1856`) relies on guest stack depth tl provides (8 MiB, `main.c:119-124`) |
| 12 | **libSystem syscalls from FEXCore/host_fex** (mmap/munmap/madvise/clock/pthread/os_sync futex shim) (`fex_darwin_syscall.h:30-74`; `host_fex_cpu.cpp` passim) | Generic fallthrough executes the native x86_64 libSystem function in-process (`hostcall.c:729-733`; `host_call.s:39`). Same-process VA identity makes arguments/results line up | **LOW** for libSystem calls — this layer genuinely works. **HIGH** for raw `SVC`: only SYS_exit/read/write (`interp.c:45-54`); the one generated `svc 0` is patched out on Apple (`0001:110-115`), but any other raw trap in generated code aborts (126) |
| 13 | **Disk code cache / hashing** — upstream disk cache disabled on Darwin (`0001:50-56`); in-memory L1/L2 + xxhash/fmt static (`build_fex_host.py:39-43`) | No `mremap` symbol exists on Darwin for the guest binary to call (and the call site is patched out); file I/O would be forwarded to the host FS anyway | **LOW** — nothing to do; FEX-as-built needs no on-disk cache under tl |
| 14 | **`fork`/`vfork`/`exec`** — not used by the embedded FEX path (§2.7) | Not intercepted: generic host calls would fork *tl itself* (interpreter state, regions) or exec an arm64 Mach-O on Intel (fails) | **LOW for FEX** (not a requirement); would matter for Neo98 features that spawn helpers (dock helper, setup) — outside this audit |
| 15 | **`allow-jit` entitlement** in host process (`arm64_hypervisor.entitlements:5-6`; `mac_app.py:434-435`) | tl ignores guest code signatures/entitlements entirely (no CS check in `loader.c`); tl strips `MAP_JIT` (`hostcall.c:579`); Intel host needs no such entitlement for RWX | **LOW (moot under tl)** — required for native Apple-Silicon execution, irrelevant here because row 1 already forbids native execution |
| 16 | **Config load / env**: `Config::Initialize/Load` (`:136-137`), `NEO98_FEX_*` getenvs (`:123,143-167,1800,2844,2880`) | Host `getenv`/file I/O forwarded with tl's own environment (`main.c:126-144` copies environ to the guest stack but leaves host environ intact) | **LOW** — `NEO98_CPU=unicorn` set for tl-run reaches guest `getenv` correctly; FEX config files would be read from the host FS (harmless) |

---

## 5. Could FEX run under tl by recursive interpretation?

The seductive argument: tl already interprets AArch64, FEX emits AArch64,
so tl could simply *decode the JIT output* the way it decodes Neo98's own
code. Control flow survives the trick better than one might expect, because
everything is in one address space: FEXCore's dispatcher and callback
pointers are guest VAs, `ExecuteThread` is ordinary guest code, and a
`BLR` from generated code to the syscall/gate handler is just a branch to
another guest region that `run_interp` will happily decode
(`interp.c:75-92`), with `LR` chaining back into the code buffer. The
`ExitOnHLT` patch (`0002:298-309`) even replaces the dispatcher's
`hlt`/`brk` exits with `ret`, which the interpreter handles.

It still does not work, for reasons that are structural, not tuning:

1. **Row 4+5 (fatal):** FEX's memory-rights enforcement *is* host page
   faults. Under tl there are none for in-region accesses and the handler
   that would emulate them is overwritten. Wrong-rights accesses succeed
   silently; write-to-code (SMC) detection, write watches (`WatchWrites`,
   `host_fex_cpu.cpp:2153-2178`), and the call-return-stack repair
   (`:2939-2943`) never trigger. Checked-block SMC (`0013`–`0015`) replaces
   *some* of this with in-code CRC checks — those at least are plain
   arithmetic on guest bytes and would run — but the default unchecked
   path (`NEO98_FEX_SMC` mtrack/full are opt-in, `:154-155`) relies on
   faults.
2. **Row 10 (fatal-ish):** `MRS NZCV` spill/restore at every host-callback
   boundary returns/stores 0 (`interp.c:110-118`), while the *same* blocks
   keep guest flags in host NZCV between instructions (`0002:701`).
   Flags are therefore corrupt after the first gate/syscall/budget exit.
   Likewise `CNTVCT_EL0` ≡ 0 freezes RDTSC, and `FPCR` writes vanish.
3. **ISA coverage (high):** tl's ASIMD implementation is a subset
   (`interp.c:358-699`); instructions FEX emits even with all
   `hw.optional` features off (row 8) include forms tl sends to `undef:`
   (abort, `interp.c:1131-1133`) — e.g. CRC32 (`crc32b/h/w/x`, emitted when
   `SupportsCRC`, `0002:242`), AES/SHA three-same ops, `LDXP/STXP` pairs
   (`interp.c:817-822` explicitly `goto undef`), PRFM in the main
   load/store path. Each is a hard stop, not a fallback.
4. **Native-stack assumptions:** generated code and the dispatcher use the
   *host* stack pointer for host-callback ABI and the separate callret
   stack for guest returns (`host_fex_cpu.cpp:558-568,1876`). Under
   interpretation both must be guest-stack regions with exactly the
   layout/alignment the code expects; Neo98's fibers already keep `Run`
   open across yields (`DetachFrame`, `:2074-2109`), multiplying the
   states tl would have to mirror.
5. **Performance:** every x86 guest instruction becomes ~10–100 generated
   AArch64 instructions, each decoded by a large switch with a binary
   region search per access (`interp.c:104`, `memory.c:125-145`). Even the
   parts that worked would run orders of magnitude slower than
   Unicorn-under-tl, for zero benefit — FEX's advantage is native speed,
   which is precisely what tl cannot provide.

Making recursive interpretation work would require, in tl: per-region
protection tracking and enforcement in `rd_mem`/`wr_mem`; a synthesized
arm64-ucontext fault-delivery protocol that calls the *guest* SIGSEGV/
SIGBUS handlers (instead of overwriting them) with faithful `__ss/__es/__ns`
state; `MRS/MSR` emulation for `NZCV`, `FPCR/FPSR`, `CNTVCT_EL0`,
`CNTFRQ_EL0`, `TPIDRRO_EL0`; and closure of the ASIMD/atomic ISA gaps
above. That is a new FEX-specific subsystem in tl, larger than the Unicorn
path by an order of magnitude — and the result would still be the slowest
way to run the guest.

**Is there a supported no-JIT/interpreter mode in FEX-as-built-by-Neo98?
No.** The build explicitly disables the VIXL simulator
(`build_fex_host.py:51`), `host_fex_cpu.cpp` always creates a native
context (`:532`) and calls `ExecuteThread` (`:1876`), and no config knob
in `GlobalInit` (`:127-201`) selects an interpreter core. Upstream FEXCore
does contain an interpreter *backend* and the VIXL simulator can execute
generated AArch64 without native pages — but Neo98's patches (signal-driven
window emulation, ucontext rewriting, checked accesses) are written against
native execution throughout, so neither upstream mode is reachable by an
env var or config flag in this tree.

---

## 6. Recommendation

**Run Neo98 under tl with the Unicorn backend: `NEO98_CPU=unicorn`.**

- It is the documented, supported switch (`docs/BUILDING.md:55-57`,
  `src/x86_cpu.cpp:181-183`, `src/x86_cpu.h:337-342`), reached without
  recompiling Neo98, and it is the backend Neo98 already requires for all
  16-bit code (`src/ne_loader.cpp:1579`) — so FEX-under-tl would not even
  avoid the Unicorn-under-tl problem, it would add FEX's on top and force
  the dual-engine wrapper (`x86_app.cpp:3828`).
- Unicorn/QEMU-TCG checks guest page rights *in generated code* rather
  than via host faults, needs no `MAP_JIT`/W^X toggle, no `ucontext`
  surgery, no `mach_vm_remap` aliasing, and no `SIGSEGV` handler of its
  own — every FATAL/HIGH row in §4 except the shared `MRS`-zeroing one
  (row 10) is FEX-specific. The remaining Unicorn-under-tl gaps (TCG
  loop-exit `sigsetjmp` path, `MRS/MSR NZCV` in emitted code) are small,
  localized tl fixes; see `agents-neo98/04-unicorn-backend.md` for the
  full list and the expected (slow) performance envelope.
- Caveats to carry into that work:
  - **Saved states still force FEX.** State restore hardcodes
    `CpuBackend::Fex` for Win32 and TrueType parts
    (`src/x86_state_machine.cpp:963,1258`, and `:1114` for validation), so
    a state saved from a FEX run cannot be restored in a
    `NEO98_CPU=unicorn` tl session (it will fail with `CpuError::Arch` on
    a `NEO98_WITH_FEX=0` build). Fresh sessions are unaffected.
  - **Which Unicorn?** If tl loads Neo98's bundled *arm64* `libunicorn`
    as a guest library, its TCG output faces the same
    recursive-interpretation question as §5, minus the fault machinery —
    consistent pointer world, needs the §5.3 ISA fixes where hit. If tl
    instead `dlopen`s a host x86_64 libunicorn, TCG runs natively at
    speed, but tl must then trampoline the `uc_hook_add` callbacks
    (`src/x86_cpu_unicorn.cpp:523-591`), which are guest-VA function
    pointers a native Unicorn would call directly — today tl has no
    `uc_*` interception at all (grep: no matches in `hostcall.c`).
  - A `NEO98_WITH_FEX=0` build (`native_app.py:305`) is the cleaner
    long-term artifact for tl (no dead FEX code, Unicorn is the default),
    subject to the state-restore caveat above.

Do not spend tl effort on FEX: there is no configuration in which its JIT
executes on this host, no supported interpreter mode in Neo98's build, and
the tl surgery required (§5) buys the slowest possible version of a backend
whose only advantage — native speed — is unattainable here.
