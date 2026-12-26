# 36 — Blocks runtime implementation spec: guest `_Block_copy` emulation in the interpreter + host block clones with trampoline invoke

| | |
|---|---|
| Agent | 36/50 — guest blocks runtime spec |
| Owns | The buildable design for blocks end-to-end inside `tl`: (1) emulation of the guest BlocksRuntime imports in the interpreter (`_Block_copy`, `_Block_release`, `_Block_object_assign`, `_Block_object_dispose`), (2) `_NSConcrete*Block` data-symbol binding, (3) the nestable-interpreter refactor it forces, (4) host-mirror ("clone") construction with a generic x86_64 capture stub + C marshaling core, (5) the registry/pairing invariants, (6) GCD test-driver rows as transport consumers. **Not owned:** queue/pump semantics and `dispatch_main` (→ `agents-app/23-gcd.md`), ObjC block-only APIs (→ ObjC bridge specs), guest-defined ObjC class registration (→ `agents-app/07/08`). |
| Inputs | `agents-app/22-blocks.md` (the design this spec implements; § references below are to it unless named otherwise), `agents-app/23-gcd.md` §2/§4 (why blind forwarding fails, proxy model), `src/tl.c` (verified line refs in §1), `src/host_call.s`, `src/trampoline.h` (spec artifact — see §1 divergence note), SDK `Block.h`, compiler-rt `Block_private.h` (constants to pin, §2) |
| Output | This spec. No code in this diff. Build order §10, acceptance gates §9 are the contract for the implementer. |

**Decision in one paragraph:** implement in three dependency-ordered layers, landmine first.
**Layer 1 (correctness, independent of GCD):** intercept the four BlocksRuntime
imports in `host_call_dispatch()` and bind `_NSConcrete*Block` as TL-owned guest
data cells, so a guest block is copied/released *as guest memory with guest code
running the copy/dispose helpers in the interpreter* — never blind-forwarded to
the host runtime, which today corrupts silently (22 §2, §4.2).
**Layer 2 (engine):** make the interpreter nestable — `run_interp_until(sentinel)`
plus a generalized `tl_guest_call()` (any arg count, FP regs, reentrant stacks) —
generalizing, not reusing, today's `run_guest_fn2`.
**Layer 3 (host crossing):** for each catalogued host API, materialize a stable
guest **heap** block (Layer 1), then mirror it into a genuine host heap block:
host `isa`, host descriptor clone whose helpers are host stubs, `invoke` =
generic asm capture stub that marshals SysV→AAPCS64 per a per-API `TlBlockSig`
and *interprets the original guest block* on whatever host thread calls it.
Where an `_f` sibling exists, transport the same `TlGuestBlockRef` as the `_f`
context instead of a mirror (22 §9.2) — the spec implements both transports
over one registry. Anything block-shaped reaching an uncatalogued API fails
loudly at the boundary (exit 126), never inside host code.

---

## 1. What exists today (verified in source, working tree at writing)

Re-grep before implementing: the import/dispatch block is a known conflict zone
(cf. `agents-next/30` baseline note). Line numbers are this working tree.

| Fact | Evidence |
|---|---|
| **Zero block support.** No `_Block_*`, `_NSConcrete*`, `dispatch_*`, or `block_invoke` symbol anywhere in `src/`. | `grep` over `src/tl.c`, `host_call.s`, headers: no matches |
| Blind-forward landmine is live: `_Block_copy` etc. resolve via `dlsym` to host fns and fall through `host_call_dispatch()` generic path to `tl_host_call(fn, a0..a5, …)` (`tl.c:1204`). Host runtime then calls guest arm64 copy helper as x86_64 / writes host refcount encoding into guest block (22 §2). | `resolve_symbol` `tl.c:202`; generic fallthrough `tl.c:1186-1207` |
| `_NSConcrete*Block` import today resolves to the **host** array address via `dlsym` (same path). Guest `isa` values point into host shared cache — workable for guest-only compares, unclassifiable by us, and indistinguishable from host-origin blocks. | `resolve_symbol` host branch `tl.c:231-241` |
| All bind paths funnel through `resolve_symbol`: chained fixups import table (`tl.c:488`), classic bind streams (`tl.c:445-448`, eager — lazy binds are applied at load, there is no lazy resolver), indirect fallback (`tl.c:549`). One hook point covers all three. | `apply_chained`, `apply_bind_stream`, `apply_indirect_fallback` |
| Guest-defined symbols win over host (`guest_sym_lookup`, `tl.c:210-216`, checked before `dlsym`). Embedded-runtime `_NSConcrete*` (§3.5 of 22) therefore already bind to guest addresses — the data hook must sit *after* this check. | `tl.c:210-216` |
| CPU state is `typedef struct Cpu { x[31]; sp; pc; N,Z,C,V; v[32][2]; }`, one `_Thread_local Cpu cpu` (`tl.c:262-263`). `trampoline.h`'s `TlCpu` (x/sp/pc only) is a spec artifact, **not** the live struct — implementations use `Cpu`; do not silently adopt `TlCpu`. | `tl.c:262-263` vs `trampoline.h:64-68` |
| `run_interp(void)` (`tl.c:1222`) exits only on `pc==0` (`:1227`, checked first), then import dispatch (`:1242`), then step budget (`:1255`, counter is **local per call** — nested entries each get a fresh budget), returns `cpu.x[0]&0xFF` (`:2287`). It reinstalls the fault `sigaction` on every entry (`:1224`). | `tl.c:1222-1255, 2287` |
| **Nested-run precedent exists but is not reusable as-is:** `run_guest_fn2(fn,a0,a1)` (`tl.c:883-893`) saves `cpu` wholesale, zeroes it, runs on a per-thread 8 MiB *handler stack* at its **top every time**, `x30=0`. Flaws for blocks: max 2 args, no FP setup, handler stack is not in `g_regions` (every stack access takes the SIGSEGV-recovery path in `rd_mem`/`wr_mem`), and re-entry resets `sp` to the same top — a nested call clobbers the suspended outer handler frame (e.g. qsort comparator that sorts). Blocks nest routinely (invoke → `_Block_copy` → copy helper → invoke). | `tl.c:872-893`; callers `qsort` `:912`, TLV inits `:936` |
| Foreign-thread precedent: `guest_thread_entry` (`tl.c:2290`) mmaps 8 MiB + guard page, `add_region`s the whole range *including* the PROT_NONE guard, zeroes `cpu`, `x30=0`, runs. It `munmap`s on exit but never calls `remove_region_range` — region entries leak (bounded by the raised cap, see next row, but still a leak to not copy). | `tl.c:2290-2313` |
| Region registry: `MAX_REGIONS 65536` (`tl.c:60`) and `remove_region_range` **exists** (`tl.c:91`) — 22 §4.3's "cap 256, never removes" is stale. Remaining gaps for blocks: entries have **no protection info** (data vs exec indistinguishable — needed to validate `invoke`), and `guest_thread_entry` leaks. | `tl.c:59-121` |
| `rd_mem`/`wr_mem` are fatal-only on bad addresses (exit 139 via the `g_fault_jb` pad, `tl.c:127-139`); there is no non-fatal probe read. `CHECK_MEM` is a no-op. Structural validation of untrusted guest block pointers (§5) needs a new probe primitive. | `tl.c:124-139` |
| `strip_pac` (`tl.c:288`) already masks to 48 bits and keeps the result iff in-region — reuse for every guest code pointer we install (`invoke`, helpers). Interpreter branch decode also strips (`tl.c:1328`). | `tl.c:288` |
| Intercept pattern to copy: exact-name `strcmp` chain in `host_call_dispatch(const char*name, void*fn)` (`tl.c:948`), reads `cpu.x[]`, writes `cpu.x[0]`, ends `cpu.pc = strip_pac(cpu.x[30]); return;`. `pthread_create` (`:1096`) is the model for handing work to a host thread; `qsort` (`:1033`) for calling back into guest code synchronously. | `tl.c:948ff, 1033, 1096` |
| Host-side symbols all exist on the Intel target (verified by `dlsym` probe against `/usr/lib/libSystem.B.dylib`): `_Block_copy`, `_Block_release`, `_Block_object_assign`, `_Block_object_dispose`, `_NSConcreteStackBlock`, `_NSConcreteMallocBlock`, `_NSConcreteGlobalBlock`, `_NSConcreteAutoBlock`, `_NSConcreteFinalizingBlock`, `_NSConcreteWeakBlockVariable`, `dispatch_async/_f`, `dispatch_sync`, `dispatch_apply`, `dispatch_once`, `dispatch_after`. Resolve at runtime under lock at first use; **never stamp addresses** (ASLR/dyld-cache variance). | probe program, this host |
| Build: single TU. `Makefile:8-9` — `tl: src/tl.c src/host_call.s`, `clang -arch x86_64 … -ldl`. `src/tl.c` statics (`cpu`, `in_regions`, `rd_mem`, `strip_pac`, import table) are file-local — see the amalgamation decision in §8.3. No `-fblocks` anywhere in `Makefile`/`tests-src/` yet. | `Makefile:8-9, 20-22` |

ABI facts re-verified this session with `clang -target arm64-apple-macosx13.0
-fblocks` (clang 17): a `__block int` capture block has header 32 B
(`isa@0, flags@8, reserved@12, invoke@16, descriptor@24`, first capture `@32`),
descriptor size **48 B including one trailing zero word** (`reserved@0, size=40@8,
copy@16, dispose@24, signature@32`, zero@40), copy helper calls
`_Block_object_assign(dst+32, src+32, 8)` — kind `8` = BYREF — and the dispose
helper calls `_Block_object_dispose(capture, 8)`. These are examples, not the
spec: §2 pins the full constant set by fixture.

---

## 2. ABI constants to pin (do not re-derive)

Copy `BLOCK_*` / `BLOCK_FIELD_*` values verbatim from compiler-rt
`Block_private.h` into `src/block_runtime.h` at implementation time and assert
them with fixture `block_abi` (§9) before any logic relies on them. Known-good
from 22 §3 (clang-verified there) and the probe above:

| Constant family | Values used by this spec |
|---|---|
| Flags word (`+8`) | `REFCOUNT_MASK 0xfffe` (refcount = `(flags&mask)/2`, `+=2` per retain; bit0 `READONLY`), `NEEDS_FREE 1<<24`, `HAS_COPY_DISPOSE 1<<25`, `HAS_CTOR 1<<26` (**reject loud, v1**), `IS_GLOBAL 1<<28`, `HAS_STRET 1<<29`, `HAS_SIGNATURE 1<<30`. Verified: stack literal `0x42000000`, global `0x50000000`. |
| Descriptor | `reserved@+0, size@+8, copy@+16, dispose@+24` (iff `HAS_COPY_DISPOSE`), `signature@+32` with helpers else `@+16` (iff `HAS_SIGNATURE`); clang emits one trailing zero word — clone zero-fills 48 B (22 §15 Q2). |
| `__block` byref | `forwarding@+0` (self-pointer when heap-bound), `flags@+8, size@+12`, optional copy/dispose helpers, value follows. Guest code always dereferences through `forwarding` — this is what makes moving a byref transparent. Exact helper offsets: pin from `Block_private.h` + fixture, do not guess. |
| Field kinds (`kind & BLOCK_FIELD_MASK`, mask pinned) | `OBJECT=3, BLOCK=7, BYREF=8` verified; `WEAK` and the rest: pin, then fatal (22 §5.3 — never guess a kind). |
| `_NSConcrete*Block` | 32-word arrays; only address identity matters. Host exports all six (§1). Guest cells: §4.3. |

Calling convention (both directions): `invoke(block, args…)` — block pointer is
implicit arg 0 (`x0`/`rdi`). Guest→guest needs nothing (interpreter executes
`blr invoke` natively); everything below exists only for crossings.

---

## 3. Shape of the implementation

```
guest code ──imports _Block_copy/_release/object_assign/dispose──▶ host_call_dispatch
                 │  (Layer 1: §5 guest-memory emulation, helpers run via Layer 2)
guest code ──imports dispatch_async…──▶ mirror wrap (§6) ──▶ host API (x86_64)
                  ▲                            │ host _Block_copy(temp) normalizes
                  │                            ▼
host thread ──mirror.invoke = tl_block_invoke_stub (asm capture)──▶ tl_block_invoke_c
                  │  (§7: TlBlockSig marshal, §4.2 tl_guest_call → interpreter)
                  └──────── original guest heap block's invoke, x30=sentinel ──┘
```

Invariant (the central correctness property, 22 §5.4): **guest dispose helper
runs iff guest copy helper ran, exactly once, on the heap block** — for every
block, on every path including wrap failures. Every fixture asserts it with
counters.

---

## 4. Prerequisites (build in this order; each step independently testable)

### 4.1 Probe reads — `tl_mem_probe_*`

`rd_mem` exits the process on fault; validation (§5.1) must instead return
false. Add, next to `rd_mem` (`tl.c:127`):

```c
bool tl_mem_probe_read64(uint64_t addr, uint64_t *out);   /* + read32/read8 as needed */
bool tl_mem_probe_read(uint64_t addr, void *dst, size_t n);
```

Implementation rules:

- Fast path: `in_regions(addr,n)` → plain `memcpy`, no signal dance.
- Slow path: `sigsetjmp(g_fault_jb,1)` in the *current* `g_fault_jb` slot,
  `g_fault_armed=1`, `memcpy`, `g_fault_armed=0`, return true; on longjmp
  return false. **Contract: probes are only called with `g_fault_armed==0`**
  (true at every dispatch/intercept site; `rd_mem` arms only around its own
  memcpy). Assert it in debug builds — the probe installs its pad in the same
  slot, and the "stale pad" is unreachable because the next armed access
  (`rd_mem`) always re-`sigsetjmp`s first (§1 fault-handler analysis).
- Probes never call `rd_mem`/`wr_mem` (fatal), never print, never exit.

### 4.2 Nestable interpreter — `tl_interp_run_until` + `tl_guest_call`

Minimal-diff refactor of `run_interp` (keep the single global `_Thread_local cpu`;
a `TlCpu*` parameter refactor touches thousands of lines and is out of scope):

```c
static int run_interp_until(uint64_t sentinel);  /* new core */
static int run_interp(void) { return run_interp_until(0); }  /* all existing callers */
```

Loop-head change (`tl.c:1227`), sentinel checked **first** — before the
`pc==0` exit and before the not-in-region import/126 path:

```c
while (1) {
    if (cpu.pc == sentinel) break;      /* sentinel is never 0 in nested runs */
    if (!sentinel && cpu.pc == 0) break; /* legacy path, unchanged */
    ...
}
```

Sentinel: one page `mmap`d `PROT_NONE` at first use, address `TL_BLOCK_SENTINEL`,
**deliberately not** `add_region`ed. Consequences to preserve: a guest `ret` to
the sentinel lands exactly here; a guest wild branch *to* the sentinel address
is indistinguishable from a return — acceptable, the address is never exposed
to guest code (x30 is restored before any guest code can read its own LR frame
slot… note guest code *can* read `[x29+8]`; it sees the sentinel value only
inside a block invoke's prologue frame, where native code would see its real
return address — a guest that returns *through* a saved LR to the sentinel
still terminates correctly; a guest that compares LR against return-address
identity is already non-portable. Documented residual, accepted.)

`tl_guest_call` — the one mechanism used for copy helpers, dispose helpers, and
block invokes (generalizes `run_guest_fn2`; §1 explains why `run_guest_fn2`
itself is not reused — blocks need >2 args, FP regs, and reentrant stacks):

```c
typedef struct {
    uint64_t fn;                 /* PAC-stripped by caller */
    uint64_t x[8];               /* x0..x7 */
    unsigned __int128 v[8];      /* v0..v7 (FP args), zero-filled if unused */
    uint64_t x8;                 /* indirect-result ptr, 0 if none */
    size_t   frame_reserve;      /* ≥256 B; + 8*nstack_args rounded up */
} TlGuestCall;
typedef struct { uint64_t x[8]; unsigned __int128 v[8]; } TlGuestResult;

int tl_guest_call(const TlGuestCall *call, TlGuestResult *out);  /* 0 ok, <0 fatal-class */
```

Algorithm (numbered — this is the contract):

1. Depth gate: `_Thread_local int tl_guest_call_depth`; `if (++depth > TL_BLOCK_MAX_DEPTH /*16*/) fatal(126, "block nesting depth …")`. Decrement on **every** exit path.
2. Save: `Cpu saved; memcpy(&saved,&cpu,sizeof cpu)` (~800 B on host stack — fine), save `errno`, save `g_fault_armed` (assert 0 per §4.1 contract at entry from dispatch; in nested-from-stub entries armed is 0 by construction).
3. Zero `cpu`; set `pc=fn`, `x[]/v[]` from call, `x[8]=call->x8`, `x[29]=0`, `x[30]=TL_BLOCK_SENTINEL`, flags zeroed (NZCV `false` — deterministic, 22 §7.3).
4. Stack selection:
   - **Nested** (a guest run is active on this host thread — tracked by the depth counter / a `_Thread_local int tl_in_guest_run` set by `run_interp_until`): `sp = align16(saved.sp − frame_reserve)`. **Never** reuse `saved.sp`: the suspended frame's locals may *be* the stack block being copied (22 §5.2). Validate the reserved window: `in_regions(sp, frame_reserve)` else fatal 126 naming fn — near-stack-bottom is a loud error, not silent corruption into the guard page. Edge case: if `saved.sp` is *not* in a guest region (the run was entered via legacy `run_guest_fn2`'s unregistered handler stack, §1), fall through to the foreign case below — allocate/use a `TlExecCtx` stack rather than writing into unregistered memory.
   - **Foreign** (host worker thread, no active run): use the thread's cached `TlExecCtx` stack (§7.2), `sp = top − frame_reserve`.
   - The handler stack is **not** used for blocks (§1: unregistered region, non-reentrant top reset).
5. `run_interp_until(TL_BLOCK_SENTINEL)`; capture result (`x0..x7`, `v0..v7`) **before** restore.
6. Restore `cpu`, `errno`; `depth--`; return 0. Guest faults inside still exit 139 via the existing fatal path — there is no recoverable channel in guest runtime semantics (22 §5.2); do not add one.

Step-budget honesty (22 §15 Q4): `steps` is local to `run_interp_until`, so each
nested invoke gets a fresh `TL_MAX_STEPS` budget and a pathological block loop
can evade the cap that mainline code hits. Phase 1 accepts this but logs
per-invoke step counts under `TL_TRACE_IMPORTS` (the loop already counts; export
the count). A shared atomic counter is a follow-up gated on a fixture showing
evasion matters — do not redesign the hot loop for it in this change.

Existing `run_guest_fn2` callers (`qsort` comparator `:912`, atexit `:894`,
TLV inits `:936`) stay untouched in Phase 1 (blast-radius control); note its
reentrancy flaw in a comment at `tl.c:883` as a follow-up unification candidate.

### 4.3 `_NSConcrete*Block` data cells + signature hook in `resolve_symbol`

Allocate one TL-owned page at first need: `mmap` RW, `add_region` it (guest code
must read/write `isa` values through it), zeroed. Each symbol gets a 256 B slot
(matches the host `[32]` declaration; guest only needs base-address identity,
but reserve the full array so any guest array-indexing stays in-bounds).
Slot assignment is by symbol name; classification (§5.1, §8.4) is exact base
address equality against the six cell addresses. Keep the cell-address table in
a small struct (`extern` within the TU) — it is also the known-`isa` set for
the safety net.

Hook placement — inside `resolve_symbol` (`tl.c:202`), **after** the
`guest_sym_lookup` block (`:210-216`, so embedded-runtime definitions win) and
**before** the host `dlsym` branch (`:217`):

```c
if (is_block_data_symbol(name)) {          /* _NSConcrete{Stack,Malloc,Global,Auto,Finalizing,WeakBlockVariable}Block */
    void *cell = tl_block_data_cell(name); /* lazily allocates page, returns slot addr */
    /* register in g_imports exactly like other results (fn = cell) so the
       name cache at :205 keeps working; pc==cell never occurs (data) */
    return cell;
}
```

Because chained (`:488`), classic-bind (`:445-448`), and indirect (`:549`)
paths all call `resolve_symbol`, this one hook covers every binding route,
including addend arithmetic (cell+addend is still guest-stack-classifiable only
at base equality — addends on these symbols are 0 in practice; note if >0 seen).
Guest `isa` writes by our copy emulation use the **malloc cell address** (§5.2),
so guest `_Block_release` code comparing `isa == &_NSConcreteMallocBlock` sees
a coherent world.

### 4.4 Executable-region predicate

Block validation needs "is this `invoke` in guest *text*", and `g_regions`
carries no protections (§1). Add a parallel pair of arrays
(`g_exec_regions[]`, same lock, same merge discipline — factor the insert or
accept the small duplication) populated in `map_guest` (`tl.c:568-577`) for
segments with `initprot & VM_PROT_EXECUTE`. Dependency images go through the
same function (`tl.c:2523`) so they are covered. Provide:

```c
bool tl_in_exec_region(uint64_t addr);  /* 4-byte aligned, addr..addr+4 contained */
```

Guest thread stacks, the data-cell page, and the sentinel are correctly
non-exec. Host import addresses are resolved through the import table, never
through this predicate.

---

## 5. Layer 1 — guest-side copy/dispose emulation

### 5.1 Parse/validate: `tl_guest_block_parse`

```c
typedef struct {
    uint64_t isa, invoke, descriptor, size;
    int32_t  flags;
    uint64_t copy_helper, dispose_helper;  /* 0 if !HAS_COPY_DISPOSE */
    const char *signature;                 /* host-owned strdup, or NULL (leaked by design, §6.2) */
} TlParsedBlock;
int tl_guest_block_parse(uint64_t ptr, TlParsedBlock *out);  /* 0 ok, <0 invalid */
```

All reads via §4.1 probes. Checks, in order (any failure → return <0; the
*catalogued-site* caller turns it into a loud fatal naming the API, the
uncatalogued caller into the §8.4 safety net):

1. `ptr` 8-aligned; header 32 B inside one registered region.
2. `invoke` (after `strip_pac`) `tl_in_exec_region`; `descriptor` readable 16 B.
3. `descriptor.size`: `32 ≤ size ≤ TL_BLOCK_MAX_SIZE (16 MiB)` and
   `ptr+size` fully inside the *same* region as `ptr` (guest-supplied size is
   untrusted input to two allocators — check before any `malloc`/`memcpy`).
4. If `HAS_COPY_DISPOSE`: `copy`/`dispose` fields present, both `tl_in_exec_region` (stripped).
5. If `HAS_SIGNATURE`: signature pointer readable, bounded C string (≤4 KiB,
   probe-read byte-wise until NUL or region end); failure → invalid.
6. If `HAS_CTOR`: invalid with distinct code (caller message "BLOCK_HAS_CTOR unsupported", 22 §7.4).

`signature` is `strdup`ed once per parse (leak-by-design is fine — parses are
per-wrap; alternatively cache with the descriptor clone, §6.2 — do that: parse
returns the guest pointer, clone step (§6.2) strdups. Parse must not allocate.)

### 5.2 Core copy: two entry points, one algorithm

```c
/* Guest-visible _Block_copy semantics. Returns guest heap/global ptr. */
uint64_t tl_block_copy_guest(uint64_t src);
/* Host-wrap acquisition: one owned guest reference + registry ref. */
TlGuestBlockRef *tl_guest_block_ref_acquire(uint64_t src);
```

`tl_block_copy_guest(src)`:

1. Parse (§5.1); failure at the `_Block_copy` import site is fatal 126 with
   guest PC (guest runtime bug, no API name — diagnostic format §8.5).
2. `BLOCK_IS_GLOBAL` → return `src` unchanged. Never copied, never freed.
3. Already `BLOCK_NEEDS_FREE` → `__atomic_fetch_add((int32_t*)(src+8), 2, __ATOMIC_RELAXED)` (guest memory is identity-mapped today, §11.3 of 22; the flags word *is* the refcount cell) and return `src`. (Overflow into flag bits at refcount 32767: accepted residual, matches runtime's own encoding limits.)
4. Stack/auto/finalizing → `dst = malloc(size)` (host malloc; guest-visible VA, recorded in the guest-allocation side table below), `memcpy(dst, src, size)`, then rewrite `dst` header: `isa = malloc_cell` (§4.3), clear refcount bits, set `NEEDS_FREE`, set refcount 1 (`flags |= 2` after mask-clear — preserve all other flag bits incl. `HAS_COPY_DISPOSE`/`HAS_SIGNATURE`). If `HAS_COPY_DISPOSE`: `tl_guest_call({copy_helper, x0=dst, x1=src})` — the guest helper runs in the interpreter and calls `_Block_object_assign` imports (§5.3), which is exactly why Layer 1 and §4.2 must land together.
5. Return `dst`.

Side table: `guest_heap_allocs` — a small locked hash `addr → size` for blocks
*we* malloc'd, so finalization frees through one place and `free()` pairing is
explicit even if guest code also `free`s the pointer via the generic import
(guest `free` of our block without `_Block_release` is a guest bug we tolerate:
table entry removed on `free` intercept? — Phase 1: table is bookkeeping for
*our* frees only; a guest free() of a block pointer then our dispose double-frees.
Mitigation accepted for v1: guest code that frees blocks directly is already
broken natively. Note it, move on.)

`tl_guest_block_ref_acquire(src)` = `dst = tl_block_copy_guest(src)` + insert/
find `TlGuestBlockRef{guest_block=dst, is_global, copy_done}` (§6.3) with
`hosts=0`. Refs are keyed by `guest_block` in a hash; acquiring the same heap
block twice returns the same ref with `guest_refs++` — the ref owns that many
guest references. Ref lifetime ends when `guest_refs` drops to 0 via the
finalizer (§5.4) **and** `hosts==0`.

### 5.3 `_Block_object_assign` / `_Block_object_dispose` (called from guest helpers)

Imports intercepted (§8.1); args `x0=dst_field, x1=src_field, x2=kind`
(assign) / `x0=field, x1=kind` (dispose). Dispatch on `kind & BLOCK_FIELD_MASK`:

| Kind | assign | dispose |
|---|---|---|
| `BYREF (8)` | `src_byref = *(void**)src_field` (the capture is a pointer to the byref head). If `forwarding == self` and byref lives in a guest **stack** region (`in_regions` and not heap-tracked): `heap = malloc(byref->size)` (size probe-read, capped like §5.1 step 3), `memcpy`, `heap->forwarding = heap`, set heap flags (`NEEDS_FREE` equivalent bits per pinned layout), **repoint stack byref's `forwarding` to heap**; then if byref has copy helper (pinned offset): `tl_guest_call({byref_copy, heap, stack_byref})`. If already heap (`forwarding==self`, non-stack region): atomic refcount++ on its flags word. Then store the correct pointer into `dst_field` (heap copy address — runtime semantics: the destination capture holds the byref pointer). | Probe the byref; if heap-bound: run byref dispose helper if present (`tl_guest_call`), refcount−−, at 0 `free` + side-table drop. If still stack-bound: no-op. |
| `BLOCK (7)` | `*(void**)dst_field = tl_block_copy_guest(*(void**)src_field)` — recursion counts against `TL_BLOCK_MAX_DEPTH` (§4.2 step 1). | `tl_block_release_guest_ptr(*(void**)field)` (§5.4 guest-ptr entry). |
| `OBJECT (3)` | Pointer passthrough, no retain (v1 C scope; retain semantics belong to the future ObjC bridge, 22 §5.3). Log under `TL_TRACE_IMPORTS`. | Passthrough, same reasoning. |
| `WEAK` / anything else | **Fatal 126** naming kind + block guest addr. Never guess. | Fatal 126. |

All byref field reads/writes via probes or `in_regions`-checked memcpy (identity
mapping); a probe failure here is a guest bug → fatal 139-class with guest PC,
same as a faulting guest deref — there is no softer channel.

### 5.4 Release: `tl_guest_block_release` (guest pairing)

```c
void tl_block_release_guest_ptr(uint64_t guest_block);        /* _Block_release import impl */
void tl_guest_block_ref_release(TlGuestBlockRef *ref);        /* host finalizer impl (§6.4) */
```

Shared core `release_one_guest_ref(guest_block)`:

1. Parse-lite (probe header only — the block is ours/known-good; full §5.1 re-parse is wasteful but harmless; use header+flags probe).
2. Global/`READONLY` → no-op. Stack (no `NEEDS_FREE`) → no-op (matches runtime).
3. Heap: atomic `fetch_add(flags, −2)`; if new refcount ≠ 0 → done.
4. At 0: if dispose helper present → `tl_guest_call({dispose, x0=guest_block})`
   (nested — dispose helpers call `_Block_object_dispose` BLOCK/BYREF kinds
   recursively, §5.3); then `free()` + side-table drop.

`_Block_release` import = `release_one_guest_ref(x0)` then `pc=x30`. Host
finalization (§6.4) = `ref->guest_refs--` under ref mutex, then
`release_one_guest_ref(ref->guest_block)` once per owned guest ref. **Exactly
one channel owns each guest reference** (§5.2): a heap block created for a host
wrap is owned by its `TlGuestBlockRef`; the guest-visible import path owns its
own. A guest that `_Block_release`s a block it does not own while mirrors live
is a guest bug that underflows the refcount — the dispose-at-0 runs once and
the mirror finalizer's later decrement sees refcount already 0 → guard:
`release_one_guest_ref` on an already-finalized block (side-table miss) is a
**fatal 126** ("double release of guest block %#llx"), never a silent no-op.
This guard is what makes the pairing invariant debuggable.

---

## 6. Layer 3a — host mirror construction ("clones")

### 6.1 Descriptor clone cache

Descriptors are per-literal templates shared by all instances: cache
`guest_descriptor_addr → host_descriptor*` process-lifetime (values immutable;
leak by design, bounded by literal count). Clone fields (`malloc(48)`, zeroed):
`reserved=0`, `size=guest size`, `copy=tl_block_copy_stub`, `dispose=tl_block_dispose_stub`,
`signature=strdup(guest signature)` or NULL. The guest descriptor address must
**never** appear in a host block (host `_Block_release` would call guest dispose
natively, 22 §2).

### 6.2 Mirror build: `tl_host_block_wrap(ref, sig)`

1. Probe-copy: `temp = malloc(ref->size)`; `memcpy` from the **guest heap block**
   (never a maybe-dead stack block — §5 materialization already ran).
2. Rewrite temp header: `isa = host _NSConcreteStackBlock` (address resolved
   once, §1); `invoke = (void*)tl_block_invoke_stub` (§7.1);
   `descriptor = clone` (§6.1); flags: clear `NEEDS_FREE|IS_GLOBAL|REFCOUNT_MASK`,
   **set** `HAS_COPY_DISPOSE`, set `HAS_SIGNATURE` iff clone signature non-NULL,
   `reserved=0`. Preserve nothing else from guest flags.
3. Register temp→`(ref, sig)` in the mirror table (§6.3), then normalize via the
   host runtime: `mirror = host_Block_copy(temp)` (cached host fn ptr, calling
   convention is a plain cdecl fn — direct C call is correct here, this is
   host-to-host). The runtime mallocs, memcpys, and calls
   `tl_block_copy_stub(dst,src)` which registers `dst` as another mirror of the
   same ref (`hosts++`) and must **not** rerun any guest copy helper (already
   done in §5; rerunning double-moves byrefs). Free temp, unregister it
   (`hosts--` net: mirror registration is the survivor).
   - `_Block_copy` global fast-path cannot fire: `IS_GLOBAL` cleared in step 2
     even for guest globals (their mirror is intentionally a private heap block;
     the guest global itself is never freed, §5.2 step 2).
4. Store `sig` in the new mirror's registry entry — signatures belong to the
   **API**, not the block; the same guest block to two APIs = two mirrors, two
   signature records (22 §6.2 step 4).
5. Failure at any step after ref acquisition: release the guest ref (§5.4) —
   every failure path visibly paired.

Host stub helpers (called by host runtime, any thread):

- `tl_block_copy_stub(dst, src)`: lookup `src` mirror (must exist), insert
  `dst` mirror sharing `(ref, sig)`, `ref->hosts++` (atomic). No guest code, no
  refcount forging — the host runtime owns the mirror's own encoding.
- `tl_block_dispose_stub(block)`: §6.4.

### 6.3 Registry

```c
typedef struct TlGuestBlockRef {
    uint64_t guest_block;          /* NEVER a host mirror address */
    uint64_t guest_invoke, guest_desc, size;
    int is_global, copy_done;      /* dispose pairing, §5.4 */
    _Atomic int hosts;             /* live host mirrors */
    _Atomic int guest_refs;        /* owned guest references (§5.2) */
    int disposed;                  /* claimed under registry mutex */
} TlGuestBlockRef;

typedef struct TlHostBlock {
    void *host_block;              /* mirror address (hash key) */
    TlGuestBlockRef *guest;
    const TlBlockSig *sig;         /* per-API, §7.3 */
} TlHostBlock;
```

Two hash tables under one mutex: `by_guest_block` (refcounts §5.2) and
`by_host_block` (mirrors). **Lock discipline (hard rule):** the mutex is held
only to insert/remove/pin — never across `tl_guest_call`, a host API call, or
host `_Block_copy` (guest code re-enters via nested `_Block_copy` intercepts;
holding it would self-deadlock, 22 §11.1). Finalization claims `disposed`
under the mutex, then runs guest dispose lock-free. Table sizes: open
addressing, grow at 0.7 load; initial 1024.

### 6.4 Finalization — `tl_block_dispose_stub(host_block)`

Called by host `_Block_release` at mirror refcount 0, *before* the runtime
frees the mirror. Steps: lookup+unregister entry (pin ref, unlock), `hosts--`;
if `hosts==0`: claim ref (`disposed=1` under mutex; loser returns), drop ref
from `by_guest_block`, then `tl_guest_block_ref_release(ref)` (§5.4 — guest
dispose helper runs **nested on this host thread** via §4.2 foreign context),
free ref. Must not call host `_Block_release` (recursion) and must not free the
mirror (runtime does).

Wrapper protocol (§8.2): the intercepting wrapper holds the initial refcount-1
and calls host `_Block_release(mirror)` after the host API returns. APIs
obeying the block contract copy before retaining, so the wrapper's release is
last unless the API still holds its copy async — then finalization happens
later, on whichever thread releases it. An API that releases the caller's block
double-releases here; that is why each catalogued row is audited against its
header (§8.2), not assumed.

In-flight safety argument (why no separate pin counter is needed): a mirror is
being invoked only while its host owner holds refcount ≥1 (the API's own copy
contract), so `tl_block_dispose_stub` for that mirror cannot run concurrently;
and while this mirror is registered, `hosts ≥ 1`, so ref finalization (which
runs guest dispose + frees the guest block) cannot run either. `tl_block_invoke_c`
still takes the pin defensively (`inflight++` atomic, assert `hosts≥1` after)
so a contract-violating host API aborts loudly instead of use-after-free.

---

## 7. Layer 3b — trampoline invoke

### 7.1 Generic capture stub (`src/block_stub.s`, x86_64 SysV)

One stub for all signatures; the mirror's `invoke` points here. A C prototype
per signature is rejected (prototype is erased at the host call site; a wrong
prototype silently drops register args — 22 §7.1).

```c
typedef struct TlBlockCallFrame {   /* filled by asm, read by C core */
    uint64_t gp[6];                 /* rdi..r9 on entry; gp[0] = host mirror */
    uint64_t xmm[8][2];             /* xmm0..7, full 128-bit capture */
    uint64_t stack[16];             /* [rsp+8]..[rsp+8+128) at entry (args 7+) */
    uint64_t al;                    /* variadic FP count — captured, rejected (§7.4) */
} TlBlockCallFrame;
typedef struct { uint64_t rax; uint64_t xmm0[2]; } TlBlockResult;
extern uint64_t tl_block_invoke_c(TlBlockCallFrame *f, TlBlockResult *r); /* returns rax */
```

ASM contract (mirror `host_call.s` conventions — caller-preserved results in
`rax`/`xmm0`, callee-saved preserved, `rsp` 16-aligned at the C call):

1. Entry invariant: `rsp % 16 == 8` (normal SysV call return address pushed).
   Push `rbp, rbx, r12–r15` (6 pushes → `rsp % 16 == 8` again), then
   `sub $8, %rsp` (or fold the 8 into the frame allocation below) so
   `rsp % 16 == 0` at the `call tl_block_invoke_c` — misaligned `movaps` in
   the C callee is the classic silent-crash here; assert alignment in the
   F3 fixture path (a misaligned stack faults immediately under ASan-less
   debug builds, which is the point).
2. Allocate frame (rounded ≥ `sizeof(TlBlockCallFrame)`), store `rdi..r9`,
   `movups` xmm0–7 (safe unaligned), copy 128 B from the *caller's* stack args —
   saved before any push offsets it: compute the source as
   `orig_rsp + 8` captured at entry, store `al` (`movzbq`).
3. `call tl_block_invoke_c(frame, &result)`; load `rax`, `xmm0` from result;
   tear down, pop in reverse, `ret`.
4. The stub keeps no state, is reentrant, and never returns if the guest body
   calls `exit()` (process exits inside the nested run — identical to guest
   `exit()` from interpreted code today, 22 §7.3).

Build: add `src/block_stub.s` to the `tl` rule (§8.3). Host is `-arch x86_64`
(`Makefile:2`), so no arm64e/rewriting concerns.

### 7.2 Execution context (`TlExecCtx`)

Keyed by `_Thread_local TlExecCtx *tl_current_exec`, set by `tl_guest_call`
(§4.2) for the duration of a run:

- **Nested** (`tl_current_exec != NULL`, same host thread already interpreting):
  `tl_guest_call` saves/restores `cpu` wholesale (§4.2) and runs on the
  suspended guest stack minus reserve. This is the `dispatch_sync` to the
  current queue, copy-helper, and enumeration case — and the recursion
  `TL_BLOCK_MAX_DEPTH` bounds.
- **Foreign** (libdispatch worker, runloop thread): lazily allocate per-host-thread
  ctx: `mmap` 8 MiB stack + guard page (`guest_thread_entry` pattern, `tl.c:2293`),
  `add_region` the usable part **excluding** the guard (§1: don't copy the leak;
  on ctx teardown — process-lifetime in Phase 1, threads come and go — either
  pool-reuse (TLS cache, never concurrent per thread by construction) or
  `remove_region_range` + `munmap`. Phase 1: TLS-cached, process-lifetime, log
  pool growth under `TL_TRACE_IMPORTS`.) Zeroed `Cpu` template; `sp` = aligned top.
- Guest TLS on foreign threads: `TPIDR_EL0` reads allocate a zeroed TCB lazily
  (`tl.c:1267`); `__thread_init` functions are **not** run for foreign ctxs —
  same existing limitation as `guest_thread_entry`. Documented, out of scope.

### 7.3 Marshaling core — `tl_block_invoke_c`

```c
typedef enum { TL_BRET_VOID, TL_BRET_INT, TL_BRET_PTR, TL_BRET_FP, TL_BRET_SRET } TlBlockRetKind;
typedef enum { TL_BARG_INT, TL_BARG_PTR, TL_BARG_FP64, TL_BARG_FP32, TL_BARG_OUT_BOOL } TlBlockArgKind;
typedef struct TlBlockSig {
    const char *api;              /* diagnostics */
    uint8_t nargs;                /* excluding the block itself */
    uint8_t arg_kind[8];
    uint8_t nstack;               /* stack slots beyond r9/x7 */
    TlBlockRetKind ret;
    uint16_t sret_size;           /* iff ret == TL_BRET_SRET */
} TlBlockSig;
```

Algorithm:

1. Lookup mirror by `frame->gp[0]` (§6.3, pin per §6.4 argument). Miss → this
   `invoke` was reached without a mirror (host-origin block or corruption):
   fatal with mirror address — never deref.
2. `al != 0` → fatal/variadic (§7.4) **at wrap time** where possible; the stub
   check is the backstop.
3. Build `TlGuestCall`: `fn = ref->guest_invoke`; `x[0] = ref->guest_block` —
   **always the guest block** (captures live there; the mirror is host-side
   identity only). Integer/ptr args: `rsi..r9` → `x[1..x5]` gp slots in order,
   stack slots → guest `[sp]` (§4.2 reserve sized `256 + 8*nstack`); FP64 args:
   `xmm[i]` low qword → `v[k]`; FP32: low 32 bits → `v[k]` low. `OUT_BOOL`: pass
   guest scratch cell address (allocated in the frame reserve); after the run,
   copy `*scratch` → host `*orig_ptr` (never hand guest a host stack address to
   write through — 22 §9.4). `SRET`: `x[8]` = guest scratch result buffer;
   copy `sret_size` bytes guest→host hidden-pointer after run.
4. Validate against guest signature if present (§5.1 step 5): cheap parse
   (return-kind char, `@?` at position 0 of args, total-size field vs
   `nargs+1`) at **wrap time** (§6.2), not here. Call-site record wins ties;
   most C GCD blocks carry no signature at all (22 §7.3).
5. `tl_guest_call(...)`; result: `INT/PTR → rax = x0`, `FP → xmm0 = v0`,
   `VOID → rax=0`. Restore host `errno` to stub-entry value (guest errno is in
   the guest cell; host errno across the stub is translator scratch).
6. Unpin. Trace under `TL_TRACE_IMPORTS`: `block-invoke api=… guest=… invoke=…`
   (distinguishes a hang inside a block from an interpreter hang, 22 §11.2).

### 7.4 Rejected shapes (v1, fatal at wrap)

- Variadic blocks (`al != 0` at stub, or `...` in signature at wrap).
- Struct-by-value args; `BLOCK_HAS_STRET` returns except catalogued
  sret-with-known-size (§7.3) — SysV/AAPCS register pairing is deferred work
  owned elsewhere (`agents/07` §7).
- `BLOCK_HAS_CTOR` literals (parse rejects, §5.1 step 6).
- Bare function pointers that are actually block `invoke`s stored without the
  block (captures lost) — the §8.4 safety net catches the catalogued shape;
  `qsort`-style fn-ptr APIs are a sibling design, not this one (22 §9.3).

---

## 8. Dispatch integration

### 8.1 Import intercepts (Layer 1) — placed with the `pthread_create` group

In `host_call_dispatch` (`tl.c:948`), alongside the existing thread intercepts
(`:1096ff`), before the generic fallthrough (`:1186`):

| Import | Body (all end `cpu.x[0]=…; cpu.pc=strip_pac(cpu.x[30]); return;`) |
|---|---|
| `_Block_copy` | `x0 = tl_block_copy_guest(x0)` |
| `_Block_release` | `tl_block_release_guest_ptr(x0)`; `x0` unchanged (void) |
| `_Block_object_assign` | §5.3 assign (`x0=dst, x1=src, x2=kind`) |
| `_Block_object_dispose` | §5.3 dispose (`x0=field, x1=kind`) |
| `_Block_signature` (if guest imports it; dispatch name after `_`-strip: `Block_signature` — verified host export exists) | Parse block; return guest signature string pointer (read-only passthrough) or NULL + trace log if none. Never blind-forward: the host runtime's version reads the *host* descriptor layout from a guest block. |

Names: Mach-O leading `_` is stripped by `resolve_symbol` (`tl.c:204`), so
dispatch compares `Block_copy`, `Block_object_assign`, … (verify against
`tl-list-imports` output for a blocks fixture — a mismatch here fails silently
to blind forwarding, so fixture F2 (§9) must assert the intercept fires).

### 8.2 Catalogued host APIs (test-driver rows; queue semantics owned by 23)

Handler skeleton (copy, wrap, call, transfer-release — 22 §8):

```c
/* dispatch_async(queue=x0, block=x1) — mirror transport */
TlGuestBlockRef *ref = tl_guest_block_ref_acquire(cpu.x[1]);   /* §5.2, fatal w/ API name on parse fail */
void *mirror = tl_host_block_wrap(ref, &sig_dispatch_async);   /* §6.2 */
host_fn(queue, mirror);                                        /* imp_fn from dispatch */
host_Block_release(mirror);                                    /* transfer release, §6.4 */
cpu.x[0] = 0; cpu.pc = strip_pac(cpu.x[30]);
```

**`_f` transport preferred** where the row has a twin (`dispatch_async_f`,
`_sync_f`, `_after_f`, `_apply_f`, `_once_f`, source `_f` handlers): pass the
`TlGuestBlockRef*` (pinned; *not* via the mirror table) as the `_f` context,
host calls `tl_block_f_invoke(ctx)` = §7.3 with the fixed signature, no fake
host block at all. Finalize mode is per-API (the `_f` contract differs per row —
getting this wrong leaks or double-frees):

| API | Sig (excl. block) | Transport | Finalize mode |
|---|---|---|---|
| `dispatch_async` | `void(void)` | `_f` pref. | after invoke (`tl_block_f_invoke` finalizes) |
| `dispatch_sync` | `void(void)` | `_f` pref. | after invoke (host returns ⇒ invoke done) |
| `dispatch_barrier_async` | `void(void)` | mirror | wrapper release (§6.4) |
| `dispatch_after` | `void(void)` | `_f` pref. | after invoke |
| `dispatch_apply` | `void(long)` | `_f` pref. | **after N invokes** — atomic countdown in ref (`apply_remaining`), finalizer at 0 |
| `dispatch_once` | `void(void)` | `_f` pref. | by wrapper (host returns after decision; losing blocks never invoke but their guest dispose must still run — §5.4) |
| `dispatch_group_async/_notify`, source event/cancel handlers, `dispatch_read/write/io_*` | per 22 §9.1 | `_f` where present | per-row audit before enabling |

Phase 1 enables only: `async, sync, after, apply, once` (the fixture drivers
F3–F8). Remaining 22 §9.1 rows land with the 23-gcd work that owns queue
semantics. `dispatch_once` token: host writes the `long` token in guest memory
(identity VA; validate token ptr `in_regions`+aligned at wrap, else fatal).

### 8.3 Files and build

Decision: **amalgamation include for Phase 1.** `block_runtime.c` needs
file-statics from `tl.c` (`cpu`, `in_regions`, `strip_pac`, probe helpers,
import table). De-static-ing ~10 symbols into a shared header touches the
conflict zone (agent 30/42 also edit `tl.c`) for no behavioral gain. So:

| File | Contents | Makefile |
|---|---|---|
| `src/block_runtime.h` | Pinned constants (§2), structs (§§5–7), prototypes | — |
| `src/block_runtime.c` | §5 emulation, §6 mirror/registry, §7.3 core, §8.1/8.2 handlers. `#include`d by `tl.c` inside a marked section (include guard, `static` everything) | not compiled separately |
| `src/block_stub.s` | §7.1 asm | added to `tl` rule |
| `src/tl.c` (edits only) | §4.1 probes (or in block_runtime.c — probes need `g_fault_jb`: keep in `tl.c` next to `rd_mem`), §4.2 run-until refactor, §4.3 cell hook, §4.4 exec regions in `map_guest`, §8.1/8.2 dispatch entries calling `tl_block_*` | `tl: src/tl.c src/host_call.s src/block_stub.s` |

Phase 2 (separate change, not this spec): extract de-static'd helpers and split
the TU properly.

### 8.4 Safety net for uncatalogued APIs

In the generic fallthrough path (`tl.c:~1186`), after all named special cases
and before `tl_host_call`: probe `x0..x7` and (if `in_regions(sp,64)`) the
first 4 stack slots with `tl_looks_like_guest_block(ptr)`:

```c
bool tl_looks_like_guest_block(uint64_t p);  /* known isa cell (§4.3) OR
    (parse-ok (§5.1) AND invoke in exec region AND size ≥ 32) */
```

Hit → fatal 126:
`tl-run: uncatalogued block-taking API '<name>' block@<guest> invoke@<guest> — add a signature record (agents-next/36 §8)`.
Rationale: a false negative (embedded-runtime block at an API we never
catalogued) is the accepted residual (22 §9.3); a false positive must be
near-impossible, hence the exec-region conjunction — a struct whose first
words mimic a header but whose "invoke" isn't guest text passes through.
Catalog audit rule for future imports: any new function-pointer/block-taking
import gets a row (or an explicit "not a block" note) before enabling.

### 8.5 Diagnostics (one format, asserted by fixtures)

All block fatals: `tl-run: block: <context> guest_block=%#llx invoke=%#llx api=%s pc=%#llx`
to stderr, exit 126 (validation/safety-net/depth) or 139 (guest fault via
existing path). `TL_TRACE_IMPORTS=1` additionally logs wrap/invoke/finalize
lines (`block-wrap api=…`, `block-invoke …`, `block-finalize guest=… hosts=0`).
Fixtures grep these strings; keep them stable.

---

## 9. Testing — fixtures and gates

New guests in `tests-src/block_*.c`, compiled `-fblocks` (Makefile `guest-tests`
needs a per-file exception: `block_%.c` built with `-fblocks`, others unchanged).
Expected outputs are hardcoded (the Intel host cannot run arm64 natively as an
oracle; on an Apple-Silicon dev machine, run each fixture natively first and
pin its output). Fatal-path fixtures assert exit code + diagnostic substring +
*absence* of the forbidden host-side effect (marker file).

| Fixture | Proves | Gate |
|---|---|---|
| `block_abi` | §2 constants: prints flags/size/kind (`w2=8` path) and descriptor fields via guest copy helper; asserted values pin `Block_private.h` copy | G1 |
| F1 guest-only: stack+global+`__block` blocks invoked by guest code | No trampoline touched; counters exact (regression) | G1 |
| F2 runtime imports: `_Block_copy` stack block, exit scope, mutate heap copy, `_Block_release` | dispose counter (guest global written by dispose helper) == 1, exactly; ×10⁴ repeat, no leak (RSS bound in harness) | G1 |
| F2b nested blocks: outer captures inner (BLOCK kind), byref-in-byref copy helper | §5.3 recursion + depth; pairing holds | G1 |
| F3 `dispatch_async` serial queue, semaphore-joined | order + `__block` counter == N; interleaved `printf` | G2 |
| F4 `dispatch_apply(1000)` | exact total under guest mutex; concurrent foreign ctxs (§7.2) | G2 |
| F5 `dispatch_once` ×100 loop | body count == 1, dispose count == 100 (wrapped-never-invoked path, §8.2) | G2 |
| F6 `dispatch_after(50ms)` + nested block | BLOCK capture through mirror/_f | G2 |
| F7 stack-death: block to `dispatch_after`, frame returns, caller scribbles stack (volatile memset) before timer | heap materialization (§5) — values exact (the fixture that kills the obvious shortcut, 22 §2) | G2 |
| F8 global block to `dispatch_async` ×100 | mirror finalize frees host side only; clean exit | G2 |
| F9 safety net: shim import taking block-shaped arg, uncatalogued | 126 + diagnostic within ms; shim never called (marker absent) | G3 |
| F10 malformed block (bad size / invoke outside text) to `dispatch_async` | wrap-time fatal naming the API; no crash in libdispatch | G3 |
| F11 sync reentrancy: block body `dispatch_sync`s to a *different* serial queue; main `dispatch_sync`s back | depth-2 nesting; caller register checksum preserved (§4.2 save/restore) | G3 |
| F12 double-release guard: guest `_Block_release` on wrapper-owned block while mirror live | §5.4 guard fatal (not silent corrupt) | G3 |

Gates: **G1** = §4 + §5 + F1/F2/F2b/`block_abi` green, `make test` regression
green (existing `hello/fib/args/malloc/float/neon/thread` fixtures unaffected —
the `run_interp_until(0)` legacy path must be behavior-identical). **G2** =
§6+§7+§8.2 rows, F3–F8 (exercise **both** transports: run F3 once via
`dispatch_async_f` build and once via `dispatch_async` build of the same
fixture — transport parity is the point of the shared registry). **G3** =
safety net + F9–F12. A gate is not passed on one run: ×3 consecutive, identical
stdout/exit (threaded fixtures).

---

## 10. Build order (each step lands green before the next)

1. Pin constants (§2) + `block_abi` fixture. *(No behavior change.)*
2. `_NSConcrete*` cells + `resolve_symbol` hook (§4.3) + exec regions (§4.4). *(Guest-visible only via better `isa` identity; `tl info` output unchanged.)*
3. Probe reads (§4.1).
4. `run_interp_until` + sentinel + `tl_guest_call` (§4.2); switch nothing yet — prove with a unit-style fixture calling `tl_guest_call` from a `qsort` comparator variant. `make test` green.
5. Layer 1: parse/copy/release/object_assign/dispose (§5) + §8.1 intercepts. F1/F2/F2b. **This step alone removes the landmine** — it is independently shippable even if G2/G3 slip.
6. Registry + descriptor clones + mirror wrap + stubs (§6, §7.1) with no API rows enabled. F8-shaped smoke via direct `tl_host_block_wrap` unit fixture if practical, else defer to step 7.
7. Invoke core + `_f` transport + five GCD rows (§7.3, §8.2). F3–F7.
8. Mirror transport for `dispatch_async` (parity run) + safety net (§8.4). F8–F12.

---

## 11. Failure modes (summary; mechanisms in §§5–8)

| Situation | Result |
|---|---|
| Guest block → guest invoke | Interpreted directly; untouched by this change |
| `_Block_copy/release/object_*` import | Emulated (§5); never blind-forwarded |
| Block arg to catalogued API, valid | §5 copy → §6 mirror/`_f` → host API → §7 interprets on invoke; pairing holds |
| Block arg to uncatalogued API, recognized | §8.4 fatal 126 naming API+block+invoke |
| Block arg to uncatalogued API, embedded runtime (missed) | Residual: host sees guest invoke → crash inside host code. Mitigation is the catalog audit (§8.4), accepted in 22 §13 |
| Stack block async, frame died | Correct by construction (§5 heap copy; F7 scribbles to prove) |
| Malformed block at catalogued API | Wrap-time fatal (§5.1), no host call made |
| Variadic / struct-arg / `HAS_CTOR` block | Wrap-time fatal (§7.4) |
| Guest block faults mid-invoke | Existing guest-fault path, exit 139, guest PC diagnostic |
| `dispatch_once` loser blocks | Wrapped, finalized by wrapper; guest dispose runs (§5.4) |
| Double/foreign release of guest block | §5.4 guard fatal 126 |
| Host-origin block invoked by guest | Not v1: lands outside guest regions → existing 126 diagnostic at `tl.c:1251`. Reverse trampolines are a later spec |

## 12. Open questions (carried from 22 §15, unchanged dispositions)

1. `BLOCK_HAS_CTOR` literals — which guests emit them; Phase 1 rejects (F10-style fixture with a C++-capture block when one is available).
2. Descriptor trailing-word reads by the host runtime (clone zero-fills 48 B; confirm no host-runtime read past byte 40 crashes — F3/F8 exercise it).
3. Signature-driven generic marshaling for recognized-but-uncatalogued blocks — attractive, but a wrong guess marshals silently wrong args; the §8.4 fatal stays until corpus data argues otherwise.
4. Cumulative `TL_MAX_STEPS` across nested invokes (§4.2) — trace first, redesign only on evidence.
5. `dispatch_main()` interplay — owned by 23-gcd; this spec's foreign-ctx machinery is what it will build on, but no claim is made here.
6. Weak byrefs / auto & finalizing blocks — classified unsupported until an ObjC fixture exists (OBJECT passthrough §5.3 covers the C-guest surface).

**Assumption stated plainly:** everything preserves today's identity-mapped
in-process memory model (guest VA == host VA for crossing pointers). If a future
out-of-process/arena mode lands, only the memcpy sites in §5/§6 change
(copy-in/copy-out via the registry — 22 §11.3); the registry, stubs, and
pairing invariants are written so that day is a localized edit, and the copy
sites carry a comment saying so.

## 13. Summary

Layer 1 makes blocks *safe*: the guest BlocksRuntime is emulated in guest
memory with guest copy/dispose helpers running in the interpreter, ending the
blind-forward corruption path. Layer 2 makes the interpreter *nestable* so host
threads can interpret guest code reentrantly. Layer 3 makes blocks
*crossable*: a guest heap block is cloned into a real host heap block (host
`isa`, cloned descriptor, capture-stub `invoke`) — or transported via `_f` —
and the stub interprets the original guest block per a per-API signature
record, with the dispose-pairing invariant enforced by construction and
asserted by counters in every fixture. libdispatch rows are the first
consumers and test drivers; ObjC block-only APIs reuse the identical machinery
once their bridge exists.
