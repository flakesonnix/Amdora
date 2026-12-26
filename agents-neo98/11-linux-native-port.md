# Agent 11 — Port Neo98's Linux-native CPU backend to macOS Intel? Assessment

Host: Intel i7-9750H, macOS 15.8.5 (24H350), x86_64. Sources read-only at
`/tmp/neo98`; probes in `/tmp/neo98-a11/` (own scratch). Amdora `tl` at
`TranslationLayer/src/` (`interp.c` arm64 interpreter).

## Verdict

**NO-GO for the Darwin native port as the primary strategy. GO for UTM/Linux-VM route now.**

The port is *mechanically possible* on Darwin — I proved compat-mode entry,
`i386_set_ldt`, low-4 GiB mapping (with linker tricks), and GS-base restore
all work on this machine (§3). It is not impossible, as a first glance at
"no `modify_ldt`, no WRFSBASE" suggests. But it is a 4–6 month, private-API
dependent rewrite of the most delicate asm in Neo98, it loses RDTSC/CPUID
trap fidelity, and it still needs a whole x86_64-Mach-O Neo98 app build
around it. The UTM route (already installed) gets the *same* Linux native
backend running at near-native speed in **days, with zero Neo98 code
changes**. The `tl` route (arm64 FEX output interpreted) remains a research
track only: double translation plus the FEX-under-interpreter walls in
agent 01 (`01-release-dmg.md:372-385`).

Ranking for running Neo98 x86 guest code on this Mac:

```
Darwin-direct (hypothetical) ≈ Linux-direct bare metal
  > Neo98-Linux inside UTM VM (HVF)          ~70–90% of bare metal, days of work
  > ptrace-mode inside VM                    (fallback if FSGSBASE absent in VM)
  > Unicorn TCG (Neo98 macOS build, x86_64 slice would need building)
  >> tl interpreting FEX JIT output          (agent 01: signal/atomics walls)
  >> tl interpreting Unicorn                 (doubly interpreted)
```

---

## 1. How the Linux-native backend works (evidence)

Two modes behind one `X86::Cpu` interface (`src/x86_cpu.h:94-96`:
"direct compatibility-mode execution in the host process, or ptrace
execution for comparison and sanitizer builds"). Selection
`NEO98_NATIVE_MODE=direct|ptrace`, direct default, ptrace forced under ASan
(`tools/host_native_cpu.cpp:1615-1634`); both test matrices in
`CMakeLists.txt:19-27`. The root `CMakeLists.txt:3-5` hard-fails non-Linux.

### 1.1 Segments: lazy translation into the host LDT — not software emulation

Guest Win98 GDT/LDT descriptors are *copied into the process LDT* with
`SYS_modify_ldt, 0x11` (`host_native_cpu.cpp:778`, clearing at `:801`;
direct mode locally at `tools/host_direct_cpu.inc:194,489-508`):

- Guest **GDT** descriptors → upper half of Linux LDT (slots 4096+):
  `slot = index + ((value & 4) ? 0 : 4096)` (`host_native_cpu.cpp:763-765`),
  raw descriptor fields unpacked into `user_desc` (`:767-778`).
- Guest **LDT** descriptors → lower half, synced lazily with a snapshot
  compare (`:782-812`; direct: `host_direct_cpu.inc:799-847`,
  shared-arena comments `:82-89`).
- Null/flat fallbacks return Linux selectors `0x23` (code) / `0x2b` (data)
  (`host_native_cpu.cpp:757,761`); `PrepareRegisters` translates every
  segment register per entry (`:813-848`, incl. FS/GS base from LDT copy
  `:838-843`); `ApplyRegisters` translates back (`:863-876`);
  `GuestSelector` hides the translation from guest `mov seg,reg` reads
  (`:1088-1092`).
- Ptrace mode: one LDT per forked child. Direct mode: one host-process LDT
  shared by all `DirectCpu`s, currently-owned guest wins
  (`host_direct_cpu.inc:71-89,187-201,770-786`).

### 1.2 Address space: guest mapped at its own low addresses, two views of one file

- One 4 GiB `memfd_create` file (`host_native_cpu.cpp:1040-1044`);
  ptrace child `munmap`s `0x10000..4GiB` then maps guest there
  (`:1074`); host maps the same file at a high shadow address.
- Direct mode: arena reserves `0x10000 .. 4GiB` `PROT_NONE|MAP_FIXED_NOREPLACE`
  (`host_direct_cpu.inc:128-129`), bridge/gates at `0xfff00000` (`:4-8,145-171`),
  per-processor `MapLow/Layout/Activate` remap runs between processes
  (`:565-764`). Guest therefore executes with **linear addresses = guest
  VAs** — the flat GDT descriptors (base 0) work unmodified.
- `x86_address_space.cpp` is **not** part of this design: it is the
  `CpuBackend::None` memory-only model (software page tables over
  `calloc` blocks, `:108-120`, backend enum `:48`). It needs no porting
  and proves nothing about segments.

### 1.3 Entry: `iretq` into compat mode

`tools/direct_bridge.S:29-50` pushes SS/ESP/flags/CS/EIP and `iretq`s;
host FS/GS bases (`rdfsbase/rdgsbase` `:15-18`), segment regs, flags and
`fxsave64` state are saved first (`:8-26`). Gate fragment copied below
4 GiB (`:55-92`). This is real hardware 32/16-bit execution, including
segment limits — no instruction translation in the fast path.

### 1.4 Syscall / gate interception (three mechanisms)

1. **API gates**: HLT (`0xF4`) bytes in the gate range are overwritten with
   a far call `9A … CS=0x33` to the bridge (`host_direct_cpu.inc:543-549`),
   or a 16-bit far jump to per-slot stubs (`:158-169,538-541`); bridge
   sets event 1/4 and jumps back to C++ (`direct_bridge.S:60-90`).
2. **Guest `syscall` instruction**: Linux `PR_SET_SYSCALL_USER_DISPATCH`
   with RIP threshold at 4 GiB (`host_direct_cpu.inc:288-293`) → `SIGSYS`
   → interrupt hook `0x80` (`:1448-1454`). Ptrace mode uses
   `PTRACE_SYSEMU` → `SIGTRAP|0x80` (`host_native_cpu.cpp:1383,1401-1407`).
3. **Host ops on guest memory** (mmap/mprotect/modify_ldt): injected
   syscalls into the stopped child in ptrace mode (`:253-274`), plain
   local syscalls in direct mode.

### 1.5 Signals

Direct: `sigaction` for `SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGTRAP/SIGSYS` +
RT signal (`host_direct_cpu.inc:172-182`). The asm trampoline
`neo98_direct_signal` (`direct_bridge.S:132-204`) restores host
segment/TLS state (`wrfsbase/wrgsbase` `:173-176`) *before* calling C;
the C handler rewrites the ucontext to redirect RIP to
`neo98_direct_finish` with `CSGSFS=0x33|…` (`host_direct_cpu.inc:388-419`),
harvesting `REG_TRAPNO/REG_ERR` (`:407-408`) — Linux-specific struct
asserted in `tools/direct_bridge.h:49-50`. Run loop then dispatches:
`SIGSYS`→int 0x80, `SIGTRAP`→trace/int3, `SIGILL`→3DNow! emulation or
error, `SIGFPE`→int 0, trap 14→page-fault kinds/write-watch/device
decode, trap≠14→software-decode segment/port/clock/cpuid, skip CLI/STI,
deliver `INT n`/trap (`host_direct_cpu.inc:1429-1535`; ptrace twin at
`host_native_cpu.cpp:1393-1491`, `HardwareFault` via altstack ucontext
`:880-892`).

### 1.6 Traps that only Linux provides

- **RDTSC/CPUID**: `prctl(PR_SET_TSC, PR_TSC_SIGSEGV)` +
  `arch_prctl(ARCH_SET_CPUID)` (`host_native_cpu.cpp:58-69`); host-side
  traps emulated with real values (`host_direct_cpu.inc:346-384`),
  guest-side masked to Win98-era leaves/clock
  (`CpuidInstruction host_native_cpu.cpp:510-536`,
  `ClockInstruction :537-551`).
- **Time slice**: `timer_create(SIGEV_THREAD_ID)` RT signal
  (`host_direct_cpu.inc:281-310`).
- **FSGSBASE requirement**: `getauxval(AT_HWCAP2) & HWCAP2_FSGSBASE`
  gate (`:126-127`); README/BUILDING require kernel ≥5.11 for SUD
  (`README.md:41`, `docs/BUILDING.md:152-155`).

Software-decoded instructions (portable C++, shared by both modes):
segment loads, port I/O, SMSW, `EnterWin16` RETF, CLI/STI-on-GP, MMIO
`DeviceInstruction`, 3DNow! (`host_native_cpu.cpp:301-1004`).

---

## 2. What Darwin gives / refuses (probed on this machine, /tmp/neo98-a11)

| Primitive | Linux (Neo98 uses) | Darwin 15.8.5 x86_64 on this i7-9750H | Probe |
|---|---|---|---|
| FSGSBASE | `rdfsbase/wrfsbase` when HWCAP2 says so | CPUID leaf7 EBX bit0 = 1, but `rdfsbase`/`wrfsbase` → **SIGILL** (CR4.FSGSBASE off) | `cpu.c`, `fsgs.c` (exit 132), `probe.c` stages 1–2 sig 4 |
| LDT | `modify_ldt(0x11)` 8192 entries | No `modify_ldt`/`set_thread_area`; **`i386_set_ldt/i386_get_ldt` work from 64-bit** (return index; descriptor incl. non-zero base stored verbatim; `lar` reads it back) | `ldt2.c`, `iret.c`, `basechk.c` |
| Compat entry | `iretq` to LDT CS | **Works**: `iretq` to LDT CS (base 0) at low EIP executed 32-bit `mov $0x11223344,%eax; int3`; handler saw `rip=0x20000006 cs=0x1f rax=11223344 trap=3` | `iret4.c` (linked `-pagezero_size 0x10000`) |
| Non-zero CS base | Win16 segments rely on it | Descriptor accepted by `set_ldt`, but my entry probes faulted #GP (rip=selector) — **unverified/likely unsupported**; Wine always uses CS base=NULL (below) | `base16.c` mode 0 |
| 16-bit CS | Win16 segmented code | Descriptor accepted (opsz=0); entry + signal delivery worked once SS flat with valid low ESP (#PF delivered normally) | `base16.c` mode 1 (fixed) |
| Low <4 GiB mappings | `mmap(MAP_FIXED)` at 0x10000, bridge at 0xfff00000 | Default `__PAGEZERO` (4 GiB) blocks all: `MAP_FIXED` ENOMEM / Mach `VM_FLAGS_FIXED` invalid addr / `MAP_32BIT` ENOMEM. **With `-pagezero_size 0x10000`: hints honored everywhere, `MAP_32BIT`→0x85aa000, `MAP_FIXED` at 0x40000000/0xfff00000 OK**; 0x10000 still ENOMEM (dyld/libSystem early low allocs) | `lowmap.c`, `map32.c`, `lowfixed_pz`, `map32b.c` |
| GS base (host TLS) | `wrgsbase` | No WRGSBASE. Mach `x86_THREAD_FULL_STATE64` exposes `gsbase` (not fsbase — Darwin TLS is GS). `_thread_set_tsd_base` **is exported** by `libsystem_kernel.dylib` (`nm -U` … `T __thread_set_tsd_base`) | `gsbase.c`, SDK `mach/i386/_structs.h:779,789` |
| Syscall dispatch | `PR_SET_SYSCALL_USER_DISPATCH` → SIGSYS | None. Compat-mode `syscall`/`int 80` → #UD/#GP-class exception (XNU ldt test point 4) — usable as int-0x80 trap if decode distinguishes it from genuine #UD | XNU test (below) |
| RDTSC/CPUID traps | `PR_SET_TSC`, CPUID faulting | None. Guest would execute real `rdtsc/cpuide`; Neo98's pre-entry software decode only catches them in stepped/budget runs | — |
| ptrace | `PTRACE_SYSEMU*`, `SETREGS` w/ segments | BSD ptrace subset only; debug via Mach `thread_set_state`/exception ports instead | — |
| memfd / punch-hole | `memfd_create`, `fallocate(PUNCH_HOLE)` | No memfd (use `shm_open` named objects); no punch-hole (Neo98 already has `zero_on_map` memset fallback `host_native_cpu.cpp:1236-1239`) | SDK |
| Per-thread CPU timer | `timer_create(SIGEV_THREAD_ID)` | None equivalent; `setitimer(ITIMER_VIRTUAL)` process-wide is the substitute (Neo98 fibers are co-operative on one host thread, so tolerable) | — |

### The Wine/XNU recipe (the "trick")

This is a solved problem in production, and the solution is exactly the
shape Neo98-direct already has:

- **XNU's own `tests/ldt.c`** documents the contract: (1) all compat
  code/data/stack must live in low 4 GiB; (2) segments via
  `i386_set_ldt` (user 32-bit only, no 64-bit code segments);
  (3) far-call/iret trampoline from a low stack; (4) compat syscalls
  unsupported → invalid-opcode; (5) restore GSbase via the mdep
  `_thread_set_tsd_base()`; signals then carry a *"full"* mcontext
  (`mcsize` distinguishes flavors; includes DS/ES/SS/GSBASE).
- **Wine WoW64 on macOS** (Shanks patch series 2022, in current Wine):
  `i386_set_ldt` CS32 with **base=NULL, limit=-1** + FS32 with
  base=TEB32; a Mach-O **zerofill section reserving the low 8 GiB** in
  the preloader executable so dyld/libSystem (which since Ventura/
  Monterey allocate/fragment low memory before `main`) cannot steal it;
  GSbase swap via `_thread_set_tsd_base`; signal code branches on
  `uc_mcsize` for full-mcontext offsets. CrossOver ships this.
- **DOSEMU2**: Linux-only (vm86/KVM/`modify_ldt`); no macOS native path
  exists to copy.

So the pattern is proven, but every load-bearing piece is private or
linker-level: `__PAGEZERO` surgery or a zerofill reserve baked into the
main executable, `_thread_set_tsd_base` SPI, mcsize-dependent mcontext
parsing. It survives in Wine because Wine's preloader *is* the main
executable entry point; Neo98's macOS app (built by `neo98.py`, arm64
+FEX-oriented, `tools/native_app.py:77,146`) would need its entry,
linker flags and codesign story reworked accordingly.

---

## 3. Port sketch (direct mode only; drop ptrace mode)

| Linux piece | Darwin replacement | Size/risk |
|---|---|---|
| `direct_bridge.S` (ELF, `@PLT`, `syscall 186` gettid, REG_CSGSFS offset assert `direct_bridge.h:49-50`) | Mach-O asm (underscore symbols, no `.type/.note`), Darwin mcontext/full-flavor offsets, GSbase save via `%gs:0` read + restore via `_thread_set_tsd_base`, tid via `mach_thread_self` | The delicate part; signal return into 64-bit `finish` must rewrite `__ss.__rip/__cs` and let kernel restore host GS |
| Arena low-4 GiB reserve + bridge at 0xfff00000 (`host_direct_cpu.inc:128-171`) | Link main exec with small `__PAGEZERO` *and/or* Wine-style zerofill reserve; reserve `PROT_NONE` at earliest ctor; verify dyld doesn't fragment (Wine needed preloader for this) | Fragility = top risk; 0x10000 already occupied on this OS |
| `Selector/SyncLdt/SyncGdt` → `SYS_modify_ldt` | `i386_set_ldt` with raw descriptor bits; Darwin validates (DPL3 user segs, no SZ_64) — guest descriptors that fail validation need mapping/filtering; semantics of start_sel (index vs selector) differ from Linux | Medium; Wine's `ldt_make_entry/set_entry` is the reference |
| memfd backing ×2 views | `shm_open`/`shm_unlink` fd + `MAP_SHARED` (guest low + host shadow); gate overlay file likewise | Easy |
| SUD SIGSYS for guest `syscall` | Catch compat #UD, decode opcode at RIP (`syscall`/`sysenter`/`int 0x80`) → interrupt 0x80; genuine #UD → SIGILL path (3DNow! check first, as now) | Easy–medium |
| `PR_SET_TSC` / CPUID faulting | **No equivalent.** Accept real RDTSC (CounterPause accounting lost) and real CPUID in fast runs; keep software decode for stepped runs. Programs of the era that misread modern CPUID leaves (the Expendable/FEMMS case, `host_native_cpu.cpp:525-532`) may break | Semantic loss, unfixable short of binary instrumentation |
| `timer_create(SIGEV_THREAD_ID)` | `setitimer`/`SIGVTALRM` or watchdog `pthread_kill`; rework `want_slice` logic | Medium |
| Win16 segment bases (non-zero CS) | My probe could not enter a non-zero-base CS cleanly. **Recommended hybrid:** keep 32-bit flat on direct, run 16-bit on Unicorn via existing dual backend (`src/x86_cpu.h:343-348` `CreateDualCpu` — same split Neo98-mac uses today, `ARCHITECTURE.md:18-20`) | Avoids the riskiest hardware question |
| Ptrace mode | Drop. Exists on Linux for ASan/comparison (`host_native_cpu.cpp:1620-1626`) | Saves the largest rewrite |
| Whole-app build | x86_64 Mach-O Neo98 (Metal/AppKit/SDL host code compiled for Intel), pagezero/zerofill in *main executable*, entitlements/codesign re-check | Separate workstream, overlaps backend |

Shared portable core (no change): all the software instruction decoders,
page-rights bookkeeping, `Activate` run-diff logic, fiber/context
plumbing in `host_direct_cpu.inc`/`host_native_cpu.cpp` above the syscall
seam. Of ~3,200 lines in the two native files, roughly the decode/logic
half ports as-is; the seam (syscalls, signals, asm, timers, auxv) is
rewritten.

## 4. Effort estimate

| Milestone | Estimate | Notes |
|---|---|---|
| Prototype: bridge round-trip (gate far-call + fault + finish) + flat 32-bit run, cf. `tools/test_direct_bridge.cpp` (41 lines) | **2–4 weeks** | Kill criteria below; proves pagezero + GSbase + full-mcontext in one binary |
| Direct backend parity (LDT/GDT sync, arena remap over shm, gates incl. Gate16, write-watch, device decode, DetachFrame/fibers, timer redesign) | **+2–4 months** | Test corpus: `test_native_cpu.cpp` 616 + `test_cpu_switch.cpp` 590 + `test_direct_yield/self_patch/nested` ≈1,600 lines must pass in direct mode |
| Win16 via Unicorn dual-backend integration | +2–4 weeks | If non-zero CS entry later proves out, direct-16-bit is a bonus, not a plan |
| shippable x86_64 Mach-O Neo98.app (host build, pagezero/zerofill, signing) | +1–2 months (overlaps) | `neo98.py` mac target currently assumes Apple-Silicon+FEX |
| **Total to dogfoodable** | **≈4–6 months** | Parity incl. full test suite: 6+ months |

Top risks, in order: (1) low-4 GiB reservation surviving dyld/libSystem
+ codesign across macOS point releases (Wine needed a preloader);
(2) private `_thread_set_tsd_base` + full-mcontext offsets changing;
(3) Darwin descriptor validation rejecting real Win98 GDT/LDT entries;
(4) CPUID/RDTSC fidelity regressions with no trap mechanism;
(5) zerofill/pagezero interactions with hardened runtime/notarization
for a distributed .app (dev builds fine).

**Prototype kill criteria (week 1–2):** if (a) low reserve can't be held
in a Neo98-sized binary, or (b) signal trampoline can't reliably return
to 64-bit host code with TLS intact under load, or (c) gate round-trip
through a real Win98 DLL entry faults — stop; the VM route already won.

## 5. VM / container route (the alternative that already works)

Presence check on this machine (verified):

- `docker`, `colima`, `lima`, `podman`, `qemu-system-x86_64`,
  `limactl`: **all absent** (`which`). Homebrew present
  (`/usr/local/bin/brew`) so anything is installable, but nothing to use today.
- **UTM 5.0.9.app installed** (`/Applications/UTM.app`, universal;
  `Contents/Frameworks/qemu-x86_64-softmmu.framework` = QEMU-as-library,
  not a CLI binary; `utmctl` exists but errors OSStatus -1743 in this
  non-GUI session). No VM bundles under
  `~/Library/Containers/com.utmapp.UTM/Data/Documents/Public` (README only).
- XQuartz absent (`/opt/X11/bin` missing). Disk 1.8 TiB free; 12 threads.

**UTM route (recommended, days):** create an x86_64 Linux VM (Ubuntu
24.04 per `docs/BUILDING.md:154-155`) — on Intel, UTM uses
Hypervisor.framework, so the guest runs near-native. Inside: apt deps
from `BUILDING.md:160-165`, then `python3 neo98.py app --target linux-x64`
or the released `Neo98-x86_64.AppImage` (`README.md:68-76`, tarball
variant if FUSE is unwelcome). Requirements translate cleanly:

- Kernel ≥5.11 for Syscall User Dispatch (`README.md:41`) — any current
  Ubuntu guest qualifies. FSGSBASE hardware bit must be passed through
  (select host-passthrough CPU model in UTM; if absent,
  `NEO98_NATIVE_MODE=ptrace` is the slower fallback — direct mode has no
  automatic fallback, `host_native_cpu.cpp:1615-1634`).
- Display: GTK+SDL2 under X11/XWayland **inside the guest**
  (`README.md:41`, `BUILDING.md:168`); UTM's emulated display shows the
  guest desktop — no XQuartz needed. Start with `--gpu none` (2D);
  guest Vulkan 3D over virgl/llvmpipe is possible but fiddly, and UTM's
  Intel-host frameworks (MoltenVK/epoxy/virgl present in the bundle)
  help only the virgl path.
- Drive C:/files: share a host folder into the guest (SPICE/virtio-fs);
  Neo98 treats drive C: as a plain folder either way. Sound via guest
  PulseAudio→UTM. Headless test runs: `xvfb-run` + SDL dummy drivers
  (the CI pattern, `.github/workflows/ci.yml:32-33`).

Expected performance: HVF overhead is a few percent for CPU-bound work;
Neo98's direct backend in-guest then runs guest code at hardware speed
with gate exits on API calls — i.e. close to bare-metal Linux-direct,
far ahead of any interpreter. Costs are integration polish (window
management, clipboard, seamless mode) rather than speed.

**Container route (not recommended):** on macOS a container still needs
a Linux VM underneath (colima/lima + QEMU), *plus* `--privileged`/seccomp
relief for `modify_ldt`/ptrace/SUD, plus XQuartz install + `DISPLAY`
forwarding for the X11 requirement, plus AppImage/FUSE handling. Every
one of those is a failure mode the full VM doesn't have, for zero
performance gain on Intel (HVF accel availability in lima/colima's QEMU
on Intel is itself a check-item; UTM is the known-good path here).

## 6. vs the `tl` route

`tl` is a decode-per-instruction AArch64 interpreter
(`src/interp.c:69-…`, `while(1)` + switch decode, `rd_mem` per insn).
Running Neo98 through it means **two** translations: x86→ARM64 JIT code
(FEX, per `01-release-dmg.md:206-213,372-385`) then ARM64-by-interpreter —
with FEX's SignalDelegator guest-signal machinery and atomic expectations
already flagged as walls in agent 01, independent of speed. Even ignoring
correctness, a C switch-loop interpreter typically sustains tens of MIPS,
while direct/VM execution lets the i7 retire billions of guest
instructions per second between API gates. Win98-era *desktop* programs
may tolerate the interpreter; Neo98's showcase workload (software-rendered
3D, `ARCHITECTURE.md:102-107` games) will not. `tl` remains the right tool
for the arm64-guest purpose it was built for; it is the wrong engine for
Neo98's x86 guest on an Intel host that can simply *run* x86.

---

## Appendix — probe artifacts (`/tmp/neo98-a11/`)

`cpu.c` (FSGSBASE CPUID bit=1), `fsgs.c`/`probe.c` (rdfsbase SIGILL),
`lowmap.c`/`lowfixed.c`/`map32.c`/`map32b.c` (low mapping refused;
`-pagezero_size 0x10000` variants succeed ≥0x100000-ish, 0x10000 still
ENOMEM), `ldt2.c`/`basechk.c` (`i386_set_ldt` indices + readback),
`iret.c`/`iret3.c` (ambiguous first probes), `iret4.c` (**clean compat
entry proof**: rax=0x11223344, cs=0x1f, trap=3), `base16.c` (non-zero CS
base #GP; 16-bit CS accepted, delivery OK with flat SS), `sigctl.c`
(signal-handler controls), `gsbase.c` (`_thread_set_tsd_base` link/SPI).
Rebuild pattern: `clang -pagezero_size 0x10000 -o probe probe.c && ./probe`.
