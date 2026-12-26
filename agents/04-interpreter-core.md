# 04 — Interpreter Core

Fetch–decode–execute loop, block execution, host-call fast path,
step/trace/debug counters, and `blr` to an imported symbol.

**Priority: correctness over speed.** Every guest instruction is fetched,
decoded, and executed in program order through the core loop. There is no
decoded-block cache, no block chaining, and no instruction reordering in this
version. Optimizations that would change observable semantics (self-modifying
code, precise faults, single-step boundaries) are deferred to a future
JIT/block-cache design (see §8). Where a shortcut is possible but would create
a second code path that must be kept equivalent, this document chooses the
single, obviously-correct path.

## 0. Assumptions and ownership

This agent owns the *loop*, not the instruction semantics. It assumes the
following contracts from sibling components (names are illustrative; align
them with the shared headers):

| Component | Contract relied on here |
|---|---|
| Guest profile | AArch64-like: fixed 4-byte instructions, `BL`/`BLR` write the return address to `X30` (LR), `BR`/`BLR` are indirect control transfers |
| `CpuState` | Per-vCPU register file (`x[0..30]`, `sp`, `pc`), memory backend handle, runtime pointer. One `CpuState` per guest thread/vCPU; never shared between threads |
| Memory backend | `mem_fetch_u32(pc, &word)` validates the mapping and read permission and returns the guest-order instruction word. Guest memory is never dereferenced through a raw host pointer by the core |
| Decoder | `decode(raw) → DecodedInsn`, or a decode-fault result. Flags control flow (`is_control_flow`) so the core knows a block ends after this instruction |
| Executor | `execute_one(cpu, &insn)` performs exactly one instruction (see precise-fault contract in §3.3) |
| Loader / import resolver | Owns the trampoline page, the import table (name → host function + ABI marshalling), and lazy resolution |
| Host ABI marshaller | Turns a guest-ABI call into a host call and back (register/stack/TLS conventions). The core only decides *that* a host call happens, and where execution resumes |

Out of scope here: individual instruction semantics, guest memory mapping,
relocation/GOT/PLT construction beyond what the loop must handle (§5.3),
signal delivery to the guest, and threading/scheduling.

## 1. The fetch–decode–execute loop

### 1.1 Shape

One dispatch loop (`interpreter_run`) repeatedly:

1. Checks for an asynchronous stop request (block boundary only, §6.4).
2. Checks whether `pc` is inside the trampoline page — the **host-call fast
   path** (§4). This runs *before* any fetch, on every iteration.
3. Otherwise executes one **block** (§2) of guest instructions.
4. Translates internal block outcomes (`BLOCK_DONE`, `TRAMPOLINE_HIT`) into
   "continue dispatching"; only terminal outcomes are returned to the caller.

There is exactly one place where a guest PC becomes a host call (the
trampoline check) and exactly one place where a host call resumes guest
execution (the trampoline dispatcher, §5.2). All control-transfer
instructions (`b`, `bl`, `br`, `blr`, `ret`, …) are handled uniformly: they
retire as guest instructions, set `pc`, end the block, and the *next* dispatch
iteration re-classifies the new `pc`. No executor case needs to know whether
its target is guest code or an import.

### 1.2 Pseudocode

```c
typedef enum {
    /* Terminal results, returned to the caller of interpreter_run() */
    STOP_STEP_LIMIT,        /* step budget exhausted (checked pre-instruction) */
    STOP_BREAKPOINT,        /* pc matched a breakpoint, insn not executed    */
    STOP_FETCH_FAULT,       /* pc unmapped / unreadable / misaligned         */
    STOP_DECODE_FAULT,      /* fetched word is not a valid guest insn        */
    STOP_EXEC_FAULT,        /* insn faulted (precise: pc == faulting insn)   */
    STOP_UNRESOLVED_IMPORT, /* trampoline slot's import could not resolve    */
    STOP_TRAMPOLINE_FAULT,  /* pc in trampoline page but not a valid slot    */
    STOP_GUEST_EXIT,        /* guest asked to terminate (e.g. exit syscall)  */
    STOP_REQUESTED,         /* async stop flag set by debugger/host          */
    STOP_INTERNAL_ERROR,

    /* Internal only: never escape interpreter_run() */
    RC_BLOCK_DONE,          /* control transfer retired, or block cap hit    */
    RC_TRAMPOLINE_HIT,      /* pc entered trampoline page mid-block          */
    RC_HOST_CALL_DONE,      /* host import returned, resume at return pc     */
} RunStop;
```

```c
RunStop interpreter_run(CpuState *cpu, RunControl *ctl)
{
    for (;;) {
        if (cpu_stop_requested(cpu))
            return STOP_REQUESTED;

        /* Fast path first: a trampoline pc is host code, not guest code.
           Fetching/decoding it as guest instructions would be wrong. */
        if (is_trampoline_pc(cpu, cpu->pc)) {
            RunStop r = dispatch_host_call(cpu, cpu->pc, ctl);
            if (r != RC_HOST_CALL_DONE)
                return r;
            continue;               /* resume pc re-classified at loop top */
        }

        RunStop r = execute_block(cpu, ctl);
        if (r == RC_BLOCK_DONE || r == RC_TRAMPOLINE_HIT)
            continue;               /* next pc is classified at loop top   */
        return r;                   /* terminal: fault / step / breakpoint */
    }
}
```

### 1.3 Why the trampoline check is before fetch, every iteration

The trampoline page contains *host* machine code (native stubs built by the
loader). It lives at guest-visible addresses so that guest code can call it
with ordinary `bl`/`blr`, but its bytes are meaningless to the guest decoder.
Therefore the check is not an optimization layered on top of the fetch path;
it is the correctness mechanism that separates "execute as guest" from
"dispatch to host". Two cheaper-looking alternatives are rejected:

- **Special-casing `BLR`/`BR` in the executor** ("if target register is in the
  trampoline range, call the import"): duplicates the dispatch decision in
  every indirect-transfer case, misses fall-through entry (§4.2), and creates
  a path whose `LR`/counter semantics can drift from the main one. A future
  peek in the `BLR` executor may *skip re-entering dispatch* for speed, but
  only by calling the same `dispatch_host_call()` helper (§8).
- **Checking only at block entry**: a block normally ends at the transfer that
  enters the trampoline, so block-entry-only checking would suffice for
  `bl`/`blr`/`br`. It would still mis-fetch if execution *falls through*
  sequentially across the boundary into the trampoline mapping, and it breaks
  the moment block chaining is added. The per-instruction range test is two
  compares; correctness wins.

## 2. Block execution

### 2.1 What a "block" is in the interpreter

A block is an **execution slice**, not a translated unit. Nothing is
pre-decoded ahead of execution. `execute_block` fetches, decodes, traces, and
executes one instruction at a time, and stops *after* retiring an instruction
that ends the block. A block therefore ends immediately after:

- any control-transfer instruction retires (`b`, `bl`, `br`, `blr`, `ret`,
  exception-generating ops such as `svc`, …), whether taken or not — the
  fall-through successor starts a fresh block;
- the per-block instruction cap is reached (§6.3), keeping the loop
  interruptible and giving debugger/statistics code a regular cadence;
- a step-budget, breakpoint, trampoline, or fault boundary is reached
  (§3, §6).

Straight-line fall-through instructions stay in the same block. There is no
block chaining: after a taken branch, dispatch re-enters through the loop
top, where the trampoline check, stop flag, and counters all run again.

### 2.2 Why blocks are not pre-decoded

Pre-fetching a whole block before executing any of it is the obvious speed
optimization — and it is incorrect under self-modifying code: an early store
in the block that overwrites a later instruction in the same block would
execute the stale fetched bytes. The incremental loop makes self-modifying
code correct *for free*, because every instruction is fetched after all
previous instructions have retired. The same argument covers code written by
another thread mid-block. Any future block cache must re-establish this
property explicitly (§8); the interpreter simply never violates it.

### 2.3 Pseudocode

```c
static RunStop execute_block(CpuState *cpu, RunControl *ctl)
{
    uint32_t n = 0;
    ctl->debug->blocks_executed++;   /* counted on entry, after dispatch */

    while (n < ctl->max_insns_per_block) {   /* clamped to [1, cap_max] */

        /* Same classification as the dispatch loop, per instruction:
           sequential fall-through into the trampoline page, or a
           transfer that did not flag is_control_flow, still lands here. */
        if (is_trampoline_pc(cpu, cpu->pc))
            return RC_TRAMPOLINE_HIT;

        if (step_budget_exhausted(ctl))
            return STOP_STEP_LIMIT;          /* nothing retired this round */

        if (breakpoint_hit(cpu, cpu->pc))
            return STOP_BREAKPOINT;          /* insn NOT executed/counted  */

        /* ---- fetch ---- */
        uint32_t raw;
        FetchResult fr = mem_fetch_u32(cpu, cpu->pc, &raw);
        if (fr != FETCH_OK) {
            ctl->debug->fetch_faults++;
            return STOP_FETCH_FAULT;         /* pc unchanged: faulting pc  */
        }

        /* ---- decode ---- */
        DecodedInsn insn;
        if (decode_insn(raw, &insn) != DECODE_OK) {
            ctl->debug->decode_faults++;
            return STOP_DECODE_FAULT;
        }
        insn.pc = cpu->pc;

        trace_insn(cpu, ctl, &insn, TRACE_PRE_EXECUTE);

        /* ---- execute (one instruction, precise-fault contract §3.3) ---- */
        ExecResult er = execute_one(cpu, &insn);
        if (er != EXEC_OK) {
            ctl->debug->exec_faults++;
            trace_insn(cpu, ctl, &insn, TRACE_FAULT);
            return (er == EXEC_GUEST_EXIT) ? STOP_GUEST_EXIT
                                           : STOP_EXEC_FAULT;
        }

        /* ---- retire point: the ONLY place retirement is counted ---- */
        ctl->debug->insns_retired++;
        if (ctl->step_budget != STEP_BUDGET_UNLIMITED)
            ctl->step_budget--;
        n++;
        trace_insn(cpu, ctl, &insn, TRACE_RETIRED);

        if (insn.is_control_flow)   /* execute_one set pc to the target */
            break;                  /* block ends AFTER this insn retires */
        /* else execute_one set pc to the next sequential instruction */
    }
    return RC_BLOCK_DONE;
}
```

### 2.4 Fetch details

- `mem_fetch_u32` goes through the memory backend every time: it validates
  that `pc` is mapped and readable as code, and returns the word in guest
  byte order. The core never assumes a host pointer equals a guest address.
- PC alignment is a fetch-time fault: for this guest profile an instruction
  address must be 4-byte aligned. A misaligned `pc` produced by a corrupted
  `blr` target therefore faults at fetch on the *next* dispatch, with `pc`
  still pointing at the bad address — precise and debuggable. (The `BLR`
  executor may check alignment early, but the fetch check remains the
  authority; the core does not trust producers.)
- No instruction cache is consulted in v1. If one is added later it must be
  keyed by guest address *and* invalidated on any write to the covered range
  (§8).

## 3. Contracts the loop relies on

### 3.1 `execute_one` and `pc`

On `EXEC_OK`, `execute_one` must leave `cpu->pc` holding the *next* pc:
the target for a control transfer, or `pc + 4` for straight-line code. The
loop does not advance `pc` itself, so there is a single owner of the
next-pc computation (the executor, which knows taken/not-taken and delay
semantics if a future profile needs them). On any fault result, `pc` must
still equal the faulting instruction's address, and no register/memory
effect of that instruction may be visible (next section).

### 3.2 `is_control_flow`

Set by the decoder/executor for every instruction that can redirect
execution or raise a synchronous exception/trap, including not-taken
conditional branches: the block ends after a conditional branch retires
regardless of outcome, and the successor (taken target or fall-through)
starts a new block. This keeps block boundaries independent of branch
prediction and makes the block counters deterministic.

### 3.3 Precise faults

The core's accounting assumes precise exceptions:

- A faulting instruction is **not** counted as retired, does not consume
  step budget, and is reported with `pc` at the faulting instruction.
- Partial effects of a multi-effect instruction (e.g. a load-pair whose
  second load faults) must be suppressed by the executor/memory layer —
  either pre-validation or rollback — before returning the fault. The loop
  cannot roll back what it cannot see.
- Counters and trace state therefore always describe fully retired guest
  instructions plus separately counted faults (§6.1).

## 4. Host-call fast path: PC-in-trampoline detection

### 4.1 The trampoline page

The loader maps a host-executable page at a fixed guest-visible address
range and fills it with fixed-size slots, one per import. Slot `i` at
`trampoline_base + i * slot_size` is the guest-callable address of import
`i`. (For the real host-execution path each slot holds a tiny native stub
that loads its import id and calls the runtime; the interpreter never
executes those bytes — §4.3.) Runtime state:

```c
typedef struct {
    uint64_t base;          /* first guest-visible trampoline address      */
    uint64_t size;          /* total bytes of the trampoline mapping       */
    uint32_t slot_size;     /* fixed, power of two (e.g. 16)               */
    uint32_t import_count;
    ImportEntry *imports;   /* indexed by slot                             */
} TrampolinePage;
```

### 4.2 Detection

```c
static bool is_trampoline_pc(const CpuState *cpu, uint64_t pc)
{
    const TrampolinePage *t = cpu->trampoline;
    if (!t)
        return false;
    /* Unsigned subtraction: one range test, no overflow case to handle. */
    return (pc - t->base) < t->size;
}
```

Properties the design relies on:

- **Checked before fetch, per instruction** (§1.3), so direct (`bl`), indirect
  (`blr`/`br`), return-to-trampoline, and sequential fall-through entry all
  take the same path.
- **Guest-unwritable:** the mapping is host-private; the guest memory backend
  must not grant guest writes to this range. Detection is by `pc` value, not
  by pointer identity, and does not depend on "the slot looks like a stub".
- **Empty/never-reached is fine:** if a program imports nothing, `base` may
  still be set with `size == 0`, and the test is always false.

### 4.3 Why detection is a range test, not a fetch

If the core fetched at a trampoline address it would decode host stub bytes
as guest instructions — garbage faults at best, arbitrary guest-visible
behavior at worst. The range test converts "pc in trampoline page" into
"dispatch import `idx`" in O(1) without touching memory, so the fast path is
also the safe path. Conversely, a guest pc that merely *equals* a trampoline
address by coincidence is impossible to distinguish — and does not need to
be: that address range *is* the trampoline by definition of the mapping.

## 5. Handling `blr` to an imported symbol

This is the common case: a relocated GOT/PLT entry holds the address of the
import's trampoline slot, and guest code calls it indirectly.

### 5.1 Step by step

1. **Guest `blr` retires as a guest instruction.** The executor computes
   the target from the source register, writes `X30 = pc + 4`, sets
   `pc = target`, and flags `is_control_flow`. The interpreter loop counts
   the `blr` as retired, then ends the block. The executor does *not* call
   the host here.
2. **Dispatch re-classifies the target.** Loop top: `is_trampoline_pc` is
   true for the slot address, so `dispatch_host_call` runs instead of a
   fetch. This is the entire `blr`-to-import handling — it is identical for
   `bl` to a slot, `br` to a slot (tail call), and `ret` to a slot.
3. **Slot validation** (§5.2): alignment to `slot_size` and index bounds.
   A `blr` to the middle of a slot, or past the last slot, is a precise
   `STOP_TRAMPOLINE_FAULT` at that pc — never a fetch of stub bytes, never
   a call into the wrong import.
4. **Resolution:** if the import is not yet resolved, resolve it now through
   the loader's resolver (lazy binding). Failure is
   `STOP_UNRESOLVED_IMPORT`; the import is not counted as called.
5. **Host call** via the ABI marshaller (§5.2). `X30` at this point already
   holds the guest return address written by step 1.
6. **Resume:** on normal return, `pc` is restored to the return address
   captured before the call (the guest `X30` value), and dispatch continues
   at the loop top — where `pc` is re-classified, so a return address that
   itself points into the trampoline (nested tail-call shape) dispatches
   correctly instead of being fetched.

### 5.2 Pseudocode

```c
typedef struct {
    const char *name;          /* diagnostic / resolver key                 */
    bool resolved;
    HostImportFn fn;           /* host entry, guest ABI (marshaller's view) */
    void *fn_ctx;              /* marshaller-specific context               */
} ImportEntry;

typedef struct {
    bool has_redirect_pc;      /* host fn deliberately redirected execution */
    uint64_t redirect_pc;      /* e.g. guest exit/longjmp-style transfer    */
    bool guest_exit;           /* host fn requests guest termination        */
} HostCallResult;

static RunStop dispatch_host_call(CpuState *cpu, uint64_t tramp_pc,
                                  RunControl *ctl)
{
    const TrampolinePage *t = cpu->trampoline;
    uint64_t off = tramp_pc - t->base;   /* caller proved off < t->size */

    if (off % t->slot_size != 0)
        return STOP_TRAMPOLINE_FAULT;    /* mid-slot pc: refuse to guess */
    size_t idx = (size_t)(off / t->slot_size);
    if (idx >= t->import_count)
        return STOP_TRAMPOLINE_FAULT;    /* padding past the last import */

    ImportEntry *imp = &t->imports[idx];
    if (!imp->resolved && resolve_import(cpu, imp) != 0)
        return STOP_UNRESOLVED_IMPORT;

    /* Capture the resume address BEFORE the call. For bl/blr this is the
       X30 the transfer instruction wrote; for a br tail-call it is the
       caller's X30, which is exactly the address execution should resume
       at — tail-call semantics fall out for free. Capturing (rather than
       re-reading X30 afterwards) makes the core immune to a marshaller
       that uses X30 as a host scratch register, per its contract below. */
    uint64_t return_pc = cpu->x[30];

    ctl->debug->host_calls++;
    trace_host_call(cpu, ctl, imp, tramp_pc, return_pc);

    HostCallResult hr = imp->fn(cpu, imp->fn_ctx);
    if (hr.guest_exit)
        return STOP_GUEST_EXIT;

    cpu->pc = hr.has_redirect_pc ? hr.redirect_pc : return_pc;
    return RC_HOST_CALL_DONE;    /* loop top re-classifies cpu->pc */
}
```

The marshaller/host-function contract (owned by the ABI agent, relied on
here):

- Argument/return registers, stack adjustment, TLS and errno handling follow
  the guest ABI; the guest register file in `CpuState` is the marshaller's
  working set, and documented return-value registers are left there.
- `X30` need not be preserved across the host call (the core saved the
  resume address), but if the host function wants the *guest-visible* `X30`
  changed on return it must say so via `has_redirect_pc`/`redirect_pc`
  rather than by writing `x[30]` — one mechanism, no ambiguity.
- The host call runs on the host stack; the guest `sp` in `CpuState` is
  preserved except for the documented marshaller adjustments. No return
  address is pushed to guest memory (AArch64 `bl`/`blr` do not push; `X30`
  is the return address).
- Host functions must return through this interface. `longjmp`/exceptions
  unwinding across `interpreter_run` frames would corrupt block/counter
  state and are prohibited in v1; guest termination is reported via
  `guest_exit`.
- Re-entering `interpreter_run` on the *same* `CpuState` from inside a host
  import (guest callback) is unsupported in v1. A marshaller that needs it
  must save/restore the core-visible state itself; the core states are not
  reentrant because counters, `pc`, and trace context are per-`CpuState`
  mutable state.

### 5.3 Lazy/PLT-shaped imports

If binding is lazy, guest code typically calls a small guest PLT stub which
loads the GOT entry and branches indirect. That stub is ordinary guest code:
steps 1–2 above execute it instruction by instruction (each `ldr`/`br`
retiring and block-ending normally) until the final indirect branch lands
in the trampoline page, where this design takes over. The core needs no
PLT awareness. If the loader instead resolves eagerly and writes trampoline
addresses directly into the GOT, the very first `blr` lands in the trampoline
and the same code path handles it. Either way there is one mechanism.

### 5.4 Corner cases

| Case | Behavior |
|---|---|
| `blr` target == slot 0 | Valid iff `import_count > 0`; index 0 is not a sentinel |
| `blr` target mid-slot / in mapping padding | `STOP_TRAMPOLINE_FAULT`, pc = bad target, no fetch, no host call counted |
| `blr` target in trampoline range, import unresolved, resolver fails | `STOP_UNRESOLVED_IMPORT`, `host_calls` not incremented |
| `br` to a slot (tail call) | Resume address is the *caller's* `X30`, captured in §5.2 step 6 — correct tail semantics |
| `blr` to guest code that then `ret`s to a slot | `ret` ends its block, dispatch sees trampoline pc, same path |
| Host fn returns `redirect_pc` into trampoline page | Loop top dispatches it as a further host call |
| Breakpoint set on the `blr` instruction itself | Honored (guest pc, checked pre-execute, §6.2); breakpoint on the trampoline address is not honored in v1 — trampoline addresses are host-internal, and debuggers should break on the call site or use the host-call trace event |
| `blr` to an address that is both a valid slot and (wrongly) guest-mapped | Cannot happen: the backend must not map guest memory over the trampoline range |

## 6. Step, trace, and debug counters

### 6.1 Counters

```c
typedef struct {
    uint64_t insns_retired;    /* guest insns successfully executed         */
    uint64_t blocks_executed;  /* execute_block() entries (§2.3)            */
    uint64_t host_calls;       /* validated imports actually invoked (§5.2) */
    uint64_t fetch_faults;
    uint64_t decode_faults;
    uint64_t exec_faults;
} DebugCounters;
```

Semantics:

- **Monotonic per `CpuState`.** Counters live in the (single-threaded)
  `CpuState`/`RunControl`, so no atomics or locks. A debugger reads them when
  the vCPU is stopped, or via an explicit snapshot API if it must peek at a
  running vCPU. `RunControl` can be reset by the caller between runs; the
  core never resets counters implicitly.
- **`insns_retired` increments only at the retire point** (§2.3): after
  `execute_one` reports success, together with step-budget consumption. A
  faulting instruction, a breakpoint-hit instruction, and a trampoline
  dispatch are *not* retired guest instructions. (The `blr` that *reached*
  a trampoline slot *is* retired — it executed fully as guest code; the
  subsequent host call is counted separately in `host_calls`.)
- **Overflow saturates awareness, not values:** at realistic rates `u64`
  counters do not wrap within a process lifetime, and the core does not spend
  cycles checking. Documented behavior: wrap is undefined-but-harmless (all
  accounting is observational); step *budgets* (§6.2) never wrap because the
  unlimited sentinel is handled explicitly.
- **`blocks_executed`** counts block entries, including a block whose first
  fetch faults. It measures dispatch activity, which is what a future
  block-cache hit-rate metric will be compared against.

### 6.2 Step control

```c
#define STEP_BUDGET_UNLIMITED UINT64_MAX

typedef struct {
    uint64_t step_budget;      /* insns until STOP_STEP_LIMIT;
                                  STEP_BUDGET_UNLIMITED = run to a stop    */
    uint32_t max_insns_per_block;                  /* §2.1, §6.3           */
    DebugCounters *debug;
    void (*trace_insn)(void *ctx, const CpuState *cpu,
                       const DecodedInsn *insn, TracePhase phase);
    void (*trace_host_call)(void *ctx, const CpuState *cpu,
                            const ImportEntry *imp, uint64_t tramp_pc,
                            uint64_t return_pc);
    void *trace_ctx;
    /* breakpoint table: small linear array in v1 (correctness > lookup) */
    uint64_t breakpoints[32];
    uint32_t breakpoint_count;
} RunControl;
```

- **Budget is checked per instruction, before fetch** — never per block — so
  single-stepping stops after exactly `N` retired instructions even when `N`
  is smaller than the remaining block (and even at `N == 1` mid-straight-line
  code). When the budget reaches zero, the *next* dispatch returns
  `STOP_STEP_LIMIT` with nothing executed. At entry, `step_budget == 0` means
  "return immediately" — a debugger that wants to resume single-steps must
  reload the budget, which also prevents the classic re-hit-the-same-
  breakpoint livelock from being the core's problem: the budget is the
  mechanism, clearing/stepping past a breakpoint is caller policy.
- **Breakpoints are checked at the same pre-execute point**, by exact pc
  equality against a short linear list. A hit returns before fetch: the
  instruction is not executed, not traced as retired, and not counted. The
  list is intentionally dumb in v1; a hash set is a drop-in replacement
  behind `breakpoint_hit()` that changes no semantics.
- **Precedence at one pc:** trampoline dispatch (§4) > step limit >
  breakpoint > fetch. Rationale: a trampoline pc is not a guest instruction,
  so neither stepping nor breakpoints apply to it; step-limit is checked
  before breakpoint so a debugger counting "stop after N" gets the limit stop
  deterministically when both coincide at the boundary instruction.

### 6.3 Block cap

`max_insns_per_block` (clamped by the core to `[1, 256]`, default 64) bounds
time spent away from the dispatch loop. It exists for interruptibility —
asynchronous stops, host signal handling, and debugger attach responsiveness
are only sampled at block boundaries — not for translation. Hitting the cap
is not a stop condition for the caller: `execute_block` returns
`RC_BLOCK_DONE`, counters have recorded the retired instructions, and
dispatch immediately starts the next block at the fall-through pc.

### 6.4 Trace callbacks

- `TRACE_PRE_EXECUTE` fires after decode, before `execute_one` (pc + raw
  word + decoded operands available; register state is pre-instruction).
  `TRACE_RETIRED` fires at the retire point (post-instruction state).
  `TRACE_FAULT` fires for a faulted instruction (pre-state; the instruction
  was not retired and did not consume budget).
- Callbacks are **observational only** in v1: they receive a `const CpuState*`
  and must not mutate guest state or call back into the interpreter. A
  debugger that needs to stop does so by setting the step budget / stop flag
  and letting the loop reach its next check, which keeps every stop
  observable-state-consistent.
- `trace_host_call` fires after validation/resolution, immediately before
  the host invocation, with the import identity and both the trampoline pc
  and the captured return pc — this is the event a debugger uses to break
  "on entry to import X".
- Tracing overhead is paid only when a callback is registered; the checks are
  single null-function-pointer tests at points the loop already visits.

### 6.5 Asynchronous stop

A host/debugger thread sets an atomic stop flag on the `CpuState`
(`cpu_stop_requested`). The loop samples it only at dispatch (block
boundaries), so worst-case latency is one block cap of instructions — the
reason the cap in §6.3 is small. The flag is consumed (cleared) by
`interpreter_run` when it returns `STOP_REQUESTED`, so a subsequent run
starts clean; clearing policy for breakpoint/step stops belongs to the
caller (§6.2), keeping exactly one owner per mechanism.

## 7. Worked trace: `blr` to an import

Guest code at `0x4000`: `blr x8`, where `x8 = trampoline_base + 2*slot_size`
(import #2), return address `0x4004` in `X30` after the `blr`.

| # | Event | `pc` after | Counters changed |
|---|---|---|---|
| 1 | Fetch/decode/execute `blr x8` at `0x4000`; `X30 ← 0x4004`, `pc ← x8`; block ends | slot addr | `insns_retired++` |
| 2 | Dispatch: `is_trampoline_pc(x8)` true → `dispatch_host_call` | — | — |
| 3 | Slot 2 validated, import resolved; `return_pc = X30 = 0x4004` captured | — | `host_calls++` |
| 4 | Host fn runs (guest ABI in registers; resumes via return value) | — | — |
| 5 | `dispatch_host_call` returns `RC_HOST_CALL_DONE`; `pc ← 0x4004` | `0x4004` | — |
| 6 | Dispatch: not trampoline → `execute_block` fetches at `0x4004` | `0x4004` | `blocks_executed++` |

No instruction was ever fetched from the trampoline page, the `blr` and the
host call are counted separately and exactly once each, and if the host
function faults or requests exit, the guest-visible state is the state after
the `blr` retired — a precise, resumable stop.

## 8. Future work: block cache and JIT

The interpreter is the semantic reference. A future block cache or JIT must
reproduce this document's observable behavior exactly — retire counts, step
boundaries, precise fault pcs, trace events — while changing only *how*
blocks are executed. The seams are already in place:

- **Decoded-IR block cache (interpreter optimization).** Cache
  `DecodedInsn` sequences keyed by block-start pc, validated against a
  per-page *code generation* counter bumped by the memory backend on any
  guest write to a code page (self-modifying code, §2.2) and on unmap/remap.
  Fetch becomes "check generation, reuse decode", but the loop still
  executes instruction-by-instruction through the same retire point, so
  step/trace/fault semantics are unchanged. This is the natural first step:
  it keeps every contract in §3 and removes only decode cost.
- **JIT.** Translate blocks to host code with the same block-boundary
  definition (§2.1) and the same exit reasons. Three exits must be
  first-class from compiled code: (a) *trampoline dispatch* — a transfer to
  a trampoline address exits the block to `dispatch_host_call` (or calls the
  runtime helper directly, which must be the same function §5.2 uses);
  (b) *step/trace exits* — compiled blocks must be splittable at any
  instruction when single-stepping or per-instruction tracing is active
  (typically: run interpreted/unoptimized while a step budget < block size
  or trace callbacks are registered); (c) *fault exits* — a faulting host
  instruction must materialize guest `pc`/register state at the exact
  faulting guest instruction, matching §3.3. Block chaining (branch from
  compiled block directly to compiled block) is safe only if the chain
  preserves the dispatch loop's checks — trampoline test, stop flag,
  budget — at least at block granularity; the per-instruction checks
  collapse to block-entry checks precisely because compiled code, unlike
  fall-through in §4.2, cannot enter a trampoline except via a transfer
  instruction the JIT itself emitted.
- **What does not change:** counters are still incremented at logical
  retire points (in JIT code, in bulk at block exits with reconciliation on
  any early exit), trampoline detection by pc range remains the single
  host-call mechanism, and the interpreter remains the fallback for blocks
  the JIT declines, for single-step/trace mode, and for differential
  testing against compiled execution.

## 9. Verification checklist (for the implementer)

- `blr`/`bl`/`br`/`ret` to slot 0, a middle slot, and the last slot dispatch
  to the correct import; mid-slot and past-end targets fault without a fetch.
- Fall-through from guest code into the trampoline range (adjacent mapping)
  dispatches instead of decoding stub bytes.
- Return address after a `blr` to an import is the instruction after the
  `blr`, even if the host function clobbers `x[30]`; tail-call (`br`) resumes
  at the caller's `X30`.
- Single-step with budget 1 across a block boundary, a taken branch, and a
  host call retires exactly one guest instruction per run (`blr` counts;
  the host call does not consume budget).
- Breakpoint at the first instruction of a block, at a `blr` to an import,
  and coinciding with step-limit exhaustion: precedence per §6.2.
- A store that overwrites the next instruction in the same straight-line
  block takes effect on the very next fetch (incremental fetch, §2.2).
- A faulting load/store mid-block: `pc` at the faulting instruction, no
  retire count, no step-budget consumption, no partial register update.
- Unresolved import: resolver invoked once per dispatch attempt, fault
  without `host_calls` increment; after successful lazy resolution the same
  `blr` succeeds.
- Counters: `insns_retired` equals the number of `TRACE_RETIRED` events;
  `host_calls` equals validated invocations; neither moves on faults.
