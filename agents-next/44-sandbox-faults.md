# 44 — Sandbox fault classification: guest faults inside V8 reservations vs tl bugs

| | |
|---|---|
| Agent | 44/50 — fault-classification spec |
| Owns | The policy that sits on top of the reservation service in `agents-node/19-v8-sandbox.md` §6.1-P0.4: given any fault (host `SIGSEGV`/`SIGBUS`, interpreter-detected fetch/access failure, or pre-access prot check), decide **which class** it belongs to and **what action** follows — deliver a Wasm trap to the guest handler, crash the guest with a named diagnostic, or abort as a real host/tl bug. Guard-page fault-side invariants and trap-handler interposition are part of this spec. |
| Inputs | `agents-node/19-v8-sandbox.md` (reservation shapes §1, collisions I6, risks R5/R6, P0.4 sketch, log vocabulary §7 — this doc is its detailed successor, not a replacement), `agents-node/13-signals.md` §4/§4.6/§5 (guest `sigaction` registry, host-handler ownership, Option C frame delivery), `agents-node/06-v8-startup.md` Phase 5 + G3 (Node's `SA_SIGINFO` SIGSEGV/SIGBUS trap handler and its chaining), `agents/09-threads-signals.md` §7.2/§7.4/§7.5 (classification discipline, landing pad), `agents/05-vm-memory.md` §7 + `src/vm.h` (`tl_vm_classify_fault` stub contract), `agents-next/42-worker-threads.md` §5.3/WK4 (secondary-thread fault labelling), current `src/tl.c` (cite by name; lines drift) |
| Output | This design. No code in this document's diff. §10 gates are the acceptance criteria. |

**Decision in one paragraph:** tl gets **one classifier, two entry
points, three actions**. Entry point A is pre-access: `rd_mem`/`wr_mem`/
fetch/atomic/vector paths consult the reservation tracker (19-P0.2,
extended in §3) *before* touching host memory and synthesise a fault
record on denial — deterministic, no host signal involved. Entry point
B is the always-armed per-thread landing pad: the host `SIGSEGV`/`SIGBUS`
handler (async-signal-safe, records scalars only, never looks anything
up) longjmps there and the *same* classifier runs in normal context.
Both feed a pure function
`classify(record, tracker_snapshot, handler_registry) → (class, action)`
with classes such as `wasm-trap`, `sandbox-guard`,
`unmapped-in-reservation`, `guest-wild`, `stack-overflow`,
`tl-desync`, `host-bug`. Actions are only: **deliver** (Wasm trap to the
recorded guest handler as interpreted guest code with a fabricated
guest frame — §7), **guest-crash** (named diagnostic, exit 139-class,
never silent), or **host-abort** (attributed tl bug, host backtrace).
The guest's `sigaction(SIGSEGV/SIGBUS)` is intercepted and recorded —
never forwarded, never host-`SIG_IGN` — and tl's host handler is never
replaced or blocked. A fault is only ever *deliverable* as a Wasm trap
when every predicate in §5 rule 3a holds; address-in-a-guard alone is
never sufficient. Anything ambiguous defaults away from delivery and
toward the louder of guest-crash/host-abort, because a wrongly delivered
trap masks a real bug and a wrongly suppressed exit is at least visible.

---

## 1. Scope and non-goals

In scope, all of it downstream of 19's reservation service:

- Fault **attribution**: sandbox front/trailing guards, uncommitted
  holes inside a reservation, Wasm-memory guards and OOB holes, trusted
  cage guards and poisoned trusted pointers, code-range prot faults,
  segment/stack faults, wild guest pointers, partially-reserved
  sandboxes, and genuine tl/host bugs — distinguished by rule, not by
  vibe (§5).
- Fault-handler **policy**: who owns the host disposition for
  SIGSEGV/SIGBUS forever, what the handler body may do, how the landing
  pad is armed, and how guest registrations are interposed (§4).
- **Trap-handler interposition**: how a `wasm-trap` classification
  reaches the guest V8 trap handler (recorded guest VA, fabricated
  Darwin arm64 siginfo/ucontext, Option C frame), chaining semantics,
  Mach-port registrations, and the anti-loop rules (§7).
- **Guard-page fault-side invariants**: what must be true of guards for
  classification to be sound (kind/owner/guest-prot stamped, host
  `PROT_NONE` permanently, nesting/specificity, partial-sandbox
  exception) (§8).

Out of scope (owned elsewhere, referenced not redesigned):

- Making the reservations/alignments/sub-commits happen at all —
  19 §6.1 P0.1–P0.3/P0.5/P0.6. This spec *consumes* its tracker; §3
  lists the extra fields classification needs from it.
- General signal delivery (SIGINT, masks, self-pipe, defaults) —
  `agents-node/13` §4. This spec only tightens §4.6's fault-signal row
  and adds the delivery that 13 deferred as "Option C" *for the
  Wasm-trap case*.
- A future tl JIT's own fault surface: when tl-generated code faults,
  the JIT must map host pc → guest pc and enter this classifier with
  `pc_owner=TL_JIT` (§9). The classifier contract is written so the JIT
  is a new record producer, not a new policy.

## 2. Where faults come from today — three sources, three gaps

| Source | Mechanism | Current tl behaviour | Gap this spec closes |
|---|---|---|---|
| **A. Pre-access (synthetic)** | Interpreter `rd_mem`/`wr_mem`, fetch, atomics, vector load/store check a tracker before dereferencing | `CHECK_MEM` is a no-op comment ("still try: may be host heap ptr"); `in_regions` is the only gate and it is also the fetch gate; fast path `memcpy`s directly | No kind/prot per region, so even a willing check could not tell a wasm guard from a sandbox hole. Denials today fall through to source B or silently succeed on host-mapped bytes the guest prot forbids |
| **B. Armed host fault** | `fault_handler` (`SA_SIGINFO`, installed per `run_interp` entry) `siglongjmp`s to the `rd_mem`/`wr_mem` pad when `g_fault_armed`, else `_exit(128+sig)` | Covers only the *slow* arm of `rd_mem`/`wr_mem` and the hand-armed vector/atomic copies. The `in_regions` fast-path `memcpy` is **unarmed**: a fault there exits 139 with no record at all. Landing pads `exit(139)` with a one-line `tl-run:` message — the same output for a Wasm OOB, a TypedArray overshoot, a wild guest pointer, and a tl bug | No always-on landing pad, no classification, no guest-pc/access context in the record, no chaining (§4.2 fixes the arming; §5 fixes the meaning) |
| **C. Host-call fault** | A forwarded host call (guest `memcpy` import, host libc reading a guest buffer, `qsort` comparator machinery) dereferences guest memory on tl's behalf | Unarmed except where the marshaller happened to arm; fault = bare `_exit(139)`; indistinguishable from B | No access descriptor for marshalled buffers, so a guest-buffer fault inside a host call cannot be attributed to the guest (or cleared of tl) (§3.2, §5 rule 1) |

19 §4-I6 named exactly this collision (tl handler vs guest trap handler
vs sandbox-guard crash all arriving as one SIGSEGV) and its R6 is the
risk this spec retires. Nothing below changes *where the reservation
bytes live*; it changes what a fault on those bytes is allowed to mean.

## 3. Inputs to the classifier

Classification is a pure function of three snapshots. If any input is
missing, the classifier must say so in its output (class suffix
`-unattributed` where §5 allows) rather than guessing silently.

### 3.1 The fault record

Built at the entry point, in normal context, before classification:

```c
typedef enum { ACC_LOAD, ACC_STORE, ACC_FETCH, ACC_ATOMIC_RMW } TlFaultAccess;
typedef enum { ARM_PREACCESS, ARM_RD_MEM, ARM_WR_MEM, ARM_VECTOR,
               ARM_ATOMIC, ARM_HOST_CALL, ARM_FETCH, ARM_NONE } TlFaultArm;

typedef struct {
    int      sig;            /* SIGSEGV/SIGBUS; 0 for pre-access/fetch-synthetic */
    int      si_code;        /* host si_code, or synthetic SEGV_ACCERR/MAPERR   */
    uint64_t fault_guest;    /* faulting byte, guest VA (bias-translated, §3.3) */
    uint64_t fault_host;     /* host VA from si_addr; == guest in identity v1     */
    uint64_t access_lo, access_hi;  /* whole guest access [lo,hi), for straddles */
    TlFaultAccess access;
    uint64_t pc;             /* guest pc of faulting instruction (or fetch pc)    */
    uint64_t sp;
    TlPcOwner pc_owner;      /* IMAGE, CODE_RANGE, SANDBOX_DATA, HOST, TL_JIT, ?  */
    TlFaultArm armed_by;
    int      thread_idx;     /* ThreadCtx index (42-WK2 tl_self_ctx)              */
    int      in_trap_delivery; /* depth counter snapshot (§7.4)                   */
} TlFaultRecord;
```

Rules for building it:

- `pc` is the guest pc of the *faulting instruction*, maintained eagerly
  by the interpreter (09 §7.3: never stale by more than one block), not
  the host pc. The host pc is captured separately for `host-bug`
  reporting and never used for guest attribution.
- For a multi-byte access straddling a page/region boundary (8-byte load
  crossing committed→guard, vector load spanning two regions), the
  record keeps the **whole access range**; `fault_guest` is the byte the
  hardware/kernel reported (pre-access path: the first denied byte).
  §5 classifies by the faulting byte's interval, and logs the straddle.
  Partial stores before the faulting byte are not rolled back — native
  semantics do the same; nobody may claim atomicity the hardware lacks.
- Atomics that fault mid-RMW (CAS page-crossing) are `ACC_ATOMIC_RMW`:
  never trap-deliverable (a Wasm atomic OOB is handled by V8's explicit
  checks in generated code, not by signal recovery, same as native);
  otherwise classified by address rule like a store.

### 3.2 The expected-access descriptor (the attribution anchor)

Before *every* armed host dereference — `rd_mem`/`wr_mem` slow arms,
vector copies, atomic pairs, fetch, and host-call buffer marshaling —
the caller writes a descriptor into the per-thread `ThreadCtx`:
`{lo, hi, need_prot, pc}`. The host handler copies only what is already
there (§4.2); after landing, classification rule 1 trusts the fault as
guest-attributable **only if** `fault_guest ∈ [lo,hi)` (or is the first
denied byte of that range). A fault with no descriptor, or a fault
outside the described range, is a host/tl bug by construction — this is
what separates "guest buffer faulted inside host `memcpy`" (source C,
descriptor set by the marshaller, guest-attributable) from "tl
dereferenced its own bad pointer" (no descriptor ⇒ `host-bug`, full
stop). Descriptors are cleared on every non-fault return; a stale
descriptor matching by coincidence is impossible because `pc` must also
match the recorded faulting instruction.

### 3.3 Tracker snapshot (what 19-P0.2 must additionally stamp)

19 §6.1-P0.2's tracker entries `{lo, hi, kind, guest_prot, host_prot,
owner}` are necessary but not sufficient for fault work. Classification
requires, per entry:

- **Kind** from an extended set: `SEGMENT, HEAP, STACK, STACK_GUARD,
  MMAP, SANDBOX, SANDBOX_GUARD_FRONT, SANDBOX_GUARD_TRAIL,
  SANDBOX_SENTINEL, SANDBOX_UNCOMMITTED` (implicit: inside a reservation
  with `guest_prot==NONE` and no more specific entry),
  `TRUSTED_CAGE, TRUSTED_GUARD, CODE_RANGE, WASM_MEMORY, WASM_GUARD,
  HOST_TABLE` (EPT/TPT/JSDT/CppHeap tables — outside the sandbox),
  `OTHER_GUEST`. The `SANDBOX_SENTINEL` page is the last page of the
  sandbox reservation (19 §1.2); V8 touches its *address*, never its
  bytes, so a dereference fault there is its own diagnostic.
- **Reservation id + parent**: Wasm memories and commits live *inside* a
  sandbox reservation (19 §1.1/§1.4). Entries nest; classification uses
  the **smallest containing interval** (specificity wins, §5 rule 0).
  A Wasm guard inside the sandbox is `WASM_GUARD`, not `SANDBOX_…`.
- **Current committed extent** for `WASM_MEMORY`: `[base, base+cur_size)`
  is RW; `[base+cur_size, base+reservation)` is a `PROT_NONE` hole that
  is still trap-range (§5 rule 3a). The tracker must update `cur_size`
  on grow/decommit — a stale extent misclassifies in both directions.
- **Sandbox completeness**: `FULL` vs `PARTIAL` (19 §1.2 ladder, P1.7
  detection). Partial reservations have no real guard bands; §5 rule 7
  handles the consequence honestly instead of pretending.
- `guest_prot` is the authority (05 §7.1); `host_prot` is recorded for
  desync detection (§5 rule 5). Guest page granularity is 16 KiB,
  host 4 KiB: host prot may be a *superset* within a guest page, never a
  subset where guest prot grants access.

Bias note: in v1 identity model `fault_guest == fault_host` (19 §6.1);
under a future 19-§6.3 bias window the record carries both, translated
per containing reservation (bias is per-range there). The classifier
works in guest VA throughout; host VA is a log field only.

### 3.4 Handler-registry snapshot

From 13 §4.1's `g_guest_sa[]`, the snapshot needs, for SIGSEGV and
SIGBUS: recorded handler VA (or DFL/IGN/none), `SA_SIGINFO` flag, and a
registration sequence number (so a handler registered *after* the fault
cannot retroactively claim it). Delivery eligibility in §5/§7 reads
only this snapshot; the registry is never mutated by classification.

## 4. Fault-handler policy

### 4.1 Ownership: tl's host handler is permanent

- tl installs its own `SA_SIGINFO` handler for SIGSEGV/SIGBUS once,
  before guest entry, and **never** replaces it, chains *through* it to
  a guest VA, or honours a guest block/ignore for these signals
  (tightens 13 §4.6 fault-row: recorded-`SIG_IGN` is *not* half-forwarded
  to the host for sync signals — a host `SIG_IGN` would suppress the
  very faults §5 must classify; the guest-visible effect of its `IGN`
  is reproduced by classification returning "guest-crash suppressed"
  only where §6 says so, which for sandbox/wasm classes is nowhere in
  v1).
- Guest threads never block SIGSEGV/SIGBUS: guest `pthread_sigmask`
  touching them updates only the recorded guest mask (13 §4.4), and the
  host mask for sync signals is tl-fixed unblocked. A blocked
  synchronous fault is undefined behaviour natively (09 §7.1); tl must
  not manufacture it.
- Host threads tl creates behind forwarded calls (framework threads,
  V8 platform workers via host pthreads) inherit tl's disposition by
  construction (they are host code in tl's process); a fault on such a
  thread with no guest descriptor is `host-bug` (§5 rule 1) — the
  landing pad is per-guest-thread, and host-only threads get the
  minimal abort path (§4.2), never a guest delivery attempt.

### 4.2 Handler body and landing pad (async-signal-safe, always armed)

The handler does **nothing** but: read the `_Thread_local ThreadCtx`
pointer, copy `{sig, si_code, si_addr}` into its preallocated fault
scratch, set `fault_pending`, and `siglongjmp` to the pad — or, if no
pad is valid on this thread, `_exit(128+sig)` after writing the minimal
record to a preallocated buffer (09 §7.1/§7.4 discipline: no locks, no
allocation, no registry lookup, no guest-memory access, no logging
formatting in signal context).

What changes vs today (source B, §2):

1. **The pad is always armed around the interpreter loop**, per thread,
   independent of any single `rd_mem` call: `sigsetjmp` before entering
   `run_interp`-class dispatch, re-validated each outer iteration.
   The `in_regions` fast path faults into classification instead of a
   bare `_exit`. (The descriptor, §3.2, is still per-access.)
2. **A fault while already classifying/delivering/panicking**
   (`in_trap_delivery > 0` or a `fault_handling` flag) does not
   re-enter: it escalates to the minimal-record `_exit` with class
   `host-bug-reentrant` in the preallocated buffer. Classifier code
   must be safe to abandon mid-way.
3. The pad's landing code runs §5 classification, then the §6 action.
   `deliver` (§7) returns into the interpreter loop; `guest-crash` and
   `host-*` actions never return.

### 4.3 Interposition of guest registrations

Intercepted in `host_call_dispatch` before the generic gate (13 §4.2
table applies; this section adds the fault-specific rows):

| Guest call | tl behaviour |
|---|---|
| `sigaction(SIGSEGV\|SIGBUS, act, old)` | Record into §3.4 registry (handler VA, flags, mask), write previous back to `old`, return 0. Host disposition untouched. `SA_SIGINFO` recorded as-is — delivery fabricates the frame (§7.2), it does not need the host to build one. |
| `signal(SIGSEGV\|SIGBUS, h)` | Same registry via 13's `signal()` sugar. Returns previous handler VA. |
| `sigaction` with `SIG_IGN`/`SIG_DFL` for sync signals | Recorded faithfully (guest code reading it back sees what it set, incl. Node's startup resets — 06 Phase 1); host stays tl's (§4.1). A recorded `DFL` means §6 guest-crash action, *not* host default re-raise, in v1 |
| `sigaltstack` | Recorded per thread (13 MVP no-op). When §7 delivery lands, `SA_ONSTACK` recorded stacks are honoured for the fabricated frame; until then delivery uses the guest stack with the §7.2 layout and logs the divergence |
| Mach exception-port registration (`mach_port_insert_right` / `thread_set_exception_ports` class calls touching SIGSEGV-equivalent ports) | **Never forwarded** to a real host port the guest could receive tl's faults on. Record the guest handler/port identity if extractable; delivery, if the pinned guest V8 actually uses this door, is synthesised through the same §7 path from classification. If no handler VA is extractable, log `mach-trap-deferred` and the guest keeps §6 named-crash behaviour. Node's POSIX path is `sigaction` (06 Phase 5), so Mach is a non-Node-guest (d8/Electron-class) contingency — verify against the pinned binary before implementing (§11) |
| `raise/kill(self, SIGSEGV)` | Not a fault: 13's pending-bit path. Classification is never invoked; a guest handler raising SIGSEGV on itself gets normal recorded-handler delivery, not §5. (Conflating self-raise with hardware faults is how wasm handlers get spuriously invoked.) |

Chaining falls out of recording, not of tl logic: Node's trap wrapper
stashes the previous handler VA and calls it for non-Wasm faults
(06 Phase 5). Under tl that previous VA is a recorded guest function;
when guest handler code calls it, it executes as ordinary interpreted
guest code. tl never invokes a guest handler except §7's delivery, and
never invokes the *previous* handler itself.

## 5. Classification: ordered rules

First matching rule wins. Every rule states all its predicates;
"addr ∈ X" means guest VA in the smallest containing tracker interval
(§3.3 specificity). The output is `(class, action, annotations[])`
where annotations carry e.g. `straddle`, `partial-sandbox`,
`handler-returned-same-pc`. Log strings reuse 19 §7's vocabulary
(`sandbox-guard`, `wasm-guard`, `segment`, `unmapped-in-reservation`,
`host-bug`) extended by this table.

| # | Predicates | Class | Action (§6) |
|---|---|---|---|
| 0 | `pc == TL_THREAD_EXIT_SENTINEL` / sigreturn sentinel landing | *not a fault* (09 §7.2.1) | resume normal control flow |
| 1 | No valid access descriptor, or `fault_guest ∉ descriptor range`, or `pc_owner ∈ {HOST, TL_JIT-internal}`, or fault during classification/delivery bookkeeping itself | `host-bug` (sub: `-reentrant`, `-undescribed`) | **host-abort** with host backtrace + last-good guest pc |
| 2 | Addr ∈ current thread's `STACK_GUARD` interval | `stack-overflow` | guest-crash (named `STACK_OVERFLOW`; V8's software stack-limit `RangeError` is guest code and never reaches here — reaching the guard means the software check was bypassed or C++ recursion ran away) |
| 3a | Addr ∈ `WASM_GUARD`, **or** addr ∈ `WASM_MEMORY` hole `[cur_size, reservation)`; **and** `access ∈ {LOAD, STORE}`; **and** `pc_owner == CODE_RANGE`; **and** a SIGSEGV/SIGBUS handler is recorded (§3.4); **and** sandbox completeness for the containing reservation is `FULL` (or the wasm guard interval is a real tracked host-`PROT_NONE` span, §8); **and** `in_trap_delivery == 0` | `wasm-trap` (19 log: `wasm-guard`) | **deliver** (§7) |
| 3b | Addr ∈ `WASM_GUARD` / wasm hole, but any 3a predicate fails (fetch access, pc outside code range, no handler recorded, partial sandbox) | `wasm-guard-undeliverable` | guest-crash, annotated with the failed predicate — this is the diagnostic 19-P0.4 promised for the pre-delivery phase |
| 4 | Addr ∈ `SANDBOX_GUARD_FRONT` / `SANDBOX_GUARD_TRAIL` (any access incl. fetch) | `sandbox-guard` | guest-crash. Native semantics for TypedArray overshoot past a `BoundedSize` guard (19 §1.2/§4-I6.3): the process dies inside V8's crash filter. tl mirrors the death, names the range. **Never** trap-delivered: these guards are not Wasm trap ranges, and delivering would teach corrupted JS that overshoot is recoverable |
| 5 | Addr ∈ `SANDBOX_SENTINEL` page | `sandbox-sentinel` | guest-crash (subclass of 4 in logs: `sandbox-guard subtype=sentinel`) |
| 6 | Addr ∈ `TRUSTED_GUARD`, or addr is a non-canonical/poison value with `pc_owner` guest (TPT tag-mismatch shape, 19 §1.3) and no containing interval | `trusted-guard` / `trusted-poison` | guest-crash. A trusted-pointer fault is never legitimate JS and never a Wasm trap; it means V8-internal corruption or a handle-substitution attempt reaching use |
| 7 | Addr ∈ any reservation interval (`SANDBOX`, `TRUSTED_CAGE`, cage, `CODE_RANGE`, …) with `guest_prot` denying `access` — includes uncommitted holes, decommit-as-`PROT_NONE` spans, `SANDBOX_UNCOMMITTED` | `unmapped-in-reservation` (19 log string) / `guest-prot` for `SEGMENT`/`HEAP`/`MMAP` kinds | guest-crash. Exception carved by 3a already: wasm holes were claimed earlier by specificity. A *store to guest-RX code* or *fetch from guest-RW data* lands here via the pre-access path (host mapping is RW, so no signal would ever fire — source A is the only witness) |
| 8 | Addr ∈ a tracked interval, `guest_prot` **grants** access, but host faulted anyway (host prot denies, or accessing a host-unmapped page inside a granted range) | `tl-desync` | **host-abort**, sub-labelled distinctly from `host-bug`: tracker↔host-map disagreement is a tl bug by definition (19 R3/R5 family), and the log must say which side lied (`guest_prot=RW host_prot=NONE`) |
| 9 | Addr ∈ no tracked interval; descriptor valid; `pc_owner` guest (`IMAGE`/`CODE_RANGE`) | `guest-wild` | guest-crash (wild/corrupted guest pointer, null+offset, Smi-as-pointer — the common corrupted-V8-heap shape). If the containing sandbox is `PARTIAL` and addr is adjacent to its emulated extent, annotate `partial-sandbox-suspect` (19-P1.7): still guest-crash, and the annotation is what stops anyone debugging it as a host bug |
| 10 | Addr ∈ no tracked interval; descriptor valid; addr lies in a known identity host-allocation range (v1 only: host `malloc` results the guest legitimately holds, e.g. EPT embedder objects) | `guest-wild` with annotation `identity-host-ptr` | guest-crash **only if** the access itself was prot-invalid for every plausible owner; otherwise this is indistinguishable from rule 1's tl bug — see the honesty note below |

Rule 0 (specificity) is applied before the table: compute the smallest
containing interval first, then match rules against its kind. Rules
3a/3b before 4/7 is exactly specificity doing its work (wasm guard
inside sandbox ⇒ wasm rules), not a special case.

**Honesty note on rules 9/10 (residual ambiguity, stated plainly):** in
the identity model, a corrupted guest pointer to an *untracked* address
and a tl bug dereferencing through a stale host pointer produce the same
observable (fault addr in no interval, guest pc nearby). The descriptor
+ `pc_owner` predicates separate the common cases — tl's own dereferences
carry no descriptor or a host pc (rule 1), guest instructions carry both
(rules 9/10) — but a tl bug *inside* the interpreter loop executing a
guest instruction's memcpy with a wrongly computed host address will
land in rule 9. That residual is accepted and mitigated, not denied:
rule-9 crashes are logged with descriptor, pc bytes, and host pc so the
/misattribution is visible in the fixture output (§10 gate F2 forces
both shapes and checks the labels differ where the predicates say they
must). Under the 19-§6.3 bias model rules 9/10 mostly evaporate
(everything guest is inside the window or exempted by range) — another
reason 19 sequences P0 first.

**Partially-reserved sandboxes** deserve their paragraph: with only
≥8 GiB actually reserved (19 §1.2), overshoot past a "guard" faults in
**unmapped space**, not in a tracked guard interval, and rule 9 fires.
tl must not fabricate trap recovery from adjacency vibes: rule 3a's
`FULL` predicate exists precisely so a partial sandbox can never
produce a delivered trap based on a guessed range. (A Wasm memory
inside a partial sandbox still gets its own tracked reservation+guard
from the guest's sub-reservation calls; if *those* intervals exist in
the tracker with real host `PROT_NONE`, 3a's predicate passes via the
guard-interval clause and delivery is sound. The reservation, not the
sandbox flag, is what makes a guard real.)

## 6. Actions

| Action | When | Behaviour |
|---|---|---|
| `deliver` | `wasm-trap` only (v1) | §7 frame delivery to the recorded guest handler. Returns to the interpreter only via §7.3's rules; every other outcome re-enters this table as a fresh classification with `in_trap_delivery` set |
| `guest-crash` | rules 2,3b,4,5,6,7,9,10 | One stderr block (§9 format), counters incremented, process exit **139** for SEGV-class / **135** for BUS-class (128+7) — matching the de-facto codes fixtures and shells already expect, now with a class name attached. On a secondary guest thread: labelled process exit per 42-WK4 (`guest thread <idx> start=<pc> rc=139 class=<…>`), never a fake JS `error` event, never a silent hang in the parent. A future refinement to true signal-death (`WIFSIGNALED` via restore + re-raise, 13 §4.5) is a signals-agent change; if it lands, only this row's exit mechanism changes, not classification |
| `host-abort` | rules 1, 8 | Abort-class exit (134 / `_exit(128+sig)` after dumping the preallocated record) with host backtrace, guest pc, descriptor, and both prots where rule 8 applies. Explicitly **not** 139: conflating `host-bug` with guest crashes in exit codes is how tl bugs get filed as guest bugs. `abort()` semantics (core, `SIGABRT`) are acceptable here — the process is already untrustworthy |
| `suppress-retry` | **never** | No classification resumes the faulting instruction in place. V8's trap handler either throws/diverts (observed via §7.3 pc change) or the fault is fatal. "Retry the memcpy" is how silent corruption loops are born |

One more action-shaped rule: a pre-access denial (source A) with class
`guest-prot` on an access the guest *could* have recovered from — there
is no such in-scope case in v1 (prot faults in segments/code are fatal
natively too; only Wasm memory OOB is recoverable, and that is 3a via
the host-fault path or its pre-access twin). If a future guest needs
recoverable prot faults (e.g. lazy-commit schemes), that is a new
class + rule, added to §5 — not a reinterpretation of `guest-crash`.

## 7. Trap-handler interposition (`wasm-trap` delivery)

This is 13's deferred Option C, scoped to exactly one case: a rule-3a
fault with a recorded guest SIGSEGV/SIGBUS handler. Everything else
keeps 13's MVP behaviour.

### Phase note (19-P0.4 sequencing, made explicit)

- **Phase 1 (named-crash only):** rules 3a/3b both take the
  `wasm-guard-undeliverable` guest-crash action with annotation
  `delivery=deferred`. Wasm modules relying on native trap recovery
  die where native Node recovers — logged as such, per 19 §6.1.4.
  Shipping Phase 1 as "Wasm works" is explicitly dishonest and the
  diagnostic must say `trap recovery not yet delivered`.
- **Phase 2 (this section):** 3a delivers. Phase 2 is a *gate* (§10-F3),
  not a follow-up nicety: sandbox-mode V8 with `--wasm` bounds-check
  elision is the designed population, and without delivery every Wasm
  OOB is a process crash.

### 7.1 Eligibility recap

Delivery requires *all* of: class `wasm-trap` (rule 3a predicates);
recorded handler ≠ DFL/IGN/none; `in_trap_delivery == 0`; delivery
landing point is a safe point (interpreter loop top / pad landing,
guest `Cpu` consistent, descriptor consumed). The handler VA is taken
from the §3.4 snapshot. If the snapshot handler is the *same VA* as a
handler currently being delivered to on another thread, that's fine —
registries are process-wide, frames are per-thread.

### 7.2 Frame fabrication (guest-view, Darwin arm64)

Built on the **guest stack** below the interrupted `SP` (or the recorded
`sigaltstack` if `SA_ONSTACK` was registered — §4.3), per 09 §7.5
narrowed to Darwin layouts (13 §5 Option C sketch):

- A Darwin arm64 `ucontext64`-shaped frame: saved `x0–x30`, `sp`, `pc`
  (= faulting guest instruction), `nzcv`, FP control/status as the
  guest Cpu holds them, plus the signal mask snapshot. Exact offsets
  are the signals agent's to pin against the SDK (13 §0 verified the
  `sigaction` layout; the ucontext layout is the same class of SDK
  fact and must be verified the same way before coding — §11).
- A guest `siginfo` block in guest memory: `si_signo`, `si_code`
  mapped from the host code (SEGV_MAPERR for guard/hole, SEGV_ACCERR
  for prot — host si_code where the entry was a real fault, synthetic
  on the pre-access twin), `si_addr` = `fault_guest` (bias-translated
  per §3.3 in the window model).
- Entry state: `pc = handler_va`, `x0 = sig`, `x1 = &siginfo`,
  `x2 = &ucontext`, `x30 = TL_SIGRETURN_SENTINEL_TRAP`, `sp` =
  frame base (16-byte aligned, guest ABI). The interrupted `Cpu` is
  *not* live in registers — it lives in the ucontext, which is the
  whole point: V8's handler inspects it, decides, and (normally)
  `siglongjmp`s/`throw`s out to its Wasm trap target inside guest code.

`run_guest_fn2`-style invocation (13 Option B) is **rejected for this
case**: the V8 handler needs the interrupted context, may longjmp out
of the interrupted stack, and returns to a sigreturn path — none of
which a fresh-frame callback vehicle provides. Option B remains 13's
vehicle for ordinary async signals.

### 7.3 Outcomes when the handler runs

The handler executes as interpreted guest code from the fabricated
frame. tl observes exactly one of:

| Handler behaviour | tl response |
|---|---|
| Diverts control out of the faulting instruction (guest `pc` on trap-exit/sigreturn path ≠ faulting pc, or C++ throw/longjmp lands in guest code) — the normal V8 trap path | Resume interpretation at the diverted pc. Clear `in_trap_delivery`. Count `wasm_trap_delivered`. The faulting load/store is *never* retried |
| Returns via `TL_SIGRETURN_SENTINEL_TRAP` with ucontext `pc == faulting pc` and no register change that alters the access | Reconstruct record with annotation `handler-returned-same-pc`; re-classify with `in_trap_delivery` **still set** → rule 3a fails its depth predicate → `wasm-guard-undeliverable` guest-crash. This is the anti-loop rule: a handler that "continues" a real fault must not spin the interpreter |
| Returns via sentinel with ucontext `pc ≠ faulting pc` (handler deliberately resumed elsewhere — the `OrContinue` shape) | Restore regs from ucontext, resume at restored pc. Bounded by the §7.4 loop guard |
| Calls the previous (chained) handler, which itself returns/diverts | Falls out naturally (§4.3): chained execution is guest code under the same frame rules; the outcome rows above apply at the outermost return |
| Faults again while executing | New fault record with `in_trap_delivery > 0`. Rules 3a predicates fail on depth ⇒ guest-crash (`…-in-trap-handler` annotation) if guest-attributable, `host-bug-reentrant` if not (§4.2.2). Never a nested delivery |
| Never returns (throws out through interpreted frames to JS) | Normal V8 behaviour; tl's frame is abandoned with the unwound guest stack. `in_trap_delivery` is cleared when control reaches a loop-top safe point whose pc is outside the handler VA range — the depth counter is derived from that check, not trusted from handler cooperation |

### 7.4 Loop and depth guards

- `in_trap_delivery` is a per-thread counter, max 1. Set on frame
  entry, cleared per §7.3 row 1/6 safe-point detection.
- Same-`pc`+same-`fault_guest` deliveries are counted; the 2nd delivery
  for the identical pair without intervening successful instruction
  retirement at a different pc escalates to guest-crash
  (`wasm-trap-loop`). Legitimate repeated traps (looping Wasm code
  faulting at the same pc on *different* iterations/data) retire
  instructions between deliveries and never trip this — the counter
  resets on forward progress, exactly like a watchdog should.

## 8. Guard-page invariants (fault-side)

19 owns *creating* guards (P0.1/P0.3: request-included bands recorded
whole, prot-raise denied, decommit-as-`PROT_NONE`). Classification is
sound only if these fault-side invariants also hold; each is checkable
in the §10 fixtures:

1. **Guards are host-`PROT_NONE` for the life of the reservation** —
   never committed, never host-allocator-reused (19-I4). A guard that
   ever becomes host-RW silently converts rule-4 faults into wrong-data
   reads; there is no classification fix for a destroyed guard, only
   detection: rule 8 fires if a *granted* access faults, and a guard
   access that *succeeds* is detectable only by the pre-access check
   (source A) — which is why guards must be tracker-denied at
   pre-access even though the host would fault anyway. Defence in
   depth is the design, not redundancy.
2. **Every guard interval is stamped** with kind, reservation id, and
   parent (§3.3) at reservation/commit time. An unstamped `PROT_NONE`
   span inside a reservation classifies as `unmapped-in-reservation`
   (rule 7) — sound but lossy; fixtures assert stamping so the lossy
   path stays unreachable in practice.
3. **Guard sizes are never pattern-matched** (19 §1.2: shipped V8s vary
   front/trailing accounting). Classification uses tracker intervals,
   assuming nothing about 32/64/288 GiB figures.
4. **tl's own guards are distinct intervals with distinct kinds**:
   guest-stack guard (`STACK_GUARD`, rule 2), vm.h window guards
   (`SEGMENT`-adjacent `GUARD` — folds into rule 7 `guest-prot` unless
   it is the stack guard), tl JIT-cache guards (future, `TL_JIT_CACHE`
   kind, rule 1 host-bug if a *guest* access lands there — guest code
   must never name tl's cache addresses, and an access that does is a
   corrupted pointer, rule 9 after the `pc_owner` check… entry kept
   explicit so the JIT agent doesn't improvise it).
5. **The sentinel page is tracked, not implied** (§3.3). If the guest's
   reservation accounting didn't include it as a separate interval,
   rule 7 catches the fault and the log loses only the subtype.

## 9. Diagnostics, counters, and threading notes

One line per classification (extends 19 §7; gated by the same
`TL_TRACE_VM=1`, no new env knob):

```
vm: fault addr_guest=0x… addr_host=0x… pc=0x… pc_owner=code_range \
    sig=11 si_code=1 access=load len=8 class=wasm-trap action=deliver \
    res=<id> kind=wasm_guard guest_prot=NONE thread=3 delivered=1
vm: fault addr_guest=0x… pc=0x… class=sandbox-guard action=guest-crash \
    res=<id> kind=sandbox_guard_trail access=load
vm: fault addr_host=0x… pc=0x…(last-good) class=tl-desync action=host-abort \
    guest_prot=RW host_prot=NONE
```

Mandatory fields on *every* fault exit (the end of bare 139): guest pc,
fault guest addr, class, action, reservation/kind or `none`, access,
thread index. Crash/Abort blocks print the same fields to stderr
unconditionally (trace-gating the *diagnostic* would recreate today's
unattributed deaths outside `TL_TRACE_VM`).

Counters (process-wide atomics, printed in the exit block when nonzero):
`faults_by_class`, `wasm_trap_delivered`, `wasm_trap_deferred`,
`guest_crashes_by_class`, `host_bugs`, `tl_desyncs`. §10 gates read
counter deltas, not log grepping, wherever the harness can.

Threading: classification reads the tracker under its lock, then
*drops* it before delivery (the handler runs guest code that may
`mmap`/`mprotect` and re-enter the tracker). The record + descriptor
are per-thread scalars — no lock is ever held across `run_interp`, a
guest handler invocation, or a host call (42-WK6 audit applies to all
new code here). A concurrent VM op that unmaps/commits a range another
thread is faulting on is excluded by 05 §7.4 quiescence; if it happens
anyway the symptom is rule 8, correctly labelled a tl bug.

## 10. Work list and gates

Prerequisites (owned elsewhere; verify, don't rebuild): 19-P0.2 tracker
with §3.3 fields, 19-P0.3 VM-op policy (guard prot-raise denied,
decommit-as-`PROT_NONE`), 13 §4 registry + sync-signal rows, 09 §7.4
landing-pad shape, 42-WK2 `tl_self_ctx`.

| ID | Change | Gate |
|---|---|---|
| SF1 | Always-armed per-thread landing pad (§4.2): handler body records scalars only; fast-path faults classified; reentrancy escalation to minimal-record `_exit` | F0, F2 |
| SF2 | Expected-access descriptor in `ThreadCtx`, set/cleared at every armed deref incl. host-call marshaling (§3.2) | F2 |
| SF3 | Pre-access prot/kind check in `rd_mem`/`wr_mem`/fetch/atomics/vector via tracker; denials synthesise the same record as host faults (§5 entry A) | F1 |
| SF4 | `TlFaultRecord` + pure classifier (§3.1/§5) + §9 logging/counters; guest-crash/host-abort actions (§6) | F1, F2 |
| SF5 | Sync-signal registration interposition incl. Mach-port recording, no-`IGN`-half-forward exception (§4.3) | F1, F3 |
| SF6 | Phase-2 delivery: guest frame fabrication (§7.2), outcome handling (§7.3), loop/depth guards (§7.4) | F3 |
| SF7 | Tracker stamping for §3.3 kinds/extents/completeness + specificity lookup | F1 |
| SF8 | `host-bug`/`tl-desync` injection hooks (test-only) so F2's negative controls don't need real memory corruption | F2 |

| Gate | Fixture | Expected |
|---|---|---|
| **F0** pad/discipline (no V8) | Synthetic arm64 guest: unarmed-fast-path fault (registered RW region, host `PROT_NONE` injected via test hook), null deref, fetch from data segment | All classified + named (no bare 139); reentrant-fault hook exits via minimal record, host survives to print it |
| **F1** reservation shapes | Extended 19-§8.1 synthetic guest, one touch per shape: front guard, trailing guard, sentinel page, uncommitted hole, committed-then-decommitted span, trusted-cage guard, store-to-RX-code, fetch-from-sandbox, stack-guard overflow, segment prot violation | Each prints its §5 class (`sandbox-guard`, `…subtype=sentinel`, `unmapped-in-reservation`, `trusted-guard`, `guest-prot`, `stack-overflow`) with `action=guest-crash`; counters match; host process clean between cases (fresh worker per case) |
| **F2** attribution negatives | SF8 injections: (a) tl-internal bad deref, no descriptor → `host-bug`; (b) guest-Prot granted / host denied (desync) → `tl-desync`; (c) guest wild pointer to untracked addr → `guest-wild`; (d) host-call `memcpy` onto a guard addr → `sandbox-guard` (guest-attributed via descriptor); (e) rule-9/10 ambiguity pair (§5 honesty note) | Labels exactly per rules 1/8/9/10; (a)/(b) exit ≠139 with host backtrace; (c)/(d) exit 139 named. Any mislabel fails the gate — this is the gate that proves the classifier earns its keep |
| **F3** Wasm trap delivery | Synthetic Wasm-shaped fixture (tracked wasm reservation + guard, code-range guest code doing OOB load, recorded `SA_SIGINFO` handler that (i) throws to a guest catch, (ii) chains to previous-handler stub, (iii) returns unchanged-pc, (iv) faults inside itself); then real guest: Wasm module with deliberate OOB → JS catches `RangeError`-class trap and continues; TypedArray OOB → `sandbox-guard` crash | (i) JS-visible trap, execution continues, counter `wasm_trap_delivered≥1`; (ii) chain stub observed; (iii) `handler-returned-same-pc` crash, no spin; (iv) `…-in-trap-handler` crash, no nested delivery. TypedArray case must **not** deliver |
| **F4** real sandbox guest | Pinned sandbox-built `d8`/Electron-smoke (19 §8.3 corpus): TypedArray OOB, large `ArrayBuffer`, Wasm OOB module, worker-thread JS | Matches 19-§8.3 expectations now with §5 class names; no `exit 139` line lacks a class; partial-sandbox forced-failure run (19 §8.5 shape) logs `partial-sandbox-suspect` annotations and refuses trap delivery from guessed ranges |
| **F5** churn/threads | 19-§8.5/F3 fixtures ×20 create/destroy + trap delivery from a secondary guest thread (42 substrate) | No leaked mappings, no stale intervals classifying live faults, secondary-thread delivery on that thread's stack; secondary-thread guest-crash is WK4-labelled process exit |

## 11. Risks and open questions

1. **Darwin `ucontext64` layout fragility (§7.2).** The fabricated frame
   must match what the pinned guest V8's handler actually reads
   (`uc_mcontext` register block offsets). Pin it against the SDK +
   the pinned binary's handler disassembly before SF6; if the layout
   proves version-fragile, Phase 2 slips and Phase 1's named-crash
   remains the honest state — do not ship a guessed frame.
2. **Mach-port door (§4.3).** Whether the pinned non-Node guests use
   Mach exceptions vs signals for trap handling is unverified. If Mach
   is load-bearing and no handler VA is extractable, those guests stay
   at Phase 1. Verify early; it decides SF5's size.
3. **Rule 9/10 residual ambiguity** (§5 note). Accepted with logging
   mitigation; F2(e) exists so the ambiguity is *measured*, not argued
   about. The bias model (19 §6.3) is the structural fix.
4. **16 KiB guest vs 4 KiB host granularity.** A guest-committed page
   may be host-committed at 4 KiB granularity with a superset prot in
   the tail sub-pages (05 §4.2). Pre-access checks use guest prot;
   host faults use rule 8 only when guest prot grants and host denies
   the *faulting byte's* sub-page. Fixtures must include a mid-guest-page
   boundary case or this will be rediscovered as flake.
5. **Explicit-check Wasm** (`--wasm-trap-handler=false` class builds,
   bounds checks in generated code): OOB becomes a guest `RangeError`
   throw with no fault at all. Classification must handle the *absence*
   of faults gracefully — it does (rules only fire on records) — but
   test corpus must include one explicit-checks module so nobody
   "fixes" a non-bug.
6. **Handler-frame vs guest `sigaltstack`/`SA_ONSTACK`** (§4.3): until
   the recorded altstack is honoured, handlers that require it
   misbehave. V8's handler doesn't (it runs on the thread stack it was
   invoked on natively — which under tl is the fabricated frame's
   stack, close enough by construction). Recorded, logged, deferred.
7. **`si_code` fidelity on the pre-access twin.** Synthetic codes are
   tl's mapping (`ACCERR` for prot, `MAPERR` for guard/hole), not the
   kernel's. A guest handler branching on `si_code` beyond
   MAPERR/ACCERR distinction would diverge — V8's doesn't, but pin the
   claim against the pinned handler before F3.

## 12. References

- `agents-node/19-v8-sandbox.md` — the parent spec: sandbox/trusted/
  code-range layouts (§1), guard derivation and `BoundedSize`
  overshoot (§1.2), trap-handler collision (§4-I6), risks R5/R6,
  P0.2 tracker + P0.3 VM-op policy + P0.4 fault sketch (§6.1), log
  vocabulary (§7), fixtures (§8). This doc implements P0.4/FaultRecord
  detail; where they differ, §5's rules are the operative ones and
  19's §7 strings are preserved.
- `agents-node/13-signals.md` §4.2/§4.6 — registry/intercepts this spec
  extends for sync signals; §5 Option C — the frame-delivery sketch
  §7 scopes to Wasm traps.
- `agents-node/06-v8-startup.md` Phase 5, §5-item-13, G3 — Node's
  SIGSEGV/SIGBUS `SA_SIGINFO` registration + previous-handler chaining
  that interposition must preserve.
- `agents/09-threads-signals.md` §7.1–§7.5 — async-safety discipline,
  classification-before-delivery ordering, landing pad, sentinel-frame
  delivery (`TL_SIGRETURN_SENTINEL` lineage of §7.2's trap sentinel).
- `agents/05-vm-memory.md` §7.1–§7.4 + `src/vm.h`
  (`tl_vm_classify_fault`, `TlVmRegionKind`) — the guest-prot authority
  and the stub signature §3.3 extends with sandbox kinds.
- `agents-next/42-worker-threads.md` §5.3/WK2/WK4/WK6 — per-thread
  context, secondary-thread fault labelling, lock audit.
- Current `src/tl.c` (by name): `fault_handler`, `g_fault_armed`,
  `rd_mem`/`wr_mem` (+ vector/atomic armed copies), `in_regions`,
  `run_interp` handler install, `host_call_dispatch` intercept table.
