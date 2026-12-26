# 17 — ASIMD AES: `AESE`/`AESD`/`AESMC`/`AESIMC` implementation spec

| | |
|---|---|
| Agent | 17/50 — `agents-next`, SIMD gap in `src/tl.c` |
| Scope | The four AArch64 AES-NEON instructions (`AESE`, `AESD`, `AESMC`, `AESIMC`), `.16B` forms only (the only forms that exist). Scalar table implementation in `tl` code is normative; host AES-NI via x86 intrinsics is specified as an optional fast path with its exact (non-obvious) mapping. |
| Inputs | `agents-node/15-abseil-init.md` **Blocker 3** (§5.3, §6, §7): Abseil `low_level_hash` AES path hits `unsupported instruction 4e284820 (aese) → exit 126` for inputs ≥33 bytes. `agents-node/16-simd-cpu-detect.md` §4.1 (FEAT_AES probe currently `0`); `agents-node/08-sysctl-features.md` §4. Current `src/tl.c` ASIMD decoder (anchors quoted as comments — line numbers drift as sibling agents land). |
| Evidence | Every encoding below was produced by assembling samples with Apple clang 17 (`-target arm64-apple-macosx13.0` on this x86_64 host, cross-assembled) and round-tripping through `llvm-objdump -d`; ARM pseudocode checked against the Arm developer docs (DDI0602 intrinsics pages). The scalar semantics were executed in Python and reproduce the FIPS-197 AES-128 vector end-to-end (§3.3, §6). The host AES-NI mapping was compiled and run on this x86_64 host (has AES+SSSE3) and matched the scalar semantics on the §5 vectors. No ARM hardware run. |

**Correction to the brief's framing (load-bearing):** these four opcodes live in the ASIMD
*three-same encoding space* (`01110`, bit 21 = 1), but they are **not three-source
instructions**. `AESE`/`AESD` are two-register *destructive* ops (`Rd` is both first
source and destination; `Rn` is the round key), and `AESMC`/`AESIMC` are unary
(`Rn` → `MixColumns`/`InvMixColumns` → `Rd`). Bit 10 = 0 (three-same has bit 10 = 1)
is what separates them in the decoder. An implementer who models them as
`Rd = f(Rn, Rm)` with a MixColumns inside `AESE` (the x86 `AESENC` shape) will be
wrong on every vector in §6.

**Verdict up front:**

1. **Implement all four, scalar S-box version, in one new decoder arm** placed
   immediately before the existing `((insn>>10)&3)==2` ASIMD arm (anchor comment
   `FP one-source` / `across lanes`). Today the AES encodings enter that arm,
   match neither sub-case (`f1716==8`), and fall to `undef:` → exit 126 — exactly
   the Abseil Blocker 3 symptom. The arm is ~45 lines plus two 256-byte tables
   (Appendix A) and one GF-multiply helper. No flags, no memory access, no state.
2. **Semantics are fragments of a round, not rounds** (§3): `AESE` = xor-key +
   SubBytes + ShiftRows (no MixColumns); `AESMC` = MixColumns alone. Full-round
   composition and the ARM key-schedule grouping are spelled out in §3.3 — do not
   transplant Intel `AESENC` semantics.
3. **Host AES-NI is optional and mostly a trap** (§5): only `AESIMC` maps directly
   (`_mm_aesimc_si128`). `AESE`/`AESD` map via `AESENCLAST`/`AESDECLAST` with a
   zeroed key after a scalar-load xor. `AESMC` has **no** x86 instruction.
   Scalar-only v1 is recommended (interpreter overhead dominates); AES-NI formulas
   are given verified, so nobody has to rediscover the trap.
4. **Flip `hw.optional.arm.FEAT_AES` to `1` in the same change** as the decoder
   (§4 probe note), and nothing else — not the `armv8_crypto` umbrella, which
   would also advertise SHA/CRC32/PMULL instructions `tl` cannot execute.
   Abseil's path is compile-time (`__ARM_FEATURE_CRYPTO`) and is unaffected by
   probe answers either way; it is unblocked by the decoder alone.

---

## 1. Evidence: assembled samples

### 1.1 Reproduction

```sh
clang -target arm64-apple-macosx13.0 -c sample.s -o sample.o
/Library/Developer/CommandLineTools/usr/bin/llvm-objdump -d sample.o
```

```asm
.text
.globl _f
_f:
    aese   v0.16b,  v1.16b
    aesd   v2.16b,  v3.16b
    aesmc  v4.16b,  v5.16b
    aesimc v6.16b,  v7.16b
    aese   v31.16b, v30.16b
    aesmc  v31.16b, v0.16b
    ret
```

```text
0:  4e284820  aese.16b    v0, v1
4:  4e285862  aesd.16b    v2, v3
8:  4e2868a4  aesmc.16b   v4, v5
12: 4e2878e6  aesimc.16b  v6, v7
16: 4e284bdf  aese.16b    v31, v30
20: 4e28681f  aesmc.16b   v31, v0
```

Cross-checked via the intrinsics guest compilers actually emit
(`clang -O2 -target arm64-apple-macosx13.0`, `<arm_neon.h>`; exactly Abseil's call sites):

```c
uint8x16_t e(uint8x16_t a, uint8x16_t b){ return vaeseq_u8(a, b); }   // 4e284820 aese.16b  v0, v1
uint8x16_t d(uint8x16_t a, uint8x16_t b){ return vaesdq_u8(a, b); }   // 4e285820 aesd.16b  v0, v1
uint8x16_t m(uint8x16_t a)             { return vaesmcq_u8(a); }     // 4e286800 aesmc.16b v0, v0
uint8x16_t i(uint8x16_t a)             { return vaesimcq_u8(a); }    // 4e287800 aesimc.16b v0, v0
```

Note `4e284820` is byte-identical to the probe word in
`agents-node/15-abseil-init.md` §7 (`AESE 4e284820`) — the intrinsic sample and
the Abseil failure are the same instruction.

### 1.2 Forms the assembler rejects (do not invent decodings for them)

- `aese v0.16b, v1.16b, v2.16b` — **rejected** (`invalid operand` at the third
  register). There is no three-source form in AArch64. (The three-register
  spelling exists in AArch32 NEON; it does not assemble for arm64.)
- `aesmc v0.16b, v1.16b, v2.16b` — rejected likewise (two operands max).
- `aese v0.8b, v1.8b` — rejected. There is **no Q=0 / 64-bit form**; bit 30 is
  fixed at 1. Any word with Q=0 in this space is not AES and must `undef`.
- SVE/SVE2 `AESE`/`AESEMC`/`AESD`/`AESDIMC` (multi-segment) are a different
  encoding class entirely and stay `undef` (out of scope, §7).

---

## 2. Encoding

```
31 30 29   28    24 23  22 21      17 16    12 11 10 9     5 4      0
0 | 1 | 0 | 01110 | 00 | 10100 | opcode | 10 |  Rn   |  Rd   |
```

| Field | Bits | Meaning |
|---|---|---|
| `0` | 31 | fixed |
| `Q=1` | 30 | fixed 1 — always `.16B`, full 128-bit registers |
| `U=0` | 29 | fixed 0 |
| `01110` | 28–24 | ASIMD class (bits 28–24 = `01110`, as in three-same) |
| `size=00` | 23–22 | fixed 0 |
| `10100` | 21–17 | fixed (bit 21 = 1 is the three-same-family discriminator) |
| `opcode` | 16–12 | `00100` AESE, `00101` AESD, `00110` AESMC, `00111` AESIMC |
| `10` | 11–10 | fixed (bit 10 = 0 separates AES from three-same, which has bit 10 = 1) |
| `Rn` | 9–5 | second operand: round key for AESE/AESD; **sole source** for AESMC/AESIMC |
| `Rd` | 4–0 | destination; also **first source** (state, inout) for AESE/AESD |

Guard (mask excludes opcode bits 16–12 and Rn/Rd):

```c
(insn & 0xFFFE0C00u) == 0x4E280800u   /* then opc = (insn>>12)&31 must be 4..7 */
```

Base words (Rn=Rd=0): AESE `0x4E284800`, AESD `0x4E285800`, AESMC `0x4E286800`,
AESIMC `0x4E287800`. The mask alone admits opcode values 0–3 and 8–31 in bits
16–12 (near-miss words sharing the fixed bits); those are **not defined** and
must `goto undef` — the range check on `opc` is not optional.

**Slicing trap:** if the implementer reuses `tl.c`'s existing three-same
variables (`rm=(insn>>16)&31`, `opc=(insn>>11)&31`), the same words read as
`rm`-field = 8 (constant — it is opcode bits, not a register) and
opc = 9/11/13/15 for AESE/AESD/AESMC/AESIMC. Both slicings are given here so
either coding style is unambiguous; the §4 sketch uses bits 16–12.

**Where it lands today:** the three-same arm requires `((insn>>10)&1)==1`
(AES has 0) and the three-different arm requires `((insn>>10)&3)==0`
(AES has `10`), so AES falls into the `((insn>>10)&3)==2` arm. Inside it,
`f1716=(insn>>16)&31` is 8 for every AES word, which matches neither the
FP-one-source sub-cases (0/1) nor `((insn>>17)&0xF)==8` (bits 20–17 are
`0100` = 4), so it reaches `goto undef` → exit 126. The fix is a new arm
**before** that arm (after the three-different block), not a patch inside
three-same — three-same can never see these words.

---

## 3. Semantics

### 3.1 State layout

The 128-bit vector is the AES state in FIPS-197 column-major order:
byte `i` of the register (lane `i`, `get_v128` low byte = byte 0 on this
little-endian host — the same `memcpy` byte-buffer pattern the EXT/ZIP arms
already use in `tl.c`) is `s[r][c]` with `i = 4c + r` (row `r`, column `c`).
All shifts below are stated in that layout. (Verified end-to-end in §3.3:
the FIPS-197 known-answer vector comes out byte-exact only under this layout.)

GF(2⁸) is modulo `x⁸+x⁴+x³+x+1` (`0x11B`, reduction `0x1B`).

MixColumns matrix (per column `a = (a0,a1,a2,a3)` = bytes `4c..4c+3`, rows 0–3):

```
|2 3 1 1|        |14 11 13  9|
|1 2 3 1|  and   | 9 14 11 13|   (inverse)
|1 1 2 3|        |13  9 14 11|
|3 1 1 2|        |11 13  9 14|
```

### 3.2 Per-instruction pseudocode (Arm DDI0602, normative)

| Insn | Operation | Reads | Writes |
|---|---|---|---|
| `AESE Vd.16B, Vn.16B` | `t = Vd XOR Vn; Vd = SubBytes(ShiftRows(t))` | Vd (state), Vn (round key) | Vd only; Vn unchanged |
| `AESD Vd.16B, Vn.16B` | `t = Vd XOR Vn; Vd = InvSubBytes(InvShiftRows(t))` | Vd (state), Vn (round key) | Vd only; Vn unchanged |
| `AESMC Vd.16B, Vn.16B` | `Vd = MixColumns(Vn)` | Vn only (**old Vd is not a source**) | Vd only |
| `AESIMC Vd.16B, Vn.16B` | `Vd = InvMixColumns(Vn)` | Vn only (**old Vd is not a source**) | Vd only |

Details that matter:

- **No MixColumns in AESE/AESD.** The xor is at the *start* (AddRoundKey of the
  next FIPS round), then Sub/Shift. `AESMC`/`AESIMC` supply the MixColumns half
  as a separate instruction. Compilers emit the pair (`vaeseq_u8` then
  `vaesmcq_u8`) for a middle round; the final round is `AESE` + a plain `EOR`.
- SubBytes commutes with ShiftRows (bytewise map vs byte permutation), as do
  their inverses — evaluation order between the two is unobservable.
- ShiftRows: `out[4c+r] = in[4·((c+r) mod 4)+r]` (row `r` rotated left by `r`).
  InvShiftRows: `out[4c+r] = in[4·((c−r) mod 4)+r]`.
- `AESD` is **not** the inverse of `AESE` with the same key register (xor
  placement differs). Decrypt compositions use transformed keys (§3.3).
- Register aliasing: snapshot both `get_v128(rd)` and `get_v128(rn)` into
  locals before `set_v128(rd, …)`. `Rd == Rn` is the common compiler output
  for AESMC/AESIMC (`inout` asm idiom) and legal for AESE/AESD; `Rn` (key)
  must survive AESE/AESD untouched.
- No flags, no memory, always full-width write (`set_v128` of 16 bytes).

### 3.3 Full-round composition (validated against FIPS-197)

With `rk[0..10]` the expanded round keys, ARM-grouped encryption — the stream
is FIPS's (`AddRoundKey` sits on the round boundary; ARM attaches it to the
*start* of the next round instead of the end of the previous one):

```c
st = pt;
for (i = 0; i <= 8; i++) { st = AESE(st, rk[i]); st = AESMC(st); }
st = AESE(st, rk[9]);
st ^= rk[10];                       /* plain EOR, no instruction needed */
```

Decryption (note the `AESIMC`-transformed keys, exploiting InvMixColumns
linearity to move the xor across it):

```c
st = AESD(ct, rk[10]);
for (i = 9; i >= 1; i--) { st = AESIMC(st); st = AESD(st, AESIMC(rk[i])); }
st ^= rk[0];
```

Both were executed with the §3.2 semantics in Python:
key `000102…0f`, plaintext `00112233…ff` → ciphertext
`69c4e0d86a7b0430d8cdb78070b4c55a`, and the decrypt composition returns the
plaintext. These two compositions are the §6 guest-test backbone.

Abseil relevance (`agents-node/15` §6.1): `low_level_hash`'s ≥33-byte path is
exactly `vaeseq_u8`/`vaesdq_u8` + `vaesmcq_u8` pairs over 16-byte blocks for
hash mixing (not block-cipher AES, but the same instructions). Per-instruction
correctness is the whole requirement; there is no key schedule to get right
inside `tl`.

---

## 4. Scalar implementation (normative v1)

Tables `AES_SBOX`/`AES_ISBOX` (Appendix A) and helper near the NEON register
helpers (`get_v128` anchor). GF multiply kept generic — 16 bytes × ≤4
coefficients per MixColumns call is noise next to interpreter dispatch:

```c
static uint8_t aes_gmul(uint8_t a, uint8_t b){
    uint8_t p = 0;
    while(b){ if(b&1) p ^= a; uint8_t hi = a & 0x80; a = (uint8_t)(a<<1);
              if(hi) a ^= 0x1b; b >>= 1; }
    return p;
}
```

Decoder arm, inserted immediately before the `((insn>>10)&3)==2` ASIMD arm
(after the three-different block; exact placement only matters relative to
that arm):

```c
if((insn & 0xFFFE0C00u) == 0x4E280800u){
    /* ASIMD AES (FEAT_AES): AESE/AESD/AESMC/AESIMC, .16B only.
       Bits 16-12: 4=AESE 5=AESD 6=AESMC 7=AESIMC. Rd is inout state
       for AESE/AESD, dest-only for AESMC/AESIMC; Rn is key / source. */
    int opc=(insn>>12)&31, rn=(insn>>5)&31, rd=insn&31;
    if(opc<4 || opc>7) goto undef;
    unsigned char d[16], n[16], o[16], t[16];
    unsigned __int128 dv=get_v128(rd), nv=get_v128(rn);
    memcpy(d,&dv,16); memcpy(n,&nv,16);          /* snapshot before write */
    if(opc==4 || opc==5){                        /* AESE / AESD */
        for(int i=0;i<16;i++) t[i]=(unsigned char)(d[i]^n[i]);
        for(int c=0;c<4;c++) for(int r=0;r<4;r++){
            int src = (opc==4) ? 4*((c+r)&3)+r : 4*((c+4-r)&3)+r;
            o[4*c+r] = (opc==4) ? AES_SBOX[t[src]] : AES_ISBOX[t[src]];
        }
    } else {                                      /* AESMC / AESIMC from Rn */
        for(int c=0;c<4;c++){
            uint8_t a0=n[4*c], a1=n[4*c+1], a2=n[4*c+2], a3=n[4*c+3];
            if(opc==6){
                o[4*c+0]=aes_gmul(a0,2)^aes_gmul(a1,3)^a2^a3;
                o[4*c+1]=a0^aes_gmul(a1,2)^aes_gmul(a2,3)^a3;
                o[4*c+2]=a0^a1^aes_gmul(a2,2)^aes_gmul(a3,3);
                o[4*c+3]=aes_gmul(a0,3)^a1^a2^aes_gmul(a3,2);
            } else {
                o[4*c+0]=aes_gmul(a0,14)^aes_gmul(a1,11)^aes_gmul(a2,13)^aes_gmul(a3,9);
                o[4*c+1]=aes_gmul(a0,9)^aes_gmul(a1,14)^aes_gmul(a2,11)^aes_gmul(a3,13);
                o[4*c+2]=aes_gmul(a0,13)^aes_gmul(a1,9)^aes_gmul(a2,14)^aes_gmul(a3,11);
                o[4*c+3]=aes_gmul(a0,11)^aes_gmul(a1,13)^aes_gmul(a2,9)^aes_gmul(a3,14);
            }
        }
    }
    unsigned __int128 ov=0; memcpy(&ov,o,16); set_v128(rd,ov);
    cpu.pc=next; continue;
}
```

Notes: `d[]` is only read for AESE/AESD (snapshot is harmless for MC/IMC);
column indexing `(c+r)&3` / `(c+4-r)&3` avoids negative-modulo surprises;
`goto undef` follows the file's existing convention.

**Probe flip (same commit, never before the decoder):** in the sysctl
`hw.optional.*` branch (anchor `hw.optional.arm64`/`hw.optional.neon`/
`hw.optional.floatingpoint`), add `hw.optional.arm.FEAT_AES` (and the legacy
alias `hw.optional.armv8_aes` if that table is adopted) → `1`, per
`agents-node/16` §4.1's table with the `0` changed to `1`. Do **not** answer
`1` for `hw.optional.armv8_crypto` — BoringSSL treats that umbrella as
AES+SHA1+SHA256+PMULL+CRC32 and will emit instructions `tl` still traps on.
Guests that read `ID_AA64ISAR0_EL0` via MRS still get the no-op path
(`agents-node/15` §5.4) — out of scope here, unchanged by this spec.

---

## 5. Host AES-NI mapping (optional v2 — verified, with the trap)

`tl` is built `-arch x86_64` with no `-march` (Makefile `CFLAGS`), so any
AES-NI use needs a **runtime CPUID gate** plus per-function target attributes.
Both were verified on this host: functions marked
`__attribute__((target("aes,ssse3")))` compile and run identically with and
without a global `-maes`, so **do not add `-maes` to the Makefile**.

The mapping is *not* "AESE = AESENC". x86 `AESENC` computes
`Mix(Sub/Shift(x)) XOR k` (xor **last**); ARM `AESE` computes
`Sub/Shift(x XOR k)` (xor **first**, no Mix). Verified equivalences
(state bytes `00..0f`, key bytes `10..1f`, so `state XOR key = 0x10`×16):

| ARM op | x86 formulation | Scalar (= host) result | Direct? |
|---|---|---|---|
| `AESE` | `_mm_aesenclast_si128(_mm_xor_si128(s,k), zero)` | `ca`×16 | via last-round instr + zero key |
| `AESD` | `_mm_aesdeclast_si128(_mm_xor_si128(s,k), zero)` | `7c`×16 | via last-round instr + zero key |
| `AESMC` | **none** — `_mm_aesenc_si128(s,zero)` = `6a6a5c45…` ≠ scalar `02070005…` (AESENC pre-applies Sub/Shift) | `02070005060304010a0f080d0e0b0c09` | scalar only |
| `AESIMC` | `_mm_aesimc_si128(s)` | `0a0f080d0e0b0c090207000506030401` | exact |
| (counter-example) | `_mm_aesenc_si128(s,k)` | `7a7b4e56…` ≠ AESE+AESMC composition | **do not use** |

Skeleton (gate once at startup into a global; conversion via `memcpy`
because `cpu.v[]` rows are not guaranteed 16-byte aligned):

```c
#if defined(__x86_64__)
#include <cpuid.h>
#include <immintrin.h>
static int g_host_aesni;   /* set once at startup */
static void tl_detect_aesni(void){
    unsigned int a,b,c,d;
    g_host_aesni = __get_cpuid(1,&a,&b,&c,&d) && (c>>25 & 1) && (c>>9 & 1); /* AES + SSSE3 */
}
__attribute__((target("aes,ssse3"))) static __m128i tl_aese_ni(__m128i s, __m128i k){
    return _mm_aesenclast_si128(_mm_xor_si128(s,k), _mm_setzero_si128());
}
/* tl_aesd_ni: _mm_aesdeclast_si128(xor,zero);  tl_aesimc_ni: _mm_aesimc_si128(s) */
#endif
```

**Recommendation:** ship scalar-only v1. AESMC stays scalar either way, the
S-box path is ~16 lookups against an interpreter step that costs far more,
and Abseil hashing is not bulk crypto throughput. Revisit only if a profiled
guest (e.g. OpenSSL EVP bulk AES) makes these arms hot; then dispatch
AESE/AESD/AESIMC to the above formulas behind `g_host_aesni`, scalar fallback
unchanged. This host does report AES+SSSE3 (sysctl `machdep.cpu.features`),
but the gate is mandatory regardless — calling AES-NI on a CPU without it is
an immediate SIGILL, not a fallback.

---

## 6. Tests

Extend `tests-src/neon_test.c` (already wired into `make test`) or add
`tests-src/aes_test.c` + one Makefile `test` line. Expected values below are
hard-coded (repo style); each was produced by the independent Python scalar
model (§3.3), not by the implementation under test.

Per-instruction vectors (inputs as byte arrays via `vld1q_u8`/`{…}` literals,
checked lane-wise with `vgetq_lane_u8`):

| Case | Input | Expected |
|---|---|---|
| `AESE(zero, zero)` | state=key=`00…00` | `63`×16 |
| `AESD(zero, zero)` | state=key=`00…00` | `52`×16 |
| `AESE(00..0f, 10..1f)` | xor = `0x10`×16 | `ca`×16 |
| `AESD(00..0f, 10..1f)` | xor = `0x10`×16 | `7c`×16 |
| `AESMC(01000000 00…)` | col0 = unit | col0 `02 01 01 03`, rest 0 |
| `AESMC(00..0f)` | — | `02070005 06030401 0a0f080d 0e0b0c09` |
| `AESIMC(00..0f)` | — | `0a0f080d 0e0b0c09 02070005 06030401` |
| `AESIMC(AESMC(x)) == x` | x = `00..0f` | identity |
| key preservation | after `vaeseq_u8(s,k)`, k unchanged | k intact (AESD same) |
| aliasing | `vaesmcq_u8` result to a *different* variable than source | source intact, dest = MC(source) |

Composition tests (guest C with `<arm_neon.h>`, scalar key expansion in the
test): §3.3 encryption → `69c4e0d86a7b0430d8cdb78070b4c55a`; §3.3 decryption
of that ciphertext → `00112233…ff`. These catch ShiftRows direction, matrix
row order, and layout errors that per-op spot checks can miss.

Negative tests (`.word` probes, each must exit 126 `unsupported instruction`,
not silently execute): Q=0 word `0x0E284820`; U=1 word `0x6E284820`;
opcode=0 word `0x4E280800` (mask matches, opcode undefined);
bit10=1 word `0x4E284C20` (three-same space — must not be decoded as AES).

Regression: the `agents-node/15` §7 `aes.c` probe shape
(`vaeseq_u8`+`vaesmcq_u8` on ≥33-byte input through `tl-run`) must exit 0
instead of 126. If the optional AES-NI path is implemented, rerun the
per-instruction table with it forced on and off — identical outputs required.

---

## 7. Risks / non-goals

- **Not constant-time.** Table lookups leak through cache timing; a pure
  scalar AES in an interpreter that already exposes every guest byte makes
  no secrecy claim. Guests doing bulk EVP crypto are the AES-NI v2 clientele
  (§5), which is also the constant-time answer.
- **Out of scope, stay `undef`:** SVE AES forms; SHA1/SHA256/SHA512 scalar
  crypto instructions (separate spec — and the reason §4 refuses the
  `armv8_crypto` probe); PMULL (agent 18); SM4 (`SM4E`/`SM4EKEY`).
- **Line numbers in `agents-node/15` §5.3/§6** (`src/tl.c:1268`) predate the
  current decoder layout; this spec anchors on the `FP one-source` /
  `across lanes` comments and the `((insn>>10)&3)==2` guard text instead.
- Correctness bar per `agents-node/15` §6.2: hash values need only be
  self-consistent in-process, but implement real AES anyway — the tables are
  short, the vectors above pin them, and persisted hashes are then safe.

---

## Appendix A — S-box tables (FIPS-197, generate-verified)

```c
static const uint8_t AES_SBOX[256] = {
  0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
  0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
  0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
  0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
  0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
  0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
  0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
  0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
  0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
  0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
  0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
  0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
  0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
  0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
  0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
  0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
};
static const uint8_t AES_ISBOX[256] = {
  0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
  0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
  0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
  0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
  0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
  0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
  0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
  0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
  0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
  0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
  0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
  0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
  0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
  0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
  0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
  0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
};
```

Spot-checks while transcribing: `SBOX[0]=0x63`, `SBOX[0x53]=0xed`,
`ISBOX[0x63]=0x00`, `ISBOX[0]=0x52` — plus the §6 zero-vector tests, which
would catch any single-byte transcription error that matters.

---

*End of agent 17. Only this file was written.*
