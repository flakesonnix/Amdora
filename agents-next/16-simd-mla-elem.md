# 16 — SIMD by-element MLA / MLAL / MLS (`agents-next` 16/50)

Agent 16/50. Status: implementation spec, **not yet implemented** in
`src/tl.c` (by-element forms currently fall through to `undef:`).
All encodings below were verified by assembling samples with the host
clang cross-assembler (§1); no encoding is taken from memory alone.

## 0. Summary and scope

Implement the Advanced SIMD **vector × scalar (by-element)** integer
multiply-accumulate family in the `tl.c` interpreter:

| Mnemonic (as assembled) | Meaning | Task shorthand |
|---|---|---|
| `MLA Vd.T, Vn.T, Vm.Ts[idx]` | `Vd[i] += Vn[i] * Vm[idx]` | MLA |
| `MLS Vd.T, Vn.T, Vm.Ts[idx]` | `Vd[i] -= Vn[i] * Vm[idx]` | MLS |
| `SMLAL`/`UMLAL Vd.W, Vn.T, Vm.Ts[idx]` (+ `…2` upper-half forms) | widening multiply-accumulate, H→S and S→D | MLAL |
| `SMLSL`/`UMLSL Vd.W, Vn.T, Vm.Ts[idx]` (+ `…2`) | widening multiply-subtract-accumulate | MLS (long) |

In scope: vector forms only, element sizes **H (16-bit) and S
(32-bit)** for MLA/MLS, and **H→S / S→D** for the long forms.
There are no B-element or D-element integer by-element forms (§2.3).

Out of scope (same encoding space, sibling specs): `MUL`/`SMULL`/
`SQDMULH`/… by element, dot products (`SDOT`/`UDOT`/`FDOT`/BF16),
`FCMLA` by element, **FP `FMLA`/`FMLS`/`FMLAL`/`FMLSL` by element**,
and all **scalar** by-element forms. §5 lists the guard rules so this
block consumes only its own rows and leaves the rest to fall through.

## 1. Verification method

Host is x86_64; assembly was done cross-target with the integrated
assembler, then read back with `objdump -d`:

```sh
clang -target arm64-apple-darwin -c one.s -o one.o   # one=.text+.globl _f+insn+ret
objdump -d one.o                                     # /usr/bin/objdump (LLVM)
```

Three checks were run:

1. **Per-instruction assembly** of every form in §3 (words quoted there).
2. **Opcode-space probe**: `.word`-encoded words sweeping
   `U × size[23:22] × opc[15:12]` (128 combos, Q=0) disassembled to map
   neighbours (§5). Assembler acceptance was used where the probe and
   assembler could disagree (Q=0 D-size FP rows decode as `<unknown>`
   to the disassembler but are real `.2s`/scalar forms — see §5 note).
3. **Decode-formula corpus**: 128 assembled in-scope instructions
   (all rows × Q × index extremes × Rm extremes) decoded with the
   §2.2 formula — **128/128 matched** mnemonic, Q, U, size, opc,
   index, Rm, Rn, Rd.

Negative samples (assembler **rejects**, §5) confirm the
H-register restriction and the absence of B/D integer forms.

## 2. Encoding

### 2.1 Layout (vector forms)

```
31 30 29 28-24 23-22 21 20 19-16 15-12 11 10 9-5 4-0
 0  Q  U  01111 size   I  Rm'    opc    I  0  Rn  Rd
                       └─ Rm[3:0] ─┘
```

- `bits28-24 = 01111`, `bit10 = 0`: vector × scalar space. (`bit28=1`
  is the scalar space; §5.)
- `Rn[9:5]`, `Rd[4:0]`: full 5-bit fields, as usual.
- `size[23:22]`, `opc[15:12]`: see table in §2.3.
- **Index `I` and `Rm` share fields, size-dependently — the one trap
  in this family (§2.2).**

### 2.2 Index / Rm decode (verified, §1 check 3)

```
size==01 (H):  idx = bit11<<2 | bit21<<1 | bit20     Rm = bits19-16   (Vm ∈ V0..V15)
size==10 (S):  idx = bit11<<1 | bit21                 Rm = bits20-16   (Vm ∈ V0..V31)
```

H needs 3 index bits, so bit20 is index bit 0 and the indexed
register is only 4 bits wide. The assembler enforces this:
`mla v0.8h, v1.8h, v16.h[0]` is rejected, `…v15.h[7]` (`6f7f0820`)
assembles. S needs only 2 index bits, so bit20 is Rm bit 4:
`mla v30.2s, v31.2s, v29.s[1]` (`2fbd03fe`) and
`smlal v0.2d, v1.2s, v16.s[0]` assemble fine.

A decoder that always reads `Rm=bits20-16` silently reads the wrong
register (and wrong index) for every odd-indexed H form. Use the
formula above verbatim.

`idx` always indexes the full 128-bit `Vm`, regardless of Q:
`mla v0.4h, …, v2.h[7]` and `smlal2 v0.4s, v1.8h, v2.h[6]` assemble.

### 2.3 Opcode table (in-scope rows only)

`size`: 01=H, 10=S. `opc` = bits15-12.

| U | size | opc | Instruction | Q meaning |
|---|---|---|---|---|
| 1 | 01 | 0000 | `MLA` `.4H`(Q0)/`.8H`(Q1) | dest width |
| 1 | 10 | 0000 | `MLA` `.2S`/`1`.4S` | dest width |
| 1 | 01 | 0100 | `MLS` `.4H`/`.8H` | dest width |
| 1 | 10 | 0100 | `MLS` `.2S`/`.4S` | dest width |
| 0 | 01 | 0010 | `SMLAL` `.4S` from `.4H` | src half (…2 = upper) |
| 1 | 01 | 0010 | `UMLAL` `.4S` from `.4H` | src half |
| 0 | 01 | 0110 | `SMLSL` `.4S` from `.4H` | src half |
| 1 | 01 | 0110 | `UMLSL` `.4S` from `.4H` | src half |
| 0 | 10 | 0010 | `SMLAL` `.2D` from `.2S` | src half |
| 1 | 10 | 0010 | `UMLAL` `.2D` from `.2S` | src half |
| 0 | 10 | 0110 | `SMLSL` `.2D` from `.2S` | src half |
| 1 | 10 | 0110 | `UMLSL` `.2D` from `.2S` | src half |

Notes:

- **Q has two meanings.** For MLA/MLS it is the destination width
  (`.4H` vs `.8H`). For MLAL/MLSL the destination is always 128-bit
  and Q selects the low (Q=0, `SMLAL`) or upper (Q=1, `SMLAL2`) half
  of `Vn` — same convention as the existing three-different (long)
  block in `tl.c` (`off=Q?dn:0`).
- **U has two meanings.** For MLA/MLS, U=1 always (it is part of the
  opcode, not signedness — same-size product low bits are identical
  signed/unsigned). For MLAL/MLSL, U is signedness:
  U=0 signed (`S…`), U=1 unsigned (`U…`).
- No B forms: `size=00` with these opcodes is other instructions
  (dot/FP, §5) or unknown — B would need a 4th index bit that does not
  exist. No D forms: `size=11`, U=1 rows are all `<unknown>` in the
  probe; `mla v0.2d, v1.2d, v2.d[0]` is rejected by the assembler.
  Long B→H by element therefore does **not** exist (unlike the
  register three-different MLAL, which does).

## 3. Verified assembled samples

`clang -target arm64-apple-darwin`, word from `objdump -d` (§1).

```
6f620020  mla   v0.8h, v1.8h, v2.h[2]
2f420020  mla   v0.4h, v1.4h, v2.h[0]
6fa20020  mla   v0.4s, v1.4s, v2.s[1]
2f820020  mla   v0.2s, v1.2s, v2.s[0]
2fbd03fe  mla   v30.2s, v31.2s, v29.s[1]
6f624020  mls   v0.8h, v1.8h, v2.h[2]
6fa24020  mls   v0.4s, v1.4s, v2.s[1]
2fa24020  mls   v0.2s, v1.2s, v2.s[1]
0f622020  smlal  v0.4s, v1.4h, v2.h[2]
2f622020  umlal  v0.4s, v1.4h, v2.h[2]
0f626020  smlsl  v0.4s, v1.4h, v2.h[2]
4f622820  smlal2 v0.4s, v1.8h, v2.h[6]
6f622820  umlal2 v0.4s, v1.8h, v2.h[6]
6f626820  umlsl2 v0.4s, v1.8h, v2.h[6]
0fa22020  smlal  v0.2d, v1.2s, v2.s[1]
2fa22020  umlal  v0.2d, v1.2d… (v2.s[1])
4fa22820  smlal2 v0.2d, v1.4s, v2.s[3]
6fa22820  umlal2 v0.2d, v1.4s, v2.s[3]
0fa26020  smlsl  v0.2d, v1.2s, v2.s[1]
4fa26820  smlsl2 v0.2d, v1.4s, v2.s[3]
```

(Full sweep also verified e.g. `mla v0.8h,…,v2.h[7]` = `6f720820`,
`mla v0.4s,…,v2.s[3]` = `6fa20820`, `smlal v0.4s,…,v2.h[7]` =
`0f722820`.) One typo-guard: the `umlal .2d` line above is
`umlal v0.2d, v1.2s, v2.s[1]` = `2fa22020`.

## 4. Semantics

Let `a[i]` = lane `i` of `Vn`, `old[i]` = lane `i` of **Vd before
the instruction** (MLA/MLS/MLAL/MLSL all accumulate into Vd), and
`s` = lane `idx` of `Vm` at the source element size. Snapshot
`a`, `b=get_v128(rm)`, `old` before writing anything — Rd may alias
Rn or Rm (exactly as the existing three-same/three-different blocks
already do).

- **MLA** (U=1, opc=0000), esize = 2 (H) or 4 (S) bytes,
  `n = (Q?16:8)/esize` lanes:
  `Vd[i] = old[i] + a[i]*s (mod 2^(8·esize))`.
  Q=0: bits[127:64] of Vd are **zeroed** (64-bit vector result).
- **MLS** (U=1, opc=0100): `Vd[i] = old[i] − a[i]*s`, same widths
  and Q=0 zeroing.
- **MLAL** (opc=0010; U=0 `SMLAL`, U=1 `UMLAL`): source esize
  2→dest 4 (`.4S`) or 4→8 (`.2D`); `dn=16/desz` dest lanes,
  `off = Q ? dn : 0`:
  `Vd[i] = old[i] + sext/zext(a[off+i]) * sext/zext(s)` computed
  exactly (product of two esize values always fits in 2·esize,
  e.g. `(−32768)²=2³⁰`, `(70000·90000)` for unsigned S→D), added
  mod 2^(8·desize). All 128 dest bits written; no Q=0 zeroing case.
- **MLSL** (opc=0110; U=0 `SMLSL`, U=1 `UMLSL`): as MLAL with
  subtraction.

No flags are set by any of these (no NZCV, no FP status). Same-size
product overflow wraps; there is no saturation in this family
(saturating relatives `SQDMLAL`/`SQDMULH` are siblings, §5).

## 5. Invalid encodings and neighbours — do not consume

Decoder rule: **claim only the §2.3 rows.** Every other word in the
`01111`/`bit10=0` space must fall through (no `goto undef` inside the
new block — see §6), so sibling by-element specs can claim their rows
in the same space; until they land, fall-through reaches the existing
`undef:` trap, which is the correct behaviour today.

Confirmed by assembly/probe:

- `size=00` or `size=11` with U=1, opc∈{0000,0010,0100,0110}:
  `<unknown>` — no B/D integer MLA/MLAL/MLS. (Assembler rejects
  `mla …16b…b[…]`, `mla …2d…d[…]`, `smlal …8h, …8b, …b[…]`.)
- `bit28=1` (scalar space, `11111`): all integer rows above are
  `<unknown>`; there are **no scalar integer by-element
  MLA/MLAL/MLS** (`mla s0, s1, v2.s[1]` rejected). Scalar FP
  `FMLA` lives there (`fmla s0, s1, v2.s[1]` = `5fa21020`) — sibling.
- `bit10=1`, `01111`: shift-by-immediate / modified-immediate space,
  already claimed by existing blocks (`0x0F`+bit10=1, `tl.c` ~L1795,
  ~L1863). Not this block.
- Index out of range cannot be encoded in-scope (H: 3 bits always
  0–7; S: 2 bits always 0–3); no runtime index check needed. Rm
  range is encoding-inherent (§2.2); no runtime check needed.

Neighbours in the same space (probe-verified, Q=0 mnemonics;
**fall through**, do not execute as MLA-family):

- `MUL` (U0, opc1000), `SMULL`/`SQDMULL` (opc1010/1011),
  `SQDMLAL`/`SQDMLSL` (opc0011/0111), `SQDMULH`/`SQRDMULH`
  (opc1100/1101), signed-dot `SDOT` (size2 opc1110) — sizes 01/10.
- `UMULL` (U1 opc1010), `SQRDMLAH`/`SQRDMLSH` (U1 opc1101/1111), `UDOT`.
- FP (U0): `FMLA/FMLS/FMUL` opc0001/0101/1001 with size = FP type
  (00=H, 10=S, 11=D; note **H is size00 here, not 01** — int and FP
  size fields differ). Assembled anchors: `fmla v0.4s,…,v2.s[1]` =
  `4fa21020`; `fmla v0.2d,…,v2.d[1]` = `4fc21820` (D vector is Q=1
  only; the Q=0 probe row is `<unknown>` because `.1d` is scalar);
  `fmla v0.8h,…,v2.h[2]` = `4f221020` (Vm≤V15 for H, same §2.2 rule).
- FP long (U0 size10 opc0000/0100 `FMLAL`/`FMLSL`; U1 size10
  opc1000/1100 `FMLAL2`/`FMLSL2`): assembled `fmlal v0.4s, v1.4h,
  v2.h[5]` = `4f920820`, `fmlal2 v0.4s, v1.4h, v2.h[5]` = `6f928820`
  (LLVM syntax writes `.4h` source for both; `2` selects upper half).
- Dot/BF16/`FCMLA` rows (e.g. U0 size00 opc0000 `FDOT`, U1 size01
  opc0001/0011/0101/0111 `FCMLA`): fall through.

## 6. Implementation in `src/tl.c`

Insert **immediately after the three-different (long) block**
(currently ending ~L1651, before the two-reg-misc block at ~L1652).
No overlap with the three-same/three-different masks (`01110`) or the
`0x0F`+bit10=1 blocks (shift/modified-immediate require bit10=1, this
block requires bit10=0). Use existing helpers (`get_v128`, `set_v128`,
`get_elem`, `set_elem`, `sext` — lane 0 = low bits, `tl.c` ~L50,
~L290). Sketch (style mirrors the adjacent blocks):

```c
if(((insn>>24)&0x1F)==0x0F && ((insn>>10)&1)==0){
    /* ASIMD by-element MLA/MLS/MLAL/MLSL (vector x scalar). Claim ONLY
       the rows below; other 0x0F/bit10=0 words fall through (§5). */
    int Q=(insn>>30)&1, U=(insn>>29)&1, size=(insn>>22)&3, opc=(insn>>12)&15;
    int rn=(insn>>5)&31, rd=insn&31;
    if(size==1||size==2){
        int esz=1<<size;                    /* H=2, S=4 */
        int idx, rm;
        if(size==1){ idx=(((insn>>11)&1)<<2)|(((insn>>21)&1)<<1)|((insn>>20)&1); rm=(insn>>16)&15; }
        else       { idx=(((insn>>11)&1)<<1)|((insn>>21)&1);                      rm=(insn>>16)&31; }
        unsigned __int128 a=get_v128(rn), b=get_v128(rm), old=get_v128(rd), r=old;
        uint64_t s=get_elem(b,idx,esz);
        if(U==1&&(opc==0||opc==4)){         /* MLA / MLS */
            int n=(Q?16:8)/esz; r=0;
            for(int i=0;i<n;i++){
                uint64_t prod=get_elem(a,i,esz)*s;   /* low bits: signedness-free */
                uint64_t ov=get_elem(old,i,esz);
                r=set_elem(r,i,esz, opc==0? ov+prod : ov-prod);
            }
            set_v128(rd,r); cpu.pc=next; continue;   /* Q=0: upper 64 zeroed via r=0 */
        }
        if(opc==2||opc==6){                 /* SMLAL/UMLAL / SMLSL/UMLSL */
            int desz=esz*2, dn=16/desz, off=Q?dn:0;
            __int128 ss = U? (__int128)s : (__int128)sext(s,esz*8);
            for(int i=0;i<dn;i++){
                uint64_t av=get_elem(a,off+i,esz);
                __int128 sa = U? (__int128)av : (__int128)sext(av,esz*8);
                __int128 rr = (__int128)get_elem(old,i,desz) + (opc==2? sa*ss : -(sa*ss));
                r=set_elem(r,i,desz,(uint64_t)rr);
            }
            set_v128(rd,r); cpu.pc=next; continue;
        }
    }
    /* not ours: fall through */
}
```

Deadlock-avoidance notes for the implementer:

- Do **not** put `goto undef` on the fall-through path: the
  `0x0F`/bit10=0 space is shared with every sibling by-element spec.
- Snapshot `a`/`b`/`old` before the loop (Rd aliasing Rn/Rm) — done
  above; do not re-read `get_v128(rd)` inside the loop.
- `r=old` initialisation in the long path is harmless (all dest
  lanes rewritten) and mirrors the adjacent long block.

## 7. Test vectors

Set lanes as shown (signed decimal unless noted), run the §3
instruction, expect lanes as shown. Hand-computed; lane0 first.

| # | Instruction | old Vd | Vn | Vm[idx] | Expected Vd |
|---|---|---|---|---|---|
| 1 | `mla v0.4s, v1.4s, v2.s[2]` | `[10,-20,30,-40]` | `[3,-4,5,6]` | `s[2]=7` | `[31,-48,65,2]` |
| 2 | `mls v0.8h, v1.8h, v2.h[7]` | `[100,200,300,400,500,600,700,800]` | `[1,2,3,4,5,6,7,8]` | `h[7]=-3` | `[103,206,309,412,515,618,721,824]` |
| 3 | `mla v0.8h, …` wrap | `[32767,0,…]` | `[2,0,…]` | `h[k]=2` | lane0 `=-32765` (32771 mod 2¹⁶) |
| 4 | `mla v0.2s, v1.2s, v2.s[0]` (Q0) | `[5,5,garbage…]` | `[-1,2]` | `s[0]=10` | `[−5,25]`, bits[127:64]=0 |
| 5 | `smlal v0.4s, v1.4h, v2.h[1]` | `[1000,-1000,2000,-2000]` | `[-100,200,-300,400]` | `h[1]=-5` | `[1500,-2000,3500,-4000]` |
| 6 | `umlsl2 v0.4s, v1.8h, v2.h[6]` upper | `[0,0,0,0]` | low `[…]`, upper `[10,-20,30,-40]` | `h[6]=3` | `[-30,60,-90,120]` |
| 7 | `umlal2 v0.2d, v1.4s, v2.s[3]` | `[2^62,-5]` | upper `[70000,80000]` | `s[3]=90000` | `[4611686024727387904, 7199999995]` |
| 8 | `smlal v0.2d, v1.2s, v2.s[0]` | `[0,0]` | `[-2^31,7]` | `s[0]=-1` | `[2147483648,-7]` |

Also test aliasing: `mla v1.4s, v1.4s, v1.s[1]` must use pre-instruction
`old==Vn` lanes (snapshot), and odd H indices (`…v15.h[7]`, §3) to
catch the §2.2 bit20 bug. Vectors 5–8 double as signedness checks
(negative×negative in 5 and 8; unsigned-large in 7).

Suggested harness: extend `tests-src/neon_test.c` with
`vmlaq_lane_*`/`vmlslq_lane_*` intrinsics (compiler emits exactly
these encodings) plus one hand-written `.s` case per §3 row driven
through `tl` directly. Re-run the §1 corpus decode as a unit test
over the §3 words.

## 8. Open questions

1. FP by-element (`FMLA/FMLS/FMLAL/FMLSL`, §5 anchors) — sibling spec
   owns semantics (fused vs unfused rounding for `FMLA` must be
   pinned there, not assumed from three-same FP code).
2. `MUL`/`SQDMULH`/dot by-element siblings share this block's guard;
   whoever lands second must merge into the §6 if-chain rather than
   adding a second `0x0F` block.
3. Scalar by-element FP (`bit28=1`) is untouched here; confirm the
   scalar-FP spec claims `11111`+bit10=0 before any scalar block is
   added adjacent to this one.
