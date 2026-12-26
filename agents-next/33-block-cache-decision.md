# 33 — Decision spec: decoded block cache vs full hand JIT (after the perf batch)

| | |
|---|---|
| Agent | 33/50 — block-cache / JIT decision spec |
| Owns | The go/no-go call, its measured inputs, and its thresholds. **No implementation, no code design beyond the interfaces the decision measures against.** |
| Inputs | `agents/19-jit-roadmap.md` (phases, speed bands, gates), `agents-node/20-integration-plan.md` §3-M5, §4 (perf batch, step budgets, instruction estimates) |
| Decision point | After the M5 perf batch (M5.1–M5.3) lands and is measured — not before |

**Decision in one paragraph:** the perf batch is the last free speed. After it,
naive-interpreter MIPS and *bisected measured* Node instruction counts decide
two separate questions in order: (1) build the decoded block cache
(agents/19 Phase 2) or stay naive; (2) once the block cache is measured on
Node itself, stop there or commit to the hand JIT (agents/19 Phase 4). On the
published bands alone the JIT is a **no-go**: at the high end of the
`agents-node/20` npm estimate (3×10¹⁰ guest instructions) even pessimistic
block-cache speed (20 MIPS) projects 1500 s against the 3600 s M6 watchdog.
The JIT becomes go only if *measured* counts or *measured* block-cache
node-effective MIPS break those bands — the criteria below say exactly by how
much, and a Unicorn result (agents/19 §3, gate 3b) can pre-empt the JIT
entirely.

---

## 1. The question, split in two

"Block cache vs full JIT" is not one binary choice, because agents/19 makes
the block cache a permanent prerequisite of the JIT (same TB discovery,
invalidation, profiling; the interpreter/block cache is the fallback and
single-step path for anything the JIT cannot translate). So:

- **Q1 (build block cache?):** does the post-perf naive interpreter still
  miss the wall-time targets for `node -e` / `npm --version` by a margin the
  block cache's expected 3–10× can plausibly close?
- **Q2 (commit to hand JIT?):** once the block cache *exists and is measured
  on Node*, does it still miss the hard M6 watchdog, is the remaining hot
  instruction mix actually JIT-translatable, and has the cheaper Unicorn
  backend (Phase 3) already been ruled out?

A "yes" to Q2 never skips Q1. "Full JIT or nothing" is not an option at any
gate (agents/19 §7 anti-patterns).

### Options considered

| Option | What it is | Speed band (agents/19) | Effort (agents/19) |
|---|---|---|---|
| A. Stay naive (post-perf) | Perf-batch interpreter is the shipped engine | ~5–30 MIPS expected; measured post-perf value replaces this | Done (M5.1–M5.3) |
| B. Decoded block cache | Phase 2: cached predecoded IR, threaded dispatch, hash-validated invalidation, no generated code | ~3–10× naive, ~20–100 MIPS | Medium, builds on A; machinery reused by D |
| C. Unicorn shipped backend | Phase 3 gated adoption (gate 3b) | ~50–300 MIPS hooks-off-hot-path | Days–weeks code + licence/bundling review |
| D. Hand JIT → x86_64 | Phase 4, incremental per block, interpreter fallback | Interpreter-class at MVP; ~100–500 MIPS mature | Weeks (MVP) to months (mature) + full §5 signing burden |

## 2. Required measured inputs (no decision without them)

Every number below is *measured on the pinned bottle / pinned host*, recorded
in the decision record (§7). Estimates from `agents-node/20` §4.2 set budgets;
they are explicitly "not pass criteria" and must not be fed into this decision
as if they were counts.

### 2.1 Instruction counts: bisected minima, cumulative counter

For each gate command record **N3, N4, N6** = the bisected minimum cumulative
guest-instruction count that exits 0 (binary-search `TL_MAX_STEPS`: smallest
N passing, `agents-node/20` §4.2/§4.3):

- N3: `node --version` (M3)
- N4: `node -e "console.log('tl-ok '+(6*7))"` (M4)
- N6: `npm --version` (M6), once runnable at all

Prerequisites for these counts to mean anything (all from `agents-node/20`):

1. **Cumulative step counter (M2.5)** landed. Until then the counter resets
   per `run_interp()` call, so any "total" is a per-segment fiction (R7).
2. **×3 consecutive runs**, identical stdout/exit 0 (M3/M4/M6 acceptance).
   Report the median bisected N and the spread; a count that only passes on a
   lucky run is a spin/race bug, not a budget.
3. The three failure signatures kept distinct (§4.3): exit 124 with step
   progress in a tight PC loop = guest spin; watchdog kill with zero step
   progress = blocked host call. Node-effective MIPS is meaningless if wall
   time is mostly a blocked host call — note host-call count
   (`TL_TRACE_IMPORTS` lines) alongside.
4. `TL_TRACE=1` (per-instruction) **off** for all timing runs; sampled traces
   only. A number without its configuration is not a result (agents/19 §8).

If N6 is not yet measurable because npm execution is blocked on correctness
rather than speed, use the provisional **N6_prov = 6 × N4** (the §4.2 estimate
ranges imply a 6× ratio at both ends: 3×10⁹/5×10⁸ = 3×10¹⁰/5×10⁹ = 6) and
mark every downstream conclusion provisional. Q1 may be decided on N6_prov;
Q2 (JIT commit, months of work) may not — it requires a bisected N6 measured
under the fastest available engine (A, then B).

### 2.2 Speeds: loop guest and node-effective

| Symbol | Definition | Source |
|---|---|---|
| `V0_loop` | MIPS on `loop.c` (M0 calibration guest, pure ALU+memory), 200M steps, no trace — before perf batch | M5 acceptance |
| `V1_loop` | Same, after M5.1–M5.3 | M5 acceptance |
| `V1_node` | Node-effective MIPS post-perf: N3 (or N4) ÷ wall of the successful bisected run | §4.3 reporting |
| `VB_loop`, `G_B_loop = VB_loop/V1_loop` | Block-cache loop MIPS and gain | M5 block-cache exit criterion: ≥3× |
| `VB_node` | Node-effective MIPS under block cache, from an actual `--version`/`-e` run under B (not extrapolated from `loop.c`) | Phase-2 exit, agents/19 §2 |
| Exit profile | Host-exit (import/syscall) count per 10⁶ guest instructions; block-cache hit rate; executed-instruction share by opcode class | Phase-2 profiler (agents/19 §2) |

`loop.c` gain alone never justifies a projection: agents/19 §6 warns all
engines converge on syscall/memory-bound guests, so `G_B_loop` is an upper
hint and `VB_node` is the decision input. This is the single most likely way
to fool ourselves — an ALU loop can show 10× while Node shows 1.5×.

### 2.3 Targets the projections are judged against

| Gate | Hard ceiling (sourced) | Decision target (sourced where noted) |
|---|---|---|
| `node --version` (M3) | 900 s watchdog | Informational only — its role is measuring N3/`V_node` early; no go/no-go hangs on it alone |
| `node -e` (M4) | 1800 s timeout | **600 s** — M4's own rule: past ~600 s, stop and make speed (M5) the prerequisite |
| `npm --version` (M6) | **3600 s** watchdog; honest-failure clause past it | **1800 s desirable** (half the watchdog = the §4.3 "watchdog = 2× measured wall" margin, applied in reverse) |

## 3. Projection model

For any engine E with node-effective speed `V_E_node`:

```
T_E(gate)        = N_gate / V_E_node
R_hard(npm)      = N6 / 3600        # MIPS needed to pass M6 at all
R_des(npm)       = N6 / 1800        # MIPS needed for the desirable target
R_target(-e)     = N4 / 600
```

Where only loop speeds exist (pre-B), project with the agents/19 bands as
*scenarios*, not point values: B at 20 / 50 / 100 MIPS, JIT-mature at
100 / 300 / 500 MIPS, and require the decision to survive the pessimistic
scenario for a "stop at B" call (see §4).

Block-exit granularity note: under B and D, `TL_MAX_STEPS` is checked at block
exits (a guest cannot be stopped mid-block — agents/19 §2/§4.4). Bisected
counts under B/D are therefore accurate to within one block; that is fine for
this decision and must be recorded, not hidden.

## 4. Go / no-go criteria

Thresholds marked *(sourced)* come from agents/19 or `agents-node/20`;
thresholds marked *(proposed)* are this spec's, chosen to be falsifiable at
the decision meeting and revisable only by recording why.

### 4.1 Q1 — build the block cache? (decided on post-perf naive measurements)

**GO for B** if any of *(sourced: M5 decision sentence, M4 stop rule)*:

- `T_A(npm) > 3600 s` projected from measured N6 (or N6_prov) and `V1_node`, **or**
- `T_A(-e) = N4 / V1_node > 600 s`, **or**
- `V1_node < R_des(npm)` even where the hard ceiling is formally met —
  i.e. npm passes only inside the watchdog with no margin for host variance.

**NO-GO for B (stay on A)** if `T_A(npm) ≤ 1800 s` **and** `T_A(-e) ≤ 600 s`
at measured counts, with the ×3 spread < 20% on wall time *(proposed)*.
Revisit triggers in §5 apply.

Grey zone (1800 s < `T_A(npm)` ≤ 3600 s, `-e` within target): **GO for B**
*(proposed)*. B is medium effort, is reused verbatim by any later JIT, and
its profiler output is a required Q2 input — building it in the grey zone is
buying the Q2 measurement instrument, not committing to B as the final
engine. There is no grey-zone outcome that skips building the profiler.

### 4.2 Q2a — stop at the block cache? (decided once B is measured on Node)

B is first held to its own exit criteria *(sourced, agents/19 §2 + M5)*:
byte-identical outputs/exit codes/step counts vs A on the corpus, SMC test
green, `G_B_loop ≥ 3×`, cache-hit rate and MIPS recorded on ALU-loop and
memory-loop guests.

**STOP at B (JIT no-go)** if `VB_node` measured on `--version`/`-e` gives
`T_B(npm) ≤ 3600 s` at bisected N6 *(sourced hard ceiling)* — i.e.
`VB_node ≥ R_hard(npm)`. The 1800–3600 s band is still stop-at-B *(proposed)*:
a desirable-target miss alone does not justify months of JIT (agents/19 §4)
against a weeks-scale optimisation pass on B (Step 5's cheaper items) or the
Unicorn option. Record the miss; §5 revisit triggers govern.

### 4.3 Q2b — commit to the full hand JIT? (all must hold)

**GO for D** only if *every* conjunct holds:

1. **B measured insufficient** *(sourced)*: `T_B(npm) > 3600 s` at bisected
   N6 with `VB_node` from a real Node run — equivalently
   `VB_node < R_hard(npm)`. (Loop-guest numbers cannot substitute.)
2. **JIT headroom exists in the measured instruction mix** *(proposed
   thresholds, from the Phase-2 profiler)*:
   - ≥70% of executed guest instructions fall in the agents/19 §4.3 MVP
     coverage set (integer ALU/move, ADR/ADRP, LDR/STR, LDP/STP, branches,
     selects, shifts/extends). Below this, the MVP JIT translates the cold
     majority and exits to the interpreter on the hot path — profile first,
     FP/NEON/atomics deferral is §4.3's explicit order, not a gap to improvise.
   - Host exits are not the bottleneck: exits per 10⁶ instructions low
     enough that projected exit overhead under D stays <25% of run time
     *(proposed)*. A syscall/import-bound profile collapses A/B/D together
     (agents/19 §6) and JIT buys nothing.
   - Hot blocks are concentrated (top-1024 blocks ≥50% of executed
     instructions, *(proposed)*) so per-block translation cost amortises;
     a flat profile favours B's cheap dispatch over D's encoder risk.
3. **Required speed is inside the mature-JIT band with margin**:
   `R_des(npm) ≤ 400 MIPS` *(proposed; band top is ~500, agents/19 §4)* and
   even pessimistic mature JIT (100 MIPS) projects `T_JIT(npm) ≤ 3600 s`.
   If `R_hard(npm) > 100` the published bands alone cannot promise a pass —
   that is a research outcome to record honestly (M6 clause), not a JIT
   commitment. Note the bands overlap: B-optimistic and JIT-pessimistic are
   both ~100 MIPS, which is why conjunct 1 uses *measured* `VB_node`, never
   band arithmetic, as the insufficiency evidence.
4. **Unicorn pre-emption checked** *(sourced, agents/19 gate 3b)*: a
   time-boxed Unicorn spike has failed — licence review not OK, or
   bundling/notarisation spike (agents/19 §5.4) not OK, or Unicorn measured
   <5× over B on the target guests with hooks kept off the hot path. If
   Unicorn passes gate 3b, **D is no-go** (defer indefinitely, ship C) —
   reaching Unicorn-class speed in days–weeks beats a hand JIT in months
   unless licence/bundling forbid it, which is a recorded project decision,
   not an engineering preference.
5. **Signing spike green** *(sourced, agents/19 §5)*: signed + hardened
   (`--options runtime`, `allow-jit`, `MAP_JIT` arena, W→X flip,
   icache flush) build executes a hello-world guest on x86_64 Intel; the
   Apple-Silicon allocator path (§5.3) is at least spiked. Unsigned-dev
   working ≠ shippable; a JIT commitment made before this spike is made
   blind. Includes the differential harness (interpreter vs B vs JIT,
   byte-identical incl. final `GuestState`) and encoder golden tests
   existing as CI gates (agents/19 §4.1/§8) — conjuncts about the harness,
   not about speed.
6. **B is done** *(sourced)*: §4.2 exit criteria green. D is a second code
   generator for B's TBs (agents/19 §4); starting D before B's profiler
   exists violates the roadmap's core ordering and this spec inherits that
   as a hard no-go.

**NO-GO for D** if any conjunct fails. The default on any failure is
stop-at-B (or ship-C if 3b passed), with the failing conjunct and its measured
evidence recorded — not "JIT later this quarter" by assertion.

### 4.4 Sensitivity: what the M5 estimates already tell us

Using §4.2's pre-calibration ranges purely as scenarios (MIPS → wall):

| N6 scenario | @5 MIPS (A low) | @20 MIPS (B low) | @100 MIPS (B high / D low) | @500 MIPS (D top) |
|---|---|---|---|---|
| 3×10⁹ (low est.) | 600 s | 150 s | 30 s | 6 s |
| 1×10¹⁰ (mid) | 2000 s | 500 s | 100 s | 20 s |
| 3×10¹⁰ (high est.) | 6000 s ✗ | 1500 s ✓ | 300 s | 60 s |

Read against §4: even the *worst* estimate needs only `R_hard = 8.3 MIPS`
(3×10¹⁰/3600) — below B's pessimistic band. **On published numbers, D is
no-go and B is sufficient with margin to spare.** D's go case requires
measured reality to break the bands, concretely any of:

- bisected N6 ≫ 3×10¹⁰ (e.g. N6 = 10¹¹ ⇒ `R_hard` = 27.8, `R_des` = 55.6 MIPS —
  B-pessimistic fails, B/JIT must be measured, not assumed), or
- `VB_node` ≪ `VB_loop` — Node's dispatch/memory/syscall mix eats the block
  cache's loop gain (`VB_node < R_hard` while `G_B_loop ≥ 3`), or
- post-perf `V1_node` so low that B's 3× floor (`G_B_loop ≥ 3` applied to
  `V1_node`) still misses `R_hard`.

Each bullet is a measurement the perf batch + Phase-2 profiler already
produce; none requires building anything JIT-shaped to discover.

## 5. Revisit triggers (a no-go is a dated decision, not a ban)

Re-open Q1/Q2 when any of these is measured, and record which fired:

- A new target workload (beyond `npm --version`: e.g. real npm installs)
  with bisected N > 2× the N6 used here *(proposed)*.
- `VB_node` re-measured after a B optimisation pass changes `T_B(npm)`
  across the 3600 s line in either direction.
- Unicorn licence/bundling posture changes (project decision reversed), or a
  Unicorn version changes the §5.4 signing picture.
- Primary host shifts to Apple Silicon (agents/19 §5.3/Step 6): JIT cost and
  the `MAP_JIT` story change materially; on an arm64 host the whole
  guest→host problem must be re-derived, not re-run through this spec.
- SMC/V8-code-page behaviour (R9) makes B's invalidation cost dominate —
  that is evidence *against* B's `VB_node`, fed back into §4.2, not around it.

## 6. Explicit non-decisions

- This spec does not choose B's IR, dispatch mechanism (computed goto vs
  threaded code), eviction policy, or hash design; agents/19 §2 bounds those
  and the Phase-2 exit criteria police them.
- It does not authorise FP/NEON/atomics JIT coverage, direct block chaining,
  or register pinning — each is a Step-5 optimisation behind its own
  differential re-run (agents/19 §7).
- It does not relitigate the perf batch itself (M5.1 `sigsetjmp` fast path,
  M5.2 O(1)-ish `in_regions`, M5.3 hash lookups): those are no-regret under
  every option A–D and are inputs to this decision, not subjects of it.
- Raising a watchdog to make a gate pass is not an outcome this spec
  recognises (`agents-node/20` §3-M6 honest-failure clause).

## 7. Decision record (fill at the meeting; attach the raw tables)

```text
Date / decision-maker:
Pinned bottle: version ________ sha256 ________   Host: ____________
Perf-batch commit: ____________   Cumulative counter (M2.5) landed: Y/N

Measured (median of 3, bisected):   N3 ________  N4 ________  N6 ________
Provisional N6 (=6*N4)?             Y/N (if Y, Q2 verdict is provisional)

Speeds:  V0_loop ______  V1_loop ______  V1_node ______
         VB_loop ______  G_B_loop _____  VB_node ______
         Exits/10^6 instr ______  Hit rate ______  MVP-coverage share ______
         Top-1024-block share ______

Projections: T_A(-e) ______  T_A(npm) ______
             T_B(npm) ______  R_hard(npm) ______  R_des(npm) ______

Q1 (build B?):        GO / NO-GO        deciding criterion: ________
Q2 (stop at B / ship C / go D): ________
  Unicorn gate 3b: PASS / FAIL (licence ___ bundling ___ measured ___x over B)
  Signing spike (§5): PASS / FAIL
  Failing conjunct if D no-go: ________

Revisit triggers armed: ________
```

**Summary of the rule:** measure N3/N4/N6 and post-perf speeds; build the
block cache unless the naive interpreter already meets targets with margin;
stop at the block cache unless B, measured on Node itself, still misses the
3600 s M6 watchdog *and* the hot mix is translatable *and* Unicorn has been
ruled out *and* the signing spike is green. On current estimates that means:
perf batch → block cache → stop, with the JIT held as a measured-evidence
contingency, exactly the ordering agents/19 §7 prescribes.
