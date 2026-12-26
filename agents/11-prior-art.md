# 11 — Prior art: running arm64 Mach-O on an Intel Mac

> Agent 11/20 research note. Question: what already exists that could legally
> and practically be reused **on an Intel (x86-64) Mac** to run **arm64 Mach-O
> command-line apps**, and why GUI `.app` bundles are not a realistic target.
> Research from project documentation/source (Oct–Dec 2026 checks) plus
> general knowledge. This is engineering research, **not legal advice** —
> licences below must be verified per-file before anything ships.

## TL;DR verdict

| Prior art | Direction / host | Reusable here? | Verdict for this project |
|---|---|---|---|
| **Apple Rosetta 2** | x86-64 → arm64, on Apple silicon only | **No** | Closed, kernel/Secure-Enclave-integrated, wrong direction, no artefacts you may copy. Useful only as a *design reference* for what a real translator must handle. |
| **QEMU `linux-user` / `bsd-user`** | Foreign CPU → Linux/FreeBSD userland | **Engine yes, OS layer no** | TCG CPU JIT + user-mode process/signal/thread infrastructure is the best reusable skeleton (mostly GPLv2; TCG core is largely BSD/MIT per-file — audit). There is **no maintained upstream `darwin-user`** in current QEMU. The Mach-O loader and Darwin syscall translation would be written by us. |
| **QEMU softmmu + UTM** | Full-system VM | **Hypervisor path: no. Emulation path: research only** | Apple's Hypervisor/Virtualization frameworks are same-ISA only: an Intel Mac cannot virtualise arm64. QEMU TCG *can* emulate an arm64 guest (e.g. arm64 Linux, slowly), but booting arm64 macOS that way is experimental research, not a product path. UTM is just a QEMU front-end. |
| **Unicorn Engine** | CPU-only JIT library (QEMU-derived) | **Yes, for prototypes** | GPLv2. Great for a proof-of-concept (load a snippet/static binary, hook `svc` syscalls). No loader, no OS, no threads/signals model — all of that is on us, and its API is a poor fit for a full process emulator. |
| **Capstone** | Disassembler | **Yes** | BSD-3-Clause. Trivial to reuse for logging/debugging/JIT analysis. Executing nothing, it solves nothing by itself. |
| **Darling** | macOS-on-**Linux** compat layer | **Concepts/tests yes, code barely** | GPLv3. The most complete open-source reimplementation of Mach/dyld/libSystem semantics, but its host layer is Linux (ptrace/`mldr`, a Linux-hosted Mach server). Porting it to a macOS-x86 host means rewriting its core. Mine its syscall tables and test cases; do not expect a drop-in port. |
| **Mach-O loaders/parsers (LIEF, LLVM, macholib, Darling `mldr`)** | Format parsing | **Parsers yes; runtime loader must be ours** | LIEF (Apache-2.0) and LLVM object libraries (Apache-2.0 w/ exception) are fine for *inspecting* binaries. A dyld-subset runtime loader — load commands, binds/rebases, chained fixups, initialisers — has to be written/adopted for our emulated address space. |
| **Box64 / FEX-Emu** (analogy) | x86↔ARM Linux ELF translation | **Analogy only** | They prove a user-mode JIT translator is buildable, but Linux ELF/glibc is a far smaller, fully-documented target than Mach-O/Darwin/libSystem. |

**Bottom line:** the CPU-emulation engine is a commodity (QEMU TCG or
Unicorn). The project *is* the Darwin layer on top of it: Mach-O loading,
dyld-subset binding, Darwin/BSD syscall + Mach-trap translation, threads,
signals and TLS. That is feasible — hard, multi-month work — for a narrow
class of **single-purpose CLI binaries**. GUI `.app` support would require
additionally reimplementing or emulating WindowServer, AppKit/SwiftUI,
Metal/GPU drivers, LaunchServices/XPC daemons and the whole private-framework
surface: that is a multi-year OS project (Darling, on its *native-CPU* Linux
host, has not finished it in ~15 years), and is not realistic here.

---

## 1. The problem decomposes into four layers

Prior art each solve different subsets, which is why "just use X" never works:

1. **CPU ISA translation/emulation** — arm64 instructions (incl. NEON,
   atomics/LSE, fused NZCV compare-and-branch, `pac/aut` pointer-auth if
   present) executed on x86-64.
2. **Mach-O loading + dyld-subset semantics** — fat binaries, `LC_SEGMENT_64`,
   dyld bind/rebase info and (on arm64e) chained fixups, weak imports,
   `LC_LOAD_DYLIB` closures, initialisers/`__mod_init_func`, TLS.
3. **Darwin operator-system ABI** — BSD syscalls (numbers and structures
   differ from Linux/FreeBSD: `stat64`, `sigaction`, mmap flags…), Mach
   traps (`mach_msg`, `thread_create`, semaphore/host/vm calls, negative
   syscall numbers), pthreads built on Mach threads, signals, `fork/exec`
   of guest code.
4. **Apple frameworks & process model** — `libSystem`, libc++, libobjc,
   Foundation/CoreFoundation, GCD/libdispatch, XPC, bootstrap/`launchd`
   mach ports, sandbox profiles, code-signing/entitlement checks.

Rosetta 2 solves 1–4 with Apple's full stack. QEMU solves 1 and half of 3
(for Linux/FreeBSD). Unicorn solves 1 only. Darling attacks 2–4 (on Linux).
**Nobody open-source solves 2+3 for Darwin on a macOS host.**

Direction note: arm64→x86-64 is not obviously harder than Rosetta's
direction for memory ordering — x86 TSO is *stronger* than ARM's weak model,
so translated code mostly errs on the safe side. The hard parts are flag
semantics (x86 separate flags vs ARM fused NZCV), NEON(128-bit)↔SSE/AVX
width/rounding corner cases, atomics (LSE `cas/swp`→`cmpxchg` loops),
unaligned-access assumptions, and missing PAC/SVE features if a binary
uses them.

## 2. Apple Rosetta 2 — admire, cannot reuse

- x86-64 → arm64, **Apple-silicon hosts only**, the opposite direction.
- Two pipelines (Apple Platform Security guide): JIT translation in-process
  when the kernel hands an x86 image to a Rosetta stub instead of `dyld`;
  and AOT translation where a privileged service produces a translated
  Mach-O signed with a **device-specific Secure Enclave key**, cached in a
  vault only the Rosetta service can read. Static trust-cache hashes bind
  AOT artefacts to the original image's code-directory hash.
- Leans on hardware assists (e.g. Apple-silicon TSO mode for x86 memory
  ordering) unavailable on Intel.
- **Licence/availability:** entirely closed and non-redistributable. There
  is no SDK, no library, no supported way to invoke it for foreign code,
  and extracting `/usr/libexec/rosetta` or AOT caches is both technically
  hostile and a licence violation. Kernel extensions and virtualisation
  are explicitly *not* translated.
- Takeaway: Rosetta is the existence proof that (a) a DBT layer, (b) a custom
  dyld-path loader, and (c) AOT caching are the right architecture — and a
  warning about the depth of kernel/code-signing integration Apple needed
  even when it controlled both ISAs, the OS, and the silicon.

## 3. QEMU user-mode (`linux-user`, `bsd-user`, historical `darwin-user`)

### What exists today
- Current upstream QEMU documents only **Linux** and **BSD** user emulation.
  `bsd-user` is FreeBSD-focused (a separate `qemu-bsd-user` fork community
  tracks NetBSD/OpenBSD). Both provide the TCG JIT, an ELF loader, syscall
  *translation* to the host kernel, signal forwarding, and multi-threaded
  guest support (async work on bsd-user threads/signals has been landing
  through 2024–2026).
- A `darwin-user` target existed in very old QEMU (pre-1.0 era) and was
  dropped as unmaintained; only stale forks remain, on ancient TCG bases
  that lack modern arm64 support. Do not build on them.

### Why BSD-user is a starting point, not a solution
Darwin *is* BSD-derived, so the bsd-user scaffolding (process setup,
`mmap`/`ioctl` translation patterns, signal queues) transfers. But Darwin
differs where it hurts: Mach traps interleaved with BSD syscalls, different
syscall numbering and struct layouts, `launchd`/bootstrap mach ports,
`pthread` implemented over Mach threads plus workqueues for libdispatch,
and code-signing-aware `exec`. Estimate: **the Darwin layer (loader +
syscall/Mach translation) is the majority of the project**; QEMU saves the
CPU engine and generic user-mode plumbing, nothing more.

### Licensing (check per file!)
QEMU as a whole is GPLv2; `linux-user/` and `bsd-user/` files are GPLv2-only
by upstream policy. The **TCG core is mostly BSD/MIT** per-file. In
practice: shipping a QEMU-derived translator binary/copied tree means GPLv2
compliance (source offer for the combined work). Keeping the emulator as a
separate process invoked over a clean IPC boundary reduces (does not
eliminate) copyleft entanglement — get advice before choosing this shape.

## 4. QEMU system emulation, UTM, and Apple Hypervisor/Virtualization

- **Hypervisor.framework / Virtualization.framework: same-ISA only, hard
  hardware fact.** UTM's docs state it plainly: virtualisation requires the
  guest arch to match the host — *x86-64 on Intel Macs, aarch64 on Apple
  silicon*; otherwise no hypervisor path is used. VT-x cannot run arm64.
  There is no flag to change this.
- **QEMU TCG emulation** (UTM's "Emulate" mode) *can* run an arm64 guest on
  Intel — an arm64 **Linux** guest works, slowly (order-of-magnitude
  slowdowns). An arm64 **macOS** guest needs Apple's `vmapple`/equivalent
  machine model, boot firmware/restore images, NVRAM and device emulation;
  2025–26 research trees (e.g. custom boot firmware for QEMU's `vmapple`
  machine) show an arm64 macOS *kernel* booting under TCG, but nobody
  offers a usable GUI desktop this way, and it is painfully slow.
- **UTM itself** (Apache-2.0 front-end over GPLv2 QEMU and LGPL libraries,
  dynamically linked) adds no emulation capability of its own. Reusing UTM
  would mean reusing QEMU-TCG-system, i.e. reimplementing a slow PC to run a
  whole second macOS — strictly worse than user-mode translation for CLI
  tools, and it inherits macOS guest licence constraints (Apple permits
  macOS virtualisation only on Apple hardware, max instances; emulating an
  arm64 Mac on Intel x86 is outside any sane reading of that).
- Conclusion: full-system emulation is a **research curiosity / last
  resort for an arm64-Linux guest**, not the product path for Mach-O CLI.

## 5. Unicorn Engine & Capstone

- **Unicorn** (GPLv2, QEMU-TCG-derived): a CPU-emulator *library* — memory
  map, registers, hooks, JIT. No loader, no syscalls, no OS, no process
  concept. You feed it translated blocks / hook every `svc`/fault and
  emulate the OS yourself. Perfect for the classic blog-post hello-world
  ("run this arm64 snippet on my Intel Mac, print via a write() hook") and
  for our **first prototype milestone**; poor scaling properties for a
  real multi-threaded process (coarse `uc_emu_start` control, hook overhead,
  no signal/thread model). GPLv2 applies to the combined work if linked.
- **Capstone** (BSD-3-Clause): disassembler. Reuse freely for logging,
  block analysis, debugging the JIT. Zero execution help.
- (Keystone assembler, BSD, exists if hand-encoding a JIT cache is ever
  needed — same permissive profile as Capstone.)

## 6. Darling (macOS-on-Linux)

The closest thing to a prior "Mach-O on a foreign host" project:

- Hosted on **Linux**: its own Mach-O loader (`mldr`, a minimal dyld
  replacement), `darlingserver` implementing Mach IPC/POSIX/Darwin syscalls
  over Linux, and clean-room reimplementations of frameworks (Foundation,
  AppKit-via-Cocotron, CoreAudio…). GPLv3 (submodules vary).
- Self-described status: CLI utilities and some apps run; **full GUI apps
  (the canonical example is Xcode) do not**, after ~15 years — on a host
  where the CPU is *native* and only layers 2–4 are missing.
- For us: its syscall/Mach semantics tables, loader tricks (documented on
  the Darling blog, e.g. sub-library loading), and test corpus are valuable
  *reading*. Its code is Linux-host-layer-bound (ptrace, Linux specifics)
  and GPLv3 — porting it to a macOS-x86 host is a rewrite of its core server
  plus a new CPU-emulation layer underneath. Treat as reference, not a
  dependency. (Apple's own XNU/dyld/libSystem sources are APSL-2.0 on
  `apple-oss-distributions` — readable for ABI facts, but APSL is
  GPL-incompatible and system binaries may not be redistributed; see §8.)

## 7. Mach-O loaders and parsers

- **LIEF** (Apache-2.0): parse/inspect Mach-O (and ELF/PE) — segment/load-
  command/bind enumeration, suitable for our *analysis tooling* and for
  validating our own loader. Not a runtime loader.
- **LLVM object/MachO libraries** (Apache-2.0 w/ LLVM exception): same role;
  also the `llvm-objdump` semantics we are reimplementing.
- **Darling's `mldr`/dyld reimplementation**: GPLv3, Linux-oriented — see §6.
- **Writing our loader is unavoidable** and is well-defined work:
  fat-slice selection (prefer a native x86-64 slice if the binary is
  universal — *that* case needs no translator at all), segment mapping with
  host `mmap` into the emulated address space, bind/rebase + chained-fixup
  application, lazy-binding stubs routed to our ABI shims, TLS setup,
  constructor invocation. For statically-linked/simple binaries this is a
  few thousand lines; dyld closures, weak-def-coalescing and
  `LC_LOAD_UPWARD_DYLIB` are the long tail. The arm64e chained-fixup format
  only matters if we accept arm64e (pointer-authenticated) binaries — most
  third-party CLI is plain arm64; scope it out for v1 and *reject* arm64e
  inputs loudly rather than half-supporting them.

## 8. Licence map — what may and may not be reused

| Component | Licence | Reuse here |
|---|---|---|
| Rosetta 2 runtime/caches, `dyld`, `libSystem`, libobjc, Apple frameworks (arm64 **or** x86-64 slices), dyld shared cache | Proprietary (macOS SDK/EULA) | **Never bundle/redistribute.** Extracting system dylibs from a machine/IPSW to ship or auto-extract is not permitted; personal experimentation doesn't create a shippable artefact. Design so the translator needs *no* Apple binaries. |
| Apple XNU/dyld/etc. open-source drops | APSL-2.0 | Read for ABI facts; do not merge into a GPL tree (incompatible) or a proprietary one without counsel. |
| QEMU (user-mode tree) | GPLv2 (TCG core mostly BSD/MIT per file) | Yes — with GPLv2 compliance for the combined work; audit TCG files individually if a permissive embed is attempted. |
| Unicorn | GPLv2 | Yes — prototype or separate-process component, same compliance note. |
| Darling | GPLv3 (submodules vary) | Reference/test-mining; code reuse contaminates under GPLv3 and needs a Linux-layer rewrite anyway. |
| Capstone, Keystone | BSD-3-Clause | Yes, freely (keep notices). |
| LIEF, LLVM libraries | Apache-2.0 (+ exception for LLVM) | Yes for parsing/tooling. |
| UTM | Apache-2.0 front-end; embeds GPL/LGPL QEMU stack | Only useful if we chose full-system emulation (we shouldn't). |
| Box64 (analogy) | MIT | Code patterns only; its ELF/Linux assumptions don't transfer. |

Reusable *legally*, the intended architecture is the Wine/Darling one:
**clean-room reimplementation of the Darwin/libSystem ABI surface in our own
host code**, with guest calls to known libSystem/libc symbols intercepted at
their PLT/dyld stubs and serviced by native x86-64 host implementations
returning arm64-ABI results. That avoids needing any Apple library binary —
guest-side libc/libobjc/Foundation code, if needed at all, must be emulated
or replaced, never copied. (Whether a given symbol table/ABI reimplementation
is clean is a counsel question; facts like syscall numbers are not copyright,
expressions copied from APSL sources are a risk to avoid.)

## 9. What is *practically* achievable: CLI scope, honestly

Reachable with a QEMU-TCG (or Unicorn-prototype) engine + our Darwin layer,
in rough order of difficulty:

1. **Static or near-static, single-purpose CLI binaries** using a small
   POSIX subset (stdio, file I/O, sockets, `exit`) — syscall-shim only.
   *Best first target.*
2. **Dynamically linked CLI** whose imports are mostly libc/libSystem
   symbols we shim natively (our dyld-subset binds stubs to host shims).
   Requires real bind/rebase/lazy-binding and `errno`/struct-layout
   translation. Feasible for well-behaved tools.
3. **Multi-threaded / libdispatch CLI** — Mach-thread creation mapped to
   host threads, guest TLS, signal delivery into emulated contexts,
   pthread-on-Mach semantics. Hard; doable for simple cases, long tail of
   races/deadlocks. Gate it behind explicit tests.
4. **Foundation/Swift/Objective-C CLI** — guest libobjc/Swift runtime can be
   *emulated* (it's just arm64 code), but the frameworks above it either run
   emulated (needing Apple binaries — no) or are reimplemented by us
   (Darling-scale). **Out of scope for v1**; revisit only if 1–3 are solid.

Non-negotiables/limits to state to users:

- **Performance:** TCG-class arm64→x86 JIT is typically ~5–20× slower than
  native (worse for NEON/syscall-heavy code), vs Rosetta's near-native speed.
  Expect it; benchmark a hello-world before promising anything.
- **Reject, don't fudge:** arm64e/PAC binaries, kernel extensions, binaries
  that require virtualisation, JIT-compiling guest code that then
  self-modifies in ways our cache invalidation can't see.
- **Security model:** a translator executing untrusted arm64 code is a
  privileged parser of hostile input — sandbox the translator process,
  never run it elevated, treat every guest pointer as untrusted.
- **JIT on macOS:** writing executable JIT pages needs care with W^X
  (`MAP_JIT`/hardened-runtime `allow-jit` entitlement on Apple silicon
  hosts; Intel is more lenient but plan for the entitlement path anyway).
- **Host longevity:** Intel Macs are at end-of-support for new macOS
  releases; the host OS is effectively frozen. Fine for this project, but
  it caps the SDK/host APIs available.
- **The better answer is often not translation:** if a tool is open-source,
  an x86-64 rebuild beats any translator; if a bundle is universal, run its
  native slice. Translation is for closed, arm-only CLI binaries, and the
  tool should say so.

## 10. Why GUI `.app` bundles are not realistic

Even a perfect CPU translator + Darwin shim leaves this untouched:

- **WindowServer/session:** GUI apps talk to system daemons (WindowServer,
  `launchd`, distnoted, fontd, pasteboard…) over Mach bootstrap ports that
  host x86-64 services cannot answer for an arm64 client.
- **AppKit/SwiftUI/CoreAnimation/Metal:** thousands of framework symbols,
  private SPI, ObjC class registration in a guest libobjc, and a GPU
  command path for Apple GPUs that cannot be encoded from Intel/AMD
  hardware (no Metal-for-Intel driver exists to translate *to*).
- **Process/signing model:** LaunchServices lifecycle, TCC consent keyed to
  the signed host identity, sandbox profiles, entitlements, XPC services
  (which would themselves be arm64 system binaries needing emulation),
  notifications, accessibility, drag-and-drop, media/VideoToolbox hardware.
- **Precedent:** Darling — native CPU, Linux host, 15 years, GPLv3, a large
  team — still cannot run full GUI apps. Adding CPU emulation on top does
  not shrink that gap; it widens it. Any GUI claim would be a research
  programme, not a feature.

Realistic ceiling, stated plainly: **arm64 CLI binaries with a modest
libSystem/libc surface.** GUI `.app`s, drivers/kexts, VM apps and anything
needing Apple frameworks beyond a shimmed subset are non-goals.

## 11. Recommended path (from the prior art)

1. **Check native first:** fat-slice / rebuild-from-source guidance in the
   UX; translation only for genuinely arm64-only binaries.
2. **Prototype** with Unicorn (GPLv2, separate process) + Capstone + LIEF:
   hand loader for one static arm64 Mach-O, `svc`→host-POSIX shim,
   print/exit. Validates demand in days, teaches us the syscall surface.
3. **Product engine:** fork QEMU `bsd-user` (TCG + process infrastructure),
   replace the FreeBSD layer with a Darwin layer (Mach traps, struct
   translation, Mach-O loader, dyld-subset stub hijacking). Consume Darling
   and APSL sources as *specifications/tests*, not code.
4. **Explicit non-goals:** GUI `.app`, arm64e/PAC, Foundation/Swift
   frameworks, Rosetta/UTM/Hypervisor shortcuts (they do not exist), and
   bundling any Apple binary component.

## Sources

- Apple Platform Security — Rosetta 2 (JIT/AOT pipelines, Secure-Enclave-signed
  AOT artefacts, trust cache): <https://support.apple.com/guide/security/rosetta-2-on-a-mac-with-apple-silicon-secebb113be1/web>
- Apple Developer — About the Rosetta translation environment (incl.
  exclusions: kernel extensions, virtualisation):
  <https://developer.apple.com/documentation/apple-silicon/about-the-rosetta-translation-environment>
- QEMU docs — User-mode emulation (Linux/BSD only), System emulation /
  `qemu-bsd-user` fork: <https://www.qemu.org/docs/master/user/main.html>,
  <https://github.com/qemu/qemu-bsd-user/qemu-bsd-user>
- QEMU LICENSE — GPLv2 whole; TCG mostly BSD/MIT per file; `bsd-user/` +
  `linux-user/` GPLv2-only policy: <https://raw.githubusercontent.com/qemu/qemu/master/LICENSE>
- UTM docs — System settings: virtualisation requires guest arch == host
  (x86-64/Intel, aarch64/Apple silicon); UTM licence (Apache-2.0 + (L)GPL
  components): <https://docs.getutm.app/settings-qemu/system>,
  <https://github.com/utmapp/UTM>
- Unicorn Engine — CPU-only, GPLv2, QEMU-derived: <https://www.unicorn-engine.org/>
- Capstone — BSD licence: <https://github.com/capstone-engine/capstone>
- Darling — GPLv3, Linux-hosted Mach-O compatibility layer; loader/daemon
  architecture, GUI limits: <https://github.com/darlinghq/darling>,
  <https://blog.darlinghq.org/2018/07/mach-o-linking-and-loading-tricks.html>
- LIEF — Apache-2.0 Mach-O parsing: <https://github.com/lief-project/LIEF>
- Box64 — MIT, x86-64-on-ARM Linux ELF translator (analogy):
  <https://github.com/ptitSeb/box64>
