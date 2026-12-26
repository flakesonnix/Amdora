# 16 (agents-node) — SIMD CPU-feature detection: simdjson / simdutf / ada-url on an arm64 guest

Agent 16/20 (agents-node series; not `agents/16-float-neon.md`, whose
"NEON deferred" staging is stale — `src/tl.c` has since landed a NEON
subset, §3). Scope: how the three libraries decide which kernel to run
in an arm64 Mach-O guest under tl, what tl must answer to their CPU
probes (`sysctl hw.optional.*`, `__builtin_cpu_*`, `getauxval`), and
which instructions the selected kernels need that tl does not execute
yet.

## 0. Decision in one paragraph

On macOS/arm64 none of the three libraries runtime-dispatches between
NEON and scalar the way it does on Linux/x86: simdjson and simdutf
compile in exactly one arm64 kernel (`arm64`, NEON) plus `fallback`,
report the NEON kernel unconditionally runnable, and select it on first
use; ada-url has no runtime dispatch at all (`ADA_NEON` is a
compile-time macro). **"icelake" in all three is an x86 AVX-512 kernel
name and is never compiled or selected in an arm64 guest.** The only
escape hatches are the env overrides `SIMDJSON_FORCE_IMPLEMENTATION`
and `SIMDUTF_FORCE_IMPLEMENTATION` (`=fallback`). Consequence for tl:
faking CPUID-style answers cannot downgrade these kernels — if the
interpreter lacks an instruction the NEON kernel emits, the guest
traps (exit 126) no matter what sysctl says. tl must therefore (a)
advertise only the feature subset it actually executes (§4), and
(b) implement the handful of NEON families in §5, led by `TBL/TBX`
and `TST`, which all three hot paths need and tl does not have.
Today tl does neither: guest `_sysctlbyname` resolves straight to the
host x86_64 libSystem (§3), and the NEON subset lacks those families.

## 1. How each library detects the CPU (upstream, per platform)

| | simdjson | simdutf | ada-url |
|---|---|---|---|
| Kernel names | `icelake` (AVX512F/VBMI/VBMI2/DQ/CD/BW/VL), `haswell` (AVX2+BMI+PCLMUL), `westmere` (SSE4.2), `arm64` (NEON), `ppc64`, `lsx`/`lasx`, `fallback` | `icelake`, `haswell`, `westmere`, `arm64`, `ppc64`, `rvv`, `lsx`/`lasx`, `fallback` (same naming scheme) | no named kernels; `ADA_NEON` / `ADA_SSE2` / `ADA_PARSER_SSSE3` compile-time paths in `parser.cpp`, `helpers.cpp`, `unicode.cpp` |
| Compile-time gate | `SIMDJSON_IMPLEMENTATION_ARM64 = SIMDJSON_IS_ARM64`; `SIMDJSON_CAN_ALWAYS_RUN_ARM64 1` on aarch64. `…_ICELAKE` requires `SIMDJSON_IS_X86_64` — never true in an arm64 binary | `SIMDUTF_IMPLEMENTATION_ARM64 = SIMDUTF_IS_ARM64`; `…_CAN_ALWAYS_RUN_ARM64 1` | `ADA_NEON 1` iff `__aarch64__ \|\| _M_ARM64` (`ada/common_defs.h`); SSSE3/SSE2 branches are x86-only |
| Runtime detection, x86 | `__cpuid` leaves 1/7 + `xgetbv` (SSE4.2 / AVX2 / AVX512 sets) in `supported_by_runtime_system()` | same, in `internal::detect_supported_architectures()` (`src/simdutf/internal/isadetection.h`) | none (compile-time only) |
| Runtime detection, arm64 Linux | none needed: NEON is mandatory in ARMv8-A, the arm64 impl's `supported_by_runtime_system()` is unconditionally true; dispatch list contains only `arm64`+`fallback` | `getauxval(AT_HWCAP)`/`(AT_HWCAP2)`: sets `SVE` if `HWCAP_SVE`, `SVE2` only if SVE also set (pre-6.14 kernels set SVE2 for SME-only parts); NEON assumed | none |
| Runtime detection, arm64 macOS | **none — no sysctl call.** `detect_supported_architectures()`… equivalent path simply returns `NEON` ("On other systems (e.g. macOS, where Apple Silicon has no SVE), we only report NEON") | same fall-through: Linux/Windows branches compiled out on Darwin (`#if defined(__linux__)` / `_WIN32`), result is `NEON` only. No sysctl, no `IsProcessorFeaturePresent` | none |
| Manual force | `SIMDJSON_FORCE_IMPLEMENTATION=fallback` env, or assign `get_available_implementations()["fallback"]` | `SIMDUTF_FORCE_IMPLEMENTATION=fallback` env in `set_best()` | none (rebuild with scalar/SSE macros off) |
| Optional simdutf inside ada | — | `ADA_USE_SIMDUTF` (default **OFF**): when ON, ada's UTF validation inherits the simdutf row above | — |

Notes and caveats:

- simdjson's docs state it plainly: "on 64-bit ARM it will include just
  one [implementation] since running dispatching is unnecessary." The
  selection happens lazily on first `parse()`/`load()` via
  `get_active_implementation()`.
- SVE2 is a moving target (2026): simdutf master now carries `SVE`/
  `SVE2` bits in its instruction-set enum and Linux `getauxval`
  detection, but its shipped implementation list still has no separate
  SVE2 singleton (single-implementation macro counts `arm64` only);
  simdjson has an open/merged-late SVE2 `svmatch` classify path gated
  on SVE2 being both compiled-in and runtime-present. Apple Silicon
  has no SVE at all, and a Mach-O guest built by Apple clang for
  `arm64-apple-macosx` does not enable SVE codegen — so today neither
  path can be selected under tl. tl must still never advertise SVE
  (§4), because a future/self-built guest kernel could probe for it.
- `__builtin_cpu_init`/`__builtin_cpu_supports` (GCC libgcc, ELF) and
  `getauxval` (glibc) are *not* used by any of the three on macOS.
  They appear only in ported Linux code statically including its own
  detector (Highway, folly, Rust `std::arch` is sysctl-based on
  Darwin, etc.). §4 specifies tl stubs for them anyway: today such a
  guest import falls through `resolve_symbol()` to the generic
  stub-returning-0, which is silently wrong for `AT_PAGESZ`-style
  queries and ambiguous for feature queries.

## 2. What tl does today (verified in `src/tl.c`)

- **Imports:** `resolve_symbol()` (`src/tl.c:123`) strips one `_`,
  checks guest-defined symbols, then `dlsym`s libSystem/`RTLD_DEFAULT`,
  else `host_stub` returning 0. There is **no `_sysctlbyname`/
  `_sysctl`/`_getauxval`/`__builtin_cpu_*` handling anywhere in
  `src/tl.c`** (grep-verified). So a guest probe currently receives
  the *host Intel* answers: `hw.machine`→`"x86_64"`,
  `hw.optional.sse4_2`/`avx2_0`→1, `hw.optional.arm64`→`ENOENT`/0,
  `hw.cpufamily`→an Intel family value. This contradicts the design in
  `agents-app/06-dyld-stubs.md` §4.4 (override `hw.machine`→`"arm64"`,
  `hw.optional.arm64`→1, `hw.cpu64bit_capable`→1), which is not yet
  implemented. §4 extends that table to the full feature matrix.
- **Interpreter NEON subset** (`src/tl.c:1260–1692`, `cpu.v[32][2]` at
  `:164`): three-same (logic incl. BSL/BIT, ADD/SUB, CMEQ/CMGT/CMGE,
  MAX/MIN, variable shifts, MUL, MLA/MLS, FP three-same S/D), three-
  different long (ADDL/SUBL/MLAL/MULL/ABAL), two-reg misc partial
  (MVN, CMEQ/CMLE/CMGT/CMGE-by-zero, CLS/CLZ, CNT, REV, FABS/FNEG/
  FSQRT, SCVTF/UCVTF/FRINT/FCVT vector), across-lanes (ADDV and
  MAXV/MINV-class reductions), `EXT`, `ZIP/UZP/TRN` permutes, copy
  class (DUP-GP, INS-GP, SMOV, UMOV, one scalar-INS form), shift-by-
  imm partial (SHL, SSHR/USHR, SRSHR/URSHR, SQSHL/UQSHL/SQSHLU,
  fixed-point SCVTF/FCVTZS), MOVI/MVNI partial, SIMD single-reg
  ld/st (unsigned/unscaled/pre/post; **register-offset → undef**,
  `:1669`), SIMD ld/st pair (`STP/LDP Q`), scalar FP S/D.
  Anything else hits `undef:` → diagnostic + exit 126 (`:1876`).
  `README.md:78` matches: "half-precision arithmetic" not yet.

## 3. Kernel selected for an arm64 Mach-O guest under tl

| Guest binary links | Selected kernel | Fallback reachable? |
|---|---|---|
| simdjson (default build) | `arm64` NEON, 64-byte blocks (4×`uint8x16_t` chunks) | only via `SIMDJSON_FORCE_IMPLEMENTATION=fallback` or programmatic override; **not** via any sysctl answer |
| simdutf (default build) | `arm64` NEON | only via `SIMDUTF_FORCE_IMPLEMENTATION=fallback` |
| ada-url (default, `ADA_USE_SIMDUTF=OFF`) | NEON code compiled in (`vld1q`/`vqtbl1q`/`vtstq` paths); scalar loops only for <16-byte tails *inside* the same functions | no runtime fallback exists to select |
| ada-url with `ADA_USE_SIMDUTF=ON` | simdutf `arm64` above | via simdutf env |
| any of them, icelake/haswell/westmere | **never** — x86-only implementations, not compiled into an aarch64 binary (`SIMDJSON_IMPLEMENTATION_ICELAKE` requires `SIMDJSON_IS_X86_64`) | — |

So for tl the question is binary: either the interpreter executes the
NEON kernel's instruction families (§5), or the user runs the guest
with the `*_FORCE_IMPLEMENTATION=fallback` env var (documented escape
hatch; ada has none — ada guests are hard-blocked by §5-P0 until
`TBL`/`TST` land).

## 4. What tl must answer to CPU probes

**Policy: advertise `min(real Apple Silicon, tl interpreter subset)`.**
Never return success/1 for a feature whose instructions tl cannot
execute, even when real M-series silicon has it — a successful probe
sends the guest down a path that traps 126 instead of its scalar
fallback. Conversely return probe *misses* (`ENOENT`) for names tl
does not know at all, so probes look like misses, not faked success
(same rule as `agents-app/06` §4.4). Known-but-unexecuted features
return success with value **0** (Apple semantics: 1 = implemented,
0 = implemented-but-not-recommended, error = nonexistent; 0 is the
safe member that every sane probe treats as "absent").

### 4.1 `sysctlbyname` / `sysctl` wrapper (consult before `dlsym` for `_sysctlbyname`, `_sysctl`)

Honour the `*oldlenp` contract: query with `oldp==NULL` → `-1`/
0-length-success convention of the kernel (`ENOMEM` with
`*oldlenp` set to needed size on a too-small buffer); copy
`min(needed, *oldlenp)`; on `-1` copy host errno into the guest errno
cell (per `agents-app/06` §4.4/§5). Value type for `hw.optional.*` is
`uint32_t` (guests allocate `int`/`uint32_t`; write 4 bytes and report
4 even when the guest buffer is larger).

| Name (all aliases → same answer) | Answer | Why |
|---|---|---|
| `hw.machine`, `CTL_HW/HW_MACHINE` | `"arm64"` | existing design (`agents-app/06` §4.4) |
| `hw.optional.arm64` | `1` | identity: guest *is* arm64 |
| `hw.optional.AdvSIMD`, legacy `hw.optional.neon`, `hw.optional.arm.AdvSIMD` | `1` | NEON subset exists (partial — see §5 caveat) |
| `hw.optional.floatingpoint` | `1` | scalar FP S/D implemented |
| `hw.cpu64bit_capable` | `1` | existing design |
| `hw.optional.arm.FEAT_PMULL`, `…FEAT_AES` | `0` | `PMULL`/AES (`AESE…`) not implemented (§5); simdjson's PMULL `prefix_xor` is commented out upstream, scalar ladder is used — safe |
| `hw.optional.arm.FEAT_SHA1`, `…FEAT_SHA256`, `…FEAT_SHA3` (+ legacy `hw.optional.armv8_2_sha3`), `…FEAT_SHA512` (+ legacy) | `0` | SHA scalar insns not implemented |
| `hw.optional.armv8_crc32`, `hw.optional.arm.FEAT_CRC32` | `0` | CRC32 DP-2 insns rejected by decoder |
| `hw.optional.arm.FEAT_LSE`, legacy `hw.optional.armv8_1_atomics` | `0` | LSE atomics not implemented; keeps guest C++ `std::atomic` on LL/SC paths tl handles (audit with threads agent) |
| `hw.optional.arm.FEAT_DotProd`, `…FEAT_I8MM`, `…FEAT_BF16`, `…FEAT_FP16`, `…FEAT_FHM` (+ legacy `hw.optional.neon_fp16`, `hw.optional.neon_hpfp`→`AdvSIMD_HPFPCvt`), `…FEAT_FCMA`, `…FEAT_FRINTTS`, `…FEAT_RDM`, `…FEAT_JSCVT` | `0` | SDOT/UDOT, I8MM, BF16, FP16, FCMA, FRINT32Z, SQRDMULH, FJCVTZS: none implemented |
| `hw.optional.arm.FEAT_SVE`, `…FEAT_SVE2`, any `…FEAT_SME*`, `…FEAT_BTI`, `…FEAT_MTE*` | `0` (or `ENOENT`) | no SVE/SME on Apple Silicon (true answer) and tl traps SVE class outright |
| all x86 names: `hw.optional.sse3`, `…ssse3`/`supplementalsse3`, `…sse4_1/4_2`, `…avx1_0`, `…avx2_0`, `…avx512*` | `0`/`ENOENT` | host Intel answers must not leak to an arm64 guest |
| `hw.optional.*` anything else, all unknown names | `-1`, `ENOENT` | probe-miss semantics (`agents-app/06` §4.4) |
| `hw.cpufamily` | `0` (unknown `uint32_t`) | host value is an Intel family; real families (M1 `0x1B588BB3`, M2 `0xDA33D83D`, M3 `0x8765EDEA`) imply feature sets tl does not execute. 0 makes tuning code (Go `cpu`, Highway) pick generic thresholds |
| `hw.pagesize`, `CTL_HW/HW_PAGESIZE` | tl's actual mapping granularity (4096 today) | kernels use page size only for buffer-safety margins; claiming Apple Silicon's 16384 while tl maps 4096 breaks guest `mmap` assumptions. Change together if tl ever maps 16K |
| `hw.cachelinesize` | host/tl actual (64) | same reasoning; no kernel here executes cache ops |
| everything else (`hw.memsize`, `hw.ncpu`, `kern.*`, …) | host passthrough via `dlsym` | unchanged |

The `_sysctl(mib,…)` form gets the same treatment for
`CTL_HW(6)/HW_MACHINE(1)`→`"arm64"`, `HW_CPU64BIT_CAPABLE`,
`HW_PAGESIZE`, `HW_CACHE_LINESIZE`; all other mibs passthrough. Note
`hw.optional.*` has no mib equivalent — name-based only.

### 4.2 `getauxval` (Linux equivalent; Mach-O guests normally don't import it)

Add a tl implementation for `_getauxval` consulted before `dlsym`
(absent in libSystem, so today it stub-returns 0):

| Type | Answer |
|---|---|
| `AT_HWCAP` (16) | `HWCAP_FP (1<<0) \| HWCAP_ASIMD (1<<1)` only — no CRC32(1<<7)/ATOMICS(1<<8)/AES/PMULL/SHA bits, matching §4.1 |
| `AT_HWCAP2` (26) | `0` — no SVE2, no DotProd bit (`HWCAP2_SVE2 1<<1`), nothing else advertised |
| `AT_PAGESZ` (6) | tl page size (4096) — a 0 here (today's stub) is a divide-by-zero-class bug in ported code |
| `AT_CLKTCK` (17) | `100` |
| anything else | `0` (Linux semantics for unknown type) |

### 4.3 `__builtin_cpu_init` / `__builtin_cpu_supports` (GCC/libgcc ELF mechanism)

Apple-clang Mach-O guests essentially never import these, but a
GCC-built aarch64 guest (or shim) may. tl stubs, consulted before
`dlsym`: `__builtin_cpu_init()` → no-op; `__builtin_cpu_supports(s)`
→ nonzero **only** for `"neon"`/`"asimd"` (and arguably `"fp"`), `0`
for `"sve"`, `"sve2"`, `"dotprod"`, `"bf16"`, `"fp16"`, `"aes"`,
`"pmull"`, `"sha1"`, `"sha2"`, `"crc"`, `"lse"`, and for every x86
feature string (`"sse4.2"`, `"avx2"`, `"avx512f"`, …). Feature
strings are exact-match; unknown → 0.

## 5. Instructions the selected kernels use that tl does not execute yet

Status below is against `src/tl.c` as read (§2). "Missing" = falls to
`undef:` → exit 126. Intrinsics evidence: simdjson `src/arm64.cpp`
(`classify`) + `include/simdjson/arm64/simd.h` (`lookup_16`,
`to_bitmask`, `compress`, `load_partial`); simdutf `src/arm64/*`
(validate/convert kernels, `arm64.cpp` counters); ada
`src/parser.cpp`, `src/helpers.cpp`, `src/unicode.cpp`,
`checkers-inl.h`, `url_pattern_list-inl.h`.

### P0 — blocks all three on their first hot loop

| Family (mnemonic) | Intrinsic(s) | Used by | tl status |
|---|---|---|---|
| **TBL / TBX** (1-, 2-, 3-, 4-table) | `vqtbl1q_u8`, `vqtbx1q_u8`, `vqtbl2q_u8` | simdjson stage-1 classify + `lookup_16`/`compress` (the `(b+3)>>4` op/ws tables); simdutf UTF pack/shuffle LUTs (`vqtbl1q_u8` in utf8↔16/32, latin1); ada nibble-table host-delimiter / tabs-or-newline / IPv4 scans | **missing** — encoding class bits11-10=00 falls through every ASIMD handler |
| **TST** (vector) | `vtstq_u8` | ada (`neon_table_stop`, `find_next_host_delimiter`: "vtstq gives a proper comparison mask, unlike AND") | **missing** — three-same opcode 00100 not in tl's handled list |
| **Narrowing shifts**: `SHRN/USHRN/SRSHRN/URSHRN/SQSHRN/UQSHRN/SQSHRUN`; **saturating narrow** `SQXTN/UQXTN/SQXTUN` | `vshrn_n_u16/u64`, `vmovn_u32/u16` | simdutf everywhere (`vmovn_u32` in utf32→utf8, `vshrn_n_u16(…,8/31)` in validate_utf16/utf32 masks); ada (`vshrn_n_u16(…,4)` nibble-mask reduction in `unicode.cpp`, `url_pattern_list` slash scan) | **missing** — shift-by-imm handler covers only SHL/SSHR/USHR/SRSHR/URSHR/SQSHL-family/SCVTF/FCVTZS |

### P1 — needed by simdjson/simdutf kernels right after P0

| Family | Intrinsic(s) | Used by | tl status |
|---|---|---|---|
| Pairwise add `PADD`; pairwise-long reductions `SADDLV/UADDLV`, `FADDLV` | `vpaddq_u8` (simdjson `to_bitmask`: AND + two `vpaddq` to fold 16 mask bytes → 64-bit mask); `vaddlvq_*` is `ADDV` (implemented) | simdjson stage 1 | **missing** (PADD encoding has bits11-10=10, Rm in the Rm field — no handler) |
| Saturating add/sub `QADD/QSUB/SQADD/UQADD/SQSUB/UQSUB` (+ `QADD` scalar) | `vqsubq_u8` (simdjson `saturating_sub` for u8 lanes) | simdjson `simd.h` | **missing** — three-same opcodes 00000/00001 not handled |
| Halving add/sub `HADD/UHADD/RHADD/URHADD`, absolute difference `SABD/UABD`, `SQDMULH` | `vhaddq_s8`, `vqdmulhq_s16`, … | simdutf validate (accumulator compares), base64 | **missing** |
| Shift-and-accumulate `SRSRA/URSRA`; shift-insert `SLI/SRI` | `vsraq_n_u8/u32` (simdutf utf8-validate accumulators, utf8→16 magic), `vsliq_n_u32/u16` (surrogate expansion), `vsriq` | simdutf | **missing** — shift-by-imm opcodes outside tl's {0,4,10,12,14,28,31} |
| Shift-left-long `SSHLL/USHLL` | `vshll_n_*` widening forms | simdutf conversions | **missing** |
| Multi-structure ld/st: `LD1{…}×2/×3/×4`, `LD2/ST2/LD3/ST3/LD4/ST4`, replicate `LD1R/LD2R…` | `vld1q_u32_x2`, `vst2q_u16`, `vld2q_u8`, `vld1q_dup_*` | simdutf (`vld1q_*_x2` in utf32→16, `vst2q_u16` interleaved store in utf8→32; note newer utf16fix replaced some `vld2q/vst2q` with plain loads + `UZP`, reducing but not eliminating this) | **missing** — tl has single-reg `LD1/ST1` and `LDP/STP Q` only |
| SIMD ld/st register-offset | `vld1q_s32(ptr+i)` with register index after unrolling | any kernel the compiler unrolls with indexed addressing | **missing** (`goto undef`, `src/tl.c:1669`) — GP register-offset exists, SIMD does not |
| By-element multiply-accumulate `MLA/MLS/SQDMULH` (vector & scalar by element), `FMLA` by element | `vmlaq_laneq_*`, `vqdmlaq_laneq_*`, `vmull_laneq_*` | base64/number kernels where the compiler picks lane forms — confirm by disassembly (§6) | **missing** — no by-element class handler |

### P2 — only if a probe/disassembly proves the guest emits it

| Family | When it appears | tl status |
|---|---|---|
| `PMULL/PMULL2` (poly multiply, FEAT_PMULL) | simdjson `prefix_xor` has the `vmull_p64` version **commented out** (scalar shift-XOR ladder used instead, `arm64/bitmask.h`); nothing else in the three kernels uses it | missing; advertise 0 (§4.1) so no guest selects it |
| AES `AESE/AESD/AESMC/AESIMC` | crypto guests only | missing; advertise 0 |
| `SDOT/UDOT` (FEAT_DotProd), `SMMLA` (I8MM), BF16 `BFDOT/BFCVTN/FMLAL` | only kernels that probe DotProd/BF16 first — none of the three NEON kernels do | missing; advertise 0 |
| FP16 vector (`FADD Hn.8H`, `FCVT H↔S`, `FMLAL` half) | FEAT_FP16/FHM-probing guests | missing (`type>1` → undef; README: half not yet); advertise 0 |
| `DUP (element)`, `INS (element)` to non-zero lane, `vcombine_u8/u16` lowering | `vdup_lane_*`, `vget_lane_*` (implemented via SMOV/UMOV), `vcombine` in simdjson `load_partial` | tl has DUP-GP/INS-GP/SMOV/UMOV + one scalar-INS form; element-DUP/INS forms need a disassembly audit before claiming |
| CRC32 scalar (`CRC32B/H/W/X`, `CRC32C*`) | zlib-style guests, not these three | missing (DP-2 opcodes other than UDIV/SDIV rejected); advertise 0 |
| SVE/SVE2 (`LD1 SVE{…}`, `MATCH`, predicated ops) | future simdjson `svmatch`/simdutf SVE2 kernels on Linux-built guests | missing by design (trap, exit 126); **never advertise** — Apple Silicon answer is "none" |

Already-executed families the kernels rely on (do not regress):
`LD1/ST1` Q loads/stores, `DUP` splat (`MOVI`/`vdupq_n_*`), `CMEQ/
CMGE/CMGT/CMLE(zero)`, `CGE/CLE` forms, logic incl. `BSL/BIT`,
`ZIP/UZP/TRN/EXT`, `CNT`, `CLZ/CLS`, `REV*`, shift-by-imm
`SHL/USHR/SRSHR`, variable shifts `SSHL/USHL`, `MUL/MLA(short)`,
long `MULL/MLAL/ADDL/SUBL/ABAL`, `ADDV/MAXV/MINV` across-lanes,
scalar `FMOV` GP↔SIMD (ada's `vdupd_lane_f64` zero-check variant
when `ADA_NEON_SAFE_ZERO_CHECK==0`, else GP compare). Audit note:
tl's `BIF` lane is explicitly approximate (`src/tl.c:1303` "BIF approx
by BSL form") and the two-reg-misc `FRINT` mapping is rough
(`:1390–1417`) — kernels here use `BSL` and integer work, but verify
`BIF/BIT` against vectors before trusting them.

## 6. Implementation order for the decoder

1. **TBL/TBX** (len 0–3 tables) — unblocks classify/lookup in all three.
2. **TST** (vector, all sizes) — one three-same opcode row; ada P0.
3. **SHRN-family + SQXTN/UQXTN/SQXTUN** — narrowing shift-by-imm
   opcodes + two-reg-misc narrow rows; simdutf/ada P0.
4. **PADD + SADDLV/UADDLV/FADDLV** — simdjson `to_bitmask`.
5. **QADD/QSUB family, HADD/RHADD, SABD/UABD, SQDMULH** (three-same
   saturating/halving rows).
6. **SRSRA/URSRA, SLI/SRI, SSHLL/USHLL** (remaining shift-by-imm rows).
7. **Multi-structure LD/ST** (`LD1×2-4`, `LD2-4/ST2-4`, `LD1R`) +
   **SIMD register-offset ld/st**.
8. By-element class, DUP/INS-element audit, then P2 families only on
   disassembly evidence.

All are lane-loop friendly in tl's existing style (`get_v128`/
`set_v128`/`get_elem`), matching how backends/16 §6 Phase-3 prescribes
lane-wise correctness before widening.

## 7. Verification

1. **Probe fixture:** arm64 guest calling `sysctlbyname` for every
   §4.1 name (plus oldlen==0 queries and unknown names → `-1/ENOENT`),
   `sysctl(CTL_HW,HW_MACHINE)`, `getauxval(AT_HWCAP/AT_HWCAP2/
   AT_PAGESZ)`, `__builtin_cpu_supports("neon"/"sve"/"avx2")`.
   Assert the §4 tables byte-for-byte, errno preserved on success.
2. **Kernel fixtures** (amalgamated/singleheader builds,
   `clang -target arm64-apple-macosx13.0`):
   - simdjson: parse a multi-KB JSON doc (stage-1 classify +
     `to_bitmask` + string scan) and a base64 field; assert
     `get_active_implementation()->name()=="arm64"`; rerun with
     `SIMDJSON_FORCE_IMPLEMENTATION=fallback` and diff results.
   - simdutf: `validate_utf8`, utf8→utf16le/be, utf16→utf8,
     utf8→utf32, utf32→utf8/16, latin1↔utf8/16, base64 round-trips
     on mixed 1/2/3/4-byte corpora incl. surrogates; assert
     `get_active_implementation()->name()=="arm64"`, same fallback
     cross-check via `SIMDUTF_FORCE_IMPLEMENTATION=fallback`.
   - ada: parse the upstream URL test set (host-delimiter + IPv4
     NEON paths need ≥16-byte hosts), `has_tabs_or_newline` inputs.
3. **Disassembly audit:** `llvm-objdump -d` each fixture, grep for
   `tbl|tbx|(^|\s)tst(\s|$)|padd|uqsub|sqsub|uqadd|usra|ssra|sli|sri|
   sshll|ushll|ld2|st2|ld1r|sdot|pmull|fmla` and confirm every emitted
   mnemonic is §5-implemented or on the §6 list — this is the ground
   truth for P1/P2 by-element and DUP/INS-element questions.
4. **Regression:** existing `make test` guests still pass; trap
   message for a deliberately SVE-encoded word remains exit 126 with
   guest PC (no silent misdecode).

## 8. Assumptions / open questions

- Upstream statements are as of the 2026 masters fetched for this
  note; simdjson/simdutf SVE2 work is in flight — re-check §1/§3 when
  either ships an SVE2 kernel before changing the "never advertise
  SVE" rule (the rule itself stays: tl cannot execute SVE).
- `hw.optional.AdvSIMD` spelling/casing follows Apple's
  "Determining Instruction Set Characteristics" doc; tl should accept
  every alias in §4.1 case-sensitively as listed and let unknown
  casings miss with `ENOENT` (probe code that matters uses the
  documented spellings or the legacy ones).
- Whether real Apple Silicon's `FEAT_LSE=1` interacts with tl's
  guest-thread atomics is the threads agent's call; this note only
  fixes the probe answer (`0`) to match the decoder.
