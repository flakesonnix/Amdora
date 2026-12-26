# 18 — Decision + impl spec: PMULL/PMULL2 (carry-less multiply)

| | |
|---|---|
| Agent | 18/50 — `agents-next`, SIMD gap in `src/tl.c` |
| Scope | `PMULL`/`PMULL2` in both forms: vector (`.8h` from `.8b`, FEAT_PMULL) and scalar (`.1q` from 64-bit lanes, `vmull_p64`). One encoding row (`opc4==14`), one software kernel. |
| Inputs | `agents-node/16-simd-cpu-detect.md` §4–§6 (PMULL is P2 there, probed `0`); `agents-node/08-sysctl-features.md` §4 (`hw.optional.armv8_pmull`: `1` iff tl implements it); current `src/tl.c` ASIMD three-different handler (anchor below — line numbers drift as other agents land, the quoted comment does not) |
| Evidence | Every encoding below was produced by assembling samples / NEON intrinsics with Apple clang 17 (`-target arm64-apple-macosx13.0`, host is x86_64, cross-assembled) and round-tripping through `llvm-objdump -d`; rejected forms are listed in §1.3. No hardware run. The `__int128` loop in §3 was compiled and run on the x86_64 host and matched an independent Python polynomial multiply on all §5 vectors. |

**Assumption (one line):** "ADVANCE" is read as the P0/P1 set in `agents-node/16` §5–§6 steps 1–7 (`TBL/TBX`, `TST`, `SHRN/SQXTN`, `PADD/SADDLV`, saturating/halving rows, `SRSRA/URSRA/SLI/SRI/SSHLL`, multi-structure + register-offset ld/st) — the unconditional NEON work that unblocks the simdjson/simdutf/ada kernels. §4 ranks PMULL against that set; if ADVANCE denotes a different tracker label, the ranking argument in §4 still applies verbatim.

**Verdict up front:**

1. **Implement PMULL/PMULL2 — but rank it after ADVANCE P0, and strictly before any probe flip (§4).** It is one `opc4` row in the existing three-different handler plus a ~6-line carry-less loop over `unsigned __int128`: no new handler class, no state, no flags. Today `opc4==14` is rejected by the handler's opcode whitelist and the guest traps (exit 126) if it ever executes one.
2. **The real consumer is OpenSSL/BoringSSL GHASH, via a probe-gated dispatch** (armcap PMULL bit ← `hw.optional.armv8_pmull` / `FEAT_PMULL`). While tl answers `0` the guest takes its scalar GHASH and stays correct-but-slow, so PMULL is *not* on the critical path the way ADVANCE items are (the simdjson/simdutf/ada arm64 kernels are selected unconditionally on macOS — §4). The brief's "ada" consumer is **not corroborated by anything in this tree**: `agents-node/16` §5 (P2) records simdjson's only PMULL use (`prefix_xor`/`vmull_p64`) as commented out upstream with a scalar shift-XOR ladder used instead, and no other kernel in the three uses it. Do not cite ada as justification for priority; cite it only as a future disassembly-audit item (§4.2).
3. **Flip the probes atomically with the decoder** (§4.3): `FEAT_PMULL`/`armv8_pmull` sysctls `0→1`, `__builtin_cpu_supports("pmull")` `0→1`, `AT_HWCAP` PMULL bit. Never flip before the opcode executes — that is the exact failure `agents-node/16` §4 exists to prevent (probe says yes → guest emits PMULL → trap 126).

---

## 1. Evidence: assembled samples

### 1.1 Reproduction

```sh
clang -target arm64-apple-macosx13.0 -c sample.s -o sample.o
/Library/Developer/CommandLineTools/usr/bin/llvm-objdump -d sample.o
```

```asm
.text
.globl _start
_start:
    pmull  v3.8h, v1.8b,  v2.8b
    pmull2 v3.8h, v1.16b, v2.16b
```

```text
0e22e023  pmull.8h   v3, v1, v2
4e22e023  pmull2.8h  v3, v1, v2
```

Cross-checked via intrinsics (`clang -O2`, `-target arm64-apple-macosx13.0` with `<arm_neon.h>`), i.e. exactly what guest compilers emit:

```c
uint16x8_t a8(uint8x8_t a, uint8x8_t b)  { return vmull_p8(a, b); }        // 0e21e000 pmull.8h   v0,v0,v1
uint16x8_t a16(uint8x16_t a, uint8x16_t b){ return vmull_high_p8(a, b); }  // 4e21e000 pmull2.8h  v0,v0,v1
poly128_t s64(poly64_t a, poly64_t b)    { return vmull_p64(a, b); }       // 0ee0e020 pmull.1q   v0,v1,v0
poly128_t s64h(poly64x2_t a, poly64x2_t b){ return vmull_high_p64(a, b); } // 4ee1e000 pmull2.1q  v0,v0,v1
```

OpenSSL's GHASH kernels (upstream `gcmv8` asm / BoringSSL `gcm128` arm64) are built from precisely `vmull_p64`/`vmull_high_p64`-style sequences (plus `AESE…` for the cipher half — AES is a separate spec, out of scope here).

### 1.2 Decoder-probe words (hand-assembled `.word`s, disassembled back)

```text
0e22e023  pmull.8h   v3, v1, v2        ; vector, Q=0
4e22e023  pmull2.8h  v3, v1, v2        ; vector, Q=1
0ee2e023  pmull.1q   v3, v1, v2        ; scalar, Q=0 (size=11)
4ee2e023  pmull2.1q  v3, v1, v2        ; scalar, Q=1 (size=11)
2e22e023  <unknown>                    ; U=1        → must undef
0e62e023  <unknown>                    ; size=01    → must undef
0ea2e023  <unknown>                    ; size=10    → must undef
0e22c023  smull.8h   v3, v1, v2        ; positive control: opc4=12 unchanged
```

### 1.3 Forms the assembler rejects (do not invent decodings for them)

`pmull v3.4s, v1.4h, v2.4h`, `pmull2 v3.4s, v1.8h, v2.8h`, `pmull v3.2d, v1.2d, v2.2d`, `pmull v3.1d, …`, `pmull d3, d1, d2` (scalar spelling is the `.1q` form above), `pmulla …` (no such mnemonic in A64 — there is **no accumulating** poly-multiply in the base A64 PMULL encoding; the AArch32 `VMLAL.P8` has no A64 counterpart here). SVE `PMULLB/PMULLT` are a different class entirely and stay `undef` (§6).

---

## 2. Encoding and semantics

### 2.1 Encoding (verified)

ASIMD **three-different** (long) — the handler anchored
`/* ASIMD three-different (long) ops: dest always 128-bit, source esize = 1<<size */`
(outer predicate already requires bits28–24=`01110`, bit21=1, bits11–10=`00`):

```text
 31 30 29 28-24 23-22 21 20-16 15-12 11-10 9-5 4-0
  0  Q  0  01110 size   1  Rm    1110   00   Rn  Rd
```
i.e. `opc4=(insn>>12)&15 == 14`, `U==0`, and `size ∈ {00, 11}` only.
Fixed-bit check: `(insn & 0xBF20FC00) == 0x0E20E000`
(variable: Q, size, Rm, Rn, Rd).

| Form | size | Q | Word (Vd=v3,Vn=v1,Vm=v2) | Sources used |
|---|---|---|---|---|---|
| `pmull.8h` (vector) | 00 | 0 | — | `0E22E023` | low 8 bytes of Vn/Vm (`.8b`) |
| `pmull2.8h` (vector) | 00 | 1 | — | `4E22E023` | **high** 8 bytes of Vn/Vm (`.16b` lanes 8–15) |
| `pmull.1q` (scalar) | 11 | 0 | — | `0EE2E023` | low 64-bit lane of Vn/Vm |
| `pmull2.1q` (scalar) | 11 | 1 | — | `4EE2E023` | **high** 64-bit lane of Vn/Vm |

(`U` here is *not* signedness as in `SMULL/UMULL` at `opc4==12` — bit29 is a fixed `0` for PMULL; `U==1` is `<unknown>`, §1.2. The existing handler's `sa`/`sb` sign-extension by `U` must therefore **not** be reused for this row.)

Destination is always the full 128-bit `Vd` (8×16-bit lanes, or the single 128-bit scalar result) — the usual three-different rule. Q selects the source half, exactly like the existing `off=Q?dn:0` logic: for `size=00`, `dn=8` source bytes; for `size=11`, `dn=1` destination element and `off=Q?1:0` source 64-bit lanes.

### 2.2 Semantics

Per element, polynomial multiplication over GF(2) **without reduction and without carries**: treat each source element as a binary polynomial (bit `i` = coefficient of `x^i`) and XOR-shift-accumulate:

```text
p = 0
for k in 0..nbits-1: if bit k of B set: p ^= A << k        (in __int128)
Rd.element = p            (nbits = 8 → 16-bit result; nbits = 64 → 128-bit result)
```

- Commutative (`A×B == B×A`); the loop above iterates over `Rm` bits and shifts `Rn`. Either operand order is correct.
- The product of two `n`-bit polynomials has degree `< 2n-1`, so it always fits the widened destination exactly — no truncation, no reduction polynomial (that is GHASH's subsequent `PMULL`-plus-reduce sequence in the *guest*, not this instruction).
- **Non-accumulating**: `Rd` is fully overwritten; old `Vd` contents are irrelevant (unlike `MLAL/ABAL` at `opc4==8/10/5` in the same handler, which read `old`). There is no `Ra` operand in this encoding.
- No flags, no FPSR/FPCR interaction, no traps on any bit pattern (zero, all-ones, high-bit — all ordinary data).
- Guards: `U==1` → `undef`; `size==01` or `size==10` → `undef` (§1.2 — these are `<unknown>` for `opc4==14`, even though the same sizes are legal for `SMULL` etc.).

---

## 3. Implementation (in the three-different block)

Two pieces. (a) A file-scope helper next to `get_v128`/`get_elem`/`set_elem` (anchored `/* NEON register helpers: lane 0 is low bits */`):

```c
static unsigned __int128 pmull_cl(uint64_t a, uint64_t b, int bits){
    unsigned __int128 p=0;
    for(int k=0;k<bits;k++) if((b>>k)&1) p ^= (unsigned __int128)a<<k;
    return p;
}
```

(b) A branch inside the three-different handler, inserted **before** the
`int sesz=1<<size; if(sesz>=8) goto undef;` guard (anchored
`/* ASIMD three-different (long) ops … */`) and before the existing
opc4 whitelist, so the other rows' guards stay byte-for-byte untouched:

```c
if(opc4==14){ /* PMULL/PMULL2: carry-less multiply, U must be 0, size 00 (vec) or 11 (scalar) */
    if(U || !(size==0||size==3)) goto undef;
    int psz=1<<size;                 /* 1: vector .8b->.8h ; 8: scalar 64->128 */
    int pdn=16/(psz*2), poff=Q?pdn:0;
    unsigned __int128 a=get_v128(rn), b=get_v128(rm), r=0;
    for(int i=0;i<pdn;i++){
        unsigned __int128 p=pmull_cl(get_elem(a,poff+i,psz), get_elem(b,poff+i,psz), psz*8);
        if(psz==8) r=p;              /* set_elem(uint64_t) cannot hold the 128-bit result */
        else r=set_elem(r,i,2,(uint64_t)p);
    }
    set_v128(rd,r); cpu.pc=next; continue;
}
```

Notes for the implementer:

- **Do not extend the existing guards instead.** The tempting one-liners both break: adding `14` to the whitelist at `if(!(opc4==0||…||opc4==12))` still leaves `if(sesz>=8) goto undef` rejecting the scalar form, and routing `opc4==14` through the shared loop reuses the `U`-selected signed `sa`/`sb` (wrong — §2.1) and `(uint64_t)rr` truncation (wrong for scalar). The early branch above avoids all three traps and changes no existing row.
- **The scalar `set_elem` trap is real:** `set_elem(v,idx,esz,val)` takes a `uint64_t` and masks with `~0ULL` for any `esz>=8`, so `set_elem(r,0,16,(uint64_t)p)` would keep the *old* high 64 bits of `r` (`r` starts as `old` in the shared loop) and drop the new ones. `psz==8 ⇒ r=p` (whole-register assign, `pdn==1`) sidesteps it; do not "fix" `set_elem` for this — no other caller needs 128-bit elements.
- `a`/`b` are snapshotted via `get_v128` before `set_v128(rd,…)` (the handler already reads both sources first), so the clang-emitted aliasing forms (`pmull v1.8h, v1.8b, v2.8b`, `pmull.1q v0,v1,v0`) are safe. `r` starts at `0`, and every destination lane is written in both forms, so no stale `Vd` bytes survive — correct for a non-accumulating op, and the `Q==0` vector form still writes all 128 bits (`.8h` is always 128-bit).
- Cost is immaterial: ≤64 `__int128` shift/XOR steps per instruction (8 lanes × 8 bits vector, 64 bits scalar), against an interpreter step already doing 16-byte `memcpy`s. No table/byte-slicing optimisation is warranted; keep the loop obviously correct. (If a future JIT lowering wants it, `PCLMULQDQ` on x86_64 is the host analogue — not this spec.)
- House style: follow the surrounding compact formatting; the multi-line form above is for spec readability.

---

## 4. Decision: priority vs. ADVANCE, and the probe flip

### 4.1 Ranking (recommendation)

**Land PMULL/PMULL2 immediately after ADVANCE P0 (`TBL/TBX`, `TST`, `SHRN`-family), in the P1 batch if bandwidth allows — never ahead of P0, and never as a reason to displace it.** Rationale, grounded in `agents-node/16` §1/§3/§5:

- ADVANCE P0/P1 instructions are **unconditional**: on macOS/arm64, simdjson/simdutf select their NEON kernel with no runtime probe and ada has no scalar fallback at all, so a single missing opcode traps the guest on its first hot loop (exit 126) no matter what sysctl answers. There is no probe answer that routes around them (except the simdjson/simdutf `*_FORCE_IMPLEMENTATION=fallback` env hatch, which does not exist for ada).
- PMULL consumers are **probe-gated with correct scalar fallbacks**: OpenSSL/BoringSSL GHASH checks the armcap PMULL bit (sourced from the §4.3 sysctls) and falls back to a portable carry-less GHASH when it is `0`; simdjson's one use is commented out upstream. Shipping PMULL late therefore costs GHASH throughput in an already interpreter-bound process, not correctness or bring-up.
- The counterweight is cost: ~25 lines, zero risk to existing rows if §3's early-branch shape is used, and it is the *only* blocker between "answer `FEAT_PMULL=0` forever" and "answer `1`" for the Node-bundled `openssl@4` GHASH path. That makes it a classic cheap-win filler between ADVANCE batches — promote `agents-node/16` §5's "P2" to **P1.5 (do-with-P1, gate-the-probe)** on that basis, not higher.

### 4.2 On the "openssl/ada" claim in the brief

- **OpenSSL: supported.** GHASH carry-less multiply is the canonical PMULL consumer, its dispatch is armcap-gated (`agents-node/08` §4 table already reserves the `hw.optional.armv8_pmull` answer for "implement the instruction first"), and Node's bottle (the bring-up target of the `agents-node` series) links `openssl@4`. After this spec lands *and* §4.3 flips, GHASH takes the PMULL kernel under tl.
- **ada: not supported by tree evidence.** `agents-node/16` §5 inventories ada's NEON usage (`vqtbl1q`, `vtstq`, `vshrn_n_u16`, … — §5 P0) with no PMULL anywhere, and §3 records ada as hard-blocked by P0 until `TBL/TST` land, PMULL notwithstanding. If a future ada/simdutf build does emit `vmull_p*`, that will be visible in the §6 disassembly audit of `agents-node/16` — at which point this spec already covers it. Until then, ada must not be used to argue PMULL outranks ADVANCE.

### 4.3 Probe flip (same change, never before)

Per `agents-node/16` §4.1–§4.3 policy ("advertise `min(real Apple Silicon, tl subset)`"), land together with §3, in one commit:

| Surface | Today | After this spec |
|---|---|---|
| `hw.optional.arm.FEAT_PMULL`, legacy `hw.optional.armv8_pmull` | `0` | `1` |
| `__builtin_cpu_supports("pmull")` | `0` | nonzero |
| `AT_HWCAP` (Linux guests) | PMULL bit clear | set `HWCAP_PMULL` |

Everything else in the §4.1 table (`FEAT_AES`, SHA, CRC32, …) stays `0` — AES is *not* implemented by this spec and OpenSSL's AES-GCM combination will still dispatch AESE-less (correct, slower); that pairing is the AES spec's problem, not a reason to delay this flip.

---

## 5. Tests for the implementer (add to `tests-src/neon_test.c` style)

Intrinsics clang lowers to the verified words: `vmull_p8`, `vmull_high_p8`, `vmull_p64`, `vmull_high_p64`. Expected values below are carry-less products (definition-level oracle; cross-check against the §1.1 words via `llvm-objdump` of the test binary). Note the discriminators: integer `MULL` gives different answers on every non-trivial vector (e.g. `0xFF×0xFF`: carry-less `0x5555`, integer `0xFE01`), and `PMULL2`/scalar-high tests use opposite low/high patterns so a wrong `Q`/`off` cannot pass.

**Vector `pmull.8h` (Q=0, low halves; preset `Vd` to all-ones first to prove full overwrite):**

| Rn byte | Rm byte | Rd lane (uint16) |
|---|---|---|
| `0xFF` | `0xFF` | `0x5555` |
| `0x80` | `0x80` | `0x4000` |
| `0x57` | `0x83` | `0x2B79` |
| `0xA5` | `0x3C` | `0x194C` |
| `0x01` | `0xFF` | `0x00FF` |
| `0x00` | `0xFF` | `0x0000` |

**Vector `pmull2.8h` (Q=1, high halves):** same first two pairs placed in lanes 8–15 of both sources with lanes 0–7 zero (and vice-versa: pair in low half, zeros high → expect `0`) — catches `off` errors both directions.

**Scalar `pmull.1q` (low 64-bit lanes; result is the full 128-bit `Vd`):**

| Rn (low) | Rm (low) | Rd (128-bit) |
|---|---|---|
| `0xFFFFFFFFFFFFFFFF` | `0xFFFFFFFFFFFFFFFF` | `0x55555555555555555555555555555555` |
| `0x8000000000000000` | `0x8000000000000000` | `0x40000000000000000000000000000000` |
| `0xFFFFFFFFFFFFFFFF` | `0x0000000000000001` | `0x0000000000000000FFFFFFFFFFFFFFFF` |
| `0x0123456789ABCDEF` | `0xFEDCBA9876543210` | `0x00E038D8688850B040A0789828C810F0` |

**Scalar `pmull2.1q` (high 64-bit lanes):** all-ones in high lanes, zeros in low lanes → `0x5555…55`; and the mixed vector above swapped low↔high → same product. Aliasing controls: `pmull.8h v1,v1,v2` and `pmull.1q v0,v1,v0` (the §1.1 intrinsic shapes).

**Negative (must exit 126 via `undef`, message carries guest PC):**
`2E22E023` (`U=1`), `0E62E023` (size=01), `0EA2E023` (size=10), and their `Q=1` twins `6E62E023`/`6EA2E023`.

**Positive control:** `smull.8h` / `umull.2d` (words `0E22C023` / `4E22C023`-family, `opc4==12`) still produce integer widening products — i.e. the `opc4==14` early branch did not swallow `opc4==12`, and `neon_test`'s existing `vmull0..3` checks still pass.

**End-to-end (when the §4.3 flip lands):** a guest that probes `hw.optional.armv8_pmull`→`1`, then runs a GHASH multiply (or an OpenSSL `EVP` AES-GCM vector through the `_crypto` dispatch) and matches the known-answer tag; rerun with the probe forced `0` and diff — results must be identical, only the path taken differs.

---

## 6. Non-goals / confusables (stay `undef` under this spec)

| Form | Why not here |
|---|---|
| `U=1` or `size=01/10` at `opc4==14` | `<unknown>` per §1.2; guarded in §3. |
| Integer widening muls at other sizes (`opc4==12`, all sizes) | Already implemented by the shared loop — must not regress (§5 control). |
| Accumulating poly ops (`*MLA*.P8`-style) | No A64 encoding exists (§1.3); nothing to decode. |
| SVE `PMULLB/PMULLT` | SVE class fails the three-different outer predicate; tl never advertises SVE (`agents-node/16` §4.1). Needs an SVE spec if ever. |
| `AESE/AESD/AESMC/AESIMC`, SHA scalar insns | Same FEAT_PMULL probe family, different instructions — separate specs; §4.3 flip must not be read as covering them. |
| Host `PCLMULQDQ` fast path | Interpreter correctness first; host-native lowering belongs to the block-cache/JIT work (`agents-next` 33), where this loop is the semantics to match. |

## 7. Risks / open questions

- **No hardware run:** semantics rest on assembler + disassembler + clang intrinsic lowering (§1) and on the §5 vectors evaluated by two independent host implementations (C loop, Python). The implementer's acceptance gate is running §5 under `tl-run` on an arm64 guest (or comparing against the intrinsic-built test binary's output on a real arm64 host).
- **Probe-flip ordering is the only systemic risk:** flipping `FEAT_PMULL` in a build that then fails to decode (e.g. scalar `size==11` missed by an over-eager guard edit — §3's named trap) converts a correct slow GHASH into an exit-126 trap. Land §3 + §5 scalar tests *first*, flip §4.3 second, ideally verifiable as two commits where the second is a no-op without the first.
- Line-number references to `src/tl.c` in older docs are stale; anchor on the quoted handler comment (`/* ASIMD three-different (long) ops … */`), the `opc4` whitelist line, and the assembled words in §1–§2, which are stable.
- Whether OpenSSL-on-Darwin sources its armcap PMULL bit from `hw.optional.armv8_pmull`, `FEAT_PMULL`, or a `sysctl` mib form is the sysctl agent's audit (`agents-node/08` §4); this spec only fixes the decoder + the three documented surfaces in §4.3 and assumes that audit covers every alias tl answers today.
