# 15 (agents-next) — SIMD LD1/ST1 multi-register, LD1R replicate, and the adjacent single-lane LD1/ST1

Agent 15/50 (agents-next series). Implementation spec only — no code
changed by this note. Implements the LD1/ST1 slice of the P1 row in
`agents-node/16-simd-cpu-detect.md` §5 ("Multi-structure ld/st:
`LD1{…}×2/×3/×4`, `LD2/ST2/LD3/ST3/LD4/ST4`, replicate `LD1R/LD2R…` —
**missing**", its §6 step 7): the whole-register ×2/×3/×4 forms, the
×1 form they share an opcode table with, `LD1R`, and — because it
sits in the same single-structure class and a broad class match
would otherwise misroute it — the one-register single-lane
`LD1/ST1 {Vt.T}[i]`. `LD2/3/4`/`ST2/3/4` deinterleaving forms are a
sibling spec (§1).

## 0. Decision in one paragraph

Add **one** handler block in `src/tl.c` for the Advanced SIMD
load/store structure class (`bit31=0`, `bits29-25=00110`), placed
immediately before the existing "SIMD load/store pair" block
(`src/tl.c:1863`, anchor on that comment). Inside it: if
`bit24=0` decode whole-register `LD1/ST1` by the opcode table in
§2 (N = 1, 2, 3, 4 registers, `L` = load/store); if `bit24=1` and
`opcode=1100, L=1` decode `LD1R`; if `bit24=1` and the lane pattern
of §4 matches, decode single-lane `LD1/ST1`. Everything else in the
class falls through to the existing `undef:` path (exit 126) for
the sibling `LD2–4` spec to pick up. All forms transfer through a
≤64-byte staging buffer with one guarded `memcpy` in the existing
fault style (`src/tl.c:1927–1932`), registers are written with
`set_v128` (`:291`, zero-extended from a zeroed temp for `Q=0`),
and writeback uses `get_reg/set_reg(...,1,1)` (`:264–265`) so
`Rn=31` is `sp`. No alignment checks, no per-element `rd_mem` calls.

## 1. Scope

| In scope (this spec) | Out of scope (sibling / other specs) |
|---|---|
| `LD1/ST1 {Vt.<T>}` ×1, ×2, ×3, ×4 whole-register, `Q=0/1`, all `size` (§2) | `LD2/ST2`, `LD3/ST3`, `LD4/ST4` whole-register deinterleave (same multi class, other opcodes — e.g. `ld2 {v5.16b,v6.16b},[x10]` = `4c408145`, opcode `1000`) |
| `LD1R {Vt.<T>}` replicate, all `size`/`Q` (§3) | `LD2R/LD3R/LD4R` (`ld2r {v5.16b,v6.16b},[x10]` = `4d60c145`) and lane forms of `LD2/3/4` (`ld2 {v5.b,v6.b}[1],…` = `0d600545`) |
| Post-index immediate and post-index register for both (§2.2, §3) | Register-offset (non-post-indexed) addressing — **does not exist** in this class: assembler rejects `ld1 {…},[x10,x11]` and `ld1 {…},[x10,#16]`. (The "SIMD ld/st register-offset" P1 row in agents-node/16 is single-reg `LDR/STR Q`, `src/tl.c:1920` — a different instruction.) |
| Single-lane `LD1/ST1 {Vt.T}[i]`, one register (§4, adjacent/decode-guard) | SVE `LD1` (vector-length-agnostic class, `bits29-25` differ; must still trap 126, never advertise — agents-node/16 §4.1) |
| `H` element size as a *bit pattern* only (§2.1 note) | FP16 arithmetic — irrelevant: loads/stores move `size`-sized bytes, no half-precision semantics |

Baseline fact (corrects a shorthand in agents-node/16 §2/§5):
tl today has **no** `LD1/ST1` structure handler at all. What it has
is `LDR/STR Q` unsigned-immediate/unscaled/pre-post
(`src/tl.c:1914–1936`, encoding `3dc00000`/`3d800000`…), and clang
lowers plain single-register `vld1q_*`/`vst1q_*` to exactly those
(`vld1q_f64` → `ldr q0,[x0]` = `3dc00000`, verified §5). The
structure encodings below are distinct words and currently hit
`undef:` (`src/tl.c:2283`).

## 2. Whole-register LD1/ST1 ×1–×4 (multi-structure class, `bit24=0`)

### 2.1 Encoding

Common layout for the whole class (multi and single, §3/§4):

| Bits | Field | Meaning |
|---|---|---|
| 31 | `0` | class bit — must be 0 |
| 30 | `Q` | register width: 0 → 64-bit (8 bytes/reg), 1 → 128-bit (16 bytes/reg). **Except** single-lane forms, where bit 30 is an index bit (§4) |
| 29–25 | `00110` | class constant |
| 24 | `T` | 0 = multiple-structure (this section), 1 = single-structure (§3, §4) |
| 23 | `post` | 1 = post-indexed, 0 = plain `[Rn]` |
| 22 | `L` | 1 = load (`LD1`), 0 = store (`ST1`) |
| 21 | `0` | must be 0 (all 396 probed words) |
| 20–16 | `Rm` | post-index register; `11111` = immediate post-index; `00000` when `post=0` |
| 15–12 | `opcode` | register count (Table 2) — or replicate/lane code in single class |
| 11–10 | `size` | element size log2: 0=B(1), 1=H(2), 2=S(4), 3=D(8) |
| 9–5 | `Rn` | base (31 = `sp`) |
| 4–0 | `Rt` | first vector register; sequence wraps mod 32 |

Table 2 — `opcode` (`bits15–12`) → N. `L` is separate, so `LD1` and
`ST1` share each row:

| `opcode` | N registers | | `opcode` | N registers |
|---|---|---|---|---|
| `0111` (7) | ×1 | | `0110` (6) | ×3 |
| `1010` (A) | ×2 | | `0010` (2) | ×4 |

Any other `opcode` here is `LD2/3/4`/`ST2/3/4` (sibling) — fall
through, do not execute. Arrangement is fully determined by
`Q,size`: lanes/reg = `(Q?128:64) / (8<<size)`, i.e.
`size=0: .8b/.16b`, `1: .4h/.8h`, `2: .2s/.4s`, `3: .1d/.2d`.
There is no invalid `Q×size` combination at the encoding level;
every size is a plain byte width for load/store purposes, so `H`
needs no FP16 support.

Constructor (verified §5): no-post word =
`(Q<<30)|(0x0C<<24)|(L<<22)|(opcode<<12)|(size<<10)|(Rn<<5)|Rt`,
with `post<<23|Rm<<16` OR-ed in for post-indexed forms.
`regbytes = Q?16:8`, `total = N*regbytes` (≤ 64).

Verified anchor words (`Rt=v5, Rn=x10`, no-post unless shown):

| Assembly | Word | | Assembly | Word |
|---|---|---|---|---|
| `ld1 {v5.16b},[x10]` | `4c407145` | | `st1 {v5.16b},[x10]` | `4c007145` |
| `ld1 {v5.16b,v6.16b},[x10]` | `4c40a145` | | `st1 {v5.16b,v6.16b},[x10]` | `4c00a145` |
| `ld1 {v5.16b,v6.16b,v7.16b},[x10]` | `4c406145` | | `st1 {v5.16b,v6.16b,v7.16b},[x10]` | `4c006145` |
| `ld1 {v5.16b,v6.16b,v7.16b,v8.16b},[x10]` | `4c402145` | | `st1 {v5.16b,v6.16b,v7.16b,v8.16b},[x10]` | `4c002145` |
| `ld1 {v5.8b,v6.8b},[x10]` | `0c40a145` | | `st1 {v5.8b,v6.8b,v7.8b},[x10]` | `0c006145` |
| `ld1 {v5.4s,v6.4s,v7.4s,v8.4s},[x10]` | `4c402945` | | `st1 {v5.2d,v6.2d},[x10]` | `4c00ad45` |
| `ld1 {v30.16b,v31.16b,v0.16b},[x10]` | `4c40615e` | | `ld1 {v5.16b,v6.16b},[sp]` | `4c40a3e5` |

### 2.2 Post-index forms (same layout, `post=1`)

| Form | `post` | `Rm` | Writeback amount | Example (`v5/v6, x10`, `ld1 … .16b×2`) |
|---|---|---|---|---|
| plain `[Rn]` | 0 | `00000` | none | `4c40a145` |
| immediate `[Rn],#imm` | 1 | `11111` | `total` bytes — **fixed by the encoding**, there is no immediate field; assembler rejects any other `#imm` | `ld1 {v5.16b,v6.16b},[x10],#32` = `4cdfa145`; `st1 …,#32` = `4c9fa145` |
| register `[Rn],Xm` | 1 | `Xm` (≠31) | signed 64-bit value of `Xm` (may be negative at runtime) | `ld1 …,x11` = `4ccba145`; `st1 …,x11` = `4c8ba145` |

Consequences that must be in the handler, not discovered later:

- `Rm=31` under `post=1` is **always** the immediate marker —
  never `xzr`/`sp` as a register offset. Verified:
  `ld1 {v5.16b,v6.16b},[x10],xzr` assembles to the immediate word
  `4cdfa145`, identical to `,#32`.
- `Rn=31` is `sp` for base and writeback (`get_reg/set_reg(...,1,1)`).
- `Rm=Rn` is encodable (`…,x10` = `4ccaa145`): writeback uses the
  **original** `Xm` value; compute `wb` before any `set_reg(rn,…)`.
- `post=0, Rm≠0` is never emitted by the assembler. tl policy:
  treat as `undef` rather than ignoring `Rm` (reserved field);
  do not silently execute.

### 2.3 Semantics

```
addr = get_reg(Rn,1,1)                     // original base
if L:  memcpy(stage, addr, total)          // guarded, once (§6)
       for i in 0..N-1:                    // ascending address order
           v = zero-extended stage[i*regbytes .. +regbytes)
           set_v128((Rt+i)&31, v)          // Q=0 → bits127:64 = 0
else:  for i: memcpy(stage+i*regbytes, get_v128((Rt+i)&31), regbytes)
       memcpy(addr, stage, total)          // guarded, once
if post: set_reg(Rn,1,1, addr + (Rm==31 ? total : get_reg(Rm,1,0)))
cpu.pc = next
```

- Register sequence wraps modulo 32 (`v31,v0` and
  `v30,v31,v0` samples above) — `(Rt+i)&31`, as the ×4 store
  `st1 {v31.16b,v0.16b,v1.16b},[sp],x11` = `4c8b63ff` confirms.
- `Q=0` load zero-extends each destination to 128 bits (upper
  64 = 0); `Q=0` store reads only the low 64 bits. This is the
  architectural 64-bit-view rule most tl NEON writers already
  follow (`if(!Q) r&=…`, e.g. `src/tl.c:1687`); for loads it means
  staging into a **zeroed** 16-byte temp per register.
- Chunk `i` ↔ register `Rt+i`, chunk order = ascending address =
  ascending register order. No deinterleaving in `LD1/ST1`
  (that is `LD2–4`).
- No alignment requirement on `addr` (any byte address); byte
  `memcpy` staging handles it, matching the existing SIMD
  pair/single handlers.
- GP and vector files are disjoint in tl (`cpu.x[]` vs `cpu.v[]`,
  `src/tl.c:262`), so `Rt…` can never alias `Rn/Rm` as storage;
  the only ordering obligation is original-value writeback above.
- Stores gather **all** source registers into `stage` before the
  single guarded write, and loads commit **no** destination
  until the guarded read completes — a fault on chunk 3 must not
  leave chunks 0–2 half-written (exit 139 via the existing
  handler, guest state consistent with "instruction not executed"
  as far as tl's exit model observes).

## 3. LD1R replicate (single-structure class, `bit24=1`, `opcode=1100`)

Same layout as §2.1 with `bit24=1`, `L=1` required (there is no
`ST1R`; `L=0,opcode=1100` falls through to `undef`), `size` =
element size, `Q` = destination width. Exactly one register `Rt`.

```
esize = 1<<size                          // bytes actually loaded
val   = load esize bytes at addr, zero-extended (little-endian)
for lane in 0..(regbytes/esize-1): dest = set_elem(dest, lane, esize, val)
set_v128(Rt, dest)                       // Q=0 → bits127:64 = 0
post-imm amount = esize; post-reg as §2.2
```

Constructor: `(Q<<30)|(0x0D<<24)|(post<<23)|(1<<22)|(Rm<<16)|
(12<<12)|(size<<10)|(Rn<<5)|Rt`. All 8 `Q×size` anchor words
(`v5,x10`, no-post): `8b=0d40c145`, `16b=4d40c145`, `4h=0d40c545`,
`8h=4d40c545`, `2s=0d40c945`, `4s=4d40c945`, `1d=0d40cd45`,
`2d=4d40cd45`. Post-index examples: `ld1r {v5.16b},[x10],#1` =
`4ddfc145` (assembler rejects `,#2` for `.16b`);
`ld1r {v5.8h},[x10],#2` = `4ddfc545`; `ld1r {v5.4s},[x10],#4` =
`4ddfc945`; `ld1r {v5.2d},[x10],#8` = `4ddfcd45`;
`ld1r {v5.16b},[x10],x11` = `4dcbc145`.

This is what `vld1q_dup_*`/`vld1_dup_*` lower to (verified §5) —
the simdutf/ada `vld1q_dup` paths in agents-node/16 §5-P1.

## 4. Adjacent single-lane LD1/ST1 `{Vt.T}[i]` (decode guard)

Same class/`post`/`L`/`Rm` layout, `bit24=1`, but `bits15–10`
encode (element size, lane index) instead of (`opcode`,`size`),
and **bit 30 `Q` is lane-index bit, not width** — the register is
always 128-bit and untouched lanes are **preserved** (both
directions). Index extraction by element size (all indices
verified §5):

| ES | `bits15–12` | `bits11–10` | lane index | `esize` |
|---|---|---|---|---|
| B | `000i` | `i i` (idx[1:0]) | `Q<<3 \| bit12<<2 \| bits11–10` | 1 |
| H | `010i` | `i 0` (bit10 must be 0) | `Q<<2 \| bit12<<1 \| bit11` | 2 |
| S | `100i` | `00` | `Q<<1 \| bit12` | 4 |
| D | `1000` | `01` | `Q` | 8 |

Decoder form: `opc=(insn>>12)&15, szf=(insn>>10)&3`;
B: `opc<2`; H: `opc==4||opc==5` with `(szf&1)==0`;
S: `(opc==8||opc==9) && szf==0`; D: `opc==8 && szf==1`.
Anything else in the single class (`bits15–13` = `001/011/101/…`,
`opcode=1100` with `L=0`, …) is `LD2–4` lane/replicate — fall
through, never decode as `LD1R` or multi.

Semantics: load `esize` bytes, `set_elem(get_v128(Rt), idx,
esize, val)`; store `get_elem(get_v128(Rt), idx, esize)` bytes.
Post-imm amount = `esize`. Anchors: `ld1 {v5.b}[1],…` =
`0d400545`, `ld1 {v5.b}[15],…` = `4d401d45`, `ld1 {v5.h}[3],…` =
`0d405945`, `ld1 {v5.s}[2],…` = `4d408145`, `ld1 {v5.d}[1],…` =
`4d408545`, `st1 {v5.s}[3],[x10],#4` = `4d9f9145`,
`st1 {v5.d}[0],[x10],x11` = `0d8b8545`. Recommended: implement in
the same block (it shares every field extraction); at minimum the
guard patterns above must route it to `undef:`, not into §2/§3.

## 5. Verification performed for this spec (assembling samples)

Host is x86_64; samples were cross-assembled with Apple clang
17.0.0 (`clang --target=arm64-apple-darwin -c`) and disassembled
with `objdump --triple=arm64`. Every word in §2–§4 was produced
by the assembler, not hand-derived alone; the constructor
formulas were then checked mechanically against the assembler
output:

- **Multi:** all 192 forms — `LD1/ST1` × `size`(4) × `Q`(2) ×
  N(1–4) × addressing{plain, post-imm with exact total, post-reg
  `x11`} — 0 mismatches vs the §2.1 constructor.
- **LD1R:** all 24 forms — `size`(4) × `Q`(2) × addressing{plain,
  post-imm `#esize`, post-reg} — 0 mismatches.
- **Single-lane:** all 180 forms — `LD1/ST1` × {B×16, H×8, S×4,
  D×2 indices} × addressing{plain, post-imm, post-reg} — 0
  mismatches vs the §4 extraction.
- Assembler **rejections** confirm negative facts: `[x10,x11]`
  and `[x10,#16]` addressing, `ld1r {v5.16b},[x10],#2`, and
  multi-lane-register `ld1 {v5.b,v6.b}[1],…` (that syntax belongs
  to `LD2`) are all errors.
- **Intrinsic lowering** (`clang -O2`, `<arm_neon.h>`):
  `vld1q_u32_x2` → `ld1 {v0.4s,v1.4s},[x0]` (`4c40a800`);
  `_x3` → `4c406800`; `_x4` → `4c402800`; `vst1q_u32_x2` →
  `st1 {v0.4s,v1.4s},[x0]` (`4c00a800`); `vld1q_dup_s32` →
  `ld1r {v0.4s},[x0]` (`4d40c800`); `vld1q_dup_u8` → `ld1r
  {v0.16b},[x0]` (`4d40c000`). Forms the kernels emit are exactly
  §2/§3.
- Semantics above (wrap, `Q=0` zeroing, post-index rules) are
  architectural (ARM ARM pseudocode for the class); the probe
  environment has no ARM execution — words were verified by
  assembling, values must be confirmed by the guest tests in §7
  on tl itself.

## 6. Decoder integration (`src/tl.c`)

Insert before the `/* SIMD load/store pair */` block (`:1863`).
Class predicate (disjoint from `LDP/STP Q` at `:1864`, whose
mask `(insn&0x3a000000)==0x28000000` this class fails, and from
the `LDR/STR Q` block at `:1915`, `bits29–24=111101/111100`):

```c
/* SIMD load/store structures: LD1/ST1 multi (x1-x4), LD1R, LD1/ST1 lane */
if(((insn>>31)&1)==0 && ((insn>>25)&0x1F)==0x06 && ((insn>>21)&1)==0){
    int Q=(insn>>30)&1, single=(insn>>24)&1, post=(insn>>23)&1, L=(insn>>22)&1;
    int rm=(insn>>16)&31, opc=(insn>>12)&15, szf=(insn>>10)&3;
    int rn=(insn>>5)&31, rt=insn&31;
    int regbytes=Q?16:8;
    int nreg=0, esize=1<<szf, lane=-1, total=0;
    if(!post && rm!=0) goto undef;            /* reserved Rm, §2.2 */
    if(!single){
        nreg = opc==7?1 : opc==10?2 : opc==6?3 : opc==2?4 : 0;
        if(!nreg){ /* LD2/3/4 multi: sibling spec — fall through */ }
        else total=nreg*regbytes;
    } else if(opc==12 && L){
        total=esize;                           /* LD1R, §3 */
    } else {                                   /* single-lane, §4 */
        if(opc<2){ esize=1; lane=(Q<<3)|((opc&1)<<2)|szf; }
        else if((opc==4||opc==5) && (szf&1)==0){ esize=2; lane=(Q<<2)|((opc&1)<<1)|(szf>>1); }
        else if((opc==8||opc==9) && szf==0){ esize=4; lane=(Q<<1)|(opc&1); }
        else if(opc==8 && szf==1){ esize=8; lane=Q; }
        if(lane>=0) total=esize;
    }
    if(total){
        unsigned char stage[64]={0};
        uint64_t base=get_reg(rn,1,1), addr=base;
        uint64_t wb=base+(rm==31? total : (int64_t)get_reg(rm,1,0));
        if(L){
            if(sigsetjmp(g_fault_jb,1)){ fprintf(stderr,"tl-run: guest memory fault reading %#llx at pc=%#llx\n",(unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139); }
            g_fault_armed=1; memcpy(stage,(void*)(uintptr_t)addr,total); g_fault_armed=0;
            if(!single && lane<0){
                for(int i=0;i<nreg;i++){ unsigned __int128 v=0; unsigned char z[16]={0};
                    memcpy(z,stage+i*regbytes,regbytes); memcpy(&v,z,16); set_v128((rt+i)&31,v); }
            } else if(opc==12 && single){      /* LD1R */
                uint64_t val=0; memcpy(&val,stage,esize); unsigned __int128 r=0;
                for(int i=0;i<regbytes/esize;i++) r=set_elem(r,i,esize,val);
                set_v128(rt,r);
            } else {                            /* lane: preserve rest */
                uint64_t val=0; memcpy(&val,stage,esize);
                set_v128(rt,set_elem(get_v128(rt),lane,esize,val));
            }
        } else {                                /* ST1 (multi or lane) */
            if(lane>=0){ uint64_t val=get_elem(get_v128(rt),lane,esize); memcpy(stage,&val,esize); }
            else for(int i=0;i<nreg;i++){ unsigned __int128 v=get_v128((rt+i)&31); unsigned char z[16]; memcpy(z,&v,16); memcpy(stage+i*regbytes,z,regbytes); }
            if(sigsetjmp(g_fault_jb,1)){ fprintf(stderr,"tl-run: guest memory fault writing %#llx at pc=%#llx\n",(unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139); }
            g_fault_armed=1; memcpy((void*)(uintptr_t)addr,stage,total); g_fault_armed=0;
        }
        if(post) set_reg(rn,1,1,wb);
        cpu.pc=next; continue;
    }
    /* no match: fall through to later handlers / undef: (LD2-4 sibling) */
}
```

Notes on the sketch: the `LD1R` arm must be tested before the
generic lane arm (`lane` stays -1 for `LD1R`; order the
`opc==12` check first as written); `wb` is only consumed when
`post`, and `rm==31` there means immediate, never
`get_reg(31,…)`; `total==0` is the fall-through signal — do
**not** `goto undef` inside the class block or the future
`LD2–4` handler inserted after this block can never match.
Existing `rd_mem/wr_mem` (`:127–139`) are 8-byte helpers with
their own fault prints — do not use them per chunk; the staged
single-`memcpy` form above matches the neighbouring SIMD
handlers' fault behaviour and keeps loads failure-atomic.

## 7. Tests to add with the patch

Extend `tests-src/neon_test.c` (built by `make test` as an arm64
guest; keep the existing hard-coded-expectation style):

1. **Round-trip ×2/×3/×4:** `vld1q_u32_x2/x3/x4` from a known
   64-byte pattern, `vst1q_u32_x2` (etc.) to a cleared buffer,
   `memcmp` — plus a misaligned address (offset +1) variant.
2. **Intrinsic audit:** `llvm-objdump`/`objdump -d` of the built
   guest must show `ld1 {…×2/×3/×4}` / `st1` words matching §5
   constructors (guards against the compiler silently lowering
   a test to `LDR Q` pairs and the test passing vacuously).
3. **LD1R:** `vld1q_dup_u8/s32/f64` (and 64-bit `vld1_dup_*`)
   store result, check every lane equal; `Q=0` upper-zeroing:
   dirty a register's upper lanes (via a preceding `mov`/`dup`
   `.16b` store), inline-asm `ld1 {v.8b},[x]` / `ld1r {v.8b},…`,
   then `str q` and assert bytes 8–15 are 0.
4. **Wrap:** inline asm `ld1 {v31.16b,v0.16b},[x0]` round-trip.
5. **Post-index loop:** hand-used sequential loads (or inline
   asm) with `[x],#32` and `[x],Xm` post forms; assert final
   pointer, including `Rm==Rn` operand-original semantics and
   a negative register offset.
6. **Single-lane:** `vld1q_lane_*`/`vst1q_lane_*` at lane 0 and
   max index per size, asserting untouched lanes preserved.
7. **Negative:** hand-encoded `4c408145` (`LD2 ×2`) still exits
   126 with guest PC until the sibling spec lands; `post=0,
   Rm≠0` word likewise.
8. `make test` green (all pre-existing guests incl. `neon_test`).

## 8. Assumptions / open questions

- `Q=0` load zeroing and single-lane preservation are stated
  from the architecture, not executed on ARM hardware in the
  probe environment (§5); test 3/6 above are the tl-side proof.
- Whether `LD2–4` lands in the same class block (preferred —
  one predicate, opcode switch grows) or a following block is
  the sibling spec's call; §6's fall-through rule keeps both
  orders correct.
- The agents-node/16 P1 row also lists SIMD register-offset
  `ld/st` and by-element forms; both are outside this class and
  unaffected by this handler.
