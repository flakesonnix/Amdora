# 09 — ARM64 Atomics: LDAR/STLR/LDXR/STXR/CAS/SWP/LDADD

Status: **Design + verified encodings** (no code changes in this doc).
Scope: the load/store exclusive, load-acquire/store-release, CAS, and
LSE atomic-memory-op instruction families as emitted by clang for
abseil/libuv/V8-style spinlocks, refcounts, and `std::atomic` code in
arm64 Mach-O guests. Owner area: `src/tl.c` decode dispatch + guest
memory helpers.

## 0. TL facts this design is anchored to (verified in `src/tl.c`)

- Host is **x86_64 macOS** (`Makefile`: `-arch x86_64`; `tl.c:2` "run
  arm64 Mach-O on Intel x86_64"). Guest is little-endian arm64. Host and
  guest endianness agree, so a guest address can be used directly as a
  host pointer for hardware atomics (see §5 caveats).
- Guest register state is `_Thread_local Cpu cpu` (`tl.c:164-167`);
  `get_reg(r,sf,use_sp)` / `set_reg(...)` implement ZR-vs-SP and
  32-bit zero-extension. Atomic handlers must use these, not raw
  `cpu.x[]`, except where noted.
- Guest threads already exist: `pthread_create` is intercepted
  (`tl.c:864ff`) and each guest thread runs `run_interp()` on its own
  host pthread (`guest_thread_entry`, `tl.c:1883ff`). There is no
  "single-threaded forever" mode to design for: the first
  `pthread_create` makes concurrent guest stores possible. But the
  common case (main thread only, `thread_test`-style binaries before
  any create) still matters for cost — see §6.3 fast path.
- All guest memory access goes through `rd_mem`/`wr_mem`
  (`tl.c:78-87`): plain `memcpy` wrapped in a `sigsetjmp` fault guard
  (`g_fault_armed` / `g_cur_pc`, exit 139 on fault). **Today atomics
  either trap or, worse, misdecode:**
  - Load/store exclusive class (`LDAR/STLR/LDXR/STXR/CAS*`): no handler
    exists; falls through to `undef` → `exit(126)` (`tl.c:1876-1878`).
  - Atomic-memory-ops class (`SWP*`, `LDADD*`…): bits `[29:24]=111000`
    match the generic load/store branch at `tl.c:1694`
    (`((insn>>24)&0x3F)==0x38`) and are **misdecoded as plain
    loads/stores** (e.g. `LDADDAL X0,X2,[X1]` = `F8E00022` currently
    executes as a sign-extending load). This is a silent-wrong-answer
    bug, not a loud trap. Atomic dispatch **must be inserted before
    `tl.c:1694`** (§3).
- Barriers are currently NOPs: the HINT-space check at `tl.c:1018`
  (`(insn&0xFFFFF000)==0xD5032000 || ==0xD5033000`) swallows
  `DMB/DSB/ISB/CLREX/YIELD`. `YIELD` as NOP is correct and important
  (spin loops use it; `sched_yield` goes to the host import). `DMB/DSB`
  as NOP is *almost* correct on an x86 host but needs a compiler fence
  once atomics exist (§5.3). `CLREX` as NOP becomes wrong once
  exclusives exist (§6.4).
- `testdata/thread_test.arm64` exists but uses host `pthread_mutex_*`
  imports, so it never executes a guest atomic instruction. Any binary
  whose headers inline `std::atomic` (abseil SpinLock fast path, V8
  `Mutex`/`AtomicSlot`, libuv-adjacent refcounts) dies today.

## 1. How encodings were verified

All sample words below were assembled with

```
clang -target arm64-apple-darwin -c s.s -o s.o
llvm-objdump -d s.o    # /Library/Developer/CommandLineTools/usr/bin/
```

(Apple clang 17.0.0; `clang -target arm64` accepted `-march` variants
too.) Compiler-codegen patterns in §2.3 were produced from a C11
`<stdatomic.h>` + `__atomic_*` + `__sync_*` sample compiled `-O2` for
`arm64-apple-darwin` (LSE on by default) and, as a control,
`aarch64-linux-gnu -march=armv8-a` (LSE off).

Conventions: `size=[31:30]` (`00`=1B/B, `01`=2B/H, `10`=4B/W, `11`=8B/X)
unless a family says otherwise; transfer width = `1<<size` bytes.
`Rn=[9:5]`, `Rt=[4:0]`. In **all** families here `Rn=31` means **SP**
(load/store class), never ZR. `Rt/Rs/Rt2=31` means ZR per-role (§4).
B/H/W forms operate on W registers and zero-extend results into the
64-bit register file (via `set_reg(rt,0,0,v)`); X forms use X registers.

## 2. What real code emits (priority evidence)

### 2.1 The spinlock idiom (clang `-O2`, `__atomic_exchange_n` acquire + relaxed spin + release store)

```
spin_lock:   SWPA   W9, W10, [X8]     ; B8A9810A  exchange 1, acquire
             CBZ    W10, done
@@:          LDR    W10, [X8]         ; relaxed spin (plain LDR is fine)
             CBNZ   W10, @@
             B      spin_lock
spin_unlock: STLR   WZR, [X8]         ; 889FFD1F  release-store 0
```

### 2.2 Verified clang codegen table (arm64-apple-darwin, `-O2`)

| C11 / builtin source | Emitted |
|---|---|
| `atomic_load(acquire)` | `LDAPR` (RCpc, ARMv8.3+, Apple default) |
| `atomic_load(seq_cst)`, `store(release)`, `store(seq_cst)` | `LDAR` / `STLR` |
| `atomic_exchange(acq_rel\|seq_cst)`, `__sync_lock_test_and_set` | `SWPAL` |
| `atomic_fetch_add(acq_rel\|seq_cst)`, `__sync_fetch_and_add` | `LDADDAL` |
| `atomic_fetch_sub(acquire)` | `LDADDA` with negated operand |
| `atomic_fetch_and(acq_rel)` | `LDCLRAL` with complemented operand |
| `atomic_compare_exchange_strong(seq_cst)` | `CASAL` |
| `atomic_compare_exchange_weak(acquire)` | `CASA` |
| `__sync_bool_compare_and_swap` | `CASAL` |
| `atomic_flag_test_and_set(acq_rel)` / `clear(release)` | `SWPALB` / `STLRB` |
| `__sync_lock_release` | `STLR WZR` |
| spinlock exchange(acquire) | `SWPA` + plain `LDR` spin + `STLR WZR` unlock |

Control build (`-march=armv8-a`, no LSE): `LDAR/STLR` still used, but
CAS/fetch-add fall back to `LDXR/STXR` retry loops. Apple-target
binaries (everything TL runs) get LSE+RCpc from Xcode clang by
default, so **P0 is the LSE set; exclusives are the fallback for
pre-LSE/baseline builds and hand-written asm** — but a baseline-built
abseil/V8 is exactly the kind of thing that would otherwise run
fine on real Apple Silicon and die here, so exclusives are P1, not
optional.

### 2.3 Where each family shows up in the target libraries

- **abseil**: `SpinLock` fast path is an atomic exchange + spin +
  release store (above shape); refcount/atomic-increment helpers are
  `fetch_add` → `LDADDAL`. Contended path leaves to futex/`pthread`
  imports (host calls, already handled; guest atomics are only the
  fast path, so a trap kills the binary before any futex call).
- **libuv**: `uv_mutex` is pthread-backed (host imports), but
  inlined header atomics/refcounts in linked code use
  `LDADD`/`CAS`/`SWP` the same way; libuv's own spin-then-futex
  mutex pattern is exchange-acquire + `STLR` release.
- **V8**: `base::Mutex`/`SpinLock`, `AtomicSlot`, `std::atomic`
  counters and CAS loops → `SWPAL`, `LDADDAL`, `CASAL`, `LDAR`/`STLR`;
  128-bit slots are the one place `CASP` can appear (hence P2, §7).

## 3. Encoding classes and dispatch

Two classes, both disjoint from everything already decoded **provided
they are checked before `tl.c:1694`**. Check order recommendation:

```
1. Class EXCL  (existing HINT check at tl.c:1018 stays first, but
                CLREX+DMB get special handling, §6.4/§5.3)
2. Class AMO   (before generic ld/st at tl.c:1694; disjoint from the
                SIMD ld/st checks at tl.c:1612-1693 by bits[29:24])
3. existing generic ld/st (tl.c:1694)
```

### 3.1 Class EXCL — load/store exclusive, LDAR/STLR, CAS, CASP

```
31 30 29     24 23 22 21 20     16 15 14        10 9     5 4     0
size  001000  o2  L  o1  Rs[20:16] o0 Rt2[14:10]   Rn       Rt
```

- Match: `(insn>>24)&0x3F == 0x08` (bits `[29:24]=001000`).
- Fields: `o2=[23]`, `L=[22]`, `o1=[21]`, `Rs=[20:16]`, `o0=[15]`,
  `Rt2=[14:10]`.
- Sub-decoding (all verified against the assembler):

| o2 | L | o1 | o0 | Rs | Rt2 | Family | Notes |
|---|---|---|---|---|---|---|---|
| 0 | 1 | 0 | 0 | – | 11111 | `LDXR<sz>` | load-exclusive, relaxed |
| 0 | 1 | 0 | 1 | – | 11111 | `LDAXR<sz>` | + acquire |
| 0 | 0 | 0 | 0 | status | 11111 | `STXR<sz>` | store-exclusive, status→Rs |
| 0 | 0 | 0 | 1 | status | 11111 | `STLXR<sz>` | + release |
| 0 | 1 | 1 | 0/1 | 11111 | Rt+1 | `LDXP`/`LDAXP` | pair; `size[30]`=pair width (0=W/8B, 1=X/16B), bit31=1 |
| 0 | 0 | 1 | 0/1 | status | src2 | `STXP`/`STLXP` | pair store; Rt=src1, Rt2=src2 |
| 1 | 1 | 0 | 1 | 11111 | 11111 | `LDAR<sz>` | load-acquire (also seq_cst load) |
| 1 | 0 | 0 | 1 | 11111 | 11111 | `STLR<sz>` | store-release (also seq_cst store) |
| 1 | 1 | 1 | Lbit | expected | 11111 | `CAS<sz>` variants | bit22 = **A** (acquire), bit15 = **L** (release) |
| 0 | A | 1 | Lbit | expLo | 11111 | `CASP` variants | bit31=0, bit30 = pair sz; bit22=A, bit15=L |

  CASP vs pair-exclusive is disambiguated **only** by bit31 (CASP
  bit31=0, exclusive-pair bit31=1) — get this wrong and `CASP` looks
  like `STXP`. `CAS` o2=1+o1=1 is distinct from `LDAR` (o1=0).
  Anything in this class not matching a row (e.g. `LDAR` with
  `Rs!=11111`, pair with `Rt2!=Rt+1` on loads) → `undef` (exit 126),
  never approximate.
- A/L in CAS/CASP: **bit22 is A, bit15 is L** (empirically: `CASAB`
  sets bit22, `CASLB` sets bit15, `CASALB` sets both). Do not assume
  bit21 participates; bit21 is the fixed `o1=1` here.

### 3.2 Class AMO — atomic memory operations (SWP, LDADD…, LDAPR)

```
31 30 29     24 23 22 21 20     16 15        12 11 10 9     5 4     0
size  111000  A   R   1   Rs[20:16] opc[15:12]   00   Rn       Rt
```

- Match: bits `[29:24]=111000` **and** `[21]=1` **and** `[11:10]=00`.
  The `[11:10]=00` condition is load-bearing: register-offset
  `LDR/STR` shares `[29:24]=111000,[21]=1` but has `[11:10]=10`;
  unscaled `LDR/STR` has `[21]=0`. Without it this class eats
  register-offset loads.
- Fields: `A=[23]` (acquire), `R=[22]` (release), `Rs=[20:16]`
  (source operand), `opc=[15:12]`, `Rt=[4:0]` (destination, receives
  the *old* memory value).

| opc[15:12] | Operation | Old→Rt, new value computed from Rs |
|---|---|---|
| `0000` | `LDADD` | `mem + Rs` (wrapping, at transfer width) |
| `0001` | `LDCLR` | `mem & ~Rs` |
| `0010` | `LDEOR` | `mem ^ Rs` |
| `0011` | `LDSET` | `mem \| Rs` |
| `0100` | `LDSMAX` | `max_signed(mem, Rs)` |
| `0101` | `LDSMIN` | `min_signed(mem, Rs)` |
| `0110` | `LDUMAX` | `max_unsigned(mem, Rs)` |
| `0111` | `LDUMIN` | `min_unsigned(mem, Rs)` |
| `1000` | `SWP` | `mem := Rs` (plain swap) |
| `1100` | `LDAPR` | load only; requires `Rs=11111`, `A=1,R=0` (RCpc acquire) |

  Equivalently `[15]=o3,[14:12]=opc` with `SWP` = o3:opc `1:000` and
  `LDADD…LDUMIN` = `0:000…111`; the 4-bit-column presentation above
  is what the samples show and needs no o3 special case.
- `ST<OP>` mnemonics (`STADD`, `STCLR`, …) are the **same encoding
  with `Rt=11111`** (old value discarded) — no separate case; the
  general handler writes old→Rt and `set_reg(31,…)` discards it.
- Suffixes: `A` bit = acquire, `R` bit = release →
  `LDADD` (relaxed), `LDADDA`, `LDADDL`, `LDADDAL`; same for `SWP*`.
  Note the assembler spells acquire-only `SWPA` (bit23=1,bit22=0).

### 3.3 Verified sample encodings (assembled, `Rn=X1` unless noted)

From `clang -target arm64-apple-darwin` (Rt=dest/observed, Rs=source
as per each syntax; `w0/w2` in operands below):

| Instruction | Encoding(s) |
|---|---|
| `LDARB/H/W/X W0,[X1]` | `08DFFC20 48DFFC20 88DFFC20 C8DFFC20` |
| `STLRB/H/W/X W2,[X1]` | `089FFC22 489FFC22 889FFC22 C89FFC22` |
| `LDAPRB/W/X W0,[X1]` | `38BFC020 B8BFC020 F8BFC020` |
| `LDXR B/H/W/X` | `085F7C20 485F7C20 885F7C20 C85F7C20` |
| `LDAXR B/H/W/X` | `085FFC20 485FFC20 885FFC20 C85FFC20` |
| `STXR B/H/W/X (Ws=W3,Rt=W2)` | `08037C22 48037C22 88037C22 C8037C22` |
| `STLXR` | `0803FC22 4803FC22 8803FC22 C803FC22` |
| `LDXP W0,W1,[X2]` / `LDXP X0,X2,[X1]` | `887F0440` / `C87F0820` |
| `LDAXP` | `C87F8820` |
| `STXP W3,W0,W1,[X2]` / X pair | `88230440` / `C8230820` |
| `STLXP` | `88238440` / `C8238820` |
| `CAS B/H/W/X (Rs=W0,Rt=W2)` | `08A07C22 48A07C22 88A07C22 C8A07C22` |
| `CASAB` / `CASLB` / `CASALB` | `08E07C22` / `08A0FC22` / `08E0FC22` |
| `CASAL X` | `C8E0FC22` |
| `CASP W0,W1,W2,W3,[X4]` / X pair | `08207C82` / `48207C82` |
| `CASPA/CASPL/CASPAL` (X) | `48607CA2 4820FCA2 4860FCA2` (sample Rn=X5) |
| `SWPB/H/W/X (Rs=W0,Rt=W2)` | `38208022 78208022 B8208022 F8208022` |
| `SWPAB` / `SWPALB` | `38A08022` / `38E08022` |
| `SWPA/SWPL/SWPAL X` | `F8A08022 F8608022 F8E08022` |
| `LDADD B/H/W/X` | `38200022 78200022 B8200022 F8200022` |
| `LDADDAL X` / `LDADDA X` / `LDADDL X` | `F8E00022` / `F8A00022` / `F8600022` |
| `LDCLRB LDEORB LDSETB` | `38201022 38202022 38203022` |
| `LDSMAXB LDSMINB LDUMAXB LDUMINB` | `38204022 38205022 38206022 38207022` |
| `STADDB W2,[X1]` / `STADD X2,[X1]` | `3822003F` / `F822003F` (Rt=31 alias) |
| `STLR WZR,[X1]` (unlock) | `889FFC3F` (B form `089FFD1F` in codegen) |
| `CLREX / DMB ISH / DSB ISH / ISB` | `D5033F5F / D5033BBF / D5033B9F / D5033FDF` |

## 4. Semantics to implement (per instruction, interpreter-level)

Snapshot **all** source registers before touching memory (guests do
emit `Rs==Rt` in CAS/SWP codegen — e.g. `SWPAL W0,W0,[X8]` in §2.2 —
and semantics are defined on the pre-values):

- **LDAR/LDAPR**: `Rt := zero_extend(mem[addr,sz])`. No writeback.
  `addr = get_reg(Rn,1,1)` (SP if Rn=31). Alignment: `addr%sz==0`
  required, else loud `undef`-style fault (§5.4).
- **STLR**: `mem[addr,sz] := low(sz, Rt)` (Rt=31 stores 0 — the
  unlock idiom). No status.
- **LDXR/LDAXR**: as LDAR, plus establish a reservation
  (§6.2). `Rt2` must be 11111 (single).
- **STXR/STLXR**: if reservation valid and matches `(addr,sz)`:
  `mem := Rt`, `Rs := 0`; else no store, `Rs := 1`. Either way the
  own reservation is consumed/cleared (§6.2). `Rs` is a W register
  (zero-extended 0/1).
- **LDXP/LDAXP, STXP/STLXP**: pair forms; load Rt and Rt+1
  (must be consecutive, Rt even not required by hardware but
  assembler enforces even/odd — decoder requires `Rt2==Rt+1` for
  loads, `Rs` even+status semantics as single). Transfer is
  8B (W pair) or 16B (X pair), naturally aligned. STXP stores Rt
  at `addr`, Rt2 at `addr+elem`.
- **CAS<sz>**: `old := mem[addr,sz]`; if `old == low(sz,Rs)` then
  `mem := low(sz,Rt)`; **always** `Rs := zero_extend(old)` — success
  is detected by the guest comparing Rs against its expected copy
  (that's exactly what the §2.2 codegen `CMP/CSET` does). Rt=31:
  desired value is 0, observed write discarded, store still happens
  on match. Rs=31: expected is 0.
- **CASP**: as CAS on a pair: expected = (Rs,Rs+1), desired =
  (Rt,Rt+1), both pairs must be even/odd consecutive, observed pair
  written back to (Rs,Rs+1) unconditionally. Element width from
  bit30 (0→4B+4B, 1→8B+8B). Alignment 8B/16B respectively.
- **SWP**: `old := mem`; `mem := low(sz,Rs)`; `Rt := zero_extend(old)`.
- **LD<OP>**: `old := mem`; `Rt := zero_extend(old)`;
  `mem := apply(opc, old, low(sz,Rs))` at transfer width, wrapping.
  Signed ops sign-extend both operands from `sz` bits before
  comparing. `ST<OP>` is this with Rt=31.
- **No instruction in this set touches NZCV.** (The status result of
  STXR goes to Rs, not flags — a common misimplementation.)
- **No writeback addressing** in any atomic form; `[Xn]` only.
  (Exclusive/atomic encodings have no imm/pre/post variants —
  anything else in the class space is `undef`.)

## 5. Host implementation (x86_64 host ← arm64 guest)

### 5.1 Use host hardware atomics, not an interpreter lock

Guest addresses are host pointers (identity-mapped regions plus
host-heap pointers handed back to the guest, `tl.c:73-87` comment).
On x86_64, `__atomic_*` builtins on `(void*)(uintptr_t)addr` lower to
`LOCK`-prefixed instructions / SSE moves that are **hardware-coherent
with host code touching the same word** — crucial because imported
host functions (`pthread_mutex_lock`, `pthread_once` control word
`tl.c:816ff`, any host `std::atomic` in a resolved import) can manipulate
guest memory between guest instructions, and an interpreter-side
mutex would not exclude them. A global interpreter lock around RMWs
would also be a convoy in front of every atomic op. So:

```
size 1 -> uint8_t*   __atomic_load_n / _store_n / _exchange_n /
size 2 -> uint16_t*  __atomic_fetch_add|sub|and|or|xor_n /
size 4 -> uint32_t*  __atomic_compare_exchange_n
size 8 -> uint64_t*
```

dispatch per size is mechanical; the interpreter's ~50–100× slowdown
makes the LOCK cost irrelevant. Implementation gate: confirm the
built `tl` binary contains no `__atomic_*` libcalls for 1/2-byte ops
on macOS/x86_64 (if a libcall appears, fall back to the §6.5 mutex
for that width only — check with `nm tl | grep atomic` at
implementation time; `Makefile` has no `-mcx16`/libatomic flags).

Op mapping (guest order bits → host order):

| Guest | Host `__atomic` order | Notes |
|---|---|---|
| relaxed (`A=0,R=0`, bare `CAS/SWP/LDADD`) | `__ATOMIC_RELAXED` | LOCK op on x86 is a full fence anyway (stronger, safe) |
| acquire (`A=1`: LDAPR, CASA, SWPA, LDADDA) | `__ATOMIC_ACQUIRE` | CAS failure order = acquire if A |
| release (`R=1`/L bit: CASL, SWPL, LDADDL) | `__ATOMIC_RELEASE` | |
| acq+rel (`CASAL/SWPAL/LDADDAL`, seq_cst from C11) | `__ATOMIC_ACQ_REL` (success) | |
| `LDAR` | `__ATOMIC_SEQ_CST` load (see §5.2) | |
| `STLR` | `__ATOMIC_SEQ_CST` store (see §5.2) | |
| `LDAXR` / `STLXR` | acquire load / release store + monitor | §6 |

`LDCLRAL` = `__atomic_fetch_and_n(p, ~Rs_masked, ord)`;
`LDSET` = fetch_or; `LDEOR` = fetch_xor; `LDADD` = fetch_add
(`fetch_sub` never needed — compilers negate for guest SUB).
`LDSMAX/LDSMIN/LDUMAX/LDUMIN`: loop on
`__atomic_compare_exchange_n` (read old, compute candidate, CAS,
retry) — or `__atomic_fetch_max/min` if the toolchain provides it
for the width; the CAS loop is portable and these ops are rare.
CAS: `__atomic_compare_exchange_n(p,&expected,desired,false,succ,fail)`
with `succ` from A/L above, `fail = A?ACQUIRE:RELAXED`; write the
(possibly updated) `expected` back to Rs afterwards (§4).

### 5.2 Why LDAR/STLR map to SEQ_CST, not ACQUIRE/RELEASE

clang lowers C11 seq_cst loads/stores to bare `LDAR`/`STLR` (§2.2).
Mapping them to host acquire/release would reproduce the ARM
encoding faithfully, but the *source-level* contract those guests
were compiled against is seq_cst. The store-buffering litmus
(`STLR x=1; LDAR y` ‖ `STLR y=1; LDAR x` both reading 0) is forbidden
for seq_cst but observable with pure release-store/acquire-load.
On the x86 host, `__ATOMIC_SEQ_CST` store costs an `XCHG` — fine at
interpreter speeds — and seq_cst load is a plain `MOV` + compiler
fence. Mapping LDAR/STLR→SEQ_CST is strictly stronger than the
guest encoding requires, and no correct C11 program can depend on
an outcome being *weakly* observable. (DMB-based old-style code gets
its ordering from §5.3, not from this.) RMW A/L forms keep their
exact orders: their LOCK op is already a full fence on x86.

### 5.3 DMB/DSB/ISB/CLREX handling

Current HINT NOP (`tl.c:1018`) must be split, checked **before** the
generic hint NOP:

- `DMB <opt>` (`D5033xBF` family) and `DSB` (`D5033x9F`-family):
  emit `__atomic_thread_fence(__ATOMIC_SEQ_CST)` and continue.
  Rationale: guest code using `DMB` + plain `LDR/STR` for sync needs
  a *compiler* fence in the interpreter (plain `memcpy` accesses can
  be reordered/sunk by the host compiler around each other); on
  x86 TSO no hardware fence is needed for guest-visible memory
  (no device/MMIO guest memory exists). Fence cost is paid only
  when a barrier executes.
- `ISB`: true NOP (no guest pipeline to flush).
- `CLREX` (`(insn & 0xFFFFF0FF)==0xD503305F`, CRm field [11:8] varies):
  clear this thread's exclusive reservation (§6.4). Currently
  silently NOPped — must special-case before the generic hint NOP.
- `YIELD` and other HINTs: NOP as today.

### 5.4 Faults, alignment, and the `rd_mem` guard pattern

Every host atomic dereferences a guest address directly, so it must
run under the same fault guard as `rd_mem`/`wr_mem` (`tl.c:78-87`):
set `g_fault_armed=1` (with `g_cur_pc` already set by the dispatch
loop), perform the op, clear. On fault the existing handler
longjmps and the helper prints/exits 139 — reuse that shape in new
`tl_atomic_*` helpers rather than open-coding. A `sigsetjmp` per
atomic op mirrors existing per-access cost; do not try to optimize
until profiling says so.

Alignment: ARM requires natural alignment for all of these
(and 8/16B for pairs). x86 tolerates unaligned atomics by splitting
the LOCK across cache lines — silently non-atomic and wrong.
Rule: `addr % sz != 0` (or pair alignment) → loud fatal with the
§7.3-style diagnostic (insn word + pc, exit 139/126), never a
best-effort access. These faults are guest bugs; real spinlock code
is always naturally aligned.

### 5.5 CASP (128-bit): mutex fallback, P2

`Makefile` builds `-arch x86_64` with **no `-mcx16`**; a
`__int128` `__atomic_compare_exchange_n` would pull a libcall that
may not link under macOS libSystem. The host CPU does have CX16
(verified: `machdep.cpu.features` includes CX16), but do not depend
on it in v1: implement CASP under a dedicated host mutex
(`g_casp_lock`): lock, `memcmp` 16B (or 8B) against expected pair,
store desired on match, snapshot observed pair, unlock, write back
to Rs/Rs+1. Add a seq_cst fence inside. This interoperates
correctly with all interpreter-side accesses; the only unprotected
actor is host-imported code doing a hardware 128-bit atomic on the
same word, which does not occur in the target binaries. Pair
exclusives (§6) can share code shape but keep separate semantics.

## 6. Exclusives: LDXR/STXR monitor

`LDXR/STXR` is the one family whose semantics cannot be reduced to a
single host operation, because the load and store are separate
guest instructions — possibly thousands of interpreter iterations
apart, with host calls in between.

### 6.1 What must be true

Two concurrent guest threads must not both succeed with overlapping
reservations (that breaks every LL/SC spinlock/CAS loop).
Spurious failure is always permitted by the ARM architecture;
false success is not. A guest program with no data races (the only
kind whose behavior is defined) never has a *plain* store racing an
exclusive sequence, so the monitor only needs to be exact for
interpreter-mediated stores: any guest store (`STR/STLR/SWP/LD*/CAS`
success/STXR success) to the reserved granule must invalidate other
threads' reservations.

### 6.2 Monitor design

Per-guest-thread (in `_Thread_local` next to `Cpu`, `tl.c:165`):

```c
typedef struct { uint64_t addr; int size; uint64_t gen; uint64_t epoch; int valid; } TlExcl;
static _Thread_local TlExcl tl_excl;      /* one outstanding reservation per thread is
                                             enough: a second LDXR replaces the first */
```

Global state:

```c
static _Atomic uint64_t tl_granule_gen[1<<18];  /* 2 MiB; index = (addr>>4) & ((1<<18)-1) */
static _Atomic uint64_t tl_hostcall_epoch;      /* bumped on every host-call dispatch */
static pthread_mutex_t   g_excl_lock;           /* STXR check+store critical section */
```

Granule = 16 bytes (`addr>>4`). Hash/modulo collisions only merge
granules → spurious STXR failures, never false success, so a fixed
table is safe. Protocol:

- **Any guest store** (in the ld/st handler and every atomic
  handler, after the store): `__atomic_fetch_add(&tl_granule_gen[idx],1,__ATOMIC_SEQ_CST)`.
  (`STR`, `STLR`, successful CAS/SWP/LD*/STXR; not loads.)
- **LDXR/LDAXR** (and pair): `gen1 = load(gen)`; `v = load(mem)`;
  `gen2 = load(gen)`; record `{addr,size,gen2,epoch}` with
  `valid = (gen1==gen2)` — a store racing the load itself is caught
  by the gen change and yields a reservation that will fail.
  (Load order acquire via §5 mapping; the seq_cst gen ops pin the
  compiler.)
- **STXR/STLXR**: if `!valid || addr/size mismatch || epoch != current
  epoch` → `Rs=1`, clear, no store. Else take `g_excl_lock`,
  re-read `gen`; if unchanged: store, bump gen, `Rs=0`; else
  `Rs=1`. Unlock, clear own reservation either way.
- The mutex closes the exploitable race (two STXR threads both
  passing the check): under the lock, check+store+bump is atomic
  w.r.t. other STXR threads, and their bumps invalidate everyone
  else's recorded gen. A plain `STR` from another thread does not
  take the lock; its pre/post bump makes the window "STR stores
  between STXR's check and STXR's store" observable only as a
  lost update in a program that already has a data race on that
  word (UB in guest C11; ARM itself does not define that program).
  Documented residual risk, acceptable for v1 (§6.5).
- **Host calls**: `host_call_dispatch` (`tl.c:817`) bumps
  `tl_hostcall_epoch` and clears the calling thread's reservation
  on entry. Rationale: host libc code may store to the reserved
  word without bumping any granule gen; forcing failure is safe
  (guest loops reload) and correct. This also covers
  `svc_emulate` boundaries and the `pthread_create` case in §6.3.

### 6.3 Single-guest-thread fast path

When exactly one guest interpreter thread has ever run
(`tl_guest_threads_created==0`, a plain counter bumped in the
`pthread_create` intercept before the host thread starts),
reservations cannot be stolen by another *guest* thread:

- `LDXR` records addr/size only; `STXR` succeeds iff addr/size match
  the thread's own reservation (still cleared by host calls, §6.2 —
  the one remaining actor is host-imported code).
- Skip granule bumps on stores entirely.
- The gate is monotonic: once a second guest thread exists, never
  go back. A thread created *between* a main-thread `LDXR` and its
  `STXR` goes through `host_call_dispatch` (epoch bump) → the
  in-flight reservation fails safe. So the fast path needs no
  locking.

This is also the right semantic reading of "single-threaded guest
atomicity": with one thread, atomics are just their sequential
semantics (§4) — plain `rd_mem`/`wr_mem` arithmetic would even
work — but §5's host-atomic implementation costs nothing extra at
interpreter speeds and avoids two code paths for every RMW. Use
host atomics unconditionally; use the fast path only to skip the
monitor bookkeeping.

### 6.4 Reservation lifecycle (clear on)

Successful or failed `STXR/STLXR/STXP/STLXP` attempt; `CLREX`;
any host call / SVC dispatch; a new `LDXR` (replaces); guest fault
exit (process dies anyway). Deliberately **not** cleared by other
guest instructions (a load-exclusive is allowed to survive
arbitrary arithmetic between LDXR and STXR — CAS loops depend on
exactly that).

### 6.5 Residual risks (accepted, documented)

- Plain guest `STR` racing an exclusive sequence (data-race UB in
  the guest; §6.2 window). Host-imported code storing to the word:
  covered by epoch invalidation for the *calling* thread's
  reservation; another guest thread inside a host call while this
  thread is between LDXR/STXR — its stores bump no gen, so this
  thread's STXR may succeed over them. Same UB argument applies
  (host call = guest-visible race on that word). Note it, move on.
- Loader/relocation writes via `wr_mem` before threads exist:
  not instrumented (no reservations can exist yet).
- `in_regions` (`tl.c:69`) already reads `g_regions` without its
  lock on the fast path — a pre-existing race outside this doc's
  scope; atomics work does not make it worse.

## 7. Priority order

| P | Item | Why |
|---|---|---|
| **P0** | Dispatch placement fix + Class AMO (`SWP*`, `LDADD*` all opc, `LDAPR`) and Class EXCL `LDAR/STLR` — all sizes | Fixes the silent misdecode at `tl.c:1694`; every clang-built spinlock/exchange/refcount/CAS fast path (§2.2) needs these. `LDAPR` is P0 not P2 because Apple-target clang emits it for *every* acquire load. |
| **P0** | `CAS` single (all A/L) via `__atomic_compare_exchange_n` | `CASAL/CASA` is the default CAS lowering on target binaries. |
| **P1** | `LDXR/STXR/LDAXR/STLXR` single + monitor (§6), `CLREX` special-case, `DMB/DSB` compiler fence (§5.3) | Pre-LSE/baseline builds and hand asm (§2.2 control build) are *only* exclusives; without P1 those binaries trap at their first CAS loop. Fence/CLREX are one-line companions. |
| **P2** | `LDXP/STXP/LDAXP/STLXP` pairs (share monitor) + `CASP` (mutex, §5.5) | Rare in spinlocks; V8 128-bit slots are the realistic source. Decoder cost is small once P1 exists, but host implementation is the most delicate piece. |
| **P3** | Hardening: make plain guest `LDR/STR` relaxed-atomic in multi-thread mode (avoid compiler-visible data races on guest words vs host imports); `__atomic_fetch_max/min` fast paths | Correctness polish, not a blocker: today plain accesses via `memcpy`+`sigsetjmp` are de-facto barriers per instruction. Revisit if a litmus failure appears. |

Sequencing note: P0 items share one helper layer (`tl_atomic_load/store/rmw`
by size+order, §5.1) — implement the helpers once, then AMO and
LDAR/STLR/CAS are table entries. Do not ship a mutex-only RMW
implementation even as a stepping stone: §5.1's host-import
interoperability argument is the whole point, and the builtins are
not harder.

## 8. Testing (proposed; no test files created by this doc)

Follow the existing `tests-src/` + `Makefile guest-tests` pattern
(compile `-target arm64-apple-macosx13.0`, run under `tl-run`):

1. **Decode vectors**: table of the §3.3 sample words executed in a
   nostdlib guest (or via a decode-only harness) — each must land in
   the right family with the right size/order bits. Guards the
   `tl.c:1694` collision specifically (`LDADDAL` must not load).
2. **Single-thread smoke**: `atomic_flag` spinlock + `__atomic_fetch_add`
   counter + CAS-loop increment, exact totals, run to completion —
   this alone would have caught today's `undef`/misdecode.
3. **Lost-update detector**: extend the `thread_test.c` shape —
   4 guest threads × 50k `__atomic_fetch_add` (relaxed) on one
   guest counter, exact total 200000. Non-atomic RMW fails this
   loudly; host-lock-only RMW passes here but see (5).
4. **Contention spinlock**: exchange-acquire/`STLR` spinlock
   (`SWPA`+`LDR` spin, §2.1) protecting a counter from 4 guest
   threads, exact total. Double-acquire (false STXR success in
   fallback builds) corrupts the total.
5. **Exclusives**: hand-asm `LDXR/STXR` loop increment and a
   baseline-build (`-march=armv8-a` via targeting
   `aarch64-linux-gnu` is *not* runnable — instead compile the same
   C with `__atomic` builtins + `-mno-lse` equivalents as the
   toolchain allows, or inline asm LL/SC loop) counter under
   contention; verify no double-success under (4)'s shape with
   exclusives substituted.
6. **Sizes**: packed byte/half fields: `LDADDH` counter in a struct
   beside a `STLRB` lock byte; adjacent-field corruption check.
7. **Host-import interop**: guest counter incremented both by guest
   `LDADD` and by a host-imported function doing a host atomic on
   the same guest word (the §5.1 scenario) — exact total.
8. **Regression**: existing `make test` incl. `thread_test` must
   stay green (mutex path untouched; new dispatch before
   `tl.c:1694` must not swallow register-offset or SIMD accesses —
   `neon_test`/`float_test` cover part of this).

Litmus (store-buffering with seq_cst ops, §5.2) as a stretch test
if a second guest-thread harness makes it deterministic enough to
be worth gating on; do not gate P0 on it.

## 9. Explicitly out of scope / reject loud

- `LDAPR` with `Rs!=11111`; any Class EXCL word not matching a §3.1
  row; Class AMO with `[11:10]!=00` (that's register-offset ld/st,
  handled by the existing path); unaligned atomic/pair addresses
  (§5.4); big-endian guest words (Mach-O arm64 is LE; a BE encoding
  here is a corrupt binary, not a feature to add).
- ARMv8.4+/`FEAT_LSRA`/`FEAT_LSE2` extensions beyond this doc
  (e.g. `LDCLRA` RCpc variants share the AMO class and will decode
  by the same table if emitted by newer guest toolchains — the
  A/R bits already cover the semantics; `LDP`-atomic and
  `STADD`-family 64-bit CASP relaxation are **not** covered).
- SWP/CAS on SIMD registers (the `V=1` forms share `[29:24]` space
  with bit26 set — §3.2 match requires bit26=0 as part of `111000`;
  ASIMD atomics remain `undef` per current policy).

## Appendix — host-call and dispatch touch points (implementation checklist)

| Location | Change |
|---|---|
| before `tl.c:1694` | Class AMO + Class EXCL dispatch (§3); this ordering is the P0 bug fix |
| `tl.c:1018` HINT check | carve out `CLREX` (clear reservation) and `DMB/DSB` (seq_cst fence) first |
| `rd_mem/wr_mem` (`tl.c:78`) | add `tl_atomic_*` siblings under the same fault guard (§5.4); store-side granule bump hook (§6.2) in guest ld/st + atomic paths only |
| `Cpu` (`tl.c:164`) | add `TlExcl tl_excl` reservation state (`_Thread_local` already) |
| `host_call_dispatch` (`tl.c:817`) | epoch bump + clear calling thread reservation (§6.2) |
| `pthread_create` intercept (`tl.c:864`) | set `tl_guest_threads_created` before starting host thread (§6.3 gate) |
| `Makefile` | no flag changes for P0/P1; CASP is mutex-based so no `-mcx16` (§5.5) |
