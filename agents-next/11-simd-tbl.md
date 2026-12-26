# 11 (agents-next) — ASIMD TBL/TBX: implementation spec (1–4 register forms)

Agent 11/50 (agents-next series). Implements the P0 item from
`agents-node/16-simd-cpu-detect.md` §5/§6 (`TBL`/`TBX`, `vqtbl1q_u8` /
`vqtbx1q_u8` / `vqtbl2q_u8`): the first missing family on the hot path of
simdjson stage-1 classify + `lookup_16`/`compress`, simdutf UTF pack/shuffle
LUTs, and ada-url nibble/host-delimiter scans. Scope is exactly the vector
`TBL`/`TBX` encodings below (one instruction, `len`/`op`/`Q` fields) in
`src/tl.c`'s interpreter — no SVE `TBL` (different encoding class, traps by
design per agents-node/16 §5-P2), no scalar form (none exists).

## 0. Decision in one paragraph

Add one decoder block guarded by the exact mask
`(insn & 0xBFE08C00) == 0x0E000000`, placed in the ASIMD permute group
between the `EXT` block (`src/tl.c:1710`) and the `ZIP/UZP/TRN` block
(`src/tl.c:1719`): snapshot the 1–4 table registers (`Rn`…`Rn+len`, modulo
32), the index register `Rm`, and (for `TBX`) the old destination into local
byte buffers **before** writing `Rd`, then for each output byte pick
`table[idx]` when `idx < 16*(len+1)`, else `0x00` for `TBL` / the old `Rd`
byte for `TBX`. The table length is `16*(len+1)` bytes from the *full*
128-bit table registers regardless of `Q` (ARM pseudocode — §2, this is the
one place a naive implementation goes wrong for `.8B` multi-table forms).
No flags are affected. Everything is verified by assembling samples (§1.1)
and by the vectors in §5.

## 1. Encoding

One encoding, parameterised by `Q` (bit 30), `len` (bits 14–13) and `op`
(bit 12; `0`=TBL, `1`=TBX). 16 combinations = {1,2,3,4 tables} × {.8B, .16B}
× {TBL, TBX}.

```
31    30 29      24 23  21 20     16 15 14  13 12 11  10 9      5 4      0
 0 |  Q | 001110 | 000 |  Rm     | 0 |  len  | op | 00 |  Rn   |  Rd   |
```

| Field | Bits | Meaning |
|---|---|---|
| `0` | 31 | fixed |
| `Q` | 30 | dest/index arrangement: 0 → `.8B` (8 output bytes), 1 → `.16B` (16) |
| `001110` | 29–24 | fixed (ASIMD permute class; bits 28–24 = `01110`) |
| `op2=000` | 23–21 | fixed — must be checked (§3) |
| `Rm` | 20–16 | index register (bytes are unsigned indices 0–255) |
| `0` | 15 | fixed |
| `len` | 14–13 | table register count − 1: `regs = len+1` (1–4) |
| `op` | 12 | 0 = `TBL`, 1 = `TBX` |
| `00` | 11–10 | fixed opcode — must be checked (§3) |
| `Rn` | 9–5 | first table register; tables are `Rn, Rn+1, …` **modulo 32** |
| `Rd` | 4–0 | destination (also the merge source for `TBX`) |

Match mask: fixed bits are 31, 29–24, 23–21, 15, 11–10 →
`(insn & 0xBFE08C00) == 0x0E000000`. Encoder used for verification:
`0x0E000000 | Q<<30 | Rm<<16 | len<<13 | op<<12 | Rn<<5 | Rd`.

Assembler syntax quirk (both LLVM and armasm, verified in §1.1): table
registers are always written `.16B`, whatever `Q` is —
`tbl v0.8b, {v1.16b, v2.16b}, v3.8b` assembles; `{v1.8b, …}` is rejected.
Destination and index register carry the `Q` arrangement (`.8B`/`.16B`).

### 1.1 Encodings verified by assembling samples

Method (host is x86_64, so no native execution): Apple clang 17
(`clang-1700.0.13.5`, integrated AArch64 assembler)
`clang -target arm64-apple-macosx13.0 -c` + `xcrun llvm-objdump -d`,
cross-checked three ways — (a) hand-written asm → words, (b) hand-crafted
words (`.byte`) → disassembly round-trip, (c) ACLE intrinsics compiled with
`vqtbl1q_u8`/`vqtbx1q_u8`/`vqtbl2q_u8`/`vqtbx2q_u8`/`vqtbl4q_u8`/`vtbl1_u8`/
`vtbx1_u8` → emitted words match the encoder above. Semantics are the ARM
A-profile pseudocode quoted in §2.

Same registers (`Rd=v0, Rn=v1, Rm=v2`) varying one field at a time:

| Asm | Word | Diff vs len-0 TBL |
|---|---|---|
| `tbl v0.16b, {v1.16b}, v2.16b` | `4e020020` | — |
| `tbl v0.16b, {v1.16b, v2.16b}, v2.16b` | `4e022020` | bit13 (len bit0) |
| `tbl v0.16b, {v1.16b, v2.16b, v3.16b}, v2.16b` | `4e024020` | bit14 (len bit1) |
| `tbl v0.16b, {v1.16b, v2.16b, v3.16b, v4.16b}, v2.16b` | `4e026020` | bits14–13 |
| `tbx v0.16b, {v1.16b}, v2.16b` | `4e021020` | bit12 (op) |
| `tbx v0.16b, {v1.16b, v2.16b}, v2.16b` / len2 / len3 | `4e023020` / `4e025020` / `4e027020` | bits14–12 = {len,op} |
| `tbl v0.8b, {v1.16b}, v2.8b` | `0e020020` | bit30 (Q) |
| `tbx v0.8b, {v1.16b}, v2.8b` | `0e021020` | — |
| `tbl v0.8b, {v1.16b, v2.16b}, v2.8b` | `0e022020` | Q=0 with len>0 is **defined** (§2) |
| `tbx v0.8b, {v1.16b, v2.16b, v3.16b, v4.16b}, v2.8b` | `0e027020` | |

Register-field and alias samples (same encoder reproduces every word):

| Asm | Word |
|---|---|
| `tbl v30.16b, {v31.16b}, v0.16b` | `4e0003fe` |
| `tbl v0.16b, {v29.16b, v30.16b, v31.16b, v0.16b}, v1.16b` (wrap + Rd = last table) | `4e0163a0` |
| `tbx v31.16b, {v28.16b, v29.16b, v30.16b, v31.16b}, v2.16b` | `4e02739f` |
| `tbl v3.16b, {v3.16b}, v3.16b` (Rd = Rn = Rm) | `4e030063` |
| `tbx v3.16b, {v3.16b, v4.16b}, v4.16b` (Rd = Rn, Rm = Rn+1) | `4e043063` |

Fixed-bit probes (hand words → `llvm-objdump`): bit11 set (`4e020820`) and
bit15 set (`4e028020`) disassemble as `<unknown>` — the mask must reject
them. Bit21 set (`4e220020`) disassembles as `saddl2.8h` (three-different)
and bit29 set (`6e020020`) as `ext.16b` — see §3 for why the loose guard is
a bug.

Intrinsic mapping (verified by compilation): `vqtbl{1,2,3,4}q_u8` /
`vqtbx{1,2,3,4}q_u8` (Q=1), `vtbl1_u8` / `vtbx1_u8` (Q=0, len=0). The
64-bit multi-table intrinsics (`vtbl2_u8`, …) take `uint8x8xN_t` table
structs carried in the low halves of the same registers — same encoding,
same pseudocode; only the assembler's register placement differs.

## 2. Semantics

ARM A-profile pseudocode (paraphrased only in formatting):

```
datasize = 64 << Q;  elements = datasize/8;  regs = len+1
table[128*regs] = concat over i<regs of V128((Rn+i) mod 32)
result = is_tbl ? Zeros(datasize) : V{datasize}(Rd)
for i in 0..<elements:
    idx = byte i of Vm
    if idx < 16*regs: result.byte[i] = table.byte[idx]
V{datasize}(Rd) = result
```

Consequences the implementor must not "simplify":

1. **Table length is `16*regs` bytes, independent of `Q`.** Each table
   register contributes all 128 bits, even for `.8B` forms. So
   `tbl v0.8b, {v1.16b, v2.16b}, v3.8b` with index 20 reads byte 4 of the
   *second* table register (limit 32, not 16). Limiting by
   `8*regs` when Q=0 is wrong (test V5, §5).
2. **Out of range:** `idx >= 16*regs` (including `idx==16*regs` exactly)
   → `0x00` for TBL, old `Rd` byte for TBX. In-range indices are taken
   modulo nothing — second/third/fourth tables are simply concatenated,
   first table = lowest bytes.
3. **Aliasing is architectural.** `Rd` may equal `Rn`…`Rn+len` and/or
   `Rm` (samples in §1.1). All sources — tables, index, old `Rd` — are
   the values at instruction start. Snapshot before any write (§4);
   an in-place lane loop reading live registers corrupts later lanes
   (test A1/A2, §5).
4. **Register wrap:** table registers are `(Rn+i) & 31`; `Rn=30, len=3`
   reads v30, v31, v0, v1.
5. **`.8B` upper half:** only the low 64 bits are written by the
   operation. Follow tl's existing ASIMD convention (`EXT`/`ZIP`/three-same
   all zero the high half for Q=0 — result buffer starts zeroed): high 64
   bits of `Rd` become 0 for both TBL and TBX. "Unchanged" for TBX applies
   within the low `datasize` bytes only.
6. No NZCV effect; no memory access; no alignment/fault cases.

## 3. Why it traps today, and the guard trap

Today every word in §1 falls through to `undef:` (`src/tl.c:2283`, exit
126): three-same requires bit21=1 ∧ bit10=1 (`:1512`), three-different
bit21=1 ∧ bits11–10=`00` (`:1600`), two-reg-misc bits11–10=`10` (`:1623`),
`EXT` requires bit29=1 (`:1710`), permute `ZIP/UZP/TRN` requires
bits11–10=`10` (`:1719`). TBL/TBX has bit21=0 and bits11–10=`00`, so no
handler claims it (agents-node/16 §5: "encoding class bits11-10=00 falls
through every ASIMD handler").

The trap for the implementor: a loose guard like
`((insn>>24)&0x1F)==0x0E && ((insn>>10)&3)==0` also matches

- **three-different** ops (bit21=1, bits11–10=`00`, e.g. `SADDL`/`UADDL2`
  word `4e220020`), and
- **`EXT`** (bit29=1, bits28–24=`01110`, e.g. `6e020020`),

silently breaking both. The exact mask `0xBFE08C00`/`0x0E000000` (§1)
excludes bit21, bit29, bit15 and bits11–10 mismatches by construction;
words failing it must continue to fall through to their existing handlers
or to `undef:`, never into this block. With the exact mask, block order
inside the ASIMD group does not matter — place it with its permute-class
relatives (§4) for readability.

## 4. Decoder integration (`src/tl.c`)

Insert one block after the `EXT` block (ends `:1718`) and before the
`ZIP/UZP/TRN` permute block (`:1719`), using the existing helpers
(`get_v128`/`set_v128`, `:290`, lane 0 = low bits; `cpu.v[r]` is 16 bytes,
little-endian byte 0 = lowest address = lane 0). Snapshot-first, mirroring
`EXT`'s pre-read into `buf[32]`:

```c
if((insn & 0xBFE08C00)==0x0E000000){
    /* ASIMD TBL/TBX: table lookup, 1-4 registers */
    int Q=(insn>>30)&1, op=(insn>>12)&1, len=(insn>>13)&3;
    int rm=(insn>>16)&31, rn=(insn>>5)&31, rd=insn&31;
    int regs=len+1, lim=16*regs, total=Q?16:8;
    unsigned char tab[64], ibuf[16], out[16]={0};
    for(int t=0;t<regs;t++){ unsigned __int128 v=get_v128((rn+t)&31); memcpy(tab+16*t,&v,16); }
    { unsigned __int128 v=get_v128(rm); memcpy(ibuf,&v,16); }
    if(op){ unsigned __int128 v=get_v128(rd); memcpy(out,&v,total); } /* TBX: merge base */
    for(int i=0;i<total;i++) if(ibuf[i]<lim) out[i]=tab[ibuf[i]];
    unsigned __int128 r=0; memcpy(&r,out,16); set_v128(rd,r); cpu.pc=next; continue;
}
```

Notes: `out` zero-initialisation gives TBL's zero-fill and the Q=0
upper-half clear (§2.5) for free; TBX copies only the low `total` old
bytes. No `goto undef` is reachable inside the block — the mask is exact,
and Q=0 with len>0 is defined (§2.1), so no special-casing.

## 5. Test vectors

Byte/i notation: registers listed byte0…byte15 (low→high). Expected `Rd`
bytes likewise; for `.8B` rows the high 8 bytes are `00` per §2.5. All
vectors computed from the §2 pseudocode; encodings from §1.1.

| # | Insn | Inputs → expected |
|---|---|---|
| V1 | `tbl v0.16b,{v1.16b},v2.16b` (`4e020020`) TBL len0 | v1=`00 01 … 0f`; idx v2=`00 0f 10 ff 01 05 09 0e 0d 02 08 03 07 04 06 0b` → `00 0f 00 00 01 05 09 0e 0d 02 08 03 07 04 06 0b` (idx 16, 255 → 00) |
| V2 | `tbl v0.16b,{v1.16b,v2.16b,v3.16b,v4.16b},v2.16b` len3 | tables `10..1f`,`20..2f`,`30..3f`,`40..4f`; idx=`00 0f 10 1f 20 2f 30 3f 40 ff 11 21 3e 01 10 3f` → `10 1f 20 2f 30 3f 40 4f 00 00 21 31 4e 11 20 4f` (idx 47→3f, 48→40, 63→4f hit; 64→00 is the boundary) |
| V3 | `tbx v0.16b,{v1.16b,v2.16b},v2.16b` len1 (`4e023020`) | tables `10..1f`,`20..2f`; old Rd=`a0..af`; idx=`00 10 1f 20 ff 11 21 05 3f 40 02 30 0f 1e 01 03` → `10 20 2f a3 a4 21 a6 15 a8 a9 12 ab 1f 2e 11 13` (idx≥32 keep old byte) |
| V4 | `tbl v0.8b,{v1.16b},v2.8b` (`0e020020`) | v1=`00..0f`; idx8=`00 0f 10 ff 01 05 09 0e` → low `00 0f 00 00 01 05 09 0e`, high 00 |
| V5 | `tbl v0.8b,{v1.16b,v2.16b},v2.8b` (`0e022020`) — the §2.1 case | tables `10..1f`,`20..2f`; idx8=`14 10 1f 20 00 11 ff 05` → `24 20 2f 00 10 21 00 15` (idx 0x14=20 → 2nd table byte 4 = `24`; an 8·regs-limit implementation wrongly yields 00) |
| V6 | `tbx v0.8b,{v1.16b,v2.16b,v3.16b,v4.16b},v2.8b` (`0e027020`) | tables as V2; old low=v0=`50..57`; idx8=`3f 40 30 00 ff 10 20 2f` → `4f 51 40 10 54 20 30 3f`, high 00 |
| A1 | `tbl v3.16b,{v3.16b},v3.16b` (`4e030063`) aliasing | v3=`0f 0e 0d 0c 0b 0a 09 08 07 06 05 04 03 02 01 00` (table=index=Rd) → `00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f` (in-place lane loop corrupts this) |
| A2 | `tbl v0.16b,{v29.16b,v30.16b,v31.16b,v0.16b},v1.16b` (`4e0163a0`) wrap+alias | v29=`10..1f`, v30=`20..2f`, v31=`30..3f`, v0=`40..4f` (Rd = last table reg); idx v1 first bytes `30 3f 40 00 …` → Rd[0..3]=`40 4f 00 10` (48→v0[0], 63→v0[15], 64→00 boundary, 0→v29[0]) |
| N1 | word `4e020820` (bit11=1) | must stay `undef:` → exit 126 |
| N2 | word `4e028020` (bit15=1) | must stay `undef:` → exit 126 |
| N3 | word `4e220020` (bit21=1) | must still decode as `saddl2.8h v0,v1,v2` (three-different), not TBL |
| N4 | word `6e020020` (bit29=1) | must still decode as `ext.16b v0,v1,v2,#0`, not TBL |

Fixture placement: extend `tests-src/neon_test.c` (style: hard-coded
expected lanes, `chk_i`/`FAIL` counters, built by the `Makefile` loop over
`tests-src/*.c` and run as `testdata/neon_test.arm64`) with intrinsic cases
for V1–V4/V6 (`vqtbl1q_u8`, `vqtbl4q_u8`, `vqtbx2q_u8`, `vtbl1_u8`,
`vtbx4q_u8`) and inline-asm (`.inst` words from §1.1) for V5/A1/A2/N1–N4,
since a compiler will not spontaneously emit overlapping-register or
`.8B`-multi-table forms. N3/N4 double as regressions for the existing
three-different and `EXT` handlers. Also rerun the agents-node/16 §7
disassembly audit (`llvm-objdump -d … | grep -E 'tbl|tbx'`) on a simdjson/
simdutf/ada guest slice to confirm the emitted forms are exactly the
`vqtbl1q_u8` (len0) / `vqtbl2q_u8` (len1) Q=1 words handled here.

## 6. Out of scope

- SVE/SVE2 `TBL`/`TBX` (scalable-vector encoding class) — remains a trap;
  never advertise SVE (agents-node/16 §4/§5-P2).
- `PMULL`, `SDOT`, by-element and multi-structure ld/st families
  (agents-node/16 §5-P1/P2) — separate agents-next specs.
- Any change to `EXT`, `ZIP/UZP/TRN`, or the three-same/three-different
  guards — §3 regression words N3/N4 exist to prove they are untouched.
