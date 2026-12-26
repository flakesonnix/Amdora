# 13 — Implementation spec: vector TST (CMTST) and FP vector compare-vs-zero

| | |
|---|---|
| Agent | 13/50 — `agents-next`, SIMD compare gaps in `src/tl.c` |
| Scope | (1) Vector `TST`/`CMTST` — per-element `(Rn & Rm) != 0 → all-ones else 0`. (2) FP vector compare against zero, one source: `FCMEQ`/`FCMGT` vs `0.0`, plus their same-table siblings `FCMGE`/`FCMLE` (they share the encoding field decoded here; leaving them `undef` while implementing EQ/GT would make the table half-decoded). |
| Inputs | `agents-node/16-simd-cpu-detect.md` §5–§6 (TST is P0, used by ada `vtstq_*`); current `src/tl.c` ASIMD three-same and two-reg-misc handlers (anchors below — line numbers drift as other agents land, the quoted comments do not) |
| Evidence | Every encoding below was produced by assembling samples with Apple clang 17 (`-target arm64-apple-macosx13.0`, host is x86_64, cross-assembled) and round-tripping through `llvm-objdump -d`; rejected forms are listed in §1.3. No hardware run. |

**Assumption (one line):** the brief's `ACMGT` is read as **`FCMGT`** — there is no `ACMGT` mnemonic/encoding; the assembler rejects `acmgt.4s v3, v1, #0.0`.

**Verdict up front:**

1. **CMTST is not merely missing — it is currently mis-decoded as CMEQ.** Vector,
   `opc==17 && U==0` is CMTST but the three-same compare arm tests `opc==17`
   without looking at `U` (CMEQ is `U==1`). A guest `vtstq_u8` (ada's host-delimiter
   scan, agents-node/16 §5) silently gets an equality mask. Fix = split `opc==17`
   on `U`, §2.3. (agents-node/16's "opcode 00100" is superseded by the assembled
   value: bits15–11 = `10001`, `U=0`; §2.1 table is authoritative.)
2. **FP compare-vs-zero is currently `undef` (exit 126)** — the two-reg-misc
   integer one-source block (`f1716==0`, anchored `opc4==9 /* CMEQ … with zero */`)
   has no `opc4==12/13` case and falls to `goto undef`. Fix = add the FP rows
   inside that same block, gated on the FP type field, §3.3.
3. Both fixes are ~15 lines each in the existing lane-loop style
   (`get_v128`/`get_elem`/`set_elem`/`set_v128`), snapshot-before-write so
   `Rd==Rn` aliasing (what clang emits) is safe, result `r` starts at 0 so the
   `Q==0` upper half is zeroed like the neighbouring compare arms.

---

## 1. Evidence: assembled samples

### 1.1 Reproduction

```sh
clang -target arm64-apple-macosx13.0 -c sample.s -o sample.o
/Library/Developer/CommandLineTools/usr/bin/llvm-objdump -d sample.o
```

`sample.s` (LLVM integrated-assembler syntax — arrangement is a suffix on the
mnemonic, `cmtst.16b`, not GNU's `tst v0.16b, …`; both spellings are the same
instruction, custom compilers only ever emit the encoding):

```asm
.text
.globl _start
_start:
    cmtst.16b v3, v1, v2
    cmtst.8b  v3, v1, v2
    cmtst.8h  v3, v1, v2
    cmtst.4h  v3, v1, v2
    cmtst.4s  v3, v1, v2
    cmtst.2s  v3, v1, v2
    cmtst.2d  v3, v1, v2
    fcmeq.4s v3, v1, #0.0
    fcmgt.4s v3, v1, #0.0
    fcmge.4s v3, v1, #0.0
    fcmle.4s v3, v1, #0.0
    fcmeq.2s v3, v1, #0.0
    fcmgt.2s v3, v1, #0.0
    fcmge.2s v3, v1, #0.0
    fcmle.2s v3, v1, #0.0
    fcmeq.2d v3, v1, #0.0
    fcmgt.2d v3, v1, #0.0
    fcmge.2d v3, v1, #0.0
    fcmle.2d v3, v1, #0.0
```

Disassembly (word, mnemonic) — verbatim rows used in §2.1/§3.1:

```text
4e228c23  cmtst.16b v3, v1, v2      4ea0d823  fcmeq.4s v3, v1, #0.0
0e228c23  cmtst.8b  v3, v1, v2      4ea0c823  fcmgt.4s v3, v1, #0.0
4e628c23  cmtst.8h  v3, v1, v2      6ea0c823  fcmge.4s v3, v1, #0.0
0e628c23  cmtst.4h  v3, v1, v2      6ea0d823  fcmle.4s v3, v1, #0.0
4ea28c23  cmtst.4s  v3, v1, v2      0ea0d823  fcmeq.2s v3, v1, #0.0
0ea28c23  cmtst.2s  v3, v1, v2      0ea0c823  fcmgt.2s v3, v1, #0.0
4ee28c23  cmtst.2d  v3, v1, v2      2ea0c823  fcmge.2s v3, v1, #0.0
                                  2ea0d823  fcmle.2s v3, v1, #0.0
                                  4ee0d823  fcmeq.2d v3, v1, #0.0
                                  4ee0c823  fcmgt.2d v3, v1, #0.0
                                  6ee0c823  fcmge.2d v3, v1, #0.0
                                  6ee0d823  fcmle.2d v3, v1, #0.0
```

Cross-checked via intrinsics: `clang -O2` lowers `vtstq_u8/u16/u32/u64` to
`cmtst.16b/8h/4s/2d` and `vceqzq_f32`/`vcgtzq_f32`/`vcgezq_f32`/`vclezq_f32`
(and the `_f64` forms) to the `fcmeq/fcmgt/fcmge/fcmle …, #0.0` rows above —
i.e. these are exactly the words guest compilers emit.

### 1.2 Decoder-probe words (assembled by hand, disassembled back)

```text
0ee28c23  <unknown>   ; CMTST shape, Q=0 size=11 (.1d)        → must undef
0ee0d823  <unknown>   ; FCMEQ-zero shape, Q=0 size=11 (.1d)   → must undef
4e20d823  <unknown>   ; FCMEQ-zero shape, size=00             → must undef
4e60d823  <unknown>   ; FCMEQ-zero shape, size=01             → must undef
4ef8d823  fcmeq.8h v3, v1, #0.0   ; FP16 form (see §3.2)      → must undef here
5ea0d823  fcmeq s3, s1, #0.0      ; scalar form, different class (§4)
6e228c23  cmeq.16b v3, v1, v2     ; positive control: CMEQ unchanged
```

### 1.3 Forms the assembler rejects (do not invent decodings for them)

`cmtst.1d`, `cmtst.d`/`cmtst s3,s1,s2` (no scalar TST in this class),
`tst.16b` (LLVM name is `cmtst`; GNU `tst v3.16b,…` is the same encoding),
`fcmeq.s/.d` and `fcmeq v3.1d, v1.1d, #0.0` (scalar compare-vs-zero is spelled
`fcmeq s3, s1, #0.0`), `acmgt.…` (see assumption above).

---

## 2. Vector TST / CMTST

### 2.1 Encoding (verified)

ASIMD three-same, in the handler anchored `/* ASIMD subset (vector) ---- */`
→ `/* three-same */` (outer predicate already requires bits28–24=`01110`,
bit21=1, bit10=1):

```text
 31 30 29 28-24 23-22 21 20-16 15-11 10 9-5 4-0
  0  Q  0  01110 size  1  Rm    10001 1  Rn  Rd
```
i.e. `opc=(insn>>11)&31 == 17`, `U==0`. Mask/value over fixed bits:
`(insn & 0xBF20FC00) == 0x0E208C00` (variable: Q, size, Rm, Rn, Rd).

| Arrangement | size | Q | Word (Vd=v3,Vn=v1,Vm=v2) |
|---|---|---|---|
| `.16b` | 00 | 1 | `4E228C23` |
| `.8b`  | 00 | 0 | `0E228C23` |
| `.8h`  | 01 | 1 | `4E628C23` |
| `.4h`  | 01 | 0 | `0E628C23` |
| `.4s`  | 10 | 1 | `4EA28C23` |
| `.2s`  | 10 | 0 | `0EA28C23` |
| `.2d`  | 11 | 1 | `4EE28C23` |
| `.1d`  | 11 | 0 | `0EE28C23` = `<unknown>` → `undef` |

The one-bit neighbour matters: `6E228C23` (same word with `U=1`) is
`cmeq.16b`. CMTST/CMEQ are distinguished **only** by U at `opc==17`.

### 2.2 Semantics

Per element `i` (element size `esz = 1<<size` bytes, count `(Q?16:8)/esz`):

```c
Rd.field[i] = (Rn.field[i] & Rm.field[i]) != 0 ? all-ones(esz*8) : 0;
```

- It is an AND-then-test-nonzero-then-splat-mask, **not** the bitwise AND
  itself and **not** equality (ada's comment, agents-node/16 §5: "vtstq gives
  a proper comparison mask, unlike AND"). Mnemonic aliases: ARM prints the
  `TST (vector)` alias for this encoding; clang prints `CMTST`.
- No flags, no FP state. `Rn`/`Rm` order irrelevant (AND commutes).
- Guards: `size==3 && Q==0` → `goto undef` (`.1d`, §1.2). No other guard:
  all of `.8b/.16b/.4h/.8h/.2s/.4s/.2d` assemble.
- `Q==0`: upper 64 bits of Rd are zero (result built from `r=0`, as the
  neighbouring compare arms do), regardless of old Rd contents.

### 2.3 Implementation (in the three-same block)

Insert **before** the combined compare/shift list
(`if(opc==16||opc==17||opc==6||…)`), and tighten the existing CMEQ arm so the
split is explicit even if the new branch is later moved:

```c
if(opc==17 && !U){ /* CMTST (TST vector): (Rn & Rm) != 0 per element -> all-ones */
    if(size==3 && !Q) goto undef;
    unsigned __int128 a=get_v128(rn), b=get_v128(rm), r=0;
    uint64_t em= esz>=8 ? ~0ULL : ((1ULL<<(esz*8))-1);
    for(int i=0;i<n;i++) if(get_elem(a,i,esz) & get_elem(b,i,esz)) r=set_elem(r,i,esz,em);
    set_v128(rd,r); cpu.pc=next; continue;
}
```
```c
else if(opc==17 && U) res= (av==bv)?em:0;   /* CMEQ: was plain opc==17 */
```

`a`/`b` are snapshotted before `set_v128(rd,…)` (the existing code already
reads both sources into locals first), so `Rd==Rn`/`Rd==Rm` is safe.

---

## 3. FP vector compare vs zero (`FCMEQ`/`FCMGT` vs `#0.0`, + `FCMGE`/`FCMLE`)

### 3.1 Encoding (verified)

ASIMD **two-reg-misc** (same outer class as the integer one-source compares:
bits28–24=`01110`, bit21=1, bits11–10=`10`). This is *not* the three-same FP
compare (`opc==28`, bits11–10=`01`, two register operands — §4):

```text
 31 30 29 28-24 23-22 21 20-16 15-12 11-10 9-5 4-0
  0  Q  U  01110  1t    1  00000  opc4   10   Rn  Rd
```
- `t` = bit22, the type bit: `t=0` ⇒ S (`size=10`), `t=1` ⇒ D (`size=11`).
  `size<2` is not an FP type here → `undef` (§1.2).
- `opc4` = bits15–12: `12` (`1100`) = GT-family, `13` (`1101`) = EQ-family.
  (bits16–12 as a 5-bit field read `01100`/`01101`; bit16=0 is why
  `(insn>>16)&31 == 0`, the `f1716==0` the integer block keys on.)
- `U` = bit29: `0` ⇒ `FCMGT` (opc4=12) / `FCMEQ` (opc4=13);
  `1` ⇒ `FCMGE` (opc4=12) / `FCMLE` (opc4=13).
- Fixed-bit check: `(insn & 0x9FBFEC00) == 0x0EA0C800`
  (variable: Q, U, bit22, bit12, Rn, Rd).

| | `FCMEQ` (U0,13) | `FCMGT` (U0,12) | `FCMGE` (U1,12) | `FCMLE` (U1,13) |
|---|---|---|---|---|
| `.4s` (Q1,size10) | `4EA0D823` | `4EA0C823` | `6EA0C823` | `6EA0D823` |
| `.2s` (Q0,size10) | `0EA0D823` | `0EA0C823` | `2EA0C823` | `2EA0D823` |
| `.2d` (Q1,size11) | `4EE0D823` | `4EE0C823` | `6EE0C823` | `6EE0D823` |
| `.1d` (Q0,size11) | `0EE0D823` `<unknown>` → `undef` | | | |

(above with Vd=v3, Vn=v1.)

### 3.2 The FP16 trap (do not fall into it)

`fcmeq.8h v3, v1, #0.0` assembles to `4EF8D823` (`.4h`: `0EF8D823`) — note
`size=11` like D, but `f1716` (bits20–16) = `11000` (24), **not** 0. A decoder
that keys only on `size`/`opc4` would execute half-precision lanes as doubles.
Gate on `f1716==0` (below) excludes H automatically: it never enters the
integer/FP one-source block and falls through to `undef`, which is correct —
`tl` advertises `FEAT_FP16=0` (agents-node/16 §4.1) and half-precision vector
FP is not implemented ("half not yet", README). If FEAT_FP16 is ever flipped,
H needs its own spec; do not stretch this one.

Also confirm no collision with the FP one-source arms above the integer block
(FABS/FNEG/FSQRT `opc11==31`, SCVTF/FRINT/FCVT `f1716==1`): compare-vs-zero has
`f1716==0` and `opc11` (bits15–11) = 25 (`…GT`) / 27 (`…EQ`), so it reaches the
`f1716==0` block untouched. Verified against the words in §3.1.

### 3.3 Semantics and implementation

Per element, ordered compare of the lane against **positive zero**:

| Lane value | FCMEQ `a==0.0` | FCMGT `a>0.0` | FCMGE `a>=0.0` | FCMLE `a<=0.0` |
|---|---|---|---|---|
| `+0.0` / `-0.0` | 1 | 0 | 1 | 1 |
| positive (incl. subnormal, +inf) | 0 | 1 | 1 | 0 |
| negative (incl. -inf) | 0 | 0 | 0 | 1 |
| NaN (any payload/sign) | 0 | 0 | 0 | 0 |

Result lane = all-ones of the element width else 0; `Q==0` upper half zero.
No NZCV/FPSR side effects (these are not `FCMP`; vector compares never set
flags, and NaN here is a quiet false, not a trap — matching the host C
comparisons below, where every NaN comparison is false and `-0.0==0.0`,
`-0.0>=0.0`, `-0.0<=0.0` are all true). Reading an S lane into a host `double`
(the house pattern in the FP three-same arm) is exact for sign, zero,
subnormality and NaN-ness, so the vs-zero truth table is preserved.

Insert inside `if(f1716==0){ … }` (anchored `opc4==9 /* CMEQ (U0) / CMLE (U1)
with zero */`), before its `goto undef`. Note `esz`/`n` in that scope are the
*integer* derivations — recompute the FP sizes explicitly (they coincide for
S/D, but the code should not rely on that):

```c
if(opc4==12 || opc4==13){ /* FP compare vs zero: 12=GT(U0)/GE(U1), 13=EQ(U0)/LE(U1) */
    if(size<2) goto undef;                 /* 00/01: not an FP type here (§1.2) */
    int fesz = (size==3) ? 8 : 4;          /* S=4 (.2s/.4s), D=8 (.2d) */
    if(fesz==8 && !Q) goto undef;          /* .1d: <unknown> (§1.2) */
    int fn=(Q?16:8)/fesz;
    uint64_t em= fesz>=8 ? ~0ULL : 0xFFFFFFFFULL;
    unsigned __int128 a=get_v128(rn), r=0;
    for(int i=0;i<fn;i++){
        double av;
        if(fesz==4){ uint32_t x=(uint32_t)get_elem(a,i,4); float fa; memcpy(&fa,&x,4); av=fa; }
        else { uint64_t x=get_elem(a,i,8); memcpy(&av,&x,8); }
        int hit = (opc4==13) ? (U ? (av<=0.0) : (av==0.0))
                             : (U ? (av>=0.0) : (av>0.0));
        if(hit) r=set_elem(r,i,fesz,em);
    }
    set_v128(rd,r); cpu.pc=next; continue;
}
```

`a` is snapshotted before the write, so the clang-emitted `Rd==Rn` form
(`fcmeq.4s v0, v0, #0.0`) is safe. Half-precision words (`f1716==24`, §3.2)
never reach this branch and remain `undef`.

---

## 4. Non-goals / confusables (stay `undef` under this spec)

| Form | Why not here |
|---|---|
| FP compare, two register operands (`fcmeq.4s v3,v1,v2` = `4E22E423`, `fcmgt.4s` = `6EA2E423`) | ASIMD three-same FP (`opc==28`, bits11–10=`01`); currently `undef` in the `opc>=24` FP arm. Beware its canonicalisation: `fcmle.4s v3,v1,v2` assembles to `fcmge.4s v3,v2,v1` (`6E22E443`, operands swapped) — that trick does **not** apply to the one-source forms, where LE-vs-zero has its own encoding (`U=1, opc4=13`, §3.1) and there is no second operand to swap. |
| Scalar FP compare vs zero (`fcmeq s3,s1,#0.0` = `5EA0D823`, `fcmgt d3,d1,#0.0` = `5EE0C823`) | Scalar two-reg-misc class (bits28–24=`11110`); fails the vector outer predicate anyway. Needs its own (scalar) spec if wanted. |
| Scalar TST | Assembler rejects it (§1.3); nothing to decode. |
| FP16 vector compares (`.8h/.4h`, e.g. `4EF8D823`) | `FEAT_FP16` advertised 0, half not implemented; must remain `undef` (§3.2). |
| `.1d` arrangements of either instruction | `<unknown>` (§1.2); guarded in §2.3/§3.3. |

## 5. Tests for the implementer (add to `tests-src/neon_test.c` style)

Intrinsics clang lowers to the verified words: `vtstq_u8/u16/u32/u64`,
`vtst_*` (64-bit forms), `vceqzq_f32/f64`, `vcgtzq_*`, `vcgezq_*`, `vclezq_*`.
Expected masks are per-lane all-ones/0; each vector
below also distinguishes the new decode from its neighbours (CMEQ for CMTST,
integer compare for FP compare).

**CMTST**
- `.16b`: Rn `{00,0F,F0,FF,…}`, Rm `{00,F0,0F,0F,…}` → `{00,00,00,FF,…}`
  (CMEQ would give lane0=`FF`, rest 0 — catches the §2.3 split).
- `.4s`: Rn `{0x00010000,0x0000FFFF,0xFFFFFFFF,0}`, Rm
  `{0xFFFF0000,0x0000FF00,0,0xFFFFFFFF}` → `{FFFFFFFF,FFFFFFFF,0,0}`.
- `.2d`: Rn `{1,0}`, Rm `{0,1}` → `{~0ULL,0}`.
- `.8b` (Q=0): preset Rd to all-ones first; expect upper 64 bits of Rd = 0.

**FP compare vs zero**
- `.4s` input `{+0.0f, -0.0f, 1.5f, NaN(0x7FC00000)}`:
  EQ→`{FF,FF,0,0}`, GT→`{0,0,FF,0}`, GE→`{FF,FF,FF,0}`, LE→`{FF,FF,0,0}`
  (all-ones = `0xFFFFFFFF`). The NaN lane is the FP/integer discriminator:
  integer `CMGT` on bits `0x7FC00000` would give all-ones, `FCMGT` gives 0.
- `.2s` input `{-2.5f, +inf}`: GT→`{0,FF}`, GE→`{0,FF}`, LE→`{FF,0}`, EQ→`{0,0}`.
- `.2d` input `{-0.0, 3.25}`: EQ→`{FF..,0}`, GT→`{0,FF..}`, GE→`{FF..,FF..}`, LE→`{FF..,0}`.
- Positive control: `cmeq.16b` (`6E228C23`) still returns equality masks after
  the `opc==17` split.

**Negative (must exit 126 via `undef`, Rd unwritten-by-this-instruction):**
`0EE28C23` (CMTST `.1d`), `0EE0D823` (FCMEQ-zero `.1d`), `4E20D823` and
`4E60D823` (FP size 00/01), `4EF8D823` (FCMEQ `.8h`, FP16), `5EA0D823`
(scalar FCMEQ — out of scope, §4).

## 6. Risks / open questions

- **Silent wrong-result today:** until §2.3 lands, any guest `vtstq_*` gets
  CMEQ semantics with no trap (ada host scans). Land the TST split first;
  it is the only behaviour-changing fix here — §3 is pure addition
  (`undef` → execute).
- Line-number references to `src/tl.c` in older docs (and §5 of
  agents-node/16's opcode numbering) are stale; anchor on the quoted
  handler comments (`/* three-same */`, `opc4==9 /* CMEQ (U0) / CMLE (U1)
  with zero */`) and on the assembled words, which are stable.
- No hardware execution was possible from this x86_64 host; semantics are
  from the ARM encoding definition as corroborated by assembler +
  disassembler + clang intrinsic lowering (§1). The §5 vectors are the
  acceptance test when the implementer runs them under `tl-run` on an
  arm64 host (or against the interpreter's own output).
