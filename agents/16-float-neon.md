# 16 — Floating-Point (Scalar FP) and SIMD/NEON Plan

Agent 16/20. Status: design proposal, not implemented. Depends on the
register-map/CPU-state, decoder, memory, and host-call agents by name;
this file does not fix their internal choices beyond the interfaces
stated in §2 and §5.

## 0. Assumptions and one-line summary

- Guest: little-endian AArch64 (AAPCS64). Host: x86_64 SysV
  (Linux/macOS profile TBD by the host-call agent; both use the same
  FP/GP register banks — see §5.4).
- MVP is **integer-only first**: FP compute lands next, FP host-call
  marshaling after that, NEON last. A guest FP instruction or an FP
  host-call argument in an earlier phase traps cleanly instead of
  executing half-correctly (§7).
- Guest V registers live in the CPU context, not in host XMM registers
  (§3). Scalar FP is translated to SSE2 scalar ops in-block (§4).
  NEON/SVE/SME is deferred and traps (§6).

## 1. Scope

In scope, in landing order:

1. Phase 0 (MVP): decode-and-trap for every FP/SIMD instruction and
   for host calls with FP arguments/returns (§7).
2. Phase 1: scalar FP compute — `fadd fsub fmul fdiv fmax fmin fmaxnm fminnm fnmul`,
   `fabs fneg fsqrt`, `fcmp/fcmpe`, `scvtf ucvtf`, `fcvt` (int↔float,
   float↔float), `fmov` (register/immediate/GP-transfer), `frint*`,
   fused `fmadd/fmsub/fnmadd/fnmsub`.
3. Phase 2: FP host-call marshaling, both directions (§5).
4. Phase 3: NEON subset, then remaining FP corners (half, HFA,
   quad long double) (§6, §8).

Out of scope throughout: SVE/SME, hardware FP traps to the guest,
byte-exact NaN payload propagation (see §4.5), guest `FPCR` trap
enables, `_Float128`/x86 80-bit `long double` conversion.

## 2. Interfaces consumed

| From | Needed here |
|---|---|
| CPU-state agent | Guest context struct; a `V0..V31` file + `FPSR`/`FPCR` fields (§3); thread-creation zero-init. |
| Decoder agent | Instruction classification that distinguishes scalar-FP from SIMD by opcode fields (type size S/D/H vs. arrangement), so the translator never guesses. |
| Host-call agent | Block-exit/full-sync convention, host-call trampoline location, stack-layout/alignment constants, variadic flag convention. |
| Memory agent | `LDR/STR` of B/H/S/D/Q widths into the same V file (Phase 3 for Q). Scalar FP ops themselves take registers only. |

If any of these change shape, §3/§5 are the only sections to re-check.

## 3. V registers and FP state

### 3.1 File layout

32 registers × 128 bits = 512 bytes in the guest context, 16-byte
aligned, one union per register:

```c
typedef union {
    uint8_t  u8[16];
    uint16_t u16[8];
    uint32_t u32[4];
    uint64_t u64[2];
    float    f32[4];   // low lane = the scalar S view
    double   f64[2];   // low lane = the scalar D view
    __m128   q;        // full Q view (NEON, Phase 3)
} vreg_t;              // vreg_t v[32]; in guest CPU context
```

Sub-register views alias the low bits, as on hardware:

| View | Bits used | On write (scalar data-processing) |
|---|---|---|
| `Bn` | [7:0] | see NEON rules, Phase 3 (not §4) |
| `Hn` | [15:0] | bits [127:16] zeroed for scalar FP ops |
| `Sn` | [31:0] | bits [127:32] zeroed |
| `Dn` | [63:0] | bits [127:64] zeroed |
| `Qn` | [127:0] | full replace |

Reads of `Hn/Sn/Dn` ignore upper bits. The zeroing rule matters:
it is observable via a later `Qn` read, `STR Qn`, or GP transfer of
the top half (`FMOV Xd, Vn.D[1]`-style insns), so translated scalar
ops must zero, not merely not-write, the upper bits — except where
an instruction specification explicitly preserves them (memory-agent
and NEON `INS`/`DUP`-element cases, Phase 3). FP loads `LDR Sn/Dn`
follow the same zeroing; `LDR Hn` likewise. This table is a test
oracle (§9), not a suggestion.

### 3.2 Why context-resident, not XMM-mapped (MVP)

x86-64 has only 16 XMM registers against 32 guest V registers, all
caller-saved in both ABIs. Mapping `V0..V15`→`xmm0..xmm15` would make
every host call a spill/restore problem and every block exit a sync
problem, for no MVP benefit. Instead:

- Translated code loads a V operand into a scratch XMM, operates,
  stores back to the context, all inside one translation block.
- A host call is therefore trivially safe for FP state: nothing live
  in XMM across the call except what §5 puts there deliberately.
- Cost: a load+store pair per FP operand. Accepted for MVP; a future
  register allocator may keep hot V values in XMM *within* a block
  (never across a host call without spilling to context) — that is an
  optimisation behind the same interface, not a redesign.

### 3.3 `FPSR` / `FPCR`

- `FPSR[31:28]` = N Z C V. These are **FP** condition flags, written
  only by `fcmp/fcmpe`, and are distinct from the integer NZCV
  register. Translators must never route `fcmp` results to integer
  flags (host `ucomiss` sets EFLAGS; §4.3 translates and clears it).
- `FPSR` exception-accumulate bits (invalid, div-by-zero, overflow,
  underflow, inexact, denormal-input) and `FPCR` (rounding mode
  `RMode[23:22]`, `FZ`, `DN`, trap enables): stored in context.
  Policy for MVP/Phase 1:
  - Rounding mode: assume `RN`. If `RMode != RN` at block entry,
    either set host MXCSR rounding bits for the block and restore
    them at every exit (§4.4), or take a slow path. Do not silently
    compute RN.
  - Exception flags: accumulate from MXCSR status bits at sync
    points (block exit, host call) into `FPSR`. Cheap version: set
    the inexact bit whenever MXCSR.PE is seen set-and-sticky.
  - Trap enables in `FPCR`: ignored in MVP/Phase 1 (host MXCSR
    exception masks forced on, §4.4). A guest that enables traps
    gets IEEE results but no signal — documented deviation, revisit
    only if a test program requires it.
  - `FZ` (flush-to-zero) / `DN` (default NaN): map to MXCSR DAZ/FTZ
    at the same sync points when set; initially treat as RN-only
    unless a test needs them.

## 4. Scalar FP translation (Phase 1)

Baseline host ISA: SSE2 scalar `ss/sd` forms only (guaranteed on
x86-64). SSE4.1/FMA/AVX are optional fast paths behind CPUID
dispatch, never assumed (§8). `S` source/destination width ⇒
`ss` form and low-32 context lane; `D` ⇒ `sd` form, lanes as above.

### 4.1 Arithmetic

| Guest | Host (S / D) | Notes |
|---|---|---|
| `fadd` | `addss` / `addsd` | — |
| `fsub` | `subss` / `subsd` | operand order preserved |
| `fmul` | `mulss` / `mulsd` | — |
| `fdiv` | `divss` / `divsd` | IEEE result incl. Inf/NaN; no trap (§4.4) |
| `fnmul` | `mulss/sd` + sign flip of result | negate after multiply; zero/NaN sign must match spec — prefer XOR sign bit on a scratch copy of an operand **before** multiply only if NaN sign handling is verified by tests, else negate result |
| `fmadd` etc. | `vfmadd*ss/sd` if FMA present | else libm `fma/fmaf` host call; a plain `mul`+`add` sequence is **wrong** (double rounding) and is not an acceptable fallback |
| `fabs` | `andps/andpd` with sign-bit mask | on a loaded copy; store back |
| `fneg` | `xorps/xorpd` with sign-bit mask | — |
| `fsqrt` | `sqrtss` / `sqrtsd` | negative ⇒ NaN, invalid flag via MXCSR |
| `fmax/fmin`, `fmaxnm/fminnm` | helper, not raw `maxss/minss` | Semantics differ by instruction and by `FPCR.AH`/`DN`: plain `fmax` (AH=0) yields a quiet NaN if *either* operand is NaN, with −0 comparing below +0; `fmaxnm` returns the numeric operand when exactly one input is a quiet NaN. x86 `maxss/minss` instead returns the *second* operand on any NaN and has its own ±0 rule, so it matches neither form in all cases. MVP: `ucomiss` unordered check (PF) plus explicit fixups — quiet NaN for `fmax`, numeric operand for `fmaxnm`, `fmax(+0,−0)=+0` / `fmin=−0` — pinned by §9 vectors for both AH settings before any inlining. |
| `frintn/p/m/z/a/x` | `roundss/sd` imm8 (SSE4.1) or helper | `n`=RN-ties-even, `p`=RP, `m`=RM, `z`=RZ(trunc), `a`=ties-away (no direct `roundss` mode — helper), `x`=ties-away ignore-inexact. Without SSE4.1: host libm `rint/nearbyint/trunc` or constant tricks; MVP may trap `frint*` until SSE4.1 dispatch exists. |

`fmov` immediate: materialise exactly per AArch64 modified-immediate
encoding into the low lane (host constants can be built with integer
ops — no FP constant pool needed). `fmov` GP↔FP transfers move raw
bits (`movd/movq` to/from the context lane), never through an FP
arithmetic op, so NaN payloads and signalling bits survive.

### 4.2 Conversions

Rounding for `scvtf`/`fcvt`-float and `fcvt*`-to-int is governed by
`FPCR.RMode` except the fixed-mode forms (`fcvtzs`=RZ, `fcvtms`=RM,
`fcvtps`=RP, `fcvtns`=RN, `fcvtas`=ties-away, `fcvtxn`=RN-ties-even,
int result only). SSE `cvtsi2ss/sd` and `cvtsd2si`-family use MXCSR
rounding, so the translator either (a) sets MXCSR to the instruction's
mode for that op, or (b) uses the truncating `cvtt*` form when the
mode is RZ. Per-op MXCSR flips are expensive; the block-entry
whole-block mode (§3.3) plus `cvtt` for RZ forms is the MVP plan,
with a slow path when a non-RZ fixed-mode op appears in an RN block.

| Guest | Host | Trap (x86 ≠ AArch64) |
|---|---|---|
| `scvtf Sn/Wn`, `scvtf Dn/Xn` (signed) | `cvtsi2ss/sd` from 32-bit sign-extended / 64-bit GP value | none; matches semantics |
| `ucvtf` (unsigned) | helper for 64-bit | x86 has no unsigned convert; naive signed convert goes negative ≥2⁶³. Use host runtime (`__floatundisf/df`) or the subtract-2⁶³-in-float trick in a slow path. 32-bit unsigned: zero-extend then signed-convert is exact enough only with care ≥2³¹ — same helper. |
| `fcvt Sn↔Dn` | `cvtss2sd` / `cvtsd2ss` | rounding per `FPCR`; narrowing overflow→Inf, underflow→0 as IEEE. |
| `fcvt H↔S/D`, `fcvt` to/from H generally | **deferred** | no baseline host FP16; F16C (`vcvtph2ps`) is an optional Phase-3 path, else software helper. MVP: trap, don't approximate. |
| `fcvtzs/ms/ps/ns/as` to W/X (float→int) | `cvttss2si` (RZ forms) or MXCSR-mode `cvtsd2si` etc. | **Saturation mismatch (must handle):** AArch64 saturates to INT_MAX/INT_MIN on overflow and yields 0 for NaN. x86 converts overflow/NaN to the "indefinite" value `0x80000000…`, which coincides with INT_MIN only at 64-bit low saturation and is wrong everywhere else. MVP: branchy fixup — compare-converted sanity check (NaN check, clamp checks against bounds as doubles where exact, §9 vectors) or a small helper. Never emit a bare `cvttss2si` to a 32-bit destination. |
| `scvtf` with fixed-point (`#fbits`) | helper | shift-scale after convert; MVP trap unless a test needs it. |

### 4.3 `fcmp` / `fcmpe`

`ucomiss/ucomisd` sets ZF/PF/CF analogously to the AArch64 result.
Mapping to `FPSR[31:28]` (N,Z,C,V):

| Relation | N | Z | C | V |
|---|---|---|---|---|
| greater | 0 | 0 | 1 | 0 |
| less | 1 | 0 | 0 | 0 |
| equal (incl. ±0) | 0 | 1 | 1 | 0 |
| unordered (any NaN) | 0 | 0 | 1 | 1 |

Translator emits the compare, then materialises the four bits into
context `FPSR` (and clears EFLAGS side effects before any branch that
reads guest integer NZCV). `fcmpe` additionally may signal on
unordered — ignored per §3.3. The `#0.0` immediate form compares
against a zero register (load `pxor` scratch, or `ucomiss` with a
zeroed lane) — same mapping. Signalling NaN inputs are quieted by
the host compare; acceptable under §4.5.

### 4.4 Host FP environment hygiene

- At thread creation: set MXCSR reserved/unmasked-exception bits so
  no host FP op traps (all exceptions masked, round-to-nearest,
  DAZ/FTZ per §3.3), and save the pre-existing MXCSR if the host
  process had custom bits. This is what makes `fdiv` by zero and
  `fsqrt(-1)` produce IEEE results instead of signals.
- Restore guest MXCSR-derived settings at §3.3 sync points; around
  **every** host call, save/restore MXCSR and merge status bits into
  guest `FPSR` (§5.3 step 6) — a host callee is allowed to change
  rounding mode and must not leak it into translated code.
- If AVX/FMA fast paths are ever enabled: `vzeroupper` before any
  host call and before returning to the host dispatcher, to avoid
  AVX-SSE transition penalties and upper-state surprises. SSE2-only
  MVP path needs no `vzeroupper`.

### 4.5 NaN policy (documented deviation)

AArch64 and x86 differ in NaN payload propagation and in which
operand's payload survives `fadd` etc. SSE quiets signalling NaNs.
MVP accepts value-and-sign-correct NaNs with possibly different
payloads. Tests assert `isnan`/sign/category, not payload bits,
except for pure data movement (`fmov` reg/GP, loads/stores), which
must be payload-exact. If a target program depends on payloads,
Phase 3 adds checked slow paths for those ops only.

## 5. Host calls with FP arguments (Phase 2) — marshaling is the design

### 5.1 The two ABIs side by side

| | AAPCS64 (guest caller) | x86_64 SysV (host callee) |
|---|---|---|
| GP/pointer args | `x0..x7`, then stack | `rdi rsi rdx rcx r8 r9`, then stack |
| FP args (S/D) | `v0..v7` (low 32/64 bits used) | `xmm0..xmm7` |
| Stack args | at `sp+0…`, 8-byte slots | after 6 GP + 8 FP slots exhausted, at `rsp+8…` (the `+8` is `call`'s return address) |
| Frame alignment at `call` | 16-byte (`sp` ≡ 0 mod 16 before `bl`) | `rsp` ≡ 8 mod 16 before `call` |
| Return | int `x0`; FP `v0` | int `rax` (and `rdx` for 128-bit); FP `xmm0` |
| Variadic | FP args still in `v0..v7`; caller-saved FP regs not preserved by callee | `AL` = number of vector-register args (0–8); floats promoted to double |

The banks are independent: each side keeps its own GP index and FP
index (`f( long a, double b, long c, float d )` ⇒ guest
`x0,v0,x1,v1`; host `rdi,xmm0,rsi,xmm1`). There is no interleaving
to undo — but the *register names* differ for GP (guest `x2` is the
third GP arg; host third GP arg is `rdx`, sixth is `r9`, seventh+
goes to the stack where guest seventh is still in `x6`). FP indices
coincidentally line up 1:1 (`vᵢ`→`xmmᵢ`, 8 slots both sides) for
scalar S/D only. Everything else — overflow order, HFA, variadic —
does not line up and is why a descriptor-driven trampoline (§5.3)
exists instead of "just set up the registers and call".

Worked overflow example: nine `double` args `d0..d8` plus a trailing
`long z`:

- Guest: `v0..v7 = d0..d7`, stack slot0 = `d8`, GP `x0 = z`.
- Host: `xmm0..xmm7 = d0..d7`, `z` → `rdi`, and stack slot0 = `d8`.
  Stack order is the order args overflow *in source order* across
  both banks: the only overflow arg is `d8` (9th FP, source position
  9), so it takes slot0 ahead of any hypothetical later GP overflow.
  Getting stack order
  wrong in mixed-overflow calls is the classic bug; §5.3 iterates the
  source-order argument list once, assigning each arg to its bank
  counter or the next stack slot. Never compute GP and FP stack
  subsets independently and concatenate.

### 5.2 Argument descriptors

Marshaling needs a signature at translation time (direct call to a
known host symbol) or at runtime (indirect call through a function
pointer / `dlsym`). One descriptor format serves both, built by the
host-call agent and consumed here:

```c
// per argument, in SOURCE order:
struct fp_arg_desc {
    enum { ARG_INT, ARG_FLOAT32, ARG_FLOAT64, ARG_UNSUPPORTED } kind;
    // kind==ARG_UNSUPPORTED covers: HFA/struct, _Complex, _Float128,
    // __m128/NEON vector, half — Phase 2 traps before touching registers
};
struct call_desc {
    const struct fp_arg_desc *args; size_t nargs;
    int variadic;                    // sets AL; floats already widened by guest caller
    enum { RET_INT, RET_FLOAT32, RET_FLOAT64, RET_NONE } ret;
};
```

Notes:

- Width is the width **as the guest allocated it**
  (`ARG_FLOAT32` arrived in low 32 bits of a `v` reg). The trampoline
  never reinterprets bits. Variadic float→double promotion happened
  in guest code (AAPCS variadic FP args occupy D slots), so no
  widening is done here; the reverse direction (host→guest callback,
  §5.5) likewise receives already-promoted doubles from the host
  caller. The one widening case is *host* code calling a guest
  callback through a variadic-like prototype — out of MVP scope.
- A direct call with a known prototype gets its descriptor at
  translation time; an indirect call's descriptor must come from
  registration (the host-call agent's function-pointer interposition)
  or the call traps in Phase 2 until then. Guessing a signature from
  register liveness is forbidden — it cannot distinguish
  `f(double)` from `f(long)` after the fact.

### 5.3 Trampoline sequence (guest → host)

Precondition: block exit has fully synced guest GP state to its home
locations, and the V file in context is authoritative (§3.2) — the
trampoline reads FP args from context, so no guest FP value needs
to be "in a register" at the call.

1. **Allocate** the host stack frame: outgoing stack args (source
   order, §5.1) + alignment padding so `rsp ≡ 8 (mod 16)` at `call`.
   Write FP stack args (9th+ FP) as 8-byte slots (double bits; a
   float stack arg occupies an 8-byte slot with low 32 bits
   significant on SysV — write the full S lane zero-extended).
   Do not use the red zone (absent on some SysV targets, §5.4).
2. **Save** host MXCSR; load guest-derived MXCSR (§4.4).
3. **GP args:** `x0..x5` homes → `rdi rsi rdx rcx r8 r9`; rest → stack
   slots assigned in step 1. (Exact source homes — host registers
   or context — are the register-map agent's business; values only.)
4. **FP args:** for `i` in 0..7 while a FP arg remains in its FP-bank
   position: `ARG_FLOAT32` ⇒ `movss xmmᵢ, [ctx_v[guest_vᵢ].low32]`;
   `ARG_FLOAT64` ⇒ `movsd xmmᵢ, [ctx_v[guest_vᵢ].low64]`.
   `movss/movsd` (not `movaps`) zero the upper bits — the callee is
   entitled to ignore them, but zero is the safe value if it doesn't.
5. **Variadic:** `eax = AL = min(nFP_args, 8)` if `desc->variadic`,
   else 0. Set it always (cheap; kills a class of callee surprises).
6. `call host_fn`. Then: `vzeroupper` if AVX was touched (§4.4);
   merge MXCSR status into guest `FPSR`, restore saved MXCSR.
7. **Returns:** `RET_FLOAT32` ⇒ `movss [ctx_v[0]], xmm0` (upper bits
   zeroed per §3.1); `RET_FLOAT64` ⇒ `movsd`; `RET_INT` ⇒ `rax`→
   guest `x0` home. Store back into `V0` (not a scratch) so the next
   block reads the authoritative location.
8. Resume: next block reloads guest GP homes per the register-map
   convention. FP state needs no reload — it never left context.

Failure atomicity: descriptor validation (any `ARG_UNSUPPORTED`,
unknown indirect signature) happens **before** steps 1–5 mutate
anything. A trapping Phase-2 call leaves guest-visible state
(`x0…`, `v0…`, stack) byte-identical.

### 5.4 SysV target-profile differences

Linux and macOS x86_64 both: GP `rdi…r9`, FP `xmm0…xmm7`, `AL` for
variadic, 16-byte stack alignment at `call`. Differences that could
bite (red zone: present on Linux, not to be relied on Darwin;
80-bit x87 `long double` passed on the stack per memory class vs.
guest quad — already `ARG_UNSUPPORTED`). The host-call agent must
publish one target profile constant; this trampoline uses explicit
stack frames and scalar S/D only, so it is portable across both
profiles by construction.

### 5.5 Reverse direction (host → guest callbacks)

Same descriptor, mirrored: host GP `rdi…r9`→guest `x0…`, `xmm0…`→
`V0…` (width-aware stores), stack args read from the host caller's
frame into guest stack slots, guest return `V0`→`xmm0` / `x0`→`rax`.
Needed the moment a host library calls back with a double
(`qsort` comparator over doubles, signal handlers, `pthread`
start routines returning `void*` are int-only and earlier). Phase 2
delivers guest→host first; callbacks land with the callback agent's
trampolines reusing §5.2 descriptors. An FP callback with no
descriptor traps like §5.3's atomicity rule.

### 5.6 Explicitly not in Phase 2

- HFA (`struct{double,double}`, `struct{float[3]}`): AAPCS puts
  members in consecutive `v` regs; SysV memory-classifies most
  aggregates with >2 eightbytes, and mixed int/FP structs classify
  completely differently. Descriptor kind `ARG_UNSUPPORTED` ⇒ trap.
- `_Complex float/double`, `__m128`, NEON vectors, `_Float128`,
  x87 `long double`: same trap. Each needs its own classification
  work; none is a marshaling tweak.

## 6. NEON / SIMD — deferred, with a defined on-ramp

Why deferred: (a) the instruction surface is an order of magnitude
larger than scalar FP and every opcode is arrangement-sensitive
(lane count/size from the type field — exactly what the decoder must
get right first); (b) MVP programs (compiler, CLI utilities) rarely
need it; (c) wrong partial NEON is worse than a clean trap — a
half-right `fadd v.4s` corrupts all four lanes quietly.

Until Phase 3, the decoder classifies SIMD instructions (vector
`fadd/fmul/…`, `mov[i]`, `dup/ins/umov/smov`, shuffles, `ld1/st1`
multi-register, integer vector ops) and the translator terminates
the block with `TRAP_UNIMPLEMENTED_NEON` before any state change.
Scalar `LDR/STR B/H/S/D` (single-register, memory agent) is *not*
NEON and is not blocked by this; `LDR/STR Q` and `LDUR/STUR Q` are
the Phase-3 bridge because they only need the §3.1 file.

Phase-3 order when it starts (correctness before width):

1. `DUP`/`MOV`(vector)/`INS` element moves + Q loads/stores —
   plumbing that makes lane-by-lane scalar fallbacks possible.
2. Lane-wise ops implemented as scalar loops over the context file
   using §4 host ops: `fadd fsub fmul fdiv fabs fneg fcvt`(vector
   forms), `cmgt/cmeq…`→mask lanes, integer `add/sub/mul/and/orr/
   eor/bic/mov/movi/mvni`. Slow, obviously correct, and it unblocks
   codecs/memcpy-shaped hot spots enough to measure.
3. Real vectorised translations (`addps/paddd`…) only for opcodes
   already proven by (2) against tests, with saturation/rounding
   lane semantics checked per opcode (AArch64 saturating forms have
   no direct SSE equivalent for all widths).

SVE/SME: permanently out of scope for this layer; decode ⇒ distinct
trap code so telemetry can tell "no NEON" from "SVE program".

## 7. Staging — what runs when

| Phase | Guest FP compute | FP host calls | NEON |
|---|---|---|---|
| 0 — MVP | all FP/SIMD ⇒ trap `TRAP_FP_UNIMPLEMENTED`, no state change | FP arg/return in desc ⇒ trap before mutation; int-only calls work | trap |
| 1 | §4 scalar ops (excl. half, fixed-point `scvtf`; `fmax` helper per §4.1) | still trap | trap |
| 2 | 1 + `frint*` dispatch complete | §5 guest→host, then callbacks §5.5; variadic included | trap |
| 3 | half via F16C/helper if needed | HFA/complex only if a real program needs them | §6 steps 1–2, then 3 |

Rationale for compute-before-calls: §4 is self-contained and
unit-testable against hardware vectors; §5 touches ABI, stack
layout, and variadic corners where bugs corrupt the host stack.
Phase 1 already runs pure-FP guest code; Phase 2 is what real
libraries (`printf("%f")`, `sin(double)→xmm0`) actually need, so it
is the first phase that must be right, not merely present.

Phase-0 trap precision: decoder must reject FP at *decode* time for
the block (not mid-block after earlier instructions executed), so
the trap is restartable/atomic — same rule as §5.3 step 0. Trap
codes are distinct for host-call rejection vs. unimplemented
instruction to keep the telemetry honest about which layer is missing.

## 8. Host feature dispatch

- Required: SSE2. Everything in §4/§5 MVP needs is `ss/sd` forms,
  `movss/movsd`, `ucomiss/ucomisd`, `cvtsi2*`, `cvtt*`, `cvtss2sd`.
- Optional, CPUID-gated (plus OS XSAVE/`vzeroupper` hygiene):
  SSE4.1 (`roundss`, `movntdqa`-class extras — only `roundss`
  matters here), FMA3 (`fmadd` family, else libm call), F16C
  (Phase-3 half), AVX (only if a future vectorised translator wants
  `vaddps` etc.). Dispatch is per-thread at startup, recorded once;
  translated blocks are cached per dispatch level — never emit an
  AVX instruction into a block that may run on an SSE2-only path.
- Processors without FMA still get correct `fmadd` via the libm
  slow path (§4.1). No feature = slower, never wrong.

## 9. Verification plan

Unit vectors (host-executed, expected values from AArch64 hardware
or a trusted emulator, NaN asserted by category per §4.5):

- Arithmetic: `+0/-0` sums and products, Inf arithmetic,
  `1.0/0.0`, `0.0/0.0`, denormal results under `FZ` off/on,
  `fmax/fmin` ±0 and one/both-NaN cases (§4.1 decides expected).
- `fcmp`: all four §4.3 outcomes for S and D, `#0.0` form, and
  `FPSR` bits read back via `fmov Sr→Wr` / `mrs`.
- Conversions: `scvtf` INT64_MIN/MAX, `2^63−1024` (largest double
  below 2⁶³); `ucvtf` `2^64−2048`, `2^63`; `fcvtzs` saturation at
  `2147483647.0/2147483648.0/−2147483649.0`, NaN→0, INT64 edges;
  `fcvt` S→D exact, D→S overflow→Inf / underflow→0.
- Aliasing: write `S0`, read `D0`/`Q0` (upper zeroed); write via
  `LDR D`, read top half via GP transfer; `fmov` GP→S→memory payload
  round-trip with a signalling-NaN bit pattern.
- Host calls: `double f(double)`, mixed bank-interleaved signature
  of §5.1, 9-double + trailing-long overflow ordering, 7-long +
  2-double double-overflow, `printf("%f %d", …)` variadic (`AL`),
  float-return (S) vs double-return (D) store width, indirect call
  via registered descriptor, host→guest `qsort` comparator callback.
  Phase 0/1 regression: each of these traps atomically (guest
  registers/stack unchanged) before its phase lands.
- Rounding: non-RN `FPCR` block (`fcvtps`, `frintp`) returns
  MXCSR-clean state to host code afterwards (§4.4).

## 10. Open questions for sibling agents

1. Register-map agent: where exactly are guest `x0..x18` homed at a
   host call? (§5.3 needs the read side only.)
2. Host-call agent: target profile (Linux-only first, or Darwin
   x86_64 too)? Trampoline is portable either way (§5.4); the
   profile constant still needs an owner.
3. Decoder agent: confirm the SIMD-vs-scalar classification fields
   so §6 traps and §4 ops never overlap.

Default if unanswered: assume GP homes per the block-exit sync
convention, Linux SysV profile, decoder classification by
type/arrangement fields as specified in the ARM ARM.
