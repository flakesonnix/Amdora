# 32 — Perf spec: drop per-access `sigsetjmp` from `rd_mem`/`wr_mem`/fetch fast paths (arm fault recovery only for non-region accesses)

| | |
|---|---|
| Agent | 32/50 — fault-path performance spec |
| Owns | One replacement: the per-access `sigsetjmp`/`g_fault_armed` dance in the interpreter's guest-memory path. Region-validated accesses become a bare `memcpy` with no jump-buffer setup and no signal-mask save; only accesses outside every registered region arm the existing `fault_handler` recovery. Fetch uses the loop head's already-proven `in_regions(pc,4)` verdict directly instead of re-validating through `rd_mem`. Design, semantics contract, and acceptance tests only — no code in this doc. |
| Parent plan | `agents-node/20-integration-plan.md` §3-M5 item 1 (`:257-260`): "Skip `sigsetjmp` on the validated fast path — `rd_mem/wr_mem` reinstall the fault handler per access (`:78-87`) while `CHECK_MEM` (`:77`) is a no-op. If the address is in a known region, plain `memcpy`; arm the handler only for unvalidated accesses." Acceptance at M5 end (`:274-275`: MIPS table before/after on `loop.c`, M3/M4 outputs byte-identical) |
| Baseline note | `20` was written against `cb7819c` (its `:78-87` is today's function shape). The working tree at writing already carries an uncommitted, partial M5.1: the region fast path landed in `rd_mem`/`wr_mem` (`src/tl.c:127-139`) but fetch still double-validates, three other armed sites remain open-coded, and the dead `CHECK_MEM` macro survived (§1). All `tl.c` line numbers below are that working tree — re-grep before implementing; this block is an active conflict zone (cf. `agents-next/31` §7-R8). |
| Out of scope | `in_regions` cost and its locking/cache protocol (`agents-next/31` — this spec *consumes* its containment verdict, §2-I1), guest-prot enforcement and host-always-RW materialisation (`agents-next/02`, `agents-node/07` §5.1), fault *classification* and the always-armed loop pad (`agents-next/44`), normalising the already-unaarmed atomic dereferences (§3.4), `g_store_gen` policy (`agents-next/33`), the interp→block-cache transition (`agents-next/33`) |

**Decision in one paragraph:** gate every guest-memory copy on the one question
the registry can already answer — *is the whole `[addr, addr+size)` inside a
single live region?* (`in_regions`, `tl.c:111-121`). **Yes:** bare `memcpy`, no
`sigsetjmp`, no `g_fault_armed` toggle, no signal-mask save — sound because a
registered region is host-mapped for exactly that range (§2-I2), so the copy
cannot fault except through a concurrent-unmap race or a registry/host desync,
both defined in §2-S5. **No:** keep today's behaviour bit-for-bit — arm
`fault_handler` around the same `memcpy` and *attempt it anyway* (host-malloc
pointers handed back to the guest are not in any region and must still read
through); on fault, the existing one-line diagnostic and `exit(139)`. Fetch
needs no `rd_mem` call at all: the loop head already proved
`in_regions(cpu.pc,4)` (`tl.c:1257`), so the 4-byte instruction fetch is a
direct `memcpy` from the validated `pc`. The four open-coded armed sites
collapse into one `guarded_memcpy` helper — which also fixes a live bug: the
`guest_stack_slot` landing pad returns with `g_fault_armed` still set
(`tl.c:634-635`), leaving a stale jump buffer armed for the next fault.

---

## 1. What exists today (verified in source, working tree)

| Fact | Evidence |
|---|---|
| Fault state: per-thread jump buffer + armed flag + fault address; handler `siglongjmp`s iff armed, else `_exit(128+sig)` | `tl.c:52-57` (`g_fault_jb`, `g_fault_armed`, `g_fault_addr`, `fault_handler`). Handler installed for SIGSEGV/SIGBUS at every `run_interp` entry (`:1253-1254`) and nowhere else |
| `rd_mem`/`wr_mem` fast path **already landed** (uncommitted): region ⇒ bare `memcpy`; non-region ⇒ open-coded `sigsetjmp` pad, `exit(139)` on fault | `tl.c:127-139`. This spec ratifies that shape as the contract (§2) and extends it to the sites below; it does not re-litigate it |
| Dead validation husk: `mem_ok` + `CHECK_MEM` macro, no callers left | `tl.c:125-126` (grep: definitions only). At `cb7819c` this no-op was the *only* check, hence M5.1 |
| Fetch double-validates: loop head proves `in_regions(pc,4)`, then `rd_mem(pc,4)` re-proves it (and, pre-fast-path, re-armed) | Gate `tl.c:1257`; fetch `rd_mem(cpu.pc,4)` at `:1286`, with `g_cur_pc` assigned between them (`:1285`) |
| `guest_stack_slot` arms per call **and leaks the armed flag**: landing pad `return 0` never clears `g_fault_armed` | `tl.c:630-637`, pad at `:634`. Callers: host-call stack-arg gathering (`:675-685`, `:1221-1228`). A later fault on this thread would `siglongjmp` into a dead frame |
| SIMD load/store arms per access, open-coded, no region check at all | `tl.c:1954-1962` (pads at `:1956`, `:1960`), `bytes` 1/2/4/8/16 from `:1950-1952`, staged through a 16 B stack buffer |
| STXR success path arms per store, correctly unlocking `atomic_lock` in the pad | `tl.c:2022`, inside the reservation check at `:2020-2027` |
| Pair load/store, register/unsigned-offset ld/st, `LDXR`, `LDAPR` go through `rd_mem`/`wr_mem` already | `tl.c:1922,1926` (pairs), `:1937-1939,2153,2161`, `:2016`, `:2060` — they inherit the fast path for free |
| Atomics that dereference directly are **already unarmed**: CAS-single, CASP-pair (under `atomic_lock`), `LDAR`/`STLR`, AMO fetch-ops | `tl.c:1985-1988`, `:2000-2006`, `:2034-2044`, `:2064+`. A fault there is the bare `_exit(128+sig)` today — pre-existing, not this spec's regression to fix (§3.4) |
| Loader contexts call `rd_mem`/`wr_mem` with **no handler installed** (binds `:445-466,551`): sound only because segment regions are registered at map time, before binds | `add_region(actual,actual+sz)` at `tl.c:576`; `sigaction` exists only at `:1253-1254`. Fast-path-only at load is a construction invariant, §2-I3 |
| `wr_mem` bumps `g_store_gen` exactly once per call, *before* validation, fast path included | `tl.c:135`. Block-cache invalidation (`agents-next/33`) reads this counter; its ordering is observable behaviour (§2-S4) |

Cost shape at `cb7819c` (the M5.1 motivation): 2–3 `sigsetjmp(…,1)` per guest
instruction (fetch + data + pair/SIMD), each saving/restoring the signal mask
in the jump buffer — the dominant per-access overhead `20` §4.2 blames for
`tl` sitting below the naive-interpreter band. In the working tree the
`rd_mem`/`wr_mem` share is gone; what remains per instruction is the fetch
re-validation (`in_regions` ×2 per instruction: `1257` + `1286`), the SIMD/
`guest_stack_slot` pads, and the armed-flag toggles on every slow access.

## 2. Semantics contract (must be preserved)

### 2.1 The two paths

- **S1 — Region-contained ⇒ direct copy, nothing armed.** If
  `in_regions(addr,size)` is true (whole-range single-interval containment,
  `agents-next/31` §2-S1, overflow-safe at `tl.c:119-120`), `rd_mem`/`wr_mem`
  are exactly `memcpy` to/from `(void*)(uintptr_t)addr`. No `sigsetjmp`, no
  `g_fault_armed` write, no landing pad. The jump buffer and signal mask are
  untouched, so an outer armed region (there are none nestable today, §2-S6)
  cannot be clobbered by a fast access.
- **S2 — Non-region ⇒ armed attempt, never a pre-denial.** If `in_regions`
  is false, `rd_mem`/`wr_mem` attempt the copy under `fault_handler`
  (`guarded_memcpy`, §3.1) exactly as today. Success is silent — this is the
  path host-`malloc` results, handler-stack words (`tl.c:889` registers it,
  but unregistered host allocations are the general case) and every other
  non-region pointer take. On fault: process exits **139** with the existing
  diagnostic byte-identical, reading address from `g_fault_addr`
  (`si_addr` — the first faulting byte, *not* the access base; a straddling
  access must keep reporting the faulting byte):
  `tl-run: guest memory fault reading %#llx at pc=%#llx` / `... writing ...`,
  `pc` from `g_cur_pc`. **Turning "not in a region" into an immediate 139 is
  the one forbidden simplification** — it breaks every guest that dereferences
  a host-heap pointer (`malloc_test` shape) and is silently wrong in a way no
  passing-run test would catch until Node does it.
- **S3 — Fetch: validated `pc`, one check total.** The loop-head gate stays
  the single validation (contract in §3.2): proven ⇒ direct 4-byte `memcpy`
  from `pc`; unproven ⇒ the existing import/tagged-pointer dispatch or exit
  126 (`tl.c:1258-1282`), unchanged. Fetch never armed-attempts a non-region
  `pc` — that asymmetry with S2 is today's behaviour and is preserved.
- **S4 — `wr_mem` side effects precede validation, exactly once.**
  `__atomic_fetch_add(&g_store_gen,1,__ATOMIC_RELAXED)` (`tl.c:135`) stays
  the first statement of `wr_mem`, once per call, on both paths, fault or
  not. (On a slow-path fault the process exits, so the bump is unobservable;
  on success it must match today's count — pair stores bump twice via two
  calls at `:1926`, SIMD stores bump zero times via their own copy at
  `:1961`. Both quirks are preserved here; `g_store_gen` *policy* is
  `agents-next/33`'s, §4.)
- **S5 — Exit codes, including the one documented divergence.** Slow-path
  fault: **139 for both SIGSEGV and SIGBUS** — the pads discard the
  `siglongjmp` value and call `exit(139)`; preserved verbatim. Fast-path
  fault (reachable only via §2.2's invariant violations): unarmed, so
  `fault_handler` falls through to `_exit(128+sig)` — **139** for SIGSEGV,
  **135** for SIGBUS, with no diagnostic line. The exit *code* for the SIGSEGV
  cases that actually occur (wild store to an RX page, raced unmap) is
  identical to today; the *diagnostic line* is lost until `agents-next/44`
  SF1's always-armed pad (or `agents-next/02`'s pre-access prot check) lands
  (§5-R1). No fixture may assert the diagnostic on a fast-path fault until
  then; slow-path diagnostics are asserted now (§6.3).
- **S6 — Armed state hygiene.** `g_fault_armed` is cleared on *both* exits of
  the guarded copy (success and landing-pad return) — fixing the
  `guest_stack_slot` leak (§1). The buffer is a single per-thread slot:
  arming is non-nestable, entry asserts `g_fault_armed==0` in debug builds,
  and the fast path (S1) never touches it at all — strictly safer than today,
  where every access overwrote the slot.
- **S7 — No new checks smuggled in.** No alignment requirement added
  (`memcpy` semantics preserved; callers pass 1/2/4/8 and SIMD 16 B), no prot
  check added (02/07 own enforcement), no PAC stripping added inside
  `rd_mem`/`wr_mem` (callers pass canonical addresses today), no `size`
  validation added. `in_regions` semantics themselves are `agents-next/31`'s.

### 2.2 Soundness invariants (what makes S1 legal)

- **I1 — Registry containment is truthful.** `in_regions(a,sz)` true ⇒ one
  live interval covers `[a,a+sz)`. Depends on `agents-next/31` making the
  scan race-free (today's unlocked binary search at `tl.c:111-121` can read
  torn entries under a concurrent `add_region` — a torn *true* sends the fast
  path to a possibly-unmapped address). Single-threaded this already holds;
  multi-threaded trust waits on 31 (§7).
- **I2 — Host coherence: region-contained ⇒ host-accessible.** Every byte of
  a registered region is host-mapped readable (loads/fetch) and — for the
  store case, modulo guest-prot — writable, for the region's whole lifetime.
  Loader segments are registered at `:576` as they are mapped; guest `mmap`
  registers at `:1097` on the host mapping it just created; stacks at
  `:2326/:2703`. The known hole is guest-prot vs host-prot mismatch (store to
  a host-RX `__TEXT` segment faults): that fault is a *guest* fault exiting
  139 either way (S5), so coherence-for-stores is required only up to the
  exit code, and full diagnostic restoration is sequenced with 02/44 (§7-R1).
- **I3 — Load-phase accesses are fast-path-only by construction.** Binds and
  fixups (`:445-466`) target segments registered at map time, before any
  `run_interp` installs the handler. This spec changes nothing there, but the
  contract is now load-bearing in the other direction: a slow-path access at
  load time would fault with no handler installed (default SIGSEGV death,
  not 139). Review must confirm no load-time `rd_mem`/`wr_mem` target can be
  non-region; if one ever is, installing the handler at load is that change's
  job, not a silent fast-path exemption.

## 3. Design

### 3.1 One guarded-copy helper; `rd_mem`/`wr_mem` rewritten on it

```c
/* The ONLY sigsetjmp site left in the file. Returns false iff the copy
 * faulted (fault_handler longjmped here); clears the armed flag on both
 * paths (S6). Caller decides: fatal diag+139, or soft-fail to 0. */
static bool guarded_memcpy(void *dst, const void *src, size_t n){
    if(sigsetjmp(g_fault_jb,1)){ g_fault_armed=0; return false; }
    g_fault_armed=1; memcpy(dst,src,n); g_fault_armed=0; return true;
}
```

`rd_mem`/`wr_mem` keep their signatures and become S1/S2 dispatchers:

```c
static uint64_t rd_mem(uint64_t addr,int size){ /* size 1,2,4,8 */
    uint64_t v=0;
    if(in_regions(addr,(uint64_t)size)){ memcpy(&v,(void*)(uintptr_t)addr,size); return v; }
    if(!guarded_memcpy(&v,(void*)(uintptr_t)addr,size)){
        fprintf(stderr,"tl-run: guest memory fault reading %#llx at pc=%#llx\n",
                (unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139);
    }
    return v;
}
static void wr_mem(uint64_t addr,uint64_t v,int size){
    __atomic_fetch_add(&g_store_gen,1,__ATOMIC_RELAXED);   /* S4: first, once */
    if(in_regions(addr,(uint64_t)size)){ memcpy((void*)(uintptr_t)addr,&v,size); return; }
    if(!guarded_memcpy((void*)(uintptr_t)addr,&v,size)){
        fprintf(stderr,"tl-run: guest memory fault writing %#llx at pc=%#llx\n",
                (unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139);
    }
}
```

Diagnostic strings are copied verbatim from `tl.c:130/:137` (log tooling and
fixtures grep them). The working tree's open-coded pads (`:130-131`,
`:137-138`) are replaced, not kept alongside — one armed implementation to
audit. `mem_ok`/`CHECK_MEM` (`:125-126`) are deleted with their last caller.

Optional, non-normative: `_Thread_local` fast/slow/fetch counters for the §6.5
measurement (single increment per access; if the measurement shows they eat
the win, drop them — the §6.1 grep gate and §6.3 fixtures carry acceptance
without counters).

### 3.2 Fetch: direct `memcpy` from the validated `pc`

`run_interp`'s loop head (`tl.c:1257`) already splits the world: `pc` in a
region (fall through to execute), or import/tagged dispatch, or exit 126. The
execute arm currently calls `rd_mem(cpu.pc,4)` (`:1286`), re-running
`in_regions` and (at `cb7819c`) re-arming. Replace with the validated fetch:

```c
g_cur_pc=cpu.pc;                                   /* unchanged: diagnostics below rely on it */
uint32_t insn; memcpy(&insn,(void*)(uintptr_t)cpu.pc,4);
```

Nothing else in the arm changes: step budget (`:1284`), trace line (`:1287`,
still prints the fetched `insn`), the `pc`/`next` locals (`:1288`). The
*residual window* is explicit: another guest thread can `munmap` the fetched
page between the `:1257` check and this `memcpy`. `agents-next/31` S7
(registry removed before host `munmap`) shrinks the outcome to "check says
false ⇒ clean 126/import path"; the remaining check→copy gap faults unarmed ⇒
S5's `_exit(139/135)`, no diagnostic. That window exists in the working tree
today (fast-path `rd_mem` at `:129` is equally unarmed after its own check);
this spec narrows it from two checks to one and documents it, it does not
close it — closing it is `agents-next/44` SF1's pad or 31's quiescence.

### 3.3 Remaining armed sites: same pattern, same diff

| Site | Migration | Preserved exactly |
|---|---|---|
| `guest_stack_slot` (`tl.c:630-637`) | Region-checked already (`:632`): `!in_regions ⇒ return 0` stays (this helper's non-region semantics are *soft-fail*, unlike `rd_mem`'s armed attempt — do not "unify" them); region ⇒ bare `memcpy`, pad deleted. Fixes the armed-flag leak (S6) as a side effect | Soft-fail 0 for non-region / out-of-range slots; only behaviour change is the desync/race fault at S5 instead of a spurious 0 |
| SIMD load/store (`tl.c:1954-1962`) | Gate on `in_regions(addr,bytes)`: true ⇒ bare `memcpy` to/from the existing 16 B stack buffer; false ⇒ `guarded_memcpy`, on false the existing `writing/reading` diagnostic + `exit(139)` from `:1956/:1960` verbatim | Buffer staging, `bytes` computation, writeback (`mode` handling after the copy) untouched; no `g_store_gen` bump added (S4 note) |
| STXR success store (`tl.c:2022`) | Gate on `in_regions(addr,sz)`: true ⇒ bare `memcpy`; false ⇒ `guarded_memcpy`, on false **unlock `atomic_lock` first**, then diagnostic + `exit(139)` | Locking discipline and the `ok`-gate at `:2021-2023`, including the post-store `g_store_gen` bump on success only |

### 3.4 Already-unarmed direct dereferences: inventory, no change

CAS-single (`:1985-1988`), CASP-pair (`:2000-2006`), `LDAR`/`STLR`
(`:2034-2044`) and the AMO block (`:2064+`) dereference `(void*)(uintptr_t)addr`
with host atomics/`memcpy` and *no* `sigsetjmp` today — a wild address there
is already the bare `_exit(128+sig)` with no diagnostic. This spec does not
add arming to them (that is `agents-next/44` SF2/F2's descriptor-plus-
classification work, and arming inside `atomic_lock` regions needs its
unlock-on-fault care taken case by case). It requires only: this diff does
not touch them, and does not regress them. Listed here so nobody later claims
M5.1 "made atomics unarmed".

### 3.5 What the diff touches, in total

`guarded_memcpy` + `rd_mem`/`wr_mem` rewrite (§3.1), the fetch `memcpy`
(§3.2), the three migrations in §3.3, deletion of `mem_ok`/`CHECK_MEM`.
Grep gate after: `sigsetjmp` occurs at exactly one site in `src/tl.c` (§6.1).

## 4. What does not change

- Diagnostic strings, `g_fault_addr`/`g_cur_pc` sources, exit codes 139
  (slow path, both signals), 126 (bad fetch PC), 124 (step budget) — §2-S5.
- `in_regions` containment semantics and cost (`agents-next/31` owns both);
  this spec calls it at exactly the same points as the working tree, minus
  fetch's duplicate.
- `fault_handler` body and install sites (`tl.c:54-57`, `:1253-1254`);
  handler *ownership* policy is `agents-node/13`/`agents-next/44`.
- `g_store_gen` bump sites and counts, including SIMD's missing bump (§2-S4)
  — invalidation coverage is `agents-next/33`'s audit, not a drive-by fix.
- Pair-store partiality: `wr_mem(addr)` then `wr_mem(addr+sz)` (`:1926`) —
  if the second half faults on the slow path the first store already landed.
  Native pair traps are likewise not atomic; no rollback is promised or added.
  (One `in_regions(addr,2*sz)` pre-check for pairs was considered and
  rejected: it would change the straddle semantics §6.3-4 pins.)
- Odd/unaligned `pc` inside a region (`guest+1` bind-bug shape, `agents-node/20`
  H4): still fetched as a garbage instruction at `pc+1`. M1.5's dispatch
  ordering fix owns that; fetch-direct at `:1257`-validated `pc` is identical.
- Host-call marshaling copies inside `host_call_dispatch` that dereference
  guest buffers on the host's behalf: untouched (44 source C).

## 5. Alternatives considered

| Design | Verdict |
|---|---|
| **Chosen: registry-gated fast path + one guarded slow path (§3)** | Minimal diff, matches the parent plan's M5.1 wording exactly, preserves the host-heap-pointer semantics (S2) that a denial-based design breaks, and composes with 31 (verdict source), 02 (prot), 44 (classification) without pre-empting any of them |
| Always-armed loop pad as the *sole* mechanism (44 SF1 shape: one `sigsetjmp` per `run_interp`, fast path faults into classification) | The right end-state for diagnostics, but a bigger change (landing-pad re-entry semantics) owned and gated by `agents-next/44`. This spec is deliberately the smaller M5.1 step; when SF1 lands it *subsumes* the slow path's diagnostic role and this spec's S5 divergence closes. Sequencing §7 |
| Deny non-region accesses outright (139 without attempting) | **Rejected**: breaks S2's host-pointer population — guest-visible behaviour change masquerading as a perf fix. The armed attempt is the semantics |
| Trust host page faults as validation (drop `in_regions`, always bare `memcpy`) | **Rejected**: every guest bug becomes a bare `_exit` with no `pc`/address diagnostic, and RX-store faults become indistinguishable from tl bugs. The registry check is one binary search (O(1)-ish after 31); the saving is the `sigsetjmp`, not the check |
| Keep per-access `sigsetjmp` (status quo ante `cb7819c`) | The cost M5.1 exists to remove; rejected by the parent plan |

## 6. Acceptance tests and measurement

Fixtures follow the existing pattern: `tests-src/*.c` are built to
`testdata/*.arm64` by the Makefile `guest-tests` loop (`Makefile:22`);
`make test` must stay green throughout (`agents-node/20` §3 preamble, M5
acceptance `:274-275`). Negative fixtures are manual invocations appended to
the `test` recipe in the same style as `:27-36`, asserting exit code (and
stderr where §2 requires it) — there is no expected-failure harness today, so
the assertions are explicit `test $? -eq N` lines, not new infrastructure.

1. **Grep gate (the M5.1 claim, made checkable).** After the change,
   `grep -n sigsetjmp src/tl.c` returns exactly one site (inside
   `guarded_memcpy`), and `CHECK_MEM`/`mem_ok` return nothing. Any other hit
   fails the milestone regardless of speed.
2. **Existing suite.** `make test` green, hello/fib/args/malloc/float/neon/
   thread outputs byte-identical ×3, exit codes unchanged. `malloc_test` is
   the S2 regression guard (host-heap pointers dereferenced by the guest must
   still succeed via the armed attempt); `thread_test` ×20 repetitions is the
   concurrent-reader smoke test for the §3.2 window (outcomes: clean pass, or
   S5's bare 139 — never a hang, never a wrong-result success).
3. **Slow-path fault fixtures (new `tests-src/faultpath_test.c`, one binary
   selected by argv, or siblings).** (a) Wild read: load from a fixed
   unmapped VA (e.g. `0x100000000`-class poison, verified unmapped on the
   host) ⇒ exit 139, stderr exactly matches
   `tl-run: guest memory fault reading 0x… at pc=0x…` with the faulting pc
   being the load's pc. (b) Wild store ⇒ same, `writing`. (c) SIMD wild store
   ⇒ same, `writing` (pins §3.3's migration). (d) Wild STXR with a prior
   reservation ⇒ exit 139, no hang (pins unlock-on-fault ordering is at least
   not a deadlock on the exit path). Each golden is captured from the
   *pre-change* tree and diffed — the point is bit-identical diagnostics.
4. **Boundary straddle.** 8-byte load at `region_end-4` within a guest
   `mmap`'ed page (containment false, S1/S2 boundary): behaviour must match
   the pre-change golden whatever it is on this host (armed attempt succeeds
   if the following host page is mapped, 139-with-diagnostic if not) — the
   fixture asserts *equality with the golden*, in both directions. This pins
   "no pre-denial, no prot invention" at the exact boundary a careless fast
   path gets wrong.
5. **Fetch paths.** (a) Existing suite covers in-region fetch (now direct).
   (b) Branch to a data label / unmapped VA ⇒ exit **126** with the existing
   not-in-guest-memory diagnostic, unchanged (S3: fetch never armed-attempts;
   if this fixture starts printing a memory-fault line, §3.2 was implemented
   as an `rd_mem` call — fail).
6. **Speed, per M5 protocol.** Calibration guest `loop.c` (`agents-node/20`
   M0 deliverable): 200M steps, no trace, before (working tree pre-change) vs
   after MIPS recorded. Required: strict improvement on the fetch-heavy loop
   (one `in_regions` + zero `sigsetjmp` per instruction, vs two checks today
   and three pads at `cb7819c` — report all three baselines if available),
   and no regression >5% attributable to the optional §3.1 counters (drop or
   gate them if so). Report the slow-path count on `loop.c`: it must be 0
   (pure-region workload) — a nonzero count means the fast path is not being
   taken and the MIPS number is measuring the wrong thing.

## 7. Risks and sequencing

| # | Risk | Mitigation |
|---|---|---|
| R1 | Fast-path fault loses the diagnostic line (store to host-RX segment, raced unmap): exit code preserved for SIGSEGV (S5), message gone until 02/44 | Documented divergence, not silent: §2-S5 + §6.3 asserts diagnostics only where they are guaranteed. Sequencing below makes 02 (host-always-RW + pre-access prot denial ⇒ fault becomes a *checked* 139) or 44 SF1 (pad ⇒ classified 139) the restoration path |
| R2 | Check→copy race vs concurrent guest `munmap` (fetch §3.2, data paths likewise) | 31 S7 registry-before-host-`munmap` shrinks it to the inter-instruction gap; residual outcome is S5's bare exit, never corruption (host `munmap`+remap at the same VA between check and copy can feed stale/wrong bytes — accepted, pre-existing in the working tree, closed only by quiescence in 31/44) |
| R3 | Torn `in_regions` true under concurrent registry mutation (pre-31 unlocked search) sends a fast copy to unmapped host pages | §2-I1 dependency: single-threaded sound today; multi-threaded trust gated on `agents-next/31` §3.2 landing. Do not land multi-threaded Node gates (M4) on this spec alone |
| R4 | Armed-state leak or slot clobber if a future site open-codes its own pad instead of `guarded_memcpy` | §6.1 grep gate (one `sigsetjmp` site) + S6 entry assert; review rule: new armed copies go through the helper |
| R5 | Slow path taken at load time (no handler installed, §2-I3) dies by default SIGSEGV instead of 139 | Construction invariant today (segments registered before binds); §6.2 suite + review must keep load-phase targets region-contained. If a future loader pass needs non-region reads, it installs the handler first — explicitly, in that change |
| R6 | Working-tree churn: parallel M5 work (regions `tl.c:59-125`, imports, TLS) is uncommitted and adjacent | Re-grep all §1 line numbers at implementation time; keep the diff confined to §3.5's list |

Sequencing within M5: with M5.2 (`agents-next/31` — alongside, since after
this spec the per-access cost is exactly the `in_regions` verdict this spec
keeps calling) and before the `agents-next/33` block-cache decision (a block
cache fetches/decodes without `rd_mem` per instruction; its validated-fetch
shape should reuse §3.2's proven-`pc` direct-copy discipline, and its
invalidation still reads the S4 `g_store_gen` bumps). It does not gate M3/M4
correctness work — the current working tree already runs the `rd_mem`/`wr_mem`
half of this spec — but honest M6 wall-time projections do: at `cb7819c`
costs they would be measuring the pads, not the interpreter.
