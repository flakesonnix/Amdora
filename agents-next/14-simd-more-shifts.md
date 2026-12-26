# 14 — Implementation spec: accumulating rounding shifts (SRSRA/URSRA), widening left shifts (SSHLL/USHLL), shift-and-insert (SLI/SRI)

| | |
|---|---|
| Agent | 14/50 — `agents-next`, remaining ASIMD shift-by-immediate gaps in `src/tl.c` |
| Scope | (1) `SRSRA`/`URSRA` — rounding right shift of `Rn` accumulated (added) into the old `Rd` lanes. (2) `SSHLL`/`USHLL` (+ `SSHLL2`/`USHLL2` upper-half forms) — sign/zero-extend each source lane to twice the width, then shift left. (3) `SLI`/`SRI` — shift `Rn` and insert the result into the old `Rd` lanes. Scalar (single-lane `D`) forms of (1) and (3) included; (2) is vector-only (verified §1.3). |
| Inputs | `agents-node/16-simd-cpu-detect.md` §5 P1 rows for `SRSRA/URSRA`, `SLI/SRI`, `SSHLL/USHLL` (lines 209–210) and §6 step 6 (line 249: “SRSRA/URSRA, SLI/SRI, SSHLL/USHLL (remaining shift-by-imm rows)”); current `src/tl.c` ASIMD shift-by-immediate handler (anchors below — line numbers drift as sibling SIMD agents land, the quoted comments do not) |
| Evidence | Every encoding below was produced by assembling samples with Apple clang 17 (`-target arm64-apple-darwin`, host is x86_64, cross-assembled) and round-tripping through `llvm-objdump -d`. Shift-range boundaries were probed by assembling min/max and min−1/max+1 forms (§1.2). Rejected scalar spellings and hand-built-word disassembly are in §1.3. No hardware run: semantics in §2–§4 are the ARM ARM pseudocode, with worked examples in the test plan (§7) so a silicon/emulator cross-check is one run away. |

**Assumption (one line):** “Scalar” means the single-lane `D` form (`srsra d1, d2, #3`); there is no `B/H/S`-scalar form of any instruction here (§1.3), and `SSHLL` has no scalar form at all, so none is specified.

**Verdict up front:**

1. **All three families are currently `undef` (exit 126) except `SLI`, which is worse:
   it is silently mis-executed as `SHL`.** The existing handler tests
   `if(opc==10){ /* SHL */` (`src/tl.c`, shift-by-immediate block) without looking
   at `U`. `SHL` is `U=0, opc=01010`; `SLI` is `U=1, opc=01010` (verified words
   §1.1). A guest `vsliq_*` (simdutf surrogate expansion, agents-node/16 §5)
   currently gets a plain left shift — wrong lanes, wrong `Rd` (old dest bits
   lost), no diagnostic. Fix = split `opc==10` on `U` (§4.2); this one-line
   gate must land even if `SLI` itself were deferred.
2. **`SRSRA`/`URSRA` (`opc=00110`, `U` = signed/unsigned) and `SSHLL`/`USHLL`
   (`opc=10100`, `U` = signed/unsigned, `Q` = lower/upper source half) fall to
   the handler’s `else goto undef`.** Fix = two new branches reusing the
   neighbouring `SRSHR` rounding code and the three-different `off=Q?dn:0`
   pattern respectively (§2.3, §3.3). `SRI` (`opc=01000`, `U` must be 1) is
   likewise `undef` today.
3. **Scalar `D` forms are unreachable today, for all shift-by-immediate ops.**
   Scalar encodings have `bits28-24 = 11111`; the handler gate requires
   `((insn>>24)&0x1F)==0x0F` (i.e. bit28 = 0), so scalar `SHL`/`SSHR`/… already
   trap, and scalar `SRSRA`/`SLI`/`SRI` would too. Including them is cheap
   (single 64-bit lane, §5) — widen the gate — but the widened gate must not
   swallow the scalar FP fused-multiply class, which shares `bits27-24=1111`
   (§5.1). Pre-existing scalar `SHL`/`SSHR`/… stay `undef` under the widened
   gate (they hit the handler’s `else goto undef`); implementing them is a
   follow-up (§8), not this spec.
4. Total delta ≈ 45 lines in one handler, lane-loop style throughout
   (`get_v128`/`get_elem`/`set_elem`/`set_v128`, `src/tl.c:290–300`),
   snapshot-before-write so `Rd==Rn` aliasing (normal compiler output for
   accumulating/insert ops) is safe, result `r` starts at 0 so `Q==0` vector
   upper halves are zeroed like the neighbouring arms.

---

## 1. Evidence: assembled samples

### 1.1 Reproduction

```sh
clang -target arm64-apple-darwin -c sample.s -o sample.o
/Library/Developer/CommandLineTools/usr/bin/llvm-objdump -d sample.o
```

```asm
.text
.globl _f
_f:
    srsra v1.8b, v2.8b, #3
    ursra v1.8b, v2.8b, #3
    srsra v1.16b, v2.16b, #7
    ursra v1.16b, v2.16b, #8
    srsra v1.4h, v2.4h, #5
    ursra v1.8h, v2.8h, #15
    srsra v1.2s, v2.2s, #10
    ursra v1.4s, v2.4s, #31
    srsra v1.2d, v2.2d, #20
    ursra v1.2d, v2.2d, #63
    sshll v1.8h, v2.8b, #3
    ushll v1.8h, v2.8b, #3
    sshll v1.4s, v2.4h, #5
    ushll v1.4s, v2.4h, #0
    sshll v1.2d, v2.2s, #10
    ushll v1.2d, v2.2s, #31
    sshll2 v1.8h, v2.16b, #3
    ushll2 v1.2d, v2.4s, #3
    sli v1.8b, v2.8b, #3
    sri v1.8b, v2.8b, #3
    sli v1.16b, v2.16b, #0
    sri v1.16b, v2.16b, #7
    sli v1.4h, v2.4h, #5
    sri v1.8h, v2.8h, #15
    sli v1.2s, v2.2s, #10
    sri v1.4s, v2.4s, #20
    sli v1.2d, v2.2d, #3
    sri v1.2d, v2.2d, #1
    shl v1.8b, v2.8b, #3        // collision witness, §1.4
    ret
```

Disassembly (`llvm-objdump -d`, encoding word first):

```
       0: 0f0d3441     	srsra.8b	v1, v2, #0x3
       4: 2f0d3441     	ursra.8b	v1, v2, #0x3
       8: 4f093441     	srsra.16b	v1, v2, #0x7
       c: 6f083441     	ursra.16b	v1, v2, #0x8
      10: 0f1b3441     	srsra.4h	v1, v2, #0x5
      14: 6f113441     	ursra.8h	v1, v2, #0xf
      18: 0f363441     	srsra.2s	v1, v2, #0xa
      1c: 6f213441     	ursra.4s	v1, v2, #0x1f
      20: 4f6c3441     	srsra.2d	v1, v2, #0x14
      24: 6f413441     	ursra.2d	v1, v2, #0x3f
      28: 0f0ba441     	sshll.8h	v1, v2, #0x3
      2c: 2f0ba441     	ushll.8h	v1, v2, #0x3
      30: 0f15a441     	sshll.4s	v1, v2, #0x5
      34: 2f10a441     	ushll.4s	v1, v2, #0x0
      38: 0f2aa441     	sshll.2d	v1, v2, #0xa
      3c: 2f3fa441     	ushll.2d	v1, v2, #0x1f
      40: 4f0ba441     	sshll2.8h	v1, v2, #0x3
      44: 6f23a441     	ushll2.2d	v1, v2, #0x3
      48: 2f0b5441     	sli.8b	v1, v2, #0x3
      4c: 2f0d4441     	sri.8b	v1, v2, #0x3
      50: 6f085441     	sli.16b	v1, v2, #0x0
      54: 6f094441     	sri.16b	v1, v2, #0x7
      58: 2f155441     	sli.4h	v1, v2, #0x5
      5c: 6f114441     	sri.8h	v1, v2, #0xf
      60: 2f2a5441     	sli.2s	v1, v2, #0xa
      64: 6f2c4441     	sri.4s	v1, v2, #0x14
      68: 6f435441     	sli.2d	v1, v2, #0x3
      6c: 6f7f4441     	sri.2d	v1, v2, #0x1
      70: 0f0b5441     	shl.8b	v1, v2, #0x3
      74: d65f03c0     	ret
```

Decoded fields (`Q=bit30, U=bit29, immh=bits22-19, immb=bits18-16,
opc=bits15-11, V=(immh<<3)|immb`; `ebits` = element size from `immh` by the
handler’s existing rule `immh&8?64 : immh&4?32 : immh&2?16 : immh&1?8`):

| Family | `opc` | `U` | `Q` meaning | Shift from `V` | Verified examples |
|---|---|---|---|---|---|
| `SRSRA` / `URSRA` | `00110` (6) | 0 / 1 | vector length (0=64-bit, 1=128-bit); scalar: fixed 1 (§5) | `s = 2*ebits − V` | `srsra.8b #3`: `V=13`, `16−13=3` ✓; `ursra.4s #31`: `V=33`, `64−33=31` ✓; `ursra.2d #63`: `V=65`, `128−65=63` ✓ |
| `SSHLL` / `USHLL` | `10100` (20) | 0 / 1 | 0 = low source half (`SSHLL`), 1 = upper half (`SSHLL2`/`USHLL2`); dest always 128-bit | `s = V − ebits` where `ebits` is the **source** element size | `sshll.8h #3`: `immh=0001` (src 8-bit), `V=11`, `11−8=3` ✓; `ushll.2d #31`: `immh=0111` (src 32-bit), `V=63`, `63−32=31` ✓; `sshll2.8h #3` = `0x4f0ba441` differs from `sshll.8h` only in `Q` ✓ |
| `SLI` | `01010` (10) | **1** | vector length | `s = V − ebits` | `sli.8b #3` = `0x2f0b5441`; `sli.16b #0`: `V=8`, `8−8=0` ✓ |
| `SRI` | `01000` (8) | **1** | vector length | `s = 2*ebits − V` | `sri.8b #3` = `0x2f0d4441`; `sri.4s #20`: `V=44`, `64−44=20` ✓ |

All words share the handler’s existing class fields: `bits31-24 = 0 Q U 0 1111`
(vector space) and `bit10 = 1`, so the new branches live inside the current
`/* ASIMD shift by immediate */` block with no new top-level decoder arm
(scalar space, §5, is the one addition).

### 1.2 Shift-range boundaries (assembler-probed)

Each pair below assembled at the stated extremes and was rejected one step
outside (31 probes, 0 mismatches):

| Family | Legal shift | Boundary witnesses |
|---|---|---|
| `SRSRA`/`URSRA`, `SRI` (right) | `1 … ebits` | `srsra.8b #1/#8` OK, `#0/#9` rejected; `ursra.2d #64` OK, `#65` rejected; `sri.2d #64` OK, `#65` rejected; `sri.8b #0` rejected |
| `SSHLL`/`USHLL`, `SLI` (left) | `0 … ebits−1` (`ebits` = source size for `SSHLL`) | `sshll.8h #0/#7` OK, `#8` rejected; `ushll.4s #15` OK, `#16` rejected; `sshll.2d #31`/`sshll2.2d #31` OK, `#32` rejected; `sli.8b #0/#7` OK, `#8` rejected; `sli.2d #63` OK, `#64` rejected |

Consequence for the decoder: compute `s` exactly as the neighbouring arms do
and `goto undef` outside the range — the assembler never emits out-of-range
forms, so this is a malformed-word guard, matching the existing `SHL`/`SSHR`
arms’ discipline.

### 1.3 Scalar forms: what exists, what does not

Scalar syntax that the assembler accepts is the register-name form
(`srsra d1, d2, #3`); every suffixed spelling (`v1.b`, `v1.d`, `v1.1d`,
`b1, b2`, `h1, h2`, `s1, s2`) is rejected for every mnemonic probed, including
the already-decoded `shl`. Accepted scalar samples (all `ebits=64`, `Q=1`,
bit28=1 — see §5.1):

```
    5f7d3441     	srsra	d1, d2, #0x3     (opc 00110, U=0, immh=1111, V=125 → s=128−125=3)
    7f7d3441     	ursra	d1, d2, #0x3     (U=1)
    5f403441     	srsra	d1, d2, #0x40    (V=64 → s=64)
    7f435441     	sli	d1, d2, #0x3       (opc 01010, U=1, immh=1000, V=67 → s=67−64=3)
    7f7d4441     	sri	d1, d2, #0x3       (opc 01000, U=1, V=125 → s=3)
    5f435441     	shl	d1, d2, #0x3       (opc 01010, U=0 — existing op, currently undef, §5)
```

Scalar ranges probed likewise: `srsra d #1/#64` OK, `#0/#65` rejected;
`sli d #63` OK, `#64` rejected; `sri d #64` OK, `#0` rejected — i.e. `ebits=64`
in the §1.2 formulas, one lane.

**`SSHLL`/`USHLL` have no scalar form.** Every spelling (`sshll d1, s2, #3`,
`sshll h1, b2, #3`, `sshll v1.d, v2.s, #3`, `sshll v1.1d, v2.2s, #3`, …) is
rejected, and hand-built scalar-space candidates (`bit30=1, bit28=1, opc=10100`
at source sizes 8/16/32, e.g. `0x5f23a441`) disassemble as `<unknown>` (or, with
`Q=0`, as scalar FP fused ops — §5.1). Spec: scalar-space `opc=10100` →
`goto undef`; do not invent a widening-scalar path.

### 1.4 The `SLI`/`SHL` collision (existing mis-decode)

```
    0f0b5441     	shl.8b	v1, v2, #0x3    (U=0, opc=01010)
    2f0b5441     	sli.8b	v1, v2, #0x3    (U=1, opc=01010)
```

Identical except `U`. The current arm is `if(opc==10){ /* SHL */` — no `U`
test — so `sli` words execute as `shl` today: `Rd` gets `Rn<<s` instead of the
insert-into-old-`Rd` result, silently. (Compare sibling agent 13’s
`CMTST`-as-`CMEQ` catch: same failure shape, same one-bit fix.) Similarly,
`opc=01000` with `U=0` is unallocated (no mnemonic assembles to it; `SRI`
requires `U=1`) — the new `SRI` arm must test `U==1` and let `U==0` fall to
`undef`.

---

## 2. SRSRA / URSRA (accumulating rounding shifts)

### 2.1 Encoding

Vector space: `opc=00110`, `U=0` → `SRSRA`, `U=1` → `URSRA`; `Q` = vector
length; `ebits` from `immh` (8/16/32/64); `s = 2*ebits − V ∈ [1, ebits]`
(§1.1–1.2). Scalar `D` space: same `opc`/`U`, `ebits=64`, `s ∈ [1,64]` (§1.3, §5).

### 2.2 Semantics (per lane, ARM ARM pseudocode)

```
shifted = RoundShiftRight(elem_n, s)     // SRSHR lane op: (elem_n + (1<<(s−1))) >> s
result  = elem_d_old + shifted            // lane-width add, wraps (no saturation)
```

- `SRSRA`: `elem_n` sign-extended to `__int128`, rounding constant added,
  arithmetic shift. `URSRA`: zero-extended, logical shift. This is exactly
  the existing `opc==0||opc==4` (`SSHR`/`SRSHR`) arm’s per-lane computation
  with `opc==4` (rounding) forced on, plus the accumulation add.
- The accumulator is the **pre-instruction** `Rd` lane. Snapshot
  `old=get_v128(rd)` alongside the existing `a=get_v128(rn)` before the loop;
  if `Rd==Rn` both snapshots see the same pre-write value, which is correct
  (the shift reads `Rn`, the add reads old `Rd` — same register, same value).
- Edge `s == ebits`: rounding term `1<<(ebits−1)`; signed `elem_n=127, s=8`
  → `(127+128)>>8 = 0`; unsigned `elem_n=255, s=8` → `(255+128)>>8 = 1`.
  Compute in `__int128` so `ebits=64, s=64` cannot overflow a 64-bit
  intermediate (`(av + 2^63) >> 64` is 0 or 1 — see the `SSHR`-arm shortcut
  warning in §2.3); `set_elem` masks the final sum to lane width (the
  accumulating add wraps, no saturation).
- `Q==0` vector: lanes `0…(64/ebits−1)` only; `r` starts at 0, so bits
  `[127:64]` of `Rd` are zeroed — same as every neighbouring arm. (Hardware
  agrees: a 64-bit-vector dest is written as a 64-bit vector.)
- Worked examples (test anchors, §7): signed 8-bit `s=3`, `elem_n=−16 (0xF0)`,
  `acc=100` → `(−16+4)>>3 = −2` → `98`. Unsigned 8-bit `s=3`, `elem_n=200`,
  `acc=10` → `(200+4)>>3 = 25` → `35`.

### 2.3 Implementation sketch (inside the existing handler, after the `SSHR` arm)

```c
} else if(opc==6){ /* SRSRA (U=0) / URSRA (U=1): rounding shift + accumulate */
    int s=2*ebits-V; if(s<1||s>ebits) goto undef;
    unsigned __int128 old=get_v128(rd);
    for(int i=0;i<n;i++){
        uint64_t av=get_elem(a,i,esz), acc=get_elem(old,i,esz), res=0;
        if(U){
            unsigned __int128 v=av; if(s>=1&&s<=64) v+=(unsigned __int128)1<<(s-1);
            res=(uint64_t)((v>>s) + (unsigned __int128)acc);
        } else {
            __int128 sv=(__int128)sext(av,ebits); if(s>=1) sv+=((__int128)1<<(s-1));
            res=(uint64_t)((sv>>s) + (__int128)sext(acc,ebits));
        }
        r=set_elem(r,i,esz,res);
    }
}
```

(`n`/`esz` from the handler head; the scalar case sets `n=1`, §5.2 — the loop
body is unchanged.) Do **not** copy the neighbouring `SSHR` arm’s
`s>=64 ? 0 : …` shortcut verbatim: at `(ebits,s)=(64,64)` unsigned rounding,
`(av + 2^63) >> 64` is 1 when `av ≥ 2^63`, not 0 — the `__int128` shift above
(`s ≤ 64` after the range check, so the shift is always defined) gets it
right. (That neighbour-arm shortcut is itself suspect at exactly that
corner; fixing it is a one-liner in the same patch, flagged here so it is a
decision, not a surprise.) Signed `sext(acc,ebits)` vs raw add: identical
bits at lane width; the `__int128` form just keeps the intermediate exact.

---

## 3. SSHLL / USHLL (widening left shifts)

### 3.1 Encoding

Vector space only: `opc=10100`, `U=0` → `SSHLL`, `U=1` → `USHLL`; `Q=0` →
low source half (mnemonic `SSHLL`), `Q=1` → upper source half
(`SSHLL2`/`USHLL2`). **`ebits` here is the source element size** (the
handler’s `immh` derivation already yields it: `immh=0001`→8, `001x`→16,
`01xx`→32). Source `ebits=64` (`immh&8`) is unallocated for this opcode
(widening from 64-bit lanes is impossible) → `goto undef`. `s = V − ebits ∈
[0, ebits−1]`. Destination is **always 128-bit**: `desz = 2*esz` bytes,
`dn = 16/desz` lanes (8×H, 4×S, or 2×D), regardless of `Q`. Scalar space
`opc=10100` → `undef` (§1.3).

### 3.2 Semantics (per destination lane `i`)

```
src_lane = elem_n[off+i, esz]             // off = Q ? dn : 0  (source-lane index)
result_i = (U ? zero_extend(src_lane) : sign_extend(src_lane)) << s   // at 2*ebits width
```

The extended value always fits the destination width exactly (e.g. signed
8-bit `−128 << 7 = −16384`, a 16-bit value), so no saturation/truncation case
exists; `set_elem` masking is belt-and-braces. `Rd`’s old value is **not**
read (pure widening write, full 128 bits) — unlike §2/§4. Worked examples:
`SSHLL.8H #7`, src lane `0x80` → `0xC000`; `USHLL.8H #3`, src `0xFF` →
`0x07F8`; `SSHLL2.4S #5` reads source lanes 4–7 (upper 64 bits), `SSHLL.4S`
lanes 0–3 — the `Q` offset is the only difference.

### 3.3 Implementation sketch

Pattern copied from the three-different-long block
(`off=Q?dn:0`, anchored `int desz=sesz*2, dn=16/desz, off=Q?dn:0;`):

```c
} else if(opc==20){ /* SSHLL (U=0) / USHLL (U=1); Q selects source half */
    if(scalar||ebits>=64) goto undef;
    int s=V-ebits; if(s<0||s>=ebits) goto undef;
    int desz=esz*2, dn=16/desz, off=Q?dn:0;
    for(int i=0;i<dn;i++){
        uint64_t sv=get_elem(a,off+i,esz);
        uint64_t res=(uint64_t)(U? (__int128)sv : ((__int128)sext(sv,ebits)<<s)) ;
        if(U) res=(uint64_t)(((unsigned __int128)sv)<<s);
        r=set_elem(r,i,desz,res);
    }
}
```

(Tidy the `U` arm into one expression at write time; `set_elem` masks to
`desz`.) `a` is the handler’s existing `get_v128(rn)` snapshot — no new
register reads. `r` starts at 0 but every destination lane (all 128 bits) is
written, so the initial value is unobservable.

---

## 4. SLI / SRI (shift-and-insert) — judged cheap, included

Both are read-modify-write of `Rd` with the same snapshot discipline as §2.
`SLI`: `opc=01010, U=1` (split from `SHL`, §4.2); `SRI`: `opc=01000, U=1`.
`SRI` with `U=0` → `undef` (§1.4).

### 4.1 Semantics (per lane, ARM ARM pseudocode)

```
SLI: result = (elem_d_old AND ((1<<s)−1))          // preserve low s bits of dest
              OR (elem_n << s)                     // truncated to ebits
     s = V − ebits ∈ [0, ebits−1]
SRI: result = (elem_d_old AND (mask << (ebits−s))) // preserve top s bits of dest
              OR (elem_n >> s)                     // logical; src is unsigned here
     s = 2*ebits − V ∈ [1, ebits]
```

(mask/full-lane = `(1<<ebits)−1`, computed in `unsigned __int128` for
`ebits=64`.) Boundary sanity: `SLI #0` → `result = elem_n` (plain per-lane
copy — the preserved field is empty); `SRI #ebits` → `result = elem_d_old`
(the shifted-in field is all zeros). These agree with the assembler ranges
(`sli.16b #0`, `sri.2d #64` both encode, §1.1–1.2).

Worked examples (test anchors — chosen so the two possible preserved-field
orientations give different answers, pinning the formula in §7):
`SLI` 8-bit `s=3`, `dest=0xA1 (10100001)`, `src=0x1F (00011111)`:
`src<<3 = 0xF8`, low-3 dest bits `001` → **`0xF9`**.
`SRI` 8-bit `s=3`, `dest=0xA1`, `src=0x1F`: `src>>3 = 0x03`, top-3 dest bits
`10100000` → **`0xA3`**.

### 4.2 The `SHL` gate fix (land with this spec regardless)

```c
if(opc==10 && !U){ /* SHL */ ...existing arm unchanged... }
...
else if(opc==10){ /* SLI */ ... }        /* U==1 here */
```

Order matters only in that the `U==0` test must be added to the existing
arm; placing the `SLI` arm anywhere after it in the `else-if` chain is fine.

### 4.3 Implementation sketch

```c
} else if(opc==10){ /* SLI: (U==1 here; U==0 took the SHL arm above) */
    int s=V-ebits; if(s<0||s>=ebits) goto undef;
    unsigned __int128 old=get_v128(rd);
    unsigned __int128 lm = ebits>=64? ~(unsigned __int128)0 : (((unsigned __int128)1<<ebits)-1);
    unsigned __int128 keep = s==0? 0 : (((unsigned __int128)1<<s)-1); /* low s bits */
    for(int i=0;i<n;i++){
        uint64_t res=(uint64_t)(((unsigned __int128)get_elem(old,i,esz) & keep)
                                | (((unsigned __int128)get_elem(a,i,esz)<<s) & lm));
        r=set_elem(r,i,esz,res);
    }
} else if(opc==8 && U){ /* SRI */
    int s=2*ebits-V; if(s<1||s>ebits) goto undef;
    unsigned __int128 old=get_v128(rd);
    unsigned __int128 lm = ebits>=64? ~(unsigned __int128)0 : (((unsigned __int128)1<<ebits)-1);
    unsigned __int128 keep = (lm << (ebits-s)) & lm; /* top s bits; s==ebits → full mask */
    for(int i=0;i<n;i++){
        uint64_t res=(uint64_t)(((unsigned __int128)get_elem(old,i,esz) & keep)
                                | ((unsigned __int128)(get_elem(a,i,esz)>>s)));
        r=set_elem(r,i,esz,res);
    }
}
```

(`SRI s==ebits`: `lm << 0 = lm` keeps the whole dest lane and `src>>ebits`
is 0 — dest unchanged, §4.1 ✓, no special case needed. `SLI s==0`: `keep=0`
and `src<<0` is a plain copy ✓.)

Scalar `D` forms: same bodies with `n=1` (§5.2) — `SLI d #0` copies the low
64-bit `Rn` lane over `Rd` (upper 64 zeroed by the `r=0` start), `SRI`/`SLI`
at `ebits=64` shifts exercise the `__int128` mask paths above.

### 4.4 Cost verdict

`SLI`/`SRI` are included: each is one mask + one shift per lane on top of the
§2 snapshot pattern, no new decoder surface beyond the `U` splits. Deferring
them would still require the `SHL`/`U` fix (§4.2), at which point `SLI`
words would correctly go `undef` instead of mis-executing — acceptable as an
interim, but there is no saving worth taking.

---

## 5. Scalar `D` space: widening the handler gate

### 5.1 Gate conditions

Vector space (existing): `bit31=0, bit28=0, bits27-24=1111`
(`((insn>>24)&0x1F)==0x0F`), `immh` bits nonzero, `bit10=1`.

Scalar space (verified words §1.3): `bit31=0, bit30=1 (Q) , bit28=1,
bits27-24=1111` — e.g. `0x5F…`/`0x7F…` top bytes. **Hazard:** scalar FP
fused multiply-add lives at top byte `0x1F…` (`00011111`: bit30=0, bit28=1,
bits27-24=1111 — hand-built `0x1f23a441` disassembles as `fnmsub`). A gate
widened to “bits27-24=1111” alone would steal those words from the FP class
the handler chain dispatches later. The distinguishing bits are `bit30`
(scalar shift ⇔ `Q=1`) and the `immh`-nonzero + `bit10=1` conditions the
handler already checks. Proposed additional entry condition, mirroring the
vector gate’s style:

```c
/* scalar (D) shift-by-immediate space alongside the vector gate:
   bit31=0, bit30(Q)=1, bit28=1, bits27-24=1111, immh nonzero, bit10=1.
   bit30=1 is what separates this space from scalar FP fused ops (0x1F..). */
int scalar = (((insn>>24)&0x1F)==0x1F) && ((insn>>30)&1) && (((insn>>19)&0x1F)!=0) && ((insn>>10)&1);
```

exactly one of vector/scalar can hold (`bit28` differs), so:

```c
if( (vector_gate_condition) || scalar_gate_condition ){ /* existing block, plus: */
    int scalar = ((insn>>28)&1);   /* 0=vector, 1=scalar D */
    ...
}
```

### 5.2 Handler-head adjustments for scalar

- `ebits` derivation unchanged (scalar words have `immh&8` set → `ebits=64`;
  if a scalar-space word arrives with `immh&8==0` its `ebits` is 8/16/32 —
  no scalar mnemonic encodes those (§1.3) → the new arms’ `scalar` checks
  below reject/guard: §2/§4 arms require `!scalar || ebits==64`, else
  `goto undef`).
- `esz`/`n`: scalar → `esz=8, n=1` (one 64-bit lane in the low bits; `r`
  starts at 0 so bits `[127:64]` of `Rd` are zeroed, matching scalar-dest
  convention). Vector `Q` bit is ignored in scalar space (always 1 in valid
  encodings; a `Q=0`+bit28=1 word never enters this handler — it is FP class).
- `SSHLL` arm: `if(scalar) goto undef;` (§3.1).
- Pre-existing scalar opcodes (`SHL` `opc10/U0`, `SSHR`…, `SCVTF`…) now
  *enter* the block and hit `else goto undef` — same exit-126 outcome as
  today, one handler deeper. No behaviour change; §8 follow-up implements
  them by adding arms, not new gates.

---

## 6. Decoder summary

| `opc` (bits15-11) | `U` | Space | Mnemonic | Change |
|---|---|---|---|---|
| 6 | 0 / 1 | vector + scalar | `SRSRA` / `URSRA` | **new arm** (§2) |
| 8 | 1 | vector + scalar | `SRI` | **new arm** (§4); `U=0` → `undef` |
| 10 | 0 | vector | `SHL` | existing arm, **add `!U` test** (§4.2) |
| 10 | 1 | vector + scalar | `SLI` | **new arm** (§4) |
| 20 | 0 / 1 | vector only | `SSHLL`/`USHLL` (`Q=0`), `SSHLL2`/`USHLL2` (`Q=1`) | **new arm** (§3); scalar/`ebits=64` → `undef` |

Everything else in the block (`opc` 0/4/12/14/28/31, and scalar-space
leftovers per §5.2) is untouched.

## 7. Verification

1. **Guest vectors** (extend `tests-src/neon_test.c` style — hard-coded
   scalar expectations, `chk_i` lane checks; intrinsics `vsraq_n_*`,
   `vshll_n_*`/`vshll2` via inline asm for the upper-half form if the
   intrinsic is unavailable in the test SDK, `vsliq_n_*`, `vsriq_n_*`):
   - `SRSRA`: signed 8-bit `s=3` (−16, acc 100 → 98) and a wrap case
     (acc near lane max); `URSRA` unsigned `s=3` (200, acc 10 → 35);
     `s=ebits` edges (§2.2); `2D` `s=64` signed (src `INT64_MIN` + rounding).
   - `SSHLL`: `0x80 <<7 = 0xC000` (H), `USHLL 0xFF<<3`; `Q=1` upper-half
     selection (distinct low/high source halves, assert high half used);
     `s=0` pure widening.
   - `SLI`/`SRI`: the §4.1 distinguishing vectors (`0xA1/0x1F/s=3` →
     `0xF9`/`0xA3`); `SLI #0` = copy; `SRI #ebits` = dest unchanged;
     `Rd==Rn` aliasing case (inline-asm guest using same register for
     `Rd`/`Rn`, as clang emits for `vsra`/`vsli` intrinsics).
   - Scalar `D` forms via inline asm (`srsra d0, d1, #64`, `sli d0, d1, #0`,
     `sri d0, d1, #64`): assert low-64 result and zeroed upper 64.
   - Expected values are computed from the §2–§4 pseudocode; **cross-check
     on Apple Silicon hardware or an emulator before merge** (host here is
     x86_64; no hardware run was possible for this spec) — the §4.1 vectors
     in particular will catch a preserved-field swap in one run.
2. **Mis-decode regression:** guest `sli` sequence whose `SHL` result differs
   from the `SLI` result (§1.4 words) — assert `SLI` semantics, proving the
   `U` split landed; plus a scalar-space `opc=10100` word (`.word 0x5f23a441`)
   asserting exit 126 with guest PC (no silent FP-class theft, §5.1).
3. **Disassembly audit:** `llvm-objdump -d` the §7.1 guest, grep
   `srsra|ursra|sshll|ushll|sli|sri` — every emitted mnemonic must be in the
   §6 table.
4. **Regression:** `make test` (existing guests incl. `neon_test`,
   `float_test`) still passes; `undef` diagnostic for a deliberately bad
   shift word (`sri` range violation, e.g. hand-built `V` giving `s=0`)
   remains exit 126.

## 8. Out of scope / follow-ups

- Scalar `D` forms of the pre-existing ops (`SHL`/`SSHR`/`USHR`/`SRSHR`/
  `URSHR`/`SQSHL`/… fixed-point converts): gate already widened by §5; arms
  are copies of the vector bodies with `n=1`. Separate small spec.
- Narrowing shifts (`SHRN` family) and saturating narrows: sibling SIMD
  agent (README “Not yet: … narrowing shifts”); orthogonal `opc` space.
- Variable-shift accumulating forms do not exist; three-same variable shifts
  (`SSHL`/`USHL`/`SRSHL`…) are already decoded.
- `FEAT_LSE`/CRC/probe answers: unchanged — none of these families is
  probe-gated (all are base AdvSIMD); no `hw.optional.*` row changes.
