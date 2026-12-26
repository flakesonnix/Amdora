# Agent 02 — ARM64 Decoder: MVP Interpreter Subset

Scope: bit-exact encodings + operand extraction for the MVP interpreter.
All instructions are 32-bit, fetched little-endian: `word = load32le(PC)`.

Conventions used below:

- Bit ranges are `31:0`, MSB first as in the ARM manuals. `[a:b]` = inclusive bit field.
- `sf` = operand size: `1` → 64-bit (X), `0` → 32-bit (W). W operations run
  modulo 2^32 and **zero-extend** the result into the 64-bit register file
  (recommended interpreter representation: X0–X30 stored as u64, always normalised).
- `sext(v,n)` = sign-extend an `n`-bit value to 64 bits. Branch/PC offsets are
  relative to the address **of the branch instruction itself**, scaled left by 2.
- Register field `31` is context-dependent (the #1 source of decoder bugs):
  - **ZR** (reads 0, writes discarded) in: shifted-register ALU, logical
    imm/reg, MOV-wide, loads/stores (`Rt`), ADR/ADRP, branches, MADD/DP2,
    CBZ/TBZ — and in ADD/SUB-immediate when `S=1` (CMP/CMN form).
  - **SP** (real stack pointer) in: ADD/SUB-immediate with `S=0` (both `Rn`
    and `Rd`), and load/store base `Rn` (including writeback).
  - Everywhere else `31` is NOT SP. E.g. `LDR X31, [X1]` discards; `ADD X0, X31, X2`
    (shifted) reads 0, not SP.
- An encoding matching a group's fixed bits but with a reserved field value
  must be **rejected as unsupported**, never silently decoded (see per-group
  "Reject" notes and §15).

## 1. Dispatch masks (check in any order — mutually exclusive for this subset)

Match `(word & mask) == value`:

| Group | Fixed bits | value | mask |
|---|---|---|---|
| ADD/SUB imm | `[28:23]=100010` | `0x11000000` | `0x1F800000` |
| Logical imm | `[28:23]=100100` | `0x12000000` | `0x1F800000` |
| MOV wide | `[28:23]=100101` | `0x12800000` | `0x1F800000` |
| ADR/ADRP | `[28:24]=10000` | `0x10000000` | `0x1F000000` |
| ADD/SUB shifted reg | `[28:24]=01011, [21]=0` | `0x0B000000` | `0x1F200000` |
| Logical shifted reg | `[28:24]=01010` | `0x0A000000` | `0x1F000000` |
| LDR/STR unsigned imm | `[29:24]=111001` (V=0) | `0x39000000` | `0x3F000000` |
| LDR/STR imm9 pre/post/unscaled | `[29:24]=111000, [21]=0` (V=0) | `0x38000000` | `0x3F200000` |
| B/BL | `[30:26]=00101` | `0x14000000` | `0x7C000000` |
| B.cond | `[31:24]=01010100, [4]=0` | `0x54000000` | `0xFF000010` |
| BR/BLR/RET | see §10 (opc discriminates) | `0xD61F0000` base | `0xFF1FFC1F` |
| CBZ/CBNZ | `[30:25]=011010` | `0x34000000` | `0x7E000000` |
| TBZ/TBNZ | `[30:25]=011011` | `0x36000000` | `0x7E000000` |
| DP-2 source (UDIV/SDIV) | `[30:21]=0011010110` | `0x1AC00000` | `0x7FE00000` |
| MADD/MSUB (MUL/MNEG) | `[30:21]=0011011000` | `0x1B000000` | `0x7FE00000` |
| NOP | exact word | `0xD503201F` | `0xFFFFFFFF` |

## 2. ADD/SUB immediate (`CMP` / `CMN` when S=1, Rd=31)

```
31    30  29  28      23 22  21        10 9     5 4     0
sf    op  S   100010   sh  imm12        Rn       Rd
```
- Extract: `op=[30]` (0=ADD, 1=SUB), `S=[29]`, `sh=[22]`, `imm12=[21:10]`, `Rn=[9:5]`, `Rd=[4:0]`.
- Immediate (zero-extended, then scaled): `imm = imm12 << (sh ? 12 : 0)`.
- `Rn=31` → SP. `Rd=31` → SP if `S=0`, else ZR-discard (this is CMP(Rn,imm) for SUB, CMN for ADD).
- `S=1` → update NZCV from the width-`sf` operation: N=msb(result), Z=(result==0),
  C = carry-out for ADD / NOT-borrow (`a>=b` unsigned) for SUB, V = signed overflow.
- Width: sf=0 → operate on low 32 bits of Rn/WSP; SP writes zero-extend to 64 bits.

Example: `ADD X0,X1,#1` = `91000420`; `CMP X1,#1` = `F100043F` (SUBS, Rd=31).

## 3. ADD/SUB shifted register

```
31    30  29  28     24 23    22 21 20     16 15        10 9     5 4     0
sf    op  S   01011  shift       0  Rm          imm6     Rn       Rd
```
- Extract: `op=[30]`, `S=[29]`, `shift=[23:22]`, `Rm=[20:16]`, `imm6=[15:10]`, `Rn=[9:5]`, `Rd=[4:0]`.
- `shift`: 00=LSL, 01=LSR, 10=ASR (**11 is reserved** — that space is extended-register, out of MVP).
- `imm6` = shift amount applied to Rm at operand width before the add/sub.
  Reject if `sf=0 && imm6 >= 32`. `[21]=1` = extended-register form → reject in MVP.
- `Rn/Rm=31` → ZR; `Rd=31` → ZR-discard if `S=1` (CMP/CMN reg form), else also ZR (shifted form has no SP).
- Flags as §2 when `S=1`.

Example: `ADD X0,X1,X2,LSL #3` = `8B020C20`; `CMP X1,X2` = `EB02003F`.

## 4. Logical immediate (AND/ORR/EOR/ANDS) and CMP-via-TST

```
31    30    29  28      23 22 21        16 15        10 9     5 4     0
sf    opc[30:29] 100100  N  immr[21:16]  imms[15:10]  Rn       Rd
```
- Extract: `opc=[30:29]` (00=AND, 01=ORR, 10=EOR, 11=ANDS), `N=[22]`, `immr=[21:16]`, `imms=[15:10]`, `Rn=[9:5]`, `Rd=[4:0]`.
- `Rn=31` → ZR (reads 0; ORR with Rn=31 is the `MOV Rd,#imm` alias). `Rd=31` → discard;
  with `opc=11` (ANDS) and Rd=31 this is `TST Rn,#imm`.
- `opc=11` (ANDS) sets flags: N,Z from result, **C=0, V=0**. Other opc never touch flags.
- The immediate is a *bitmask immediate*: decode with `DecodeBitMasks(N, imms, immr, datasize)`:

```
x     = (N<<6) | (~imms & 0x3F)
len   = index of highest set bit of x        // 0..6
if len < 1: REJECT
levels = (1<<len) - 1
S = imms & levels;  R = immr & levels
esize = 1<<len
if S == levels: REJECT        // element would be all-ones (reserved)
if esize > datasize: REJECT   // datasize = sf?64:32
elem  = ROR_esize((1<<(S+1))-1, R)     // S+1 ones, rotated right within esize bits
imm   = elem replicated datasize/esize times across datasize bits
```

Examples: `ORR X0,XZR,#1` = `B24003E0` (N=1, imms=0 → len=6, esize=64, elem=1);
`EOR W0,W1,#0xFF` = `52001C20` (N=0, imms=7 → len=5, esize=32, S=7 → 8 ones).

## 5. Logical shifted register (+ `MOV`/`MVN`/`BIC`/`ORN` aliases)

```
31    30    29  28     24 23    22 21 20     16 15        10 9     5 4     0
sf    opc[30:29] 01010 shift     N  Rm          imm6     Rn       Rd
```
- Extract: `opc=[30:29]` as §4, `shift=[23:22]` (00 LSL, 01 LSR, 10 ASR; **11 reserved → reject**),
  `N=[21]` (invert Rm), `Rm=[20:16]`, `imm6=[15:10]`, `Rn=[9:5]`, `Rd=[4:0]`.
- Order matters: **shift Rm first, then invert if N=1** (`NOT` within operand width),
  then apply opc against Rn. (N=1 gives BIC/ORN/EON forms automatically.)
- `Rn/Rm=31` → ZR. Reject if `sf=0 && imm6 >= 32`.
- Flags only for `opc=11` (ANDS/TST): N,Z from result, C=V=0.

Example: `AND X0,X1,X2,LSR #1` = `8A420420`; `TST X1,X2` = `EA02003F`.

## 6. MOV wide immediate (MOVN / MOVZ / MOVK)

```
31    30    29  28      23 22    21 20              5 4     0
sf    opc[30:29] 100101  hw[22:21] imm16[20:5]       Rd
```
- Extract: `opc=[30:29]` (**01 reserved → reject**), `hw=[22:21]`, `imm16=[20:5]`, `Rd=[4:0]`.
- `shift = hw*16`. Reject if `sf=0 && hw > 1`.
- Semantics at operand width (then zero-extend if sf=0):
  - `opc=00` MOVN: `Rd = ~(imm16 << shift)`
  - `opc=10` MOVZ: `Rd = imm16 << shift` (all other bits cleared) — the common `MOV Rd,#imm16<<shift` alias
  - `opc=11` MOVK: `Rd = (old Rd & ~(0xFFFF<<shift)) | (imm16<<shift)` (other bits preserved; old Rd read as ZR if Rd=31)
- `Rd=31` → ZR-discard (MOVK then has no visible effect).

Examples: `MOVZ X0,#0x1234,LSL#16` = `D2A24680`; `MOVK X0,#0xABCD,LSL#32` = `F2D579A0`; `MOVN X0,#0x1234` = `92824680`.

## 7. Load/store — unsigned immediate (LDR/STR + byte/half/sign-extending)

```
31        30 29     27 26 25    24 23    22 21              10 9     5 4     0
size[31:30]   111    V=0 01     opc[23:22] imm12[21:10]      Rn       Rt
```
- Extract: `size=[31:30]`, `opc=[23:22]`, `imm12=[21:10]`, `Rn=[9:5]`, `Rt=[4:0]`.
- Scaled offset: `EA = Rn_val + (imm12 << size)` — i.e. shift 0/1/2/3 for B/H/W/X. (Note bit 21 is part of imm12 here; don't use it as a discriminator.)
- `Rn=31` → SP. `Rt=31` → ZR (loads discard, stores store 0).
- Size/opc table (MVP-supported; anything else → reject):

| size | transfer | opc=00 STR | opc=01 LDR | opc=10 | opc=11 |
|---|---|---|---|---|---|
| 00 (1B) | byte | STRB | LDRB | LDRSB → X | LDRSB → W |
| 01 (2B) | half | STRH | LDRH | LDRSH → X | LDRSH → W |
| 10 (4B) | word | STR (W) | LDR (W) | LDRSW → X | reserved |
| 11 (8B) | double | STR (X) | LDR (X) | PRFM → reject | reserved |

- Sign-extending loads: sign-extend from transfer size to the target width
  (opc=11 targets W: sign-extend to 32 bits, then zero-extend into X register).
- Stores write the low `1<<size` bytes of Rt. Loads zero-extend if unsigned.
- `V=1` (bit 26) = SIMD/FP variant → reject in MVP.

Examples: `LDR X0,[X1,#8]` = `F9400420` (imm12=1); `STRB W0,[X1,#3]` = `39000C20`; `LDRH W0,[X1,#2]` = `79400420`; `LDRSB X0,[X1,#1]` = `39800420`.

## 8. Load/store — unscaled / pre-index / post-index (imm9)

```
31        30 29     27 26 25    24 23    22 21 20              12 11    10 9     5 4     0
size        111    V=0 00   opc[23:22] 0  imm9[20:12]           op2[11:10] Rn       Rt
```
- Same `size`, `opc`, `Rn=[9:5]`, `Rt=[4:0]` extraction and same size/opc table as §7
  (mnemonics LDUR/STUR when unscaled, e.g. `LDUR X0,[X1,#-8]`).
- `imm9 = sext([20:12], 9)` — a **signed byte offset, not scaled**.
- `op2=[11:10]`: `00` unscaled (no writeback), `01` post-index, `11` pre-index, `10` unprivileged (LDTR/STTR → reject in MVP).
- Address/writeback semantics (base `Rn=31` is SP, including the writeback):
  - pre-index: `EA = Rn + imm9`; transfer; then `Rn = EA`
  - post-index: `EA = Rn`; transfer; then `Rn = Rn + imm9`
  - If `Rt == Rn` on a load with writeback the result is constrained-unpredictable
    in the ARM ARM — MVP may reject it; do not rely on it.
- `[21]=1` here is the register-offset form → out of MVP, reject. `V=1` → reject.

Examples: `LDR X0,[X1,#8]!` = `F8408C20`; `LDR X0,[X1],#8` = `F8408420`; `STR X0,[X1,#-8]!` = `F81F8C20`.

Note: LDR-literal, load/store pair, register-offset, exclusive/atomic and SIMD
forms all share the `111` ld/st class but are **not** in MVP — reject, don't misdecode.

## 9. ADR / ADRP

```
31    30    29  28     24 23                 5 4     0
op    immlo[30:29] 10000   immhi[23:5]         Rd
```
- Extract: `op=[31]` (0=ADR, 1=ADRP), `imm = sext( (immhi<<2) | immlo , 21 )` where `immhi=[23:5]`, `immlo=[30:29]`.
- ADR:  `Rd = PC + imm`                     (range ±1 MiB, byte granular)
- ADRP: `Rd = (PC & ~0xFFF) + (imm << 12)`  (4 KiB-page granular, ±4 GiB)
- PC is the address of *this* instruction. `Rd=31` → ZR-discard.

Examples: `ADR X0,.` = `10000000`; `ADRP X0,0` = `90000000`.

## 10. Branches

### B / BL
```
31    30        26 25                       0
op    00101           imm26[25:0]
```
- `op=[31]` (0=B, 1=BL), `target = PC + (sext(imm26,26) << 2)` (±128 MiB).
- BL additionally: `X30 = PC + 4` before jumping.

### B.cond
```
31              24 23                 5 4  3        0
01010100              imm19[23:5]     0  cond[3:0]
```
- `target = PC + (sext(imm19,19) << 2)` (±1 MiB), taken only if `cond` holds (§11).
- `[4]` must be 0 (it's part of the encoding, not a field to extract).

### BR / BLR / RET (register)
```
31         25 24 23       21 20     16 15        10 9     5 4     0
1101011 0     opc[23:21]    11111     000000     Rn        00000
```
- `opc=[23:21]`: `000`=BR, `001`=BLR, `010`=RET. **Other opc values (ERET, DRPS,
  authenticated branches) → reject.** Fixed fields `[20:16]=11111`, `[15:10]=0`, `[4:0]=0` must match (see mask).
- BR: `PC = Rn_val`. BLR: `X30 = PC+4; PC = Rn_val`. RET: `PC = Rn_val` (no link write).
  Bare `RET` is encoded with `Rn=30`, so no special-casing needed.
- `Rn=31` reads ZR (=0) here — SP is not available in this encoding.

Examples: `B .` = `14000000`, `BL .` = `94000000`, `B.EQ .` = `54000000`,
`BR X2` = `D61F0040`, `BLR X2` = `D63F0040`, `RET X2` = `D65F0040`, `RET` = `D65F03C0`.

## 11. Condition codes (B.cond `cond=[3:0]`)

Test against NZCV. `cond<14`: compute the base condition, invert if `cond[0]=1`.

| cond | mnem | true iff | cond | mnem | true iff |
|---|---|---|---|---|---|
| 0000 | EQ | Z=1 | 1000 | HI | C=1 and Z=0 |
| 0001 | NE | Z=0 | 1001 | LS | C=0 or Z=1 |
| 0010 | CS/HS | C=1 | 1010 | GE | N==V |
| 0011 | CC/LO | C=0 | 1011 | LT | N!=V |
| 0100 | MI | N=1 | 1100 | GT | Z=0 and N==V |
| 0101 | PL | N=0 | 1101 | LE | Z=1 or N!=V |
| 0110 | VS | V=1 | 1110 | AL | always |
| 0111 | VC | V=0 | 1111 | NV | never |

## 12. CBZ / CBNZ and TBZ / TBNZ

```
CBZ/CBNZ:  31  30        25 24 23                 5 4     0
           sf  011010     op  imm19[23:5]           Rt
TBZ/TBNZ:  31   30       25 24 23      19 18              5 4     0
           b5  011011     op  b40[23:19] imm14[18:5]      Rt
```
- CBZ/CBNZ: `op=[24]` (0=CBZ, 1=CBNZ), `target = PC + (sext(imm19,19)<<2)` (±1 MiB).
  Taken iff `(read(Rt) width-masked to sf) == 0` (CBZ) / `!= 0` (CBNZ). `Rt=31` reads ZR.
- TBZ/TBNZ: `b5=[31]`, `op=[24]` (0=TBZ, 1=TBNZ), `bitpos = (b5<<5) | [23:19]`, `target = PC + (sext(imm14,14)<<2)` (±32 KiB).
  Taken iff bit `bitpos` of the full 64-bit Rt is set (TBZ) / clear (TBNZ). There is no sf:
  bitpos ≥ 32 always refers to the X register. `Rt=31` reads 0.

Examples: `CBZ X0,.` = `B4000000`, `CBNZ W0,.` = `35000000`,
`TBZ X0,#63,.` = `B6F80000`, `TBNZ W0,#0,.` = `37000000`.

## 13. DP-2 source: UDIV / SDIV; DP-3 source: MADD / MSUB (MUL / MNEG)

```
UDIV/SDIV: 31    30 29 28                21 20     16 15        10 9     5 4     0
           sf    0011010110               Rm        opcode[15:10] Rn       Rd
MADD/MSUB: 31    30 29 28                21 20     16 15 14        10 9     5 4     0
           sf    0011011000               Rm        o0  Ra[14:10]  Rn       Rd
```
- UDIV/SDIV: `opcode=[15:10]` — `000010`=UDIV, `000011`=SDIV.
  **All other DP-2 opcodes (LSLV/LSRV/ASRV/RORV, CRC, …) → reject in MVP.**
  Semantics (width = sf): unsigned divide / signed divide truncating toward zero.
  **Division by zero returns 0** (no fault — special-case before any host division,
  since x86 `idiv` traps). Signed overflow `INT_MIN / -1` returns `INT_MIN`.
  Operands truncated to width; result zero-extended to X if sf=0. `Rn/Rm=31` → ZR, `Rd=31` → discard.
- MADD/MSUB: `o0=[15]` (0=MADD, 1=MSUB), `Ra=[14:10]`, `Rm=[20:16]`, `Rn=[9:5]`, `Rd=[4:0]`.
  `Rd = Rn + Rm*Ra` (MADD) or `Rd = Rn - Rm*Ra` (MSUB), modulo 2^width, zero-extended if sf=0.
  Aliases: `MUL Rd,Rn,Rm` ⇔ MADD with `Ra=31`; `MNEG Rd,Rn,Rm` ⇔ MSUB Rd,XZR,Rm,Rn.
  **Long/multiply-high forms (SMADDL/UMADDL/SMULH/UMULH — different `[30:29]`/`[23:21]`) → reject in MVP.**
  `Ra=31` reads ZR (this is what makes MUL work); all other 31s are ZR.

Examples: `UDIV X0,X1,X2` = `9AC20820`; `SDIV W0,W1,W2` = `1AC20C20`;
`MUL X0,X1,X2` = `9B027C20`; `MADD X0,X1,X2,X3` = `9B020C20`; `MSUB X0,X1,X2,X3` = `9B028C20`.

## 14. NOP

Exact word `0xD503201F` (`HINT #0`). `PC += 4`, nothing else.
Other HINT/system encodings (YIELD, WFI, barriers, …) are **not** NOP — reject in MVP.

## 15. Explicitly out of MVP — decoder must reject, not approximate

ADD/SUB extended-register; bitfield (SBFM/BFM/UBFM) and EXTR; DP-1 source
(REV/CLZ/CLS/RBIT); conditional select/compare; DP-2 opcodes other than
UDIV/SDIV; DP-3 long & multiply-high; ADC/SBC; LDR/STR pair, LDRliteral,
register-offset, exclusive/atomic, SIMD/FP (`V=1`), PRFM; authenticated
branches; SVC/exceptions/system registers (except exact NOP above);
unprivileged load/store (`op2=10`); `MOV` wide with `opc=01`.

## 16. Reference test vectors (verified against an AArch64 assembler)

| Encoding | Instruction |
|---|---|
| `91000420` | `ADD X0, X1, #1` |
| `51402020` | `SUB W0, W1, #0x8000` |
| `8B020C20` | `ADD X0, X1, X2, LSL #3` |
| `8A420420` | `AND X0, X1, X2, LSR #1` |
| `B24003E0` | `ORR X0, XZR, #1` |
| `52001C20` | `EOR W0, W1, #0xFF` |
| `EA02003F` | `TST X1, X2` |
| `EB02003F` | `CMP X1, X2` |
| `D2A24680` | `MOVZ X0, #0x1234, LSL #16` |
| `F9400420` | `LDR X0, [X1, #8]` |
| `39000C20` | `STRB W0, [X1, #3]` |
| `F8408C20` | `LDR X0, [X1, #8]!` |
| `F81F8C20` | `STR X0, [X1, #-8]!` |
| `90000000` | `ADRP X0, page(PC)` |
| `54000000` | `B.EQ .` |
| `D61F0040` | `BR X2` |
| `D63F0040` | `BLR X2` |
| `D65F03C0` | `RET` (X30) |
| `B4000000` | `CBZ X0, .` |
| `B6F80000` | `TBZ X0, #63, .` |
| `D503201F` | `NOP` |
| `9B027C20` | `MUL X0, X1, X2` |
| `9AC20820` | `UDIV X0, X1, X2` |
| `9B020C20` | `MADD X0, X1, X2, X3` |
