# 08 — `sysctl` / `sysctlbyname`: guest feature queries vs. x86_64 host answers

| | |
|---|---|
| Agent | 08/20 — sysctl feature overrides (nodes) |
| Owns | What an **arm64 guest** is told about the machine by `_sysctlbyname` / `_sysctl`, and what TranslationLayer (tl) should synthesize, forward, zero, or refuse. |
| Extends | `agents-app/06-dyld-stubs.md` §4.4 (3 overrides: `hw.machine`, `hw.optional.arm64`, `hw.cpu64bit_capable`) and `agents/08-libsystem-syscalls.md` tier **W**. This doc supersedes that minimal list. |
| Host facts below | Verified live on the dev host: Intel i7-9750H, macOS 15.8.5 / Darwin 24.6.0, x86_64 (`sysctl -n …`). Values are examples, not constants — forward the real host values at runtime. |

**Decision in one paragraph:** intercept both calls in tl before the generic
host trampoline (today `src/tl.c:123` `resolve_symbol` is dlsym-first and
`src/tl.c:817` `host_call_dispatch` has no sysctl case, so the x86_64 host
answers verbatim). Answer from a small typed table with four dispositions:
**synthesize** (arm identity + capability bits tl can actually deliver),
**forward** (host-truthful sizing/OS data: RAM, CPUs, caches, OS version),
**zero** (known x86-only `hw.optional.*` features), **suppress**
(x86-only `machdep.cpu.*` / `kern.crypto.*` → `ENOENT`, as on native arm64).
Capability bits must describe what tl's interpreter implements — *not* what
an Apple Silicon chip has: NEON is baseline-claimable (AArch64 mandates it;
tl implements a subset and traps loudly on the rest), crypto/LSE/dotprod
extensions are claimable only when their guest instructions are implemented,
otherwise a dispatcher-visible `0` buys a slow-but-correct scalar path
instead of a trap. An unknown or synthesized-negative probe is
`-1`/`ENOENT`, never fake success with an untouched buffer.

---

## 1. The two entry points and the semantics guests rely on

```c
int sysctlbyname(const char *name, void *oldp, size_t *oldlenp,
                 const void *newp, size_t newlen);
int sysctl(int *mib, unsigned miblen, void *oldp, size_t *oldlenp,
           const void *newp, size_t newlen);
```

Both are in libSystem; guests reach them directly, via library
initializers (Foundation, libedit, curl, …), and via feature-dispatch
code compiled into the dependency itself (crypto, codecs, zlib, Go/Rust/
JVM runtimes — §2). Contract points a wrapper must preserve exactly,
because probes are usually written as *size-query first, then read*:

| Behavior | Rule |
|---|---|
| Size query | `oldp == NULL` → `0`, `*oldlenp` = exact byte size of the value (strings **include** the NUL: `"arm64"` reports 6). |
| Short buffer | `*oldlenp` < needed → `-1`, `errno = ENOMEM`, `*oldlenp` = needed size. Buffer contents are then unusable — guest code re-queries and retries. |
| Exact fit | Copy exactly the typed value, `0`, `*oldlenp` = needed size. Types per SDK `sys/sysctl.h`: most `hw.*` are 32-bit `int`; byte counts and frequencies (`hw.memsize`, cache sizes, `hw.cpufrequency*`) are 64-bit. Reporting host `int` size for a synthesized `quad` (or vice versa) corrupts probe buffers. |
| Unknown name / MIB | `-1`, `errno = ENOENT`. The SDK documents the convention for `hw.optional.*`: *"Selectors that return errors are not support[ed] on the system"* — error-as-absent is an expected answer, and correct probes initialize their buffer to 0 and test `rc==0 && val!=0`. |
| Set (`newp != NULL`) | tl **never forwards a write** to the host kernel (§5). Return `-1`/`EPERM`. |
| errno | Failure: copy host errno into the **guest** errno cell (`agents/08` #29). Success: preserve guest errno (`agents-app/06` §4.4). |

Numeric MIB equivalents guests use via `sysctl()` (SDK `sys/sysctl.h`,
verified): `CTL_KERN=1` — `KERN_OSTYPE=1`, `KERN_OSRELEASE=2`,
`KERN_VERSION=4`, `KERN_HOSTNAME=10`, `KERN_BOOTTIME=21` (struct
`timeval`), `KERN_OSVERSION=65`; `CTL_HW=6` — `HW_MACHINE=1`,
`HW_MODEL=2`, `HW_NCPU=3`, `HW_BYTEORDER=4`, `HW_PHYSMEM=5`,
`HW_PAGESIZE=7`, `HW_MACHINE_ARCH=12`, `HW_MEMSIZE=24`,
`HW_AVAILCPU=25`, `HW_TARGET=26`, `HW_PRODUCT=27`. Both entry points must
produce identical answers for the same OID — a byname-only override leaks
through the MIB path, which is how `hw.machine` is commonly read.

## 2. What guests ask, and what the x86_64 host answers today

### 2.1 Identity / architecture

| Query | Type | Native arm64 Mac | This x86_64 host | Typical consumer / consequence |
|---|---|---|---|---|
| `hw.machine` | string | `"arm64"` | `"x86_64"` | Arch dispatch everywhere: slice selection in fat binaries/libs the guest dlopens itself, `uname` output, Rosetta-style detection inverted. |
| `hw.machine_arch` / `HW_MACHINE_ARCH` | string | `"arm64"` | name unknown via byname; MIB 12 → `"x86_64"` | Same class, MIB-path variant. |
| `hw.cputype` / `hw.cpusubtype` | int32 | `0x0100000C` (16777228) / `0` (`ARM64_ALL`) or `1` (`ARM64_V8`) | `7` / `8` | SDK: *"should be used to determine what processor family the running cpu is from so that the best binary can be chosen"* — literally the binary-selection probe. Forwarding `7` tells a fat-library loader to pick an x86_64 slice tl cannot run as guest code. |
| `hw.cpu64bit_capable` | int32 | `1` | `1` | 64-bit capability gates. |
| `hw.byteorder` | int32 | `1234` | `1234` | Both little-endian; no translation needed. |
| `hw.model`, `hw.target`, `hw.product` | string | model id (e.g. `Mac14,2`); target may be empty | `MacBookPro16,1` / empty / `MacBookPro16,1` | Hardware feature gates (thermal, GPU). Enclosure, not ISA — honest either way (§4.3). |
| `machdep.cpu.brand_string` | string | absent on Apple Silicon | `"Intel(R) Core(TM) i7-9750H CPU @ 2.60GHz"` | `--version` banners, heuristic chip detection. |

### 2.2 Capability probes — the dangerous class

These have no architectural answer; they gate *which code path the guest
executes*. Convention (SDK): supported feature → `1` (test non-zero);
unsupported → error **or** `0`.

| Query family | Native arm64 | This x86_64 host | Who probes / what flips |
|---|---|---|---|
| `hw.optional.arm64` | `1` | **ENOENT** (unknown OID — verified) | BoringSSL/OpenSSL `OPENSSL_armcap` setup (also sets NEON bit), runtime arch asserts. |
| `hw.optional.neon` | `1` | **ENOENT** (verified) | BoringSSL armcap, zlib-crc dispatch, ffmpeg/libvpx NEON kernels, memcpy variants. |
| `hw.optional.floatingpoint` | `1` | `1` | FP presence gates; safe on both. |
| `hw.optional.armv8_crypto`, `…armv8_aes`, `…armv8_sha1`, `…armv8_sha256`, `…armv8_sha512`, `…armv8_crc32`, `…armv8_pmull` (names vary by macOS/chip — BoringSSL probes `armv8_crypto` and `armv8_crc32`) | `1` on Apple Silicon | ENOENT | The crypto dispatch switch: `1` → guest AES/SHA/CRC32 *instructions* (`AESE`, `SHA256H`, `CRC32B`…); `0`/ENOENT → portable C fallback, same results, much slower. |
| `hw.optional.armv8_lse_atomics`, `…rdm`, `…dotprod`, `…jsc` (probe-family names) | `1` on recent chips | ENOENT | CAS/SWP atomics, rounding doubles, dot-product, JSC baseline JIT gates. |
| `hw.optional.x86_64`, `…mmx`, `…sse`, `…sse2/3`, `…supplementalsse3`, `…sse4_1/4_2`, `…avx1_0`, `…avx2_0`, `…fma`, `…aes`, `…bmi1/2`, `…rdrand`, `…f16c`, `…altivec` | absent/0 | `1` for most (verified: `x86_64`, `sse4_1`, `avx2_0` = 1) | Meaningless to arm64 code, but universal-binary and shared-library dispatchers read them; a `1` here beside `"arm64"` in `hw.machine` is an incoherent world (§3.3). |
| `machdep.cpu.features`, `machdep.cpu.leaf7_features`, `machdep.cpu.extfeatures` | largely absent | long x86 CPUID strings (`FPU … SSE4.2 … AVX1.0 …`) | x86 capability parsers. An arm64 guest almost never parses these — but if one does, forwarding invites it onto a path with no arm64 implementation. |
| `kern.crypto.sha256`, `kern.crypto.aes.ecb.encrypt`, … | `SHA256_ARM_…` / `AES_ECB_ARM_…` style | `SHA256_VNG_INTEL_AVX2`, `AES_ECB_INTEL_AESNI` (verified) | Kernel-crypto dispatch keyed on the vendor string. Forwarding `INTEL_*` to arm64 code is a direct wrong-path invitation. |

### 2.3 Sizing, topology, caches (performance heuristics, low danger)

| Query | This host | Consumer |
|---|---|---|
| `hw.memsize` (uint64) | `68719476736` (64 GiB) | Arena/GC sizing, malloc arenas, Go `GOMEMLIMIT` defaults, mmap reservation sizing. |
| `hw.ncpu`, `hw.physicalcpu`, `hw.logicalcpu`, `hw.availcpu`, `hw.activecpu`, `hw.perflevelN.…` | `12 / 6 / 12 / 12 / …` | Thread-pool and worker sizing. tl guest threads are host threads running interpreted code, so the *host* count is the truthful budget. |
| `hw.pagesize` | `4096` (arm64 Macs: `16384`) | Alignment and VM sizing. Mechanically host-true today (§3.2, §7). |
| `hw.cachelinesize`, `hw.l1icachesize`, `hw.l1dcachesize`, `hw.l2cachesize`, `hw.l3cachesize`, `hw.cpufrequency*`, `hw.busfrequency*`, `hw.tbfrequency` | `64`, `32768/32768/262144/12582912`, `2600000000`, … | Loop-stride and memcpy-threshold heuristics, diagnostics. Wrong-but-plausible values only cost speed. |

### 2.4 OS / kernel version and miscellany

| Query | This host | Note |
|---|---|---|
| `kern.ostype` | `"Darwin"` | Same on arm64. |
| `kern.osrelease` | `"24.6.0"` | Darwin release ⇔ macOS version; guest feature gates (`>= 24` ⇒ newer API) compare this. The host libSystem actually serving trampolines *is* this release, so forwarding is truthful (§4.3). |
| `kern.osversion` | `"24H350"` | Build train; arch-neutral format, identical style on arm64. |
| `kern.osproductversion` (+ `…extensions`) | `"15.8.5"` | What `NSProcessInfo.operatingSystemVersion` surfaces. |
| `kern.version` | `"Darwin Kernel Version 24.6.0: … RELEASE_X86_64"` | The arch suffix leaks the host. Forwarding is the honest answer about the kernel behind the trampolines (§4.3). |
| `kern.hostname`, `kern.boottime`, `kern.maxfilesperproc`, `vm.*`, `net.*`, `kern.ipc.*`, … | host values | No arch meaning. Default-forward (§4.3). |

## 3. Dangerous mismatches

### 3.1 Raw forwarding → false negatives (guest thinks features are absent)

- **`hw.optional.arm64` / `hw.optional.neon` → ENOENT.** Verified on this
  host: both are unknown OIDs. Well-written probes read that as `0`
  (SDK convention) and fall back: BoringSSL/OpenSSL clear their NEON and
  ARMV8 bits, zlib drops hardware CRC32, codecs drop NEON kernels. Results
  stay *correct* but the interpreter is already ~10–50× slow (`README.md`
  roadmap); scalar crypto inside it compounds to unusable. Worse-behaved
  guests treat ENOENT from `hw.machine`-class probes as fatal, or assert.
- **`hw.machine` → `"x86_64"`, `hw.cputype` → `7`.** The guest is an
  arm64-only binary running arm64 code *right now*; telling it otherwise
  inverts arch dispatch. Fat libraries it dlopens itself get steered to
  an x86_64 slice, which tl would then have to interpret as guest code it
  never selected. Programs also print `x86_64` in `--version`, uname,
  and machine-readable output that scripts then misparse.
- **Positive x86 lies.** `hw.optional.x86_64/sse4_1/avx2_0 = 1` and
  `kern.crypto.* = INTEL_AESNI/AVX2` are not harmless noise: they are
  dispatch inputs. Any consumer that keys on them (universal libs,
  feature-string parsers) selects code tl cannot execute as translated
  guest instructions.
- **Fake success (the worst failure).** If a probe misses tl's table and
  lands on generic `host_stub` (`src/tl.c:94`, returns 0 without writing
  the buffer), the guest reads uninitialized stack as feature flags —
  a coin-flip between NEON and scalar paths. Every probe path must end
  in a fully-written value or a real `-1` (§5).

### 3.2 Naive arm overrides → false positives (guest thinks features tl lacks)

- **Claiming NEON/crypto tl cannot execute.** tl implements the core
  NEON subset (`README.md` §What works: vector load/store, three-same/
  different, EXT/ZIP/UZP/TRN, DUP/INS/UMOV, MOVI, vector FP…) but not
  everything (`agents/16-float-neon.md`: narrowing shifts and half
  precision still outstanding, unsupported instructions fail loudly with
  exit 126). A dispatcher told `hw.optional.armv8_crypto = 1` will emit
  `AESE/SHA256H` sequences; if tl's decoder lacks them, the program dies
  where the scalar path (`= 0`) would have run correctly, slowly. Loud
  failure is better than silent wrong lanes — but no failure is best.
  The same applies to `armv8_lse_atomics` (guest CAS/SWP loops vs.
  ll/sc fallback) and dotprod.
- **Claiming arm64e.** There is no benefit: tl strips PAC in `strip`
  mode (`agents/15-arm64e.md` §3–4) and rejects `pacga` images outright.
  Advertising pointer authentication invites exactly the patterns strip
  mode cannot honor. Never claim it.
- **Fabricating a target machine.** Synthesizing an M-series `hw.model`,
  a fictional core count, or 8 GiB `hw.memsize` makes sizing decisions
  *less* truthful than the host's: the RAM and CPUs really available to
  the interpreted process are the host's. Oversubscribing thread pools
  against an interpreter is a self-inflicted denial of service.
- **Fabricating the kernel.** Rewriting `kern.version` to
  `RELEASE_ARM64…` or bumping `kern.osrelease` past the host's makes the
  guest gate itself onto APIs/behaviors of a kernel that is not serving
  its trampolines. Forward the version; rewrite only identity (§4).

### 3.3 Incoherent mixtures (worse than either pure lie)

`hw.machine="arm64"` beside `machdep.cpu.brand_string="Intel…"`,
`hw.cputype=7`, `hw.optional.sse4_1=1`, `hw.optional.neon=ENOENT`,
`kern.crypto.sha256="SHA256_VNG_INTEL_AVX2"` is the default outcome of a
partial override (today's §4.4 three-liner). Consumers cross-check in
all orders: `machine=="arm64" && neon` (safe), `machine=="arm64"` alone
then assume NEON baseline (crash if tl lacks an opcode), brand-string
parsers (wrong-chip heuristics). The override set must be *coherent*:
one arch story across machine, cputype, optional.*, machdep.*, and
kern.crypto.* — which is what §4's table is.

### 3.4 Page size is a consistency trap, not a number

Native arm64 macOS reports `hw.pagesize = 16384`; this host reports
`4096`, and tl's mappings are host `mmap`s, so 4096 is mechanically true
for guest memory today. Synthesizing `16384` in sysctl alone — while
`getpagesize()`/`sysconf(_SC_PAGESIZE)` and host mmap granularity still
say 4096 — creates guests that reserve 16K-aligned arenas the host
satisfies anyway (harmless) *and* guests that mask addresses with
`~(pagesize-1)` assuming one granularity (corrupting offsets). Either
policy is defensible; mixing sources is not. Default: **forward**
(`agents/05-vm-memory.md` owns the mapping policy; revisit only if the
VM layer ever emulates 16K pages, and then change every source together).

## 4. Recommended override policy

Principle: **identity is synthesized, capability is truthful to tl,
everything host-mechanical is forwarded, x86-only surfaces are
suppressed.** Dispositions:

| Disposition | Meaning |
|---|---|
| **SYNTH** | tl writes the value itself (typed, exact size per §1); host never asked. |
| **FORWARD** | Ask the host (cached per name at first query); pass value/size/errno through. |
| **ZERO** | Success with typed `0` written. For known x86-only `hw.optional.*` probes: on native arm64 these selectors are absent, and a defined `0` is safer than ENOENT for guests that don't check `rc` before reading an initialized buffer — while `rc==0 && val!=0` probes still read "absent" correctly. |
| **ENOENT** | `-1` with `errno=ENOENT`, buffer untouched, `*oldlenp` unchanged. For names absent on native arm64 too (`machdep.cpu.*` feature strings, `kern.crypto.*` until implemented). |

### 4.1 Always synthesize (arm identity)

| Query | Answer | Why |
|---|---|---|
| `hw.machine`, `HW_MACHINE(1)`, `HW_MACHINE_ARCH(12)` | `"arm64"` | Slice selection, dispatch, output coherence. |
| `hw.cputype` | `0x0100000C` (`CPU_TYPE_ARM64`) | The SDK's binary-selection probe must not return `7`. |
| `hw.cpusubtype` | selected guest slice's subtype, masked (`0` = `ARM64_ALL` typical) | Echoes the code actually running; never `8` (x86_64), never a PACCAP subtype in strip mode. |
| `hw.cpu64bit_capable` | `1` (int32) | Already true on host; synthesize anyway so the table is complete. |
| `hw.optional.arm64`, `hw.optional.floatingpoint` | `1` (int32) | The two probes every arm64 dispatcher makes first. |
| `hw.byteorder` | `1234` | Same as host; listed for completeness. |
| `hw.optional.arm64e` / ptrauth probes, if any | `0` or ENOENT — never `1` | §3.2: PAC is stripped, not honored. |

### 4.2 Synthesize capability-truthfully (the neon/crypto dial)

These bits advertise *tl's decoder*, so they are the one place an
environment override is justified — dispatchers cache the answer at
startup and there is no runtime negotiation. Proposed:
`TL_SYSCTL_FEATURES=baseline` (default) | `conservative` | `host` (debug:
forward §2.2 verbatim to reproduce raw-forwarding bugs).

| Query | `baseline` (default) | `conservative` |
|---|---|---|
| `hw.optional.neon` | `1` | `0` |
| `hw.optional.armv8_crypto`, `…_aes`, `…_sha1`, `…_sha256`, `…_sha512`, `…_pmull` | `1` **iff** tl implements the corresponding guest instructions; else `0` | `0` |
| `hw.optional.armv8_crc32` | `1` iff CRC32 instructions implemented; else `0` | `0` |
| `hw.optional.armv8_lse_atomics`, `…_rdm`, `…_dotprod`, SVE/SME probes | `0`/ENOENT unless implemented | `0`/ENOENT |

Rationale for the asymmetry in `baseline`: NEON is *mandatory* in AArch64 —
ordinary compiler output uses it unconditionally, probes or not, so
claiming `0` buys nothing for straight-line code and only forces
dispatchers (BoringSSL, zlib, codecs, whose kernels sit inside tl's
implemented subset) onto scalar paths inside an already-slow
interpreter, while an unimplemented opcode still traps loudly (§3.2)
rather than corrupting data. Crypto extensions are *optional* in the
architecture and exist purely as dispatcher hints with correct scalar
fallbacks, so the bit must track actual decoder coverage opcode by
opcode. When in doubt: `0` (correct-and-slow) beats `1`-and-trap.
`conservative` exists for bisecting "works scalar, dies NEON" guest bugs
without a rebuild.

### 4.3 Forward verbatim (host-truthful)

`hw.memsize`, `hw.physmem`/`HW_PHYSMEM`, `hw.usermem`, `hw.ncpu`,
`hw.physicalcpu[_max]`, `hw.logicalcpu[_max]`, `hw.availcpu`,
`hw.activecpu`, `hw.perflevelN.*`, `hw.packages` (all cpu selectors
mutually consistent — if a future TL thread cap is added, cap them all
together), `hw.pagesize` (§3.4), `hw.cachelinesize`, `hw.l1/l2/l3cache*`
(including `hw.perflevelN.*cache*`, where absence is also a legal
answer), `hw.cpufrequency*`, `hw.busfrequency*`, `hw.tbfrequency`,
`hw.model`, `hw.target`, `hw.product`, `kern.ostype`, `kern.osrelease`,
`kern.osversion`, `kern.osproductversion[extensions]`, `kern.version`
(arch suffix is an honest leak; the kernel behind the trampolines is
this kernel), `kern.hostname`, `kern.boottime`, `kern.maxfilesperproc`,
and by default **everything not named in §4.1/4.2/4.4** (network, IPC,
VM, debug subtrees) — default-forward keeps unknown OIDs working with
host semantics instead of inventing failures.

### 4.4 Suppress the x86-only surfaces

| Query pattern | Disposition |
|---|---|
| `hw.optional.{x86_64,mmx,sse,sse2,sse3,supplementalsse3,sse4_1,sse4_2,avx1_0,avx2_0,avx512*,fma,bmi1,bmi2,rtm,hle,adx,mpx,sgx,rdrand,f16c,aes,altivec,enfstrg}` | **ZERO** (int32 `0`) |
| `machdep.cpu.brand_string`, `machdep.cpu.features`, `machdep.cpu.leaf7_features`, `machdep.cpu.extfeatures`, `machdep.cpu.*` generally | **ENOENT** — native arm64 does not expose these; do not fabricate an `"Apple M…"` brand either. |
| `kern.crypto.*` | **ENOENT** until/unless the corresponding ext is claimed in §4.2, in which case an `*_ARM_*` string may be synthesized. Never forward `INTEL_*`. |
| Writes (`newp != NULL`) on any OID | `-1`/`EPERM`, host untouched. |

## 5. Implementation shape in tl

One special case in `host_call_dispatch` (`src/tl.c:817`, beside the
existing `pthread_once`/`readdir` precedents), entered **before** the
generic fallthrough at `src/tl.c:955`, and resolved ahead of `dlsym` in
`resolve_symbol` (`src/tl.c:123`) per `agents-app/06` §2 ordering —
otherwise `RTLD_DEFAULT` can hand the guest the raw host symbol:

```c
if (!strcmp(name,"sysctlbyname") || !strcmp(name,"sysctl"))
    { tl_sysctl(name, cpu.x[0..5], cpu.sp); return; }   /* sets x0, pc */
```

`tl_sysctl` logic (static const tables; no per-call allocation, safe on
any guest thread):

1. **Decode the OID.** byname: read the name from guest memory with a
   bounded `rd_mem` scan (never unbounded `strlen` — `agents/08` §2).
   MIB: read `miblen` int32s from guest memory — note guests pass stack
   arrays; validate the range is inside a registered guest mapping.
   Map MIB → canonical name via a `{ctl,id,name}` table covering
   `CTL_HW`/`CTL_KERN` ids in §1, so one policy table serves both APIs.
2. **Reject writes.** `newp != NULL` → `-1`, guest `errno = EPERM`.
3. **Look up policy** (§4): synthesized rows carry `{type, size, value}`
   (string literals include NUL in size; ints are 4 bytes; `hw.memsize`
   is only ever forwarded, never synthesized, so its 8-byte size comes
   from the host query). Feature dial (§4.2) resolves at startup into
   the table once — no env parsing per call.
4. **Forward** otherwise: call host `sysctlbyname`/`sysctl` directly,
   cache the first successful `(value,size)` per name (most are
   immutable; `kern.boottime`/hostname-class values are too — cache is
   safe and keeps hot dispatcher probes off the kernel).
5. **Apply §1 semantics** uniformly for synthesized and forwarded
   answers: NULL-buffer size query, short-buffer `ENOMEM` + needed
   size, exact copy via `wr_mem`, `-1` + guest-errno copy on failure,
   errno preserved on success. Unknown name: forward once; host ENOENT
   propagates (still `-1`/`ENOENT` — the §3.1 fake-success hole stays
   closed because this path always writes or fails).
6. **Trace:** under `TL_TRACE_IMPORTS`, one line per distinct name at
   first query: `sysctlbyname hw.optional.neon -> SYNTH 1`, `-> FORWARD`,
   `-> ENOENT`. Probe storms (Foundation init) must not spam per call.

Two bypasses to close in the same change: (a) raw BSD syscalls — a
nostdlib guest issuing `svc` with syscall 202 (`__syscall`/`sysctl`)
must reach this same function, not the host kernel-relative path;
(b) `dlsym("sysctlbyname")` from guest code (`src/tl.c:937` `dlsym`
special case already routes through `resolve_symbol`, so (a)'s ordering
fix covers it). Host libraries calling sysctl internally are untouched
and correctly see host answers for themselves.

## 6. Verification

Guest fixture (arm64, linked against libSystem) prints `name rc=…
size=… value=… errno=…` for every OID below; compare against native
arm64 expectations and the host's own `sysctl -n` output:

1. Identity: `hw.machine=="arm64"` (byname **and** MIB `{6,1}`),
   `hw.cputype==0x0100000C`, `hw.cpu64bit_capable==1`,
   `hw.optional.arm64==1` — with guest errno preset to 42 and asserted
   unchanged on success.
2. Capabilities per dial: default run has `neon==1`; the §4.2 crypto
   rows match tl's implemented instruction set (assert by probing with
   a guest binary that executes `AESE`/`SHA256H` — must trap if and
   only if the bit claimed it); `TL_SYSCTL_FEATURES=conservative`
   flips neon/crypto to `0` and a SHA-256/OpenSSL-style guest still
   produces identical digests via its scalar path.
3. Forwarding: `hw.memsize`, `hw.ncpu`, `kern.osversion`,
   `kern.osrelease` equal the host's `sysctl -n` output byte-for-byte.
4. Suppression: `hw.optional.x86_64==0` success; `machdep.cpu.features`
   and `kern.crypto.sha256` → `-1`/`ENOENT`.
5. Protocol: size query (`oldp=NULL`) returns exact sizes (`"arm64"`→6,
   `hw.optional.neon`→4); 2-byte buffer for `hw.machine` → `-1`/`ENOMEM`
   with `*oldlenp==6`, then succeeds on retry; unknown name
   (`"hw.bogus"`) → `-1`/`ENOENT`; write attempt → `-1`/`EPERM` and the
   host value is unchanged afterwards.
6. No fake success: every probe above either writes its full typed
   value or fails — run the fixture under `TL_TRACE_IMPORTS=1` and
   assert zero `unresolved import … -> stub returning 0` lines for
   sysctl symbols.

## 7. Open questions

- Exact `hw.optional.armv8_*` selector names differ across macOS
  versions/chips (BoringSSL's `armv8_crypto`/`armv8_crc32` are the
  load-bearing ones). Policy: intercept by known-name table plus the
  `hw.optional.armv8_` prefix → §4.2 dial; unknown future selectors
  default to ENOENT (correct = "absent" to a probe), never forward.
- `hw.pagesize` stays forwarded until/unless the VM layer emulates 16K
  pages; then `hw.pagesize`, `getpagesize`, and `sysconf` must change
  together (§3.4). Owner: `agents/05-vm-memory.md`.
- Whether `kern.version`'s `RELEASE_X86_64` suffix should be masked in
  a future "coherent fiction" mode is deferred: current policy forwards
  it (§4.3). Revisit only with a guest that demonstrably parses it.
- arm64e sysctl surface: no PAuth OID is claimed (§4.1); if a future
  passthrough mode (§1.5/§10 of `agents/15`) ever executes guest code
  natively, this table's arm64e row flips with the mode, at startup,
  process-wide.

