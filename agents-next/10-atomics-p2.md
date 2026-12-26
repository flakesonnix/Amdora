# 10 — Atomics P2: LDXP/STXP pair exclusives + monitor generation semantics

| | |
|---|---|
| Agent | 10/50 — pair-exclusive / monitor spec |
| Owns | `LDXP`/`LDAXP`/`STXP`/`STLXP` decode + semantics in the `tl` interpreter, and the **generation semantics of the exclusive monitor** shared by single and pair exclusives (what bumps a generation, what a reservation records, when it is cleared). Includes the decode split that separates pair exclusives from `CASP`, which shares the same encoding subtree. **Spec only — no code in this document's diff.** |
| Inputs | `agents-node/09-atomics.md` P2 row (§7) and its §3.1/§4/§5.5/§6 design; working-tree `src/tl.c` (uncommitted P0/P1 atomics — see §2.1); encodings re-verified by assembling samples with `clang -target arm64-apple-darwin` + `llvm-objdump` (§3) |
| Output | Implementable spec: rewrite of the `o2==0 && o1==1` subtree (~90 lines), monitor state refactor (~60 lines), bump-site/CLREX/epoch wiring (~25 lines), all in `src/tl.c`. Fixtures in §8 are the acceptance gate. No `Makefile` change. |

**Decision in one paragraph:** split the pair subtree on **bit 31**
(pair-exclusive = 1, `CASP` = 0 — the only discriminant, §3.2), and
implement `LDXP/LDAXP/STXP/STLXP` on the **same one-slot-per-thread
monitor** as `LDXR/STXR`, upgraded from the working tree's single global
store counter to **per-granule generations**: a 2 MiB table indexed by
`(addr>>4)`, bumped (SEQ_CST) after every successful guest store touching
the granule; a pair load records both endpoint granule generations via a
load–gen sandwich and the total access size; a pair store succeeds only
if address, size, both generations, and the host-call epoch still match,
checked under the existing atomic mutex. `Rt2` is an **explicit encoding
field** for pair exclusives — consecutive/even pairs are *not* required
(assembler-verified correction to 09 §4, §3.3) — while `CASP` keeps its
even-pair requirement. The global counter and its bump-before-store in
`wr_mem` are retired (§2.2, §6.1): they fail reservations on *unrelated*
stores (livelock hazard in store-heavy retry bodies) and have a
stale-load window that pair loads would widen.

---

## 1. Scope

**In scope**

- Decode of `LDXP/LDAXP/STXP/STLXP` (W pair = 8 B total, X pair = 16 B
  total), including `Rt/Rt2=31` (ZR), odd/non-consecutive register pairs,
  and `Rn=31` (SP).
- The bit-31 split vs `CASP` in the shared `o2=0,o1=1` subtree, and the
  `CASP` validation/fault-guard/bump corrections that split forces (§4.3).
- Monitor generation semantics (§6): state, granule indexing, bump
  sites, load sandwich, store check under lock, clearing rules
  (`CLREX`, host call, SVC, consumption, replacement), and the
  single↔pair sharing rules.
- `CLREX` carve-out from the HINT-space NOP (§4.4).

**Out of scope (owned elsewhere / unchanged)**

- Single exclusives' *semantics* stay as implemented; §6 changes only
  their bookkeeping (size field, sandwich, granule bump sites) so pairs
  and singles share one monitor. No new single instructions.
- `CASP` host implementation stays mutex-based (09 §5.5: no `-mcx16`,
  no `__int128` atomics); §4.3 only fixes its decode validation, fault
  guard, and missing generation bump.
- `DMB/DSB` fence insertion (09 §5.3, P1 companion): still NOPed by the
  HINT skip. x86 TSO + SEQ_CST monitor ops make this near-moot; pairs do
  not depend on it. Noted in §9, not changed here.
- ARMv8.1+ extensions sharing the class space (e.g. `LDP`-atomic), SIMD
  exclusive forms, and any second reservation slot per thread (§6.5).

## 2. What breaks today (working-tree audit)

### 2.1 Baseline note

HEAD (`8147697`) has no atomics: class `001000` falls to `undef`, class
`111000` is misdecoded as plain loads/stores (09 §0). The **uncommitted
working tree** adds the P0/P1 interpreter block (`/* ---- atomics:
exclusive / acquire-release / CAS / AMO ---- */` in `run_interp`) with
`LDAR/STLR`, single `CAS`, `CASP`, single `LDXR/STXR`, and all AMO ops.
This spec is written against that working tree. Line numbers below are
working-tree values at spec-writing time and drift; symbols are the
stable anchors — re-grep before implementing.

### 2.2 The pair subtree misdecodes STXP as CASP today

Current subtree (`o2==0 && o1==1`, in the `((insn>>24)&0x3F)==0x08`
block):

```c
if(rs==31) goto undef; /* LDXP/STXP pair exclusives: not yet */
/* CASP pair (pair size = bit30) */
```

- `LDXP/LDAXP` have `Rs==11111` → `undef` (exit 126). Loud, at least.
- `STXP/STLXP` have `Rs` = status register (≠31 in every real loop, §3.4)
  → **fall into the CASP body**: it compares a fabricated expected pair
  `(Rs,Rs+1)` against memory and may store `(Rt,Rt+1)` there, writing a
  garbage "observed" pair into the status register's neighbours. Silent
  wrong answer, worse than the `undef` it was meant to precede. Any
  baseline-built (no-LSE) 128-bit atomic loop dies this way only after
  corrupting memory.
- The branch never checks bit 31, `Rt2`, pair evenness, alignment, or
  faults (§4.3): `CASP` with hand-encoded `Rt2!=11111` or odd `Rs`
  executes instead of undef; its `memcpy` is unguarded (bad address =
  host segfault, no 139 diagnostic); a successful `CASP` store bumps
  **no** generation, so a concurrent `LDXR` reservation survives it.

### 2.3 Monitor flaws the pair work must fix (not just extend)

The single-exclusive monitor in the working tree is:

```c
static uint64_t g_store_gen=0;                 /* file scope */
static _Thread_local uint64_t tls_res_addr=0, tls_res_gen=0;  /* block-local statics */
static pthread_mutex_t atomic_lock = PTHREAD_MUTEX_INITIALIZER;
```

with `wr_mem` doing `__atomic_fetch_add(&g_store_gen,1,RELAXED)` **before**
its `memcpy`, `LDXR` recording `tls_res_gen` **after** `rd_mem`, and
`STXR` success storing via direct `memcpy` with no bump. Defects, in
order of severity for pairs:

1. **False success (two threads).** Successful `STXR`, single-`CAS`, and
   `CASP` stores bump nothing. Two threads can both `LDXR` the same word,
   both pass the `gen` equality check (nothing changed it), and both
   `STXR` stores land — lost update in exactly the LL/SC loops the
   monitor exists for. A pair version inheriting this would double-grant
   16-byte reservations, which is worse, not equivalent.
2. **Stale-load window.** `LDXR` loads the value, *then* loads the
   generation. A store from another thread landing between the two is
   folded into the recorded generation: the reservation validates over
   memory the load never saw. Needs the gen1/load/gen2 sandwich (§6.3):
   record only if `gen1==gen2`.
3. **Bump-before-store in `wr_mem`.** Bump → `memcpy` lets a racing
   loader record the *new* generation over *old* data (gen read after
   bump, data read before `memcpy` lands), validating a stale
   reservation. Bump must follow the store (§6.2).
4. **Global generation.** Any store anywhere (e.g. another thread's
   stack spill) invalidates every reservation. False failure is
   arch-permitted, but a retry body that itself stores between
   `LDXP` and `STXP` can fail forever → livelock, not just slowness.
   16-byte reservations make the window wider. Per-granule generations
   (§6.1) confine invalidation to the reserved bytes (plus hash
   collisions, which only add spurious failures).
5. **Size-blind reservation.** Records address only: `LDXR.B` then
   `STXR.X` at the same address succeeds if the gen matches. Pairs need
   the total-size field (§6.4); singles gain it in the same refactor.
6. **Inaccessible state.** `tls_res_*`/`atomic_lock` are function-local
   statics inside `run_interp`'s atomics block — `CLREX` handling, host
   calls, and SVC cannot clear the reservation. `CLREX` currently hits
   the HINT NOP (`(insn&0xFFFFF000)` space at `run_interp` head) and
   does nothing: `LDXR; clrex; STXR` with no intervening store wrongly
   succeeds. State must move to file scope (§6.1), beside
   `_Thread_local Cpu cpu`.
7. **Plain gen read at check time.** `tls_res_gen==g_store_gen` is a
   non-atomic read racing other threads' fetch-adds (host-C data race).
   All generation reads/writes become `__atomic_*` SEQ_CST (§6.2).

## 3. Encodings (assembler-verified)

Method, repeated for this spec (Apple clang 17.0.0, x86_64 host):

```
clang -target arm64-apple-darwin -c s.s -o s.o
/Library/Developer/CommandLineTools/usr/bin/llvm-objdump -d s.o
```

plus per-case single-instruction files for accept/reject probes, and
`.inst` words for forms the assembler grammar rejects but the encoding
space contains. Conventions as in 09 §1: `Rn=[9:5]` (31 = SP here, never
ZR), `Rt=[4:0]`.

### 3.1 Field layout (pair subtree)

```
31 30 29     24 23 22 21 20     16 15 14        10 9     5 4     0
sz  001000  o2  L  o1  Rs[20:16] o0 Rt2[14:10]   Rn       Rt
```

- Match: `(insn>>24)&0x3F == 0x08`, `o2=[23]=0`, `o1=[21]=1`.
- **Bit 31 is the family discriminant**: `1` = load/store-exclusive
  pair, `0` = `CASP`. Bit 30 = pair element size in both families
  (0=W element / 4 B, 1=X element / 8 B). This is the correction the
  current code is missing (§2.2): `CASP` and `STXP` differ *only* in
  bit 31 (and in which fields software reads meaning).
- Pair exclusives: `L=[22]` (1=load `LDXP/LDAXP`, 0=store
  `STXP/STLXP`), `o0=[15]` (acquire on loads / release on stores).
- `CASP`: `A=[22]`, `Lbit=[15]`, `Rt2` fixed `11111`, pair bases are
  `Rs` and `Rt` (successors `Rs+1`/`Rt+1` implied, §3.3).

### 3.2 Verified sample encodings

Assembled with `Rn=X2` (loads/stores) or `X4` (CASP) unless noted:

| Instruction | Encoding |
|---|---|
| `ldxp w0,w1,[x2]` | `887F0440` |
| `ldxp x0,x1,[x2]` | `C87F0440` |
| `ldxp w28,w29,[x30]` | `887F77DC` |
| `ldxp w30,wzr,[x2]` | `887F7C5E` |
| `ldxp w0,w1,[sp]` | `887F07E0` |
| `ldaxp w0,w1,[x2]` / `x0,x1,[x2]` | `887F8440` / `C87F8440` |
| `ldaxp x28,x29,[x3]` | `C87FF47C` |
| `stxp w3,w0,w1,[x2]` | `88230440` |
| `stxp w3,x0,x1,[x2]` | `C8230440` |
| `stxp wzr,w0,w1,[x2]` | `883F0440` |
| `stlxp w3,w0,w1,[x2]` / pair-X | `88238440` / `C8238440` |
| `stxp w3,w30,wzr,[x2]` / `x30,xzr` | `88237C5E` / `C8237C5E` |
| `casp w0,w1,w2,w3,[x4]` / X pair | `08207C82` / `48207C82` |
| `caspa/caspl/caspal` X | `48607C82` / `4820FC82` / `4860FC82` |
| `caspa/caspl/caspal` W | `08607C82` / `0820FC82` / `0860FC82` |
| `casp w28,w29,w30,wzr,[x4]` / X | `083C7C9E` / `483C7C9E` |
| `ldxr x0,[x1]` / `stxr w3,x0,[x1]` (contrast) | `C85F7C20` / `C8037C20` |
| `clrex` / `clrex #0` | `D5033F5F` / `D503305F` |

Bit checks (scripted over the words above): pair exclusives all have
bit31=1, bit30=element size, `[29:24]=001000`, `o2=0`, `o1=1`;
loads have `Rs=11111`, stores read `Rs` as the W status register
(`stxp wzr,…` = `883F0440` has `Rs=11111` as a *value*, status-to-ZR,
not a fixed field — §3.3). `CASP` words all have bit31=0, `Rt2=11111`,
`A` at bit22 only (`caspa`), `Lbit` at bit15 only (`caspl`).

### 3.3 Assembler accept/reject probes (decoder contract)

Each probe assembled separately; "accept" = LLVM produced the word.

**Pair exclusives — permissive grammar (decoder must honour):**

| Probe | Result | Encoding / note |
|---|---|---|
| `ldxp w1,w2,[x2]`, `ldxp x1,x2,[x2]` (odd base) | accept | `887F0841` / `C87F0841` |
| `ldxp w0,w2,[x2]`, `ldxp x0,x2,[x1]` (non-consecutive) | accept | `887F0840` / `C87F0820` |
| `ldxp wzr,w0,[x2]`, `ldxp w0,wzr,[x2]`, `ldxp wzr,wzr,[x2]` | accept | `887F005F` / `887F7C40` / `887F7C5F` |
| `stxp w3,w1,w2,[x2]`, `stxp w3,w0,w2,[x2]` | accept | `88230841` / `88230840` |
| `stxp w3,x0,x1,[x0]`, `ldxp x0,x1,[x1]` (`Rn` aliased by dest/src) | accept | `C8230400` / `C87F0420` |
| `stxp wzr,w0,w1,[x2]` (status = ZR) | accept | `883F0440` |
| `ldaxp x0,x1,[sp]`, `casp x0,x1,x2,x3,[sp]` | accept | `C87F87E0` / `48207FE2` |

**Pair exclusives — assembler rejects, encoding still exists (`.inst`):**

| Probe | Result |
|---|---|
| `stxp x3,w0,w1,[x2]` (X status register) | reject — status is always W |
| `stxp w0,w0,w1,[x2]` (status == src1), `stxp w1,w0,w1,[x2]` (status == src2) | reject; `.inst 0x88200440` = `stxp w0,w0,w1,[x2]` assembles/hand-encodes fine |
| `ldxp x0,x0,[x2]` (Rt == Rt2) | reject in this spelling order; `.inst 0x887F0040` disassembles as `ldxp w0,w0,[x2]` |
| `ldxp` with `Rs!=11111` | assembler always emits 11111; `.inst 0x88600440` (Rs=0) disassembles as `ldxp` (LLVM ignores the field on loads) — decoder policy in §4.2 |

**CASP — strict grammar (decoder must validate):**

| Probe | Result |
|---|---|
| `casp w1,w2,w4,w5,[x4]` (odd `Rs`), `casp w0,w1,w3,w4,[x4]` (odd `Rt`) | reject |
| `casp w0,w2,w4,w5,[x4]` (non-consecutive expected) | reject |
| `casp wzr,w0,w2,w3,[x4]` (`Rs=31`), `casp w0,w1,wzr,w0,[x4]` (`Rt=31`) | reject |
| `casp w0,w1,w1,w2,[x4]` (expected/desired overlap) | reject |
| `casp w28,w29,w30,wzr,[x4]` (`Rs=30`, `Rt=30`) | **accept** (`083C7C9E`): second element is ZR |
| `.inst` CASP with `Rt2=5` (`08201482`), odd `Rs=1` (`08217C82`) | `<unknown>` in llvm-objdump — fixed-field/evenness violations are outside the defined encoding |

**Correction to 09 §3.1/§4:** 09 states the assembler enforces
even/consecutive pairs for `LDXP/STXP` and requires `Rt2==Rt+1` on
loads. The probes above falsify that: LLVM accepts odd, non-consecutive,
and ZR pair-exclusive registers, and `Rt2` is a real `[14:10]` field
loaded independently (the encoding `C87F0820` for `ldxp x0,x2,[x1]` is
the very sample 09 §3.3 lists). The even/consecutive rule is real but
belongs to **`CASP` only**, where `Rs+1`/`Rt+1` are implied. A decoder
that `undef`s non-consecutive `LDXP` would reject encodable, accepted
code; a decoder that treats `CASP` pairs as free `Rt2` fields would
accept `<unknown>` words. §4 encodes exactly this split.

### 3.4 What real code emits

Apple-target clang (LSE on) lowers 128-bit CAS to `CASPAL`:

```
__sync_bool_compare_and_swap(&g128,exp,des)   ; caspal x4,x5,x2,x3,[x8]  4864FD02
__sync_lock_test_and_set(&g128,v)             ; caspal x2,x3,x0,x1,[x8]  4862FD00
```

Baseline control (`aarch64-linux-gnu -march=armv8-a`, as in 09 §2.2 —
not runnable here, codegen evidence only) lowers the same sources to
exclusive-pair retry loops:

```
cas128:  ldaxp  x9,x10,[x8]      ; C87FA909   load pair, reserve
         cmp    x9,x0 / x10,x1   ; mismatch → clrex path (singles)
         stlxp  w11,x9,x10,[x8]  ; C82BA909   commit-probe: store loaded pair back
         cbnz   w11,retry
         stlxp  w11,x2,x3,[x8]   ; C82B8D02   store desired pair
         cbnz   w11,retry
xchg128: ldaxp  x0,x8,[x10]      ; C87FA140
         stlxp  w11,x9,x1,[x10]  ; C82B8549
         cbnz   w11,retry
```

Properties the implementation must preserve: status lands in a **W**
register even for X pairs; the commit-probe stores the *loaded*
registers themselves (`Rt/Rt2` alias the `LDXP` destinations — snapshot
discipline §5 is load-bearing); retry always reloads before retrying
`STXP` (so consumption-on-failure and replacement-on-load are both
compatible); and the single-width version of this loop exits through
`clrex` (`D5033F5F` in its epilogue), which is why §4.4 is in scope.

## 4. Decode

All in the existing atomics block in `run_interp`
(`((insn>>24)&0x3F)==0x08`, before the AMO check at `[29:24]==111000`
and before generic load/store). Keep the working tree's field
extraction (`asize,o2,L,o1,rs,o0,rt2,rn,rt`); `asize` is only the
single-width size field — pair code uses bit 30 alone (§4.1), never
`1<<asize` (which would misread W-pair `asize=2` as element 4 B/total
4 B instead of 4+4, and X-pair `asize=3` as total 8 instead of 16).

Replace the `o2==0 && o1==1` subtree head with a bit-31 split:

```c
if(o2==0 && o1==1){
    int pair64 = (insn>>30)&1;              /* element size: 0=W/4B, 1=X/8B */
    if((insn>>31)&1){ /* ---- pair exclusives ---- */ ... §4.1/§4.2 ... }
    else            { /* ---- CASP ---- */           ... §4.3 ... }
}
```

Branch order inside the class block is otherwise unchanged:
`o2=1,o1=1` → single `CAS`; `o2=1,o1=0` → `LDAR/STLR`;
`o2=0,o1=0` → single exclusives. (The four `(o2,o1)` combos are
exhaustive; the trailing `goto undef` stays unreachable-but-present
as today.)

### 4.1 Pair-exclusive validation (before any memory access)

Common: `elem = pair64 ? 8 : 4; total = 2*elem; addr = get_reg(rn,1,1)`
(SP when `rn==31` — `get_reg(...,1,1)`, never raw `cpu.x[rn]`).

| Condition | Disposition |
|---|---|
| Load (`L=1`) with `rs != 31` | `goto undef` (126). `Rs` is the fixed `11111` field on loads (§3.3); the one place LLVM is permissive, tl is loud — generated code always emits 11111, so this only fires on hand-corrupt words. |
| Store (`L=0`) | `rs` is status: any value incl. 31 (discard). No `rt2` fixed-field check — `Rt2` is the second source register. |
| `addr % total != 0`, or `addr + total` wraps | `fprintf` (insn + pc, existing `undef` idiom) + `goto undef`, **before** load/store and before touching the reservation. ARM requires natural alignment for pair exclusives; x86 would split a 16 B store silently (§7). |
| `Rt/Rt2/Rs` values (odd, equal, 31, aliased with `Rn`) | all defined encodings — no validation; semantics in §5. |

### 4.2 Sub-decode

`L=1,o0=0` → `LDXP`; `L=1,o0=1` → `LDAXP`; `L=0,o0=0` → `STXP`;
`L=0,o0=1` → `STLXP`. Element loads/stores use `sf=pair64` in
`get_reg/set_reg(...,sf,0,...)` (W elements zero-extend; `set_reg`
with `sf=0` already masks). Status write is always
`set_reg(rs,0,0,ok?0:1)` — W register, zero-extended, even for X pairs.

### 4.3 CASP amendments (same subtree, forced by the split)

Keep the working tree's mutex body (snapshot `expv/des` as 128-bit or
packed-64, compare, store on match, write observed back to
`(rs,rs+1)`), with four corrections:

1. **Validate first:** `rt2!=31 || (rs&1) || (rt&1)` → `goto undef`
   (outside the lock, before any access). `rs==30/rt==30` is legal
   (§3.3); the existing `(rs+1)&31` indexing must go — with evenness
   validated, `rs+1` is a real register or 31 (ZR: `get_reg(31,*,0)=0`,
   `set_reg(31,*,0,…)` discards — both already correct for the second
   element, and must stay `use_sp=0`).
2. **Alignment:** `addr % total != 0` (total 8/16 by bit 30) →
   `goto undef`.
3. **Fault guard:** wrap the `memcpy` pair in the same
   `sigsetjmp(g_fault_jb,1)` / `g_fault_armed` pattern the `STXR`
   success path already uses, unlocking before the exit-139 message.
   Today a bad CASP address segfaults the host process raw.
4. **Bump on success:** if the compare matched and the store landed,
   bump both touched granules (§6.2) before unlocking.

Snapshot order (hand-encoded overlap, assembler-rejected):
`exp_lo,exp_hi,des_lo,des_hi` all read before the compare; observed
pair written to `(rs,rs+1)` last, unconditionally. This makes overlap
deterministic (observed wins over desired in aliased regs) and matches
the current body's effective order.

### 4.4 CLREX carve-out

Insert before the HINT-space NOP in `run_interp`:

```c
if((insn & 0xFFFFF0FF)==0xD503305F){ tl_excl_clear_by_clrex(); cpu.pc=next; continue; }
```

(`clrex` = `D5033F5F`, `clrex #0` = `D503305F`; CRm `[11:8]` varies,
verified §3.2.) Effect (§6.6): clear **this thread's** reservation
only — no generation bump, no epoch change, other threads unaffected.
`DMB/DSB/ISB/YIELD` remain NOPs as today.

## 5. Semantics (per instruction)

Snapshot discipline (applies to every form): read `rn` address and all
source registers into locals **before** any memory access or register
write. Aliasing (`Rn==Rt`, `Rt==Rt2`, `Rs==Rt` — §3.3, all encodable)
is then deterministic. No form touches `NZCV`; none has writeback.

### 5.1 `LDXP` / `LDAXP`

```
addr = get_reg(rn,1,1); validate §4.1 (rs==31, alignment)
g1 = granule gens of [addr,addr+total)        /* §6.3 sandwich */
lo = load_elem(addr);  hi = load_elem(addr+elem)
g2 = granule gens again
record reservation {addr,total,g2,epoch, valid=(g1==g2)}   /* §6.3 */
set_reg(rt, pair64,0, lo);  set_reg(rt2,pair64,0, hi);    /* rt2 written last */
```

- `Rt2` receives the element at `addr+elem` — from the **explicit
  field**, not `Rt+1` (§3.3). `Rt==Rt2` (hand-encoded): `hi` wins
  (second write last). ARM calls this unpredictable; tl defines it.
- `Rt=31`/`Rt2=31`: value discarded (`set_reg(...,0)`), reservation
  still established — `ldxp wzr,wzr,[x2]` is accepted code and a
  following `STXP` depends on it.
- Acquire (`LDAXP`): element loads `__ATOMIC_ACQUIRE`; relaxed
  (`LDXP`): `__ATOMIC_RELAXED` (§7). Generation reads are SEQ_CST
  regardless (§6.3).

### 5.2 `STXP` / `STLXP`

```
addr = get_reg(rn,1,1); validate §4.1 (alignment)
src_lo = get_reg(rt,pair64,0); src_hi = get_reg(rt2,pair64,0);  /* snapshots */
status_reg = rs;
lock(g_atomic_lock);
ok = reservation matches (addr,total,gens,epoch)   /* §6.4 */
if(ok){ store_elem(addr,src_lo); store_elem(addr+elem,src_hi); bump gens; }
clear reservation (valid=0)                        /* always, §6.6 */
unlock;
set_reg(status_reg,0,0, ok?0:1);                   /* last guest-visible effect */
```

- Failure = no store, status 1, reservation consumed. Success =
  both elements stored (under the lock, so vs guest `CASP`/`STXP`/
  `STXR` the pair is atomic; §7), generations bumped, status 0.
- Status write is last: hand-encoded `Rs==Rt`/`Rs==Rt2` (§3.3)
  deterministically leaves the status value in that register (ARM:
  unpredictable; tl defines status-wins, mirroring pseudocode order).
- `Rs=31`: status discarded, store still conditional on the monitor.
- Release (`STLXP`): element stores `__ATOMIC_RELEASE`; relaxed
  (`STXP`): `__ATOMIC_RELAXED`. The generation bumps are SEQ_CST
  fetch-adds (§6.2) and the lock provides the drain; see §7 note.

## 6. Monitor generation semantics (normative)

One monitor, one slot per guest thread, shared by `LDXR/LDAXR`,
`STXR/STLXR`, `LDXP/LDAXP`, `STXP/STLXP`. This section replaces the
working tree's `g_store_gen` scheme (§2.3); 09 §6.2 is the reference
design, amended for pair spans that cross a granule boundary.

### 6.1 State (file scope, replacing block-local statics)

```c
typedef struct {
    uint64_t addr;        /* reservation base */
    uint32_t size;        /* total bytes: 1,2,4,8 single; 8,16 pair */
    uint64_t gen_lo;      /* generation of granule(addr) at load */
    uint64_t gen_hi;      /* generation of granule(addr+size-1); == gen_lo if same */
    uint64_t epoch;       /* tl_hostcall_epoch at load */
    int      valid;
} TlExclRes;
static _Thread_local TlExclRes tl_excl_res;              /* zero-init: valid=0 */
static _Atomic uint64_t tl_granule_gen[1<<18];           /* 2 MiB BSS */
static _Atomic uint64_t tl_hostcall_epoch;
static pthread_mutex_t g_atomic_lock = PTHREAD_MUTEX_INITIALIZER;
#define TL_GRANULE(a) (((a)>>4) & ((1<<18)-1))
```

- `g_atomic_lock` is the hoisted `atomic_lock` (currently a
  function-local static also used by `CASP`): one lock serialises
  `STXR/STXP` check+store *and* `CASP`, giving pair-vs-pair atomicity
  among guest threads (§5.2). Helpers must never re-enter it (no
  nested pair op exists in one instruction).
- `tl_excl_res` is **not** part of `Cpu`: `run_guest_fn2`'s
  `memset(&cpu,0,…)` must not silently manufacture a reservation, and
  host-call/SVC/CLREX paths (§6.6) must reach it from outside
  `run_interp`. It is deliberately not saved/restored across nested
  `run_interp` (callbacks): the callback's own exclusives replace it,
  and the host-call epoch (§6.6) already invalidated the caller's.
- Granule = 16 B by address bits; table index masks to 2 MiB, so
  distant addresses alias into one slot → only spurious failures,
  never false success (§6.5 proof). A pair touches 1 granule (X pair
  at 16 B alignment; W pair at `addr%16==0`) or 2 (W pair at
  `addr%16==8`); single accesses touch 1 (natural alignment ≤8 B
  cannot cross a 16 B granule). `gen_hi` exists solely for the
  crossing W-pair case.

### 6.2 Store-side bumps (every successful guest store)

Rule: **after** the store data is visible, for every granule in
`[addr, addr+n)`:

```c
__atomic_fetch_add(&tl_granule_gen[TL_GRANULE(a)], 1, __ATOMIC_SEQ_CST);
```

After, not before (§2.3.3). Sites:

| Store | Bump where |
|---|---|
| Plain GP `STR` (unsigned/unscaled/reg-offset/pre/post) via `wr_mem` | inside `wr_mem`, **after** the `memcpy`, for the access range (see below) |
| GP `STP` (two `wr_mem` element stores) | covered by `wr_mem` (double-bump of a shared granule is harmless) |
| SIMD pair/single stores (direct `memcpy` paths in `run_interp`) | explicit bump after the guarded `memcpy` (2 sites; pre-existing missing fault guard on the pair path is untouched here) |
| `STLR` | existing explicit bump site → granule bump |
| AMO RMW (`SWP/LD<OP>`, always stores) | existing explicit bump site → granule bump |
| Single `CAS` on success (`__atomic_compare_exchange_n` ok) | **new** (today `(void)ok`) |
| `CASP` on match+store | **new** (§4.3.4) |
| `STXR/STLXR` success | **new** (inside lock, §6.4) |
| `STXP/STLXP` success | new (§5.2, inside lock) |

`wr_mem` change: delete the pre-`memcpy`
`__atomic_fetch_add(&g_store_gen,…)`; add a post-store granule bump
loop (`for a in granules(addr,size)`). This automatically covers
loader/relocation writes (445ff-style `wr_mem` users — harmless:
generations only need to be *consistent* once threads exist, and no
reservation can predate the loader) and host-call `wr_mem` writes
(`pthread_create` out-param etc.). Direct-`memcpy` host writes
(segment loading, `NSGetExecutablePath` buffer, `sysctlbyname` oldp)
bump nothing — §6.6 epoch rule covers the calling thread; the
cross-thread residual is 09 §6.5, accepted unchanged.

`g_store_gen` and its three remaining bumps (`STLR`, AMO, `wr_mem`)
are deleted; single-`CAS`/`CASP`/`STXR`/`STXP` success bumps above are
the replacement set. Grep gate at implementation time:
`grep -n g_store_gen src/tl.c` must return nothing.

Cost: one SEQ_CST fetch-add per store (two for a crossing W-pair/`STP`
already-paid case) — the same atomic op count as today's global bump
in `wr_mem`, now distributed over granules (less contention, strictly
fewer false failures). No single-thread fast path (§6.7).

### 6.3 Load-side sandwich (`LDXR/LDAXR`, `LDXP/LDAXP`)

```
gen_lo_1 = atomic_load(&tl_granule_gen[TL_GRANULE(addr)], SEQ_CST);
gen_hi_1 = crossing ? atomic_load(&tl_granule_gen[TL_GRANULE(addr+size-1)], SEQ_CST) : gen_lo_1;
v = element load(s) per §5.1 / existing single code;
gen_lo_2 = atomic_load(..., SEQ_CST);  gen_hi_2 = ...;
tl_excl_res = { addr, size, gen_lo_2, gen_hi_2,
                epoch = atomic_load(&tl_hostcall_epoch, SEQ_CST),
                valid = (gen_lo_1==gen_lo_2 && gen_hi_1==gen_hi_2) };
```

A store racing the load itself changes a generation between the two
reads → `valid=0` with the loaded (possibly torn/stale) value still
delivered to `Rt/Rt2` — guest must not use it without a successful
store-exclusive, which is the LL/SC contract (§3.4 loops all reload on
status≠0). Recording `gen_*_2` (not `_1`) is then correct: if `_1==_2`
they are equal; if the bump landed after `_2`, the store-check (§6.4)
sees the mismatch. The load **replaces** any previous reservation
unconditionally (even when `valid=0`).

Register writes happen after recording (§5.1); no guest instruction
interleaves inside one interpreter step, so order vs. recording is
unobservable except on fault (process exits 139).

### 6.4 Store-side check (`STXR/STLXR` success condition, `STXP/STLXP` §5.2)

Under `g_atomic_lock`, success iff **all** hold:

```
res.valid && res.addr==addr && res.size==total
  && atomic_load(gen[TL_GRANULE(addr)],SEQ_CST)==res.gen_lo
  && (!crossing || atomic_load(gen[TL_GRANULE(addr+total-1)],SEQ_CST)==res.gen_hi)
  && res.epoch==atomic_load(&tl_hostcall_epoch,SEQ_CST)
```

then store (fault-guarded per the existing `STXR` pattern, unlock
before exit-139), bump (§6.2), clear, unlock, write status.

**Size-match rule (new vs. working tree):** match is on
`(addr,total_bytes)` only. Consequences, all deliberate:
`LDXR.X` (8) → `STXP` W-pair (8) may succeed; `LDXR.W` (4) →
`STXP` W-pair (8) fails; `LDXP` X-pair (16) → single `STXR.X` (8)
fails. Element width beyond the total is meaningless to the granule
protocol, and every real loop reloads with the same-shape load before
retrying (§3.4), so stricter-than-hardware cases degrade to a spurious
failure + reload, never a wrong success or livelock.

### 6.5 Why false success is impossible (guest-mediated stores)

Any successful intervening guest store to a reserved granule bumps
that generation SEQ_CST (§6.2). The sandwich (§6.3) catches stores
racing the load; the locked re-read (§6.4) catches stores between
load and store-exclusive; two store-exclusives serialise on
`g_atomic_lock` and the first's bump invalidates the second's recorded
generation. Hash aliasing (§6.1) only merges granules → extra bumps →
spurious failure. Host-call epoch (§6.6) kills the caller-thread
reservation across any host code that might have stored without
bumping. **Residual (accepted, 09 §6.5):** a plain `STR` from another
thread whose `memcpy` lands after a locked check but whose bump lands
after the pair store — guest-program data race (UB in guest C11; ARM
does not define it either). Same for host-import stores on behalf of
a *different* guest thread mid-sequence. Documented, not engineered
away in P2.

### 6.6 Clearing / invalidation lifecycle

| Event | Effect |
|---|---|
| `STXR/STLXR/STXP/STLXP` attempt (success or fail) | consume: `valid=0` |
| `CLREX` (§4.4) | clear own reservation only |
| Entry to `host_call_dispatch` (first statement, before all name special-cases incl. early returns) | `valid=0` + `__atomic_fetch_add(&tl_hostcall_epoch,1,SEQ_CST)` |
| Entry to `svc_emulate` | same clear+epoch bump |
| New `LDXR/LDAXR/LDXP/LDAXP` | replace slot (§6.3) |
| Guest thread exit / process exit | slot is `_Thread_local`; nothing to do (host threads are never reused) |

Notably **not** cleared by other guest instructions, arithmetic, or
plain loads/stores to other granules — CAS loops depend on surviving
arbitrary computation between load and store-exclusive (§3.4), and a
store to the *reserved* granule by the same thread invalidates via
generation bump, not via the slot. The epoch mechanism needs the slot
at file scope (§6.1) precisely so the two dispatch entries above can
reach it; both call sites already funnel every host/SVC transition
(`run_interp` import branch and SVC branch).

### 6.7 No single-thread fast path (divergence from 09 §6.3)

09 §6.3's gate (`tl_guest_threads_created==0` ⇒ skip bumps) is **not**
adopted. With per-granule bumps inside `wr_mem` the always-monitor
cost is identical to today's global bump, and a gate would need
epoch-style retroactive invalidation when thread #2 appears mid-pair
(plus a crossing-granule case 09's single-width design never had).
One code path for one- and many-thread guests; the counter variable
does not exist.

## 7. Host implementation notes

- **Element ops only.** Pair loads/stores are two `__atomic_load_n` /
  `__atomic_store_n` of element width (4 or 8 B) — never `__int128`
  atomics (libcall/link risk, 09 §5.5; `Makefile` builds
  `-arch x86_64` with no `-mcx16`/libatomic). The observed pair for
  `CASP` stays the existing mutex `memcpy` under the same
  `g_atomic_lock`, which is also what makes guest `CASP` vs guest
  `STXP` pair-atomic w.r.t. each other.
- **Orders.** `LDAXP` → `ACQUIRE`, `LDXP` → `RELAXED` element loads;
  `STLXP` → `RELEASE`, `STXP` → `RELAXED` element stores; all
  generation/epoch ops SEQ_CST; lock provides serialisation of the
  success store. (SEQ_CST element ops would also be correct — stronger
  than the encoding asks — and match the working tree's all-SEQ_CST
  house style for `CAS`/AMO; RELAXED here is safe only because the
  SEQ_CST bumps + lock already order the monitor protocol. Either is
  acceptable; pick the table mapping and be consistent for singles,
  whose current `rd_mem` load should become an order-tagged atomic load
  in the same refactor.)
- **Fault guard.** Every direct host dereference in the new paths
  (pair element loads, pair stores under lock, §4.3 `CASP` memcpy)
  runs under the `rd_mem`/`wr_mem` pattern (`g_fault_armed` +
  `sigsetjmp(g_fault_jb,1)` → exit 139 with pc), with the in-regions
  fast path skipping the guard exactly as `rd_mem`/`wr_mem` do
  (`in_regions(addr,total)`). Pair loads validate `in_regions` for the
  **whole** 8/16 B range, not per element.
- **Alignment before access.** §4.1/§4.3 checks precede loads, stores,
  generation reads that assume alignment, and any reservation change.
  Misaligned pair address = loud `undef` (126), never a split x86
  LOCK/`memcpy` best-effort. (Singles remain unchecked as today —
  pre-existing, out of scope.)
- **No NZCV, no writeback, no flags** side effects anywhere above;
  `cpu.pc=next` on every path incl. failed store-exclusive (failure is
  data in `Rs`, not a trap).

## 8. Verification (acceptance gate)

Fixtures follow `tests-src/` + `make guest-tests` (apple-target guests
run under `tl-run`). Apple clang emits `CASPAL`, never pair exclusives,
for C-level 128-bit atomics (§3.4) — pair fixtures therefore use inline
asm / `.inst` words in C (`__asm__ volatile`), in the style of existing
hand-asm guests. Each fixture asserts exact values and exits nonzero
on mismatch; all must pass under `make test` additions.

1. **Decode vectors.** Table-driven nostdlib guest executing the §3.2
   valid words on a known pair buffer: `LDXP` W/X into distinct
   sentinel regs (incl. odd `w1,w2`, non-consecutive `x0,x2`, `wzr`
   dests, `[sp]` base) assert reg values; `STXP/STLXP` (incl.
   `stxp wzr,…`, `w30,wzr` srcs) assert memory + status 0 after a
   matching `LDXP`, status 1 + unchanged memory with no load.
   Invalid words (`LDXP` with `Rs!=31` via `.inst 88600440…` recomputed
   per §4.1, `CASP` `Rt2!=31`, odd-`Rs` CASP, misaligned `LDXP` X-pair
   at `addr%16==8`) each in its own guest run: expect exit 126 and the
   `unsupported instruction` diagnostic. **This fixture fails on the
   working tree twice over** (`STXP` misdecoded as `CASP` corrupts the
   buffer; `CASP Rt2!=31` executes) — it is the regression core.
2. **Single-thread pair loop.** Inline-asm 128-bit increment
   (`ldaxp`/`add`+`adc`/`stlxp` retry, §3.4 shape) ×100k: exact total,
   no status leak (final status reg 0-path taken).
3. **False-success detector (the §2.3.1 bug).** Two guest threads,
   1000 rounds: both `LDAXP` the same pair, rendezvous on a host
   `pthread_mutex` barrier (import), both `STLXP` different desired
   values; assert exactly one status==0 per round and memory equals
   the winner's pair. Pre-fix monitor double-grants; this fails loudly.
4. **Contention exactness.** 4 guest threads × 20k `LDAXP/STLXP`
   increments of one guest `__int128` counter (carry into high word):
   final == 80000 exactly. Any lost update or torn pair shows here.
   Include a store-heavy variant (each iteration also `STR`s a private
   counter between load and store-exclusive): must still complete —
   the §2.3.4 livelock check that per-granule generations fix.
5. **Clearing rules.** (a) `LDXP; clrex; STXP` → status 1, no store;
   then `LDXP; STXP` → 0. (b) `LDXP`, imported host call (`printf` or a
   resolved import), `STXP` → status 1 (epoch), reload → 0. (c) Own
   plain `STR` to the reserved granule between `LDXP`/`STXP` → status 1;
   `STR` to a different granule → status 0.
6. **CAS interop.** Guest thread A in `LDAXP/STLXP` loop on a pair,
   thread B `CASPAL` (existing path) on the same pair: exact combined
   total (exercises §4.3.4 bump + shared `g_atomic_lock`).
7. **Sizes/edges.** W-pair at `addr%16==8` (crossing granule) under
   contention from (4) shape with W-pair loop: exact total (the
   `gen_hi` path). `LDXP wzr,wzr` then `STXP` succeeds (reservation
   from discarded loads). Hand-encoded `.inst` alias
   `stxp w0,w0,w1,[x2]` after `LDXP`: defined outcome = memory stored,
   `w0` == status 0.
8. **Regression.** `make test` green incl. `thread_test`, `neon_test`
   (SIMD store bump sites touched), and the working tree's existing
   atomic behaviour (spinlock/`LDADD` guests if present at land time).
   `grep g_store_gen src/tl.c` empty (§6.2 gate).

## 9. Risks and conscious divergences

- **Divergence: 09 §4 `Rt2==Rt+1`.** Superseded by §3.3 probes:
  pair-exclusive `Rt2` is explicit; only `CASP` implies successors.
  09 §3.3's own `LDXP X0,X2` sample already contradicted its §4 text.
- **Divergence: 09 §6.3 fast path.** Dropped (§6.7) — always-monitor is
  cost-equal under per-granule bumps and removes a thread-creation
  race from the correctness argument.
- **Behaviour change for singles:** size field (§6.4) and sandwich
  (§6.3) make some currently-"working" sequences fail-and-reload
  (e.g. mismatched-size `LDXR`→`STXR` that succeeded by accident).
  Correct loops reload on any status≠0, so this is safe; it is called
  out here so nobody "fixes" a fixture by loosening the check.
- **`DMB/DSB` still NOP** (§1): a guest doing `LDXP; DMB; plain STR`
  synchronisation relies on x86 TSO + SEQ_CST monitor ops, not on a
  fence instruction. Pre-existing posture from 09 §5.3/P1; revisit only
  with a litmus failure in hand.
- **Host-import 128-bit atomics** on a guest pair word (hardware
  `CASP` in an imported function) bypass `g_atomic_lock` and bump
  nothing: same accepted residual as 09 §5.5/§6.5. No target binary
  does this; if one surfaces, fix belongs in the host-call epoch, not
  here.
- **`svc_emulate` coverage** is currently 3 syscalls; the entry-point
  clear (§6.6) is placed so future syscalls inherit it. Any *new*
  guest→host transition added later must go through
  `host_call_dispatch` or `svc_emulate`, or explicitly clear
  `tl_excl_res` — checklist item 9.

## 10. Implementation checklist

1. Hoist monitor state (§6.1) beside `_Thread_local Cpu cpu`; delete
   block-local `tls_res_*`/`atomic_lock`; rename lock `g_atomic_lock`.
2. `wr_mem`: move bump after `memcpy`, per-granule over `[addr,addr+size)`
   (§6.2); delete `g_store_gen` and bumps at `STLR`/AMO sites → granule
   bumps; add success bumps: single `CAS`, `CASP` (§4.3.4), `STXR`,
   SIMD store sites.
3. Rewrite `o2==0&&o1==1` subtree: bit-31 split (§4), pair bodies
   (§5), CASP validation/guard (§4.3). Keep single/CAS/LDAR branches
   byte-identical except monitor calls.
4. Refactor single `LDXR/STXR` onto §6.3/§6.4 (sandwich, size,
   locked check, status-last already correct there).
5. `CLREX` carve-out before HINT NOP (§4.4) → `tl_excl_res.valid=0`.
6. `host_call_dispatch` first statement + `svc_emulate` entry:
   clear + epoch bump (§6.6).
7. Fixtures §8.1–8.7; wire into `make test`; §8.8 greps + regression.
8. `git diff` review: no `Makefile`, `host_call.s`, or loader changes;
   monitor comment block states the §6.5 residuals in one place.

Estimated diff: ~175 lines in `src/tl.c` plus fixtures.
