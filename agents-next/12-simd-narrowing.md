# 12 — Implementation spec: narrowing shift-by-immediate family + saturating narrow (XTN)

| | |
|---|---|
| Agent | 12/50 — `agents-next`, SIMD narrowing gaps in `src/tl.c` |
| Scope | (1) Vector narrowing shifts by immediate: `SHRN`/`RSHRN` (truncating) and `SQSHRN`/`UQSHRN`/`SQRSHRN`/`UQRSHRN` (saturating, plain + rounding). (2) Saturating narrowing without shift: `SQXTN`/`UQXTN`/`SQXTUN` (two-register miscellaneous). (3) The `*2` (upper-half) vector forms of all of the above, and the scalar saturating forms of the same mnemonics (§4), which share the encoding tables. |
| Inputs | `agents-node/16-simd-cpu-detect.md` §2 (current subset/anchors), §5-P0 (narrowing shifts + `SQXTN/UQXTN/SQXTUN` are P0: `vshrn_n_*`, `vmovn_u32/u16` used by simdutf/ada), §6 step 3; current `src/tl.c` ASIMD shift-by-immediate handler (anchored `/* ASIMD shift by immediate */`, opc chain … `else goto undef`) and ASIMD two-reg-misc handler (anchored bits11–10=`10` block, `f1716=(insn>>16)&31`) |
| Evidence | Every encoding below was produced by assembling samples with Apple clang 17 (`-target arm64-apple-macosx13.0`, host is x86_64, cross-assembled) and round-tripping through `llvm-objdump -d`; rejected forms are listed in §1.3. No hardware run. |

**Assumptions (two lines):** three same-table siblings are included because the
decoder cannot split them out — `SQSHRUN`/`SQRSHRUN` (shift-imm `opc` 16/17,
`U=1`) and plain `XTN` (two-reg-misc, `opc4=2,U=0`; this is what clang lowers
`vmovn_s16/u16/u32…` to, §1.2 — the P0 consumer in agents-node/16 §5). The
`brief`'s nine names are all covered in full regardless.

**Verdict up front:**

1. **Both families are currently clean `undef` (exit 126), no misdecode.**
   Shift-imm `opc` 16–19 falls to `else goto undef` in the shift-by-immediate
   handler; XTN words (`f1716==1`, `opc4` 2/4) fall through the two-reg-misc
   block to its `goto undef` (the FP one-source arms in that block key on
   `opc11` 17/19/21/23/25/27/31, XTN has `opc11` 5/9 — disjoint, §3.3).
   So this spec is pure addition: `undef` → execute.
2. **Destination is always a 64-bit half-vector** (source is the full
   128-bit `Rn`): `.8b`←`.8h`, `.4h`←`.4s`, `.2s`←`.2d`. `Q=0` writes the
   low half and zeroes the upper 64 bits of `Rd`; `Q=1` (the `*2` form, e.g.
   `shrn2.16b`) writes the upper half and **preserves** the old low half.
   The existing shift handler's `total=(Q?16:8)` / `n=total/esz` must not be
   reused for these rows (§2.3) — its `ebits` derivation, however, already
   yields the *destination* element size, which is exactly what narrowing
   needs.
3. Both fixes are one branch each in the existing lane-loop style
   (`get_v128`/`get_elem`/`set_elem`/`set_v128`, `__int128` intermediates),
   source snapshotted before the write so `Rd==Rn` is safe.

---

## 1. Evidence: assembled samples

### 1.1 Reproduction

```sh
clang -target arm64-apple-macosx13.0 -c sample.s -o sample.o
/Library/Developer/CommandLineTools/usr/bin/llvm-objdump -d sample.o
```

Disassembly (word, mnemonic), `Vd=v3, Vn=v1`, shift `#3` — verbatim rows used
in §2.1/§3.1 (all 8 shift ops × 3 sizes and all 4 XTN ops × 3 sizes were
assembled; the size rows differ only in `immh`/`size`, §2.1/§3.1):

```text
0f0d8423  shrn.8b    v3, v1, #3     0e214823  sqxtn.8b  v3, v1
0f1d8423  shrn.4h    v3, v1, #3     0ea14823  sqxtn.2s  v3, v1
0f3d8423  shrn.2s    v3, v1, #3     2e214823  uqxtn.8b  v3, v1
0f0d8c23  rshrn.8b   v3, v1, #3     2e212823  sqxtun.8b v3, v1
0f0d9423  sqshrn.8b  v3, v1, #3     0e212823  xtn.8b    v3, v1   (sibling)
2f0d9423  uqshrn.8b  v3, v1, #3     4e214823  sqxtn2.16b v3, v1  (Q=1)
0f0d9c23  sqrshrn.8b v3, v1, #3     4f0d8423  shrn2.16b  v3, v1, #3 (Q=1)
2f0d9c23  uqrshrn.8b v3, v1, #3     5f0d9423  sqshrn b3, h1, #3  (scalar, §4)
2f0d8423  sqshrun.8b v3, v1, #3 (sibling)   5e214823  sqxtn b3, h1 (scalar)
```

### 1.2 Intrinsic lowering (what guest compilers actually emit)

`clang -O2` on `arm_neon.h` intrinsics (all verified in `objdump`):

| Intrinsic | Emitted word (v0 form) | Instruction |
|---|---|---|
| `vshrn_n_s16/u16`, `vshrn_n_s32`, `vshrn_n_u64` | `0F0D8400` / `0F1D8400` / `0F3D8400` | `shrn` (signed and unsigned intrinsics share the encoding; §2.2 note) |
| `vrshrn_n_s16` | `0F0D8C00` | `rshrn` |
| `vqshrn_n_s16` / `vqshrn_n_u16` | `0F0D9400` / `2F0D9400` | `sqshrn` / `uqshrn` |
| `vqshrun_n_s16` | `2F0D8400` | `sqshrun` (sibling row) |
| `vqrshrn_n_s16` / `vqrshrn_n_u16` | `0F0D9C00` / `2F0D9C00` | `sqrshrn` / `uqrshrn` |
| `vqrshrun_n_s16` | `2F0D8C00` | `sqrshrun` (sibling row) |
| `vqmovn_s16` / `vqmovn_s64` | `0E214800` / `0EA14800` | `sqxtn` |
| `vqmovn_u32` | `2E614800` | `uqxtn` |
| `vqmovun_s16` | `2E212800` | `sqxtun` |
| `vmovn_s16` / `vmovn_u16` | `0E212800` | **`xtn`** (plain truncation, sibling row — not `uqxtn`) |
| `vshrn_high_n_s16(d,a,3)` / `vqmovn_high_s16(d,a)` | `4F0D8420` / `4E214820` | `shrn2` / `sqxtn2` (`Q=1` forms) |

### 1.3 Probes and rejected forms (verified)

Decoder-probe words (assembled by hand as `.word`, disassembled back):

```text
0f458423  <unknown>   ; SHRN shape, immh=1000 (dest .1d)        → must undef
0f0d7c23  <unknown>   ; opc=15 neighbour                        → must undef
0f0da423  sshll.8h    ; opc=20 widening neighbour (other spec)  → must undef here
0ee14823  <unknown>   ; SQXTN shape, size=11, Q=0               → must undef
4ee14823  <unknown>   ; SQXTN shape, size=11, Q=1               → must undef
5f0d8423  <unknown>   ; scalar SHRN shape (opc16,U0)            → must undef (§4)
5f0d8c23  <unknown>   ; scalar RSHRN shape (opc17,U0)           → must undef (§4)
5e212823  <unknown>   ; scalar XTN shape (opc4=2,U0)            → must undef (§4)
0f058423  movi.4h v3, #0xa1  ; immh=0000: this is MOVI, a different handler (§5)
```

Assembler rejects (do not invent decodings): shift `#0` on any narrowing
shift (that is what the XTN forms are for), `shrn.8b …, #9` / `shrn.4h …, #17`
/ `shrn.2s …, #33` (ranges are 1–8 / 1–16 / 1–32, §2.1), `shrn.16b` /
`sqxtn.16b` (the `Q=0` spelling is `.8b`; `.16b` exists only as the `Q=1`
`*2` arrangement), `shrn b3, h1, #3` and `xtn b3, h1` (no scalar plain forms).

---

## 2. Narrowing shifts by immediate (`SHRN` family)

### 2.1 Encoding (verified)

ASIMD shift-by-immediate — the handler anchored
`/* ASIMD shift by immediate */` already gates this class
(bits28–24=`01111`, bit10=1, `immh:immb`≠0; fields `Q,U,immh,immb,opc` are
already extracted there, and its `ebits` derivation reads the *destination*
element size for these rows):

```text
 31 30 29 28-24  22-19 18-16 15-11 10 9-5 4-0
  0  Q  U  01111 immh  immb  opc   1  Rn  Rd
```

`opc` (bits15–11) × `U` (bit29) selects the operation — a complete 2×4 table,
no holes:

| `opc` | `U=0` | `U=1` |
|---|---|---|
| 16 (`10000`) | `SHRN` | `SQSHRUN` *(sibling)* |
| 17 (`10001`) | `RSHRN` | `SQRSHRUN` *(sibling)* |
| 18 (`10010`) | `SQSHRN` | `UQSHRN` |
| 19 (`10011`) | `SQRSHRN` | `UQRSHRN` |

Fixed-bit check over the family (variable: Q, U, immh, immb, Rn, Rd):
`(insn & 0xBF80FC00)` is `0x0F008400` (e.g. SHRN), `0x0F009400`
(SQSHRN), `0x2F009C00` (UQRSHRN).

`immh:immb` (7 bits, = existing `V`) encodes dest element size by the
position of the highest set bit of `immh` — exactly the handler's existing
`ebits` — and the shift amount `s = 2*ebits − V`:

| `immh` pattern | `ebits` (dest) | Dest arr. (Q=0) | Source arr. (in Rn, 128b) | `s` range |
|---|---|---|---|---|
| `0001` | 8 | `.8b` | `.8h`  (16-bit lanes) | 1–8 |
| `001x` | 16 | `.4h` | `.4s`  (32-bit lanes) | 1–16 |
| `01xx` | 32 | `.2s` | `.2d`  (64-bit lanes) | 1–32 |
| `1xxx` | 64 | `.1d` | — impossible → `<unknown>` → `undef` | — |

(`x` bits are the high bits of `V`.) Verified edges: `shrn.8b #1`=`0F0F8423`,
`#8`=`0F088423`; `shrn.4h #16`=`0F108423`; `shrn.2s #32`=`0F208423`.
`Q=1` is the same word with bit30 set (`4F0D8423` = `shrn2.16b`), i.e. the
`*2` form writing the upper half (§2.2) — not a wider destination.

### 2.2 Semantics

Per lane `i` (lane count `n = 8/dest_bytes` = 8/4/2; source lane size is
twice the dest size, source lanes are `Rn[0..n−1]` of the full 128-bit
register):

```c
x = src_signed ? sign_extend(src_lane) : zero_extend(src_lane);   // __int128
if (rounding) x += 1 << (s-1);        // s >= 1 always (§2.1), so no s=0 case
y = x >> s;                           // arithmetic for signed src, logical for unsigned
res = truncating ? low_bits(y, ebits)          // SHRN / RSHRN
      : clamp_signed(y, ebits)                 // SQSHRN / SQRSHRN: [−2^(d−1), 2^(d−1)−1]
      : clamp_unsigned(y, ebits);              // UQSHRN/UQRSHRN, SQSHRUN/SQRSHRUN: [0, 2^d−1]
```

Per-row parameters:

| Row | Source signed? | Rounding? | Result |
|---|---|---|---|
| `SHRN` (16,U0) | yes (see note) | no | truncate |
| `RSHRN` (17,U0) | yes (see note) | yes | truncate |
| `SQSHRUN` (16,U1) † | yes | no | clamp unsigned |
| `SQRSHRUN` (17,U1) † | yes | yes | clamp unsigned |
| `SQSHRN` (18,U0) | yes | no | clamp signed |
| `UQSHRN` (18,U1) | no | no | clamp unsigned |
| `SQRSHRN` (19,U0) | yes | yes | clamp signed |
| `UQRSHRN` (19,U1) | no | yes | clamp unsigned |

† sibling rows (§0 assumption). Unified source-signedness rule:
signed unless (`opc`≥18 ∧ `U`).

- **Note (truncating rows):** `y`'s low `ebits` bits are identical whether
  the shift is arithmetic or logical (sign fill only touches bits ≥
  src_bits−s ≥ ebits, given s ≤ ebits), which is why clang lowers both
  `vshrn_n_s16` and `vshrn_n_u16` to `shrn.8b`. The `__int128` code in
  §2.3 may therefore shift either way for `SHRN`/`RSHRN`; saturating rows
  must shift the correctly-signed `x`.
- **Rounding overflow must not wrap before the clamp:** rounding is
  `x + 2^(s−1)` in the widened `__int128` (e.g. `SQRSHRN` on `0x7FFF`,s=1:
  (32767+1)>>1 = 16384 → clamps to 127, not a wrapped negative). The
  `__int128` intermediate makes this automatic; do not add the rounding
  constant in the source lane width.
- **Destination placement:** `Q=0` (`shrn.8b`): result lanes 0..n−1 (low 64
  bits), upper 64 bits of `Rd` = 0. `Q=1` (`shrn2.16b`): result lanes
  n..2n−1 (upper 64 bits), **low 64 bits of `Rd` preserved** (snapshot
  `Rd` before the loop, as the existing three-different handler does).
- No flags, no FPSR side effects.

### 2.3 Implementation (in the shift-by-immediate handler)

Add as a new `else if` arm in the existing `opc` chain, immediately before
its final `else goto undef` (after the `opc==31` FCVTZS arm). Existing
locals `Q,U,opc,V,ebits,esz,a` are in scope; `r` is already declared
(`unsigned __int128 a=get_v128(rn), r=0;`) — assign, don't redeclare.
Do **not** reuse the handler's `total`/`n` (they assume a same-width
result):

```c
else if(opc>=16 && opc<=19){ /* narrowing shifts: dest=ebits(encoded), src=2*dest */
    if(ebits==64) goto undef;                  /* .1d dest: <unknown> (§1.3) */
    int desz=esz, sesz=esz*2;                  /* esz is already dest bytes here */
    int s=2*ebits-V; if(s<1||s>ebits) goto undef;
    int dn=8/desz, off= Q? dn:0;               /* Q=1: *2 form, upper half */
    int sgn= !(opc>=18 && U);                  /* signed src except UQSHRN/UQRSHRN */
    int rnd= (opc==17||opc==19);
    __int128 mxS= (((__int128)1<<(ebits-1))-1), mnS= -mxS-1;
    __int128 mxU= (((__int128)1<<ebits)-1);
    r= Q? get_v128(rd) : 0;                    /* Q=0: zero upper; Q=1: keep low */
    for(int i=0;i<dn;i++){
        uint64_t av=get_elem(a,i,sesz);
        __int128 x= sgn? (__int128)sext(av,sesz*8) : (__int128)av;
        if(rnd) x += (__int128)1<<(s-1);
        __int128 y= x>>s, res;
        if(opc<=17 && !U) res=y;               /* SHRN/RSHRN: set_elem truncates */
        else if(opc>=18 && !U) res= y>mxS?mxS : y<mnS?mnS : y;   /* clamp signed */
        else res= y<0?0 : y>mxU?mxU : y;                          /* clamp unsigned */
        r=set_elem(r,off+i,desz,(uint64_t)res);
    }
}
```

`a` is the handler's existing snapshot of `get_v128(rn)`, so `Rd==Rn`
(the form clang emits) is safe, and `r` starts from a `Rd` snapshot in
the `Q=1` case before any lane is written.

---

## 3. Saturating narrowing, no shift (`SQXTN`/`UQXTN`/`SQXTUN` + `XTN`)

### 3.1 Encoding (verified)

ASIMD **two-reg-misc** — the handler gated bits28–24=`01110`, bit21=1,
bits11–10=`10` (anchored `/* ASIMD three-different… */` neighbour block;
in its variables: `f1716=(insn>>16)&31`, `size=(insn>>22)&3`):

```text
 31 30 29 28-24 23-22 21 20-16 15-12 11-10 9-5 4-0
  0  Q  U  01110 size   1  00001  opc4   10   Rn  Rd
```

i.e. `f1716==1` and `opc4=(insn>>12)&15` ∈ {2,4} (`opc11=(insn>>11)&31` is
5 resp. 9). Fixed-bit check over the family (variable: Q, U, size, opc4,
Rn, Rd): `(insn & 0x9F3F0C00) == 0x0E210800`.

| `opc4` | `U=0` | `U=1` |
|---|---|---|
| 2 (`0010`) | `XTN` *(sibling, plain truncate)* | `SQXTUN` |
| 4 (`0100`) | `SQXTN` | `UQXTN` |

| `size` | Dest (Q=0) | Source (in Rn, 128b) | Lanes |
|---|---|---|---|
| 00 | `.8b`  (1 byte) | `.8h` (2-byte lanes) | 8 |
| 01 | `.4h`  (2 byte) | `.4s` (4-byte lanes) | 4 |
| 10 | `.2s`  (4 byte) | `.2d` (8-byte lanes) | 2 |
| 11 | — `<unknown>` → `undef` (§1.3) | | |

Words (`Vd=v3,Vn=v1`): `sqxtn.8b`=`0E214823`, `sqxtn.4h`=`0E614823`,
`sqxtn.2s`=`0EA14823`; `uqxtn.8b`=`2E214823`; `sqxtun.8b`=`2E212823`;
`xtn.8b`=`0E212823`. `Q=1` (`4E214823`=`sqxtn2.16b`, `6E212823`=`sqxtun2`)
is the upper-half `*2` form, same placement rule as §2.2.

### 3.2 Semantics

The `s=0` case of §2.2 (no rounding variant exists):

```c
x = src_signed ? sign_extend(src_lane) : zero_extend(src_lane);
res = truncating ? low_bits(x, dest_bits)               // XTN
      : clamp_signed(x, dest_bits)                      // SQXTN
      : clamp_unsigned(x, dest_bits);                   // UQXTN, SQXTUN
```

Source signedness: signed for `SQXTN`, `SQXTUN`, `XTN`; unsigned only for
`UQXTN` (rule: `!(opc4==4 && U)`). Result placement (`Q`/upper-half rule)
identical to §2.2. No flags.

### 3.3 Implementation (in the two-reg-misc handler)

Insert inside the bits11–10=`10` block, **after** the FP one-source brace
block and after the `total/esz/n` derivation (`esz=1<<size` there is the
*source* element size), immediately before `if(f1716==0){…}`. Placement
warnings:

- `f1716==1` is shared with the FP one-source arms above (SCVTF/FRINT/
  FCVT key on it) — gate on `opc4` 2/4 (`opc11` 5/9), which those arms
  never match (they require `opc11` ∈ {17,19,21,23,25,27,31}); do not
  gate on `f1716==1` alone.
- The block-local `esz/n/total` describe a same-width result — recompute
  dest sizes as below.

```c
{ int opc4x=(insn>>12)&15;
  if(f1716==1 && (opc4x==2||opc4x==4)){ /* XTN family: src 128b -> dest 64b half */
      if(size==3) goto undef;                       /* <unknown> (§1.3) */
      int sesz=esz, desz=esz/2, dn=16/sesz, off= Q? dn:0;
      int sgn= !(opc4x==4 && U);                    /* unsigned src: UQXTN only */
      unsigned __int128 src128=get_v128(rn), rr= Q? get_v128(rd):0;
      __int128 mxS= (((__int128)1<<(desz*8-1))-1), mnS= -mxS-1;
      __int128 mxU= (((__int128)1<<(desz*8))-1);
      for(int i=0;i<dn;i++){
          uint64_t av=get_elem(src128,i,sesz);
          __int128 x= sgn? (__int128)sext(av,sesz*8) : (__int128)av, res;
          if(opc4x==2 && !U) res=x;                                   /* XTN: truncate */
          else if(opc4x==4 && !U) res= x>mxS?mxS : x<mnS?mnS : x;     /* SQXTN */
          else res= x<0?0 : x>mxU?mxU : x;                            /* SQXTUN/UQXTN */
          rr=set_elem(rr,off+i,desz,(uint64_t)res);
      }
      set_v128(rd,rr); cpu.pc=next; continue;
  }
}
```

(`desz`≤4 after the `size==3` guard, so the clamp constants fit
`__int128` trivially. Snapshots (`src128`, and `Rd` for `Q=1`) precede
the write.)

---

## 4. Scalar saturating forms (same mnemonics, scalar class)

The saturating rows above also have scalar encodings (verified §1.1):
identical fields, except bit30=1 fixed and the class bits28–24 change
`01111`→`11111` (shift-imm) resp. `01110`→`11110` (two-reg-misc). One
lane: source = `Rn` lane 0 at source size, dest = lane 0 at dest size,
rest of `Rd` zeroed (write with `set_elem(0,…)` base, the house scalar
pattern). Only the saturating rows exist scalar-wise:

| Form | Scalar exists? | Example words (`b`:0→1B←2B) |
|---|---|---|
| `SQSHRN`/`UQSHRN`/`SQRSHRN`/`UQRSHRN` | yes | `sqshrn b3,h1,#3`=`5F0D9423`, `uqshrn`=`7F0D9423`, `sqrshrn`=`5F0D9C23` |
| `SQSHRUN`/`SQRSHRUN` † | yes | `sqshrun b3,h1,#3`=`7F0D8423` |
| `SHRN`/`RSHRN` | **no** (`5F0D8423`/`5F0D8C23` = `<unknown>`) | — must `undef` |
| `SQXTN`/`UQXTN`/`SQXTUN` | yes | `sqxtn b3,h1`=`5E214823`, `uqxtn`=`7E214823`, `sqxtun`=`7E212823` |
| `XTN` † | **no** (`5E212823` = `<unknown>`) | — must `undef` |

Immh/size tables and per-lane math are §2.1/§3.1 unchanged (`.b`←`.h` =
immh`0001`; `.h`←`.s` = immh`001x`/`size`=01; `.s`←`.d` = immh`01xx`/
`size`=10). Implementation: two small additional predicates adjacent to
their vector counterparts — shift-imm scalar after the vector shift
handler, XTN scalar near the scalar-INS handler. Their class guards must
include bit31=0 ∧ bit30=1 (bit30 is *not* a `Q` here; treating it as one
would misdecode scalar words as `*2` forms or collide with the scalar-FP
class `0x1F…` with bit30=0, e.g. `1F0D9423` = `fmsub s3,s1,s13,s5`):

```c
/* scalar shift-imm narrow (saturating rows only): same lane math, dn=1, r=0 */
/* scalar XTN narrow:                  same lane math, dn=1, r=0             */
```

with per-row guards rejecting the plain rows (`opc<=17 && !U` for shifts,
`opc4==2 && !U` for XTN) to `undef` per the probe words above. The lane
bodies of §2.3/§3.3 apply verbatim with `dn=1, off=0`.

---

## 5. Non-goals / confusables (stay `undef` under this spec)

| Form | Why not here |
|---|---|
| Widening shifts `SSHLL`/`USHLL` (shift-imm `opc` 20/21, e.g. `0F0DA423` = `sshll.8h v3,v1,#5`) and remaining shift-imm rows (`SRSRA/URSRA/SLI/SRI`, agents-node/16 §5-P1) | Same handler, different `opc` arms — a widening-shifts spec owns them; this spec's arm must not swallow `opc`≥20. |
| `MOVI/MVNI` with `immh:immb`=`0000000` (`0F058423`) | Already handled by the existing modified-immediate block (`(insn>>19)&0x1F)==0`); the shift handler's `!=0` predicate keeps it out — narrowing immh is never 0, so no new interaction. |
| Dest `.1d` / `size==3` XTN / `immh=1xxx` rows | `<unknown>` (§1.3); explicitly guarded in §2.3/§3.3. |
| FP16 narrowing (`FCVTN` `.4h/.8h`, half-precision converts) | Different class/fields; `FEAT_FP16` advertised 0 (agents-node/16 §4.1), half not implemented. Must remain `undef`. |
| Scalar plain `SHRN`/`RSHRN`/`XTN` | Do not exist (§4 probes); guarded to `undef`. |

---

## 6. Tests for the implementer (add to `tests-src/neon_test.c` style)

Intrinsics: `vshrn_n_s16/u16/s32/u64`, `vrshrn_n_s16`,
`vqshrn_n_s16/u16`, `vqshrun_n_s16`, `vqrshrn_n_s16/u16`,
`vqrshrun_n_s16`, `vqmovn_s16/u32/s64`, `vqmovun_s16`, `vmovn_s16/u16`,
and the `_high_` forms (`vshrn_high_n_s16`, `vqmovn_high_s16`) for `Q=1`.
All expected values below are per-lane, lane 0 first; `.8b` rows list
result bytes (hex). Each row distinguishes its decode from its neighbours
(truncate vs clamp-signed vs clamp-unsigned, rounding vs plain).

**Vector shifts, `.8b` (src = 16-bit lanes, shift 3 unless noted):**

| Op | Source lanes | Expected dest bytes |
|---|---|---|
| `SHRN` | `1234 FF80 8000 00FF FF00 7FFF 0000 0100` | `46 F0 00 1F E0 FF 00 20` (last-but-one `7FFF>>3=0xFFF`→`FF`: truncation, would be `7F` if clamped) |
| `RSHRN` | `1234 00FF 0104 0103 FF80 8000 7FFF 0008` | `47 20 21 20 F0 00 00 01` (lane2: `(0x104+4)>>3=0x21` rounding discriminator) |
| `SQSHRN` | `1234 FF80 8000 7FFF 00FF FFFF 0000 0400` | `7F F0 80 7F 1F FF 00 7F` (clamp +127/−128 bytes shown as `7F`/`80`) |
| `UQSHRN` | `FFFF 8000 1234 0000 00FF 0400 01FF 0200` | `FF FF FF 00 1F 80 3F 40` |
| `SQRSHRN` | `7FFF 8000 0104 FF80 FFFF 0000 1234 03FF` | `7F 80 21 F0 00 00 7F 7F` |
| `UQRSHRN` | `FFFF 8000 0104 0000 1234 01FF 0200 07FF` | `FF FF 21 00 FF 40 40 FF` |
| `SQSHRUN` † | `7FFF 8000 FFFF 1234 0000 FF80 0400 00FF` | `FF 00 00 FF 00 00 80 1F` (signed src, unsigned clamp) |

**Wider lanes (spot checks):** `SHRN .4h #16`, src32
`12345678 80000000 FFFFFFFF 00010000` → dest16 `1234 8000 FFFF 0001`;
`SQSHRN .4h #16` on `7FFFFFFF 80000000 …` → `7FFF 8000 …`;
`SHRN .2s #32`, src64 `123456789ABCDEF0 8000000000000000` → dest32
`12345678 80000000`. Rounding-overflow edge: `SQRSHRN .8b #1` on `0x7FFF`
→ `0x7F` (not wrapped); `UQRSHRN .8b #1` on `0xFFFF` → `0xFF`;
`RSHRN .8b #1` on `0x00FF` → `0x80` (truncation of the rounded 128).

**XTN family, 16→8:** `SQXTN` src `1234 00FF 01FF FF80 FFFF 8000 7FFF 0080`
→ `7F 7F 7F 80 FF 80 7F 7F`; `UQXTN` src `1234 00FF 01FF FFFF 8000 0000
00FF 7FFF` → `FF FF FF FF FF 00 FF FF`; `SQXTUN` src `1234 FFFF FF80
8000 00FF 0000 7FFF FFFF` → `FF 00 00 00 FF 00 FF 00`; `XTN` † src
`1234 FF80 8000 00FF 7FFF FFFF 0000 0100` → `34 80 00 FF FF FF 00 00`.
64→32 spot checks: `SQXTN` on `{0x7FFFFFFFFFFFFFFF, 0x8000000000000000}`
→ `{0x7FFFFFFF, 0x80000000}`; `UQXTN` on `0xFFFFFFFFFFFFFFFF` →
`0xFFFFFFFF`; `SQXTUN` on `-1` (all-ones) → `0`.

**Placement:** preset `Rd` to all-ones; `shrn.8b` (`Q=0`) → upper 64 bits
of `Rd` are 0; `shrn2.16b`/`sqxtn2.16b` (`Q=1`) → low 64 bits unchanged
(all-ones), upper half = narrowed result. Scalar spot check:
`sqshrn b3, h1, #3` lane0 `0x1234` → `B3` low byte `0x7F`, rest of `V3` 0.

**Negative (must exit 126 via `undef`):** `0F458423` (immh=1000),
`0F0D7C23` (opc15), `0F0DA423` (sshll, §5), `0EE14823` + `4EE14823`
(XTN size=11), `5F0D8423` / `5F0D8C23` (scalar plain shifts), `5E212823`
(scalar plain XTN).

---

## 7. Risks / open questions

- **No silent wrong-result today:** both families currently trap 126, so
  landing §2.3/§3.3 is pure gain — the only regression risk is the
  placement notes (do not reuse handler `total/n` in §2.3; do not gate
  §3.3 on `f1716==1` alone).
- The `Q=1` `*2` forms and scalar forms are included because guest
  compilers emit them from the `_high_` intrinsics and scalar saturating
  intrinsics respectively (§1.2, §4); if the implementer scopes them out,
  the `Q`/scalar guards above turn them back into `undef` cleanly — but
  note `vmovn_high_*` guests (simdutf utf16 paths) would then still trap.
- Line numbers for `src/tl.c` in older docs are stale; anchor on the
  quoted handler comments (`/* ASIMD shift by immediate */`, the
  bits11–10=`10` two-reg-misc block) and on the assembled words.
- No hardware execution was possible from this x86_64 host; semantics are
  from the ARM encoding definition as corroborated by assembler +
  disassembler + clang intrinsic lowering (§1). The §6 vectors are the
  acceptance test when the implementer runs them under `tl-run`.
