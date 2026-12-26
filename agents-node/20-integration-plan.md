# 20 — Integration plan: current `host+1` dep-initializer crash → `node --version`, `node -e`, `npm --version` under `tl`

| | |
|---|---|
| Agent | 20/20 — Node integration plan |
| Owns | Ordered milestone path from the current crash to three gated commands. No code in this doc. |
| Inputs | `src/tl.c` @ `cb7819c` ("Node arm64 bottle now loads all ~40 deps and runs initializers; still crashes inside a dep initializer (host funcptr+1 branch)"), `e1067c9` (multi-image dep loading), `README.md`, `agents/19-jit-roadmap.md`, `agents-app/40-cpp-initializers.md`, `agents-app/49-integration-plan.md` |
| Fixture | One pinned arm64 Homebrew Node bottle (exact version + sha256 recorded in M0), guest path denoted `$NODE` below. Goldens are captured from that bottle under native arm64 — never invented here. |
| Gates | M3: `tl-run $NODE --version` · M4: `tl-run $NODE -e "console.log('tl-ok '+(6*7))"` · M6: `tl-run $npm --version` |

**Decision in one paragraph:** the `host+1` crash is first *classified*, not
guessed at (M0 instrumentation → hypothesis table §2), then fixed at the bind
layer (M1), then dep initializers are driven to completion in dyld order
(M2). `node --version` (M3) needs no JS engine execution beyond V8/Node
process init; `node -e` (M4) additionally needs the JS bootstrap, event loop
and guest threads; `npm --version` (M6) is a JS-heavy workload executed by a
JS engine interpreted by `tl`, and is gated on a speed milestone (M5) — on
the naive interpreter its wall time is likely impractical (§4), and saying
so with measurements is an acceptable M6 outcome, not a fudge.

---

## 1. Baseline (verified in source at `cb7819c`)

| Fact | Evidence |
|---|---|
| ~40 guest deps load (BFS queue, `realpath` dedup), exports registered (cap raised to 200k; `libnode` alone ≈14,737 exports), two-phase binds (all deps mapped before any binds), then dep + main initializers run interpreted | `load_guest_deps()` `src/tl.c:2164`; `dep_phase1/2` `:2080/:2106`; initializer loop in `run_mode()` `:2248-2271` |
| Crash: inside a dep initializer, control branches to `host_fn + 1` | commit `cb7819c` message |
| Host-call dispatch is by *value equality* of PC against `g_imports[]` | `import_name_for_pc()` `:154-161`; odd-PC fallback `pc-1` at `:997-1000` |
| Unresolved imports bind to one shared `host_stub` returning 0 | `:94,145-148` |
| No atomics/exclusives/LSE in the interpreter (grep: no `LDXR/STXR/CAS/SWP/LDAR` handling) → falls to `undef:` `:1883` | §5 |
| `MRS/MSR/SYS` including `TPIDR_EL0` read as 0 | `:1019-1020` |

## 2. Crash anatomy: what `host+1` can mean, and how M0 tells them apart

Dispatch today (`run_interp`, `:994-1012`): if `import_name_for_pc(pc)` hits,
`host_call_dispatch(name, pc & ~1)` runs and resumes at `strip_pac(x30)`;
else if `pc & 1`, retry with `pc-1`; else if `pc` is outside all guest
regions → exit 126 "pc is not in guest memory". So a `host+1` branch crashes
(126) only if the `pc-1` fallback *misses*, and mis-dispatches if it hits
the *wrong* name. Hypotheses, each with its discriminating evidence:

| # | Hypothesis | Mechanism in current code | M0 discriminator |
|---|---|---|---|
| H1 | **Bind addend misapplied** | Chained fmt-2/3 import addend added at `:390`, *plus* per-bind addend at `:411` (`(raw>>24)&0xFF`, unsigned — a legitimate `−1` reads as +255); arm64e auth-bind addend forced 0 at `:419-421`; classic-stream `addend` (sleb, `:344`) persists across records | Dump `(ordinal, symbol, import_addend, bind_addend, raw word, resolved value, GOT contents)` for the crashing slot; compare against `otool -dyld_info` and a manual dyld-spec decode. `+1` exactly ⇒ addend arithmetic, not aliasing. |
| H2 | **Fallback misses: host fn not in `g_imports[]`** | Overflow path returns the fn but does not record it (`:150` conditional add, `MAX_IMPORTS=4096` `:91`); or fn resolved before import table existed | Count distinct resolutions vs 4096 at crash time; check `pc-1 ∈ {g_imports.fn}` in the M0 dump. |
| H3 | **Shared-stub aliasing** | Every unresolved symbol → same `host_stub` address (`:148`); `pc-1 == host_stub` matches the *first* unresolved import registered, so dispatch uses the wrong name/intercept | Count unresolved (`-> stub returning 0` lines); test whether crashing symbol was unresolved. Distinct symbols sharing one host fn (legit aliases) have the same ambiguity. |
| H4 | **Guest symbol +1** (not host) | `resolve_symbol` is guest-first (`:127-133`); a bind addend of +1 on a guest export yields an *unaligned guest* PC. `import_name_for_pc` short-circuits on `in_regions(pc)` (`:155`) before the odd-PC retry, so this is fetched as an instruction at `guest+1` → garbage/`undef` | Dump whether `pc-1` is in guest regions / in `g_guest_syms`. |
| H5 | **Partially bound dep image** | `dep_phase2()` return is ignored by its caller (`:2197`); a dep whose binds fail midway (e.g. threaded-bind opcodes → `-1` at `:351`, lazy-stream DONE semantics) still has initializers run against unbound GOT slots | Log per-image bind rc; correlate crash image with rc≠0 or with "unsupported bind opcode" lines. |
| H6 | **Dep init pointers read pre-bind** | `dep_phase1` collects `S_MOD_INIT_FUNC_POINTERS` from mapped memory *before* phase-2 binds (`:2095-2098`): chained/rebase-encoded words are taken as runtime pointers. (`S_INIT_FUNC_OFFSETS` is unaffected — offsets are bind-independent.) Main image collects post-bind (`:2253-2262`) and is correct | Compare pre-bind word vs post-bind `rd_mem` at the same slot for the crashing image. |
| H7 | **Data symbol branched through** | `dlsym` returns data addresses too; a mis-bound slot (e.g. segment-ordinal drift) can put `&variable` where a stub loads a function pointer | Classify crashing symbol (function vs data) via `nm`/exports-trie flags; check slot's section (`__got` vs `__data`/`__la_symbol_ptr`). |

M0 output is a one-page classification naming the winning hypothesis (or
combination) with the dump attached. M1's fix list is then executed in the
order in §3-M1, skipping only items the classification rules out — each
skipped item needs the dump evidence, not preference.

## 3. Milestones

Conventions for every milestone: `make test` green before and after;
acceptance run ×3 consecutive with identical stdout/exit; `TL_TRACE_IMPORTS=1`
in the log; zero `unresolved import … -> stub returning 0` for *strong* binds
before the gate (weak binds → 0, logged once); external watchdog timer
separate from `TL_MAX_STEPS` (§4) — a guest blocked in a host pthread call
trips neither the step budget nor the interpreter, so every acceptance
command is wrapped (`gtimeout` if present, else a `perl -e 'alarm …; exec'`
wrapper recorded in the harness). Exit codes are part of the assertion:
`0` pass, `124` step budget, `126` unsupported/bad-PC/load failure,
`139` guest memory fault.

### M0 — Pin the fixture, reproduce deterministically, classify the crash · size S

1. Pin bottle: version, sha256, extraction path; record `tl info $NODE`,
   `otool -L $NODE`, full dep closure (install name → `realpath` → image
   base → init count per image), cpusubtype (arm64 vs arm64e — decides
   whether PAC formats matter at all), and native goldens for all three
   gate commands.
2. Audit every fixed cap in `tl.c` against observed counts and log
   headroom: `MAX_REGIONS 256` (`:60`), `MAX_IMPORTS 4096` (`:91`),
   `g_dep_inits[512]` (`:223`), dep snaps `64` / loaded `128`
   (`:2169-2170`), `g_libs[32]` per snapshot (`:2051`), sections `1024`
   (`:220`), segments `64` (`:213`). Each `add_region`/registration beyond
   a cap is *silently dropped* today (`:64-68`) — any count at/over cap is
   an M1 fix, not a footnote.
3. Instrumentation (debug env-gated, no behaviour change): per-initializer
   line (image, index, section type, target); on the 126 path dump
   `pc, pc-1, x16, x30, sp`, the GOT slot address+contents, and for that
   slot the H1/H2/H3/H4 fields; first-entry-to-`LC_MAIN` marker line.
4. Add `tests-src/loop.c` (pure ALU+memory spin, no I/O) as the MIPS
   calibration guest for §4.

**Acceptance:** crash reproduces 3/3 at the same initializer/slot/symbol;
classification table (§2) filled with evidence; cap audit table filled.
Budget: `TL_MAX_STEPS=100000000`, watchdog 60 s (crash is early).

### M1 — Bind-layer correctness (fix the `host+1` class) · size M

In order, each independent of which single hypothesis won:

1. **Never run initializers on a partially bound image.** Propagate
   `dep_phase2`/`apply_image_binds` failure with image + stream + opcode
   (`:2106-2114,2197`); threaded/lazy bind opcodes either implemented or
   loud 126 at load — never silent.
2. **Read `__mod_init_func` pointers after binds**, from mapped guest
   memory, unified for dep and main images at initializer-collection time
   in `run_mode` (`:2253` pattern); validate each target `in_regions` and
   4-aligned, else loud 126 naming image+index. (Fixes H6 regardless.)
3. **Correct addend arithmetic per format**, cross-checked against
   `otool -dyld_info` on the pinned bottle: no double-count of
   import-addend + bind-addend (fmt 2/3, `:390` vs `:411`); sign-extend the
   ptr64 bind addend; verify arm64e auth-bind addend handling against the
   chained-fixups spec before touching `:419-421`. (H1.)
4. **Registration completeness:** raise `MAX_IMPORTS` (or make it dynamic)
   and record *every* resolution including overflow-path returns; log
   distinct/resolved/unresolved counts at load. Unresolved *strong* import
   → load-time fatal listing all of them (agents-app/06 rule 6), replacing
   the shared `host_stub`; unresolved *weak* → slot 0. (H2, H3.)
5. **Dispatch hardening:** match `pc` and `pc-1` against imports *before*
   the `in_regions` short-circuit for odd PCs; `guest+1` (H4) is a bind
   bug → loud diagnostic naming slot+symbol, never silently aligned;
   `host+1` via shared stub (H3) cannot be dispatched by value at all —
   if M0 confirms H3, the fix is per-import unique stub identities
   (generated trampoline pages, cf. `src/trampoline.h`), sized as its own
   sub-milestone before M2.
6. **Init order = graph order, recorded.** Replace BFS-queue order with
   post-order DFS over the recorded `LC_LOAD_DYLIB` graph (dependencies'
   initializers before dependents'), matching dyld; print the order under
   `TL_DEBUG_INITS`. (Order bugs masquerade as bind bugs when dep B's init
   reads state dep A was supposed to initialize.)

**Acceptance:** new two-image fixture (main + dep dylib built by the
Makefile) whose dep `__mod_init_func` initializer (chained-fixup image)
runs exactly once, before `main`, and whose flag `main` asserts; data-symbol
fixture (`environ`, `___cxa_atexit` registered in init, drained at exit);
then on `$NODE`: log shows progress *past* the M0 crashing initializer to
the `LC_MAIN`-entry marker. `make test` still green.
Budget: `TL_MAX_STEPS=200000000` per segment, watchdog 180 s.

### M2 — All dep initializers complete · size L (long pole is triage, not code)

Drive the initializer list to completion dep-by-dep in M1 order. Expected
blockers, in the order to attempt them — each only when the crash/log says
it is actually hit (instrument first: unsupported-instruction log already
names PC+opcode; add MRS-system-register logging):

1. **Atomics/exclusives/LSE** (absent today, §1): `LDXR/STXR/LDAXR/STLXR`,
   `LDAR/STLR`, `CAS/CASP`, `SWP`, `LDADD/LDCLR/LDEOR/LDSET/LDSMAX…`,
   `CLREX`, paired loads/stores already present. Implement on guest memory
   (identity-mapped) with host `__atomic_*` builtins; exclusive monitor =
   per-guest-thread reservation address (documented approximation under
   true host parallelism — see R4). Fixture: two guest threads hammering
   one atomic counter + a CAS spinlock, asserted exact total.
2. **TLS:** if the MRS log shows `TPIDR_EL0` reads, implement minimal
   TLS: per-guest-thread TLS block in a registered region, image
   `__thread_data/__thread_bss` templates copied per thread,
   `__tlv_bootstrap/_tlv_get_addr/_tlv_atexit` intercepts. If instead all
   thread-local access goes through host pthread keys (uv/OpenSSL style),
   record that evidence and skip — do not build TLS speculatively.
3. **C++ runtime sweep:** `__cxa_guard_*` (host-call acceptable under
   identity mapping; verify), `__cxa_throw/__cxa_begin_catch/_Unwind_*` →
   intercept to a loud diagnostic with guest PC (host libc++abi must never
   unwind through interpreter frames). **Kill criterion:** if a dep init
   (or M3) actually throws through guest EH, stop — loading guest libc++abi
   as a dep instead of host-binding it is a re-plan, not an M2 tweak (R2).
4. **Host→guest callback sweep:** cross-reference the closure's undefined
   symbols against callback-taking libc APIs; route each through the
   existing `run_guest_fn2` save/restore pattern (`:785-795`:
   `pthread_once` done `:818`, `qsort/bsearch` done, `atexit` done) —
   candidates: `dispatch_once`, `sigaction`/`signal` handlers,
   `pthread_key_create` destructors. Note `run_guest_fn2` uses one global,
   non-thread-local handler stack (`:779-784`) — flag before any guest
   thread takes a callback path concurrently (R5).
5. **Cumulative step accounting** (§4): one `_Atomic uint64_t` counter
   across all `run_interp` invocations/threads, reported per initializer
   and at exit under `TL_TRACE_IMPORTS`. Without this, M2–M6 budgets are
   per-segment fictions (counter resets at `:991` per call).

**Acceptance:** `TL_DEBUG_INITS=1` log lists every dep initializer with
rc=0 (count per image matches M0 closure), then the `LC_MAIN` marker;
`node`'s own initializers included. No 126/139 in the log.
Budget: 200M steps/init segment, 600 s watchdog total.

### M3 — `node --version` · size M

`--version` runs: dyld init (M2) → `Node::InitializeOncePerProcess` → V8
isolate creation incl. snapshot deserialize → option parse → print, exit.
No user JS executes. Ordered fixes as evidence demands:

1. **dyld query APIs answered from loader state**, never host-dlsym'd
   (host `tl` images would lie): `_dyld_image_count/get_image_header/
   get_image_name/get_image_vmaddr_slide`, `_NSGetExecutablePath` → guest
   path as invoked, per agents-app/06 §4.1/05 §6. Node locates its
   resources (incl. ICU data) through these.
2. **Feature probes:** `sysctlbyname("hw.machine")` → `"arm64"`,
   `hw.optional.*` and `MRS ID_AA64*` reads (currently 0, `:1019`) →
   report a coherent arm64 baseline (NEON/FP present, nothing exotic) so
   V8/ICU/OpenSSL take their normal arm64 paths; unknown probes → honest
   miss (`-1/ENOENT`), not fake success.
3. **Allocator/JIT-space bring-up:** V8 `mmap/mprotect/madvise/munmap`
   sequence — the `mmap` intercept (`:846-850`) registers regions, but
   the 256-region cap (M0 audit) will be exceeded by V8 arenas + guest
   thread stacks; make regions dynamic or interval-based here (also §4
   perf item). `munmap` must deregister (stale regions → false-positive
   `in_regions`).
4. **errno/TLS discipline:** host-call errno copied to the *guest* errno
   cell on failure only; guest `___error` returns that cell (agents-app/06
   §5 matrix for the symbols M3 actually hits).

**Acceptance (the gate):**
```sh
timeout 900 env TL_MAX_STEPS=5000000000 TL_TRACE_IMPORTS=1 \
  ./tl-run "$NODE" --version >out.txt 2>err.log; echo exit=$?
diff <native-golden --version> out.txt   # exact, exit 0, ×3 runs
grep -c 'unresolved import.*stub' err.log  # == 0 for strong binds
```
Record: total steps (bisected minimum, §4), wall time, MIPS. A hang with
zero step progress = blocked host call → watchdog kill + import-log tail
is the diagnostic, not a bigger budget.

### M4 — `node -e` (first JS) · size L

Runs M3 plus: environment creation, internal JS bootstrap from the
embedded snapshot/blob, `-e` script compile+run under Ignition, event-loop
drain, exit. Ordered work:

1. Everything M3 left partial: resource-path correctness for the embedded
   JS blob, ICU/OpenSSL data files via guest paths.
2. Guest threads in anger: uv threadpool + V8 background threads —
   per-thread stack regions (cap fix from M3.3), atomics under contention
   (M2.1 fixture is the gate), `pthread_once` re-entrancy (the dispatch
   holds `g_pthread_once_lock` across `run_guest_handler` `:820-828` —
   a handler that blocks on another guest thread needing the same lock
   deadlocks; log+watchdog is the detector).
3. Signal audit (expected finding): V8/uv install `sigaction` handlers;
   `tl`'s own `SIGSEGV` recovery (`fault_handler`, `:54`) is the same
   signal. Intercept guest `sigaction/signal`, chain through `tl`'s
   handler, and log every guest handler installation before M4 acceptance.
   Full guest SEGV-to-JS semantics are out of scope unless hit (R3).
4. Remaining instruction gaps as logged (NEON narrowing/pairwise, FP
   conversions in dtoa paths) — implement per-log, fixture-backed, in
   `agents/16-float-neon.md` order.

**Acceptance (the gate):**
```sh
timeout 1800 env TL_MAX_STEPS=20000000000 TL_TRACE_IMPORTS=1 \
  ./tl-run "$NODE" -e "console.log('tl-ok '+(6*7))" >out.txt 2>err.log; echo exit=$?
# expect stdout exactly: tl-ok 42 ; exit 0 ; ×3
```
Plus `--version` and `make test` unchanged. If wall time exceeds ~600 s
at the step counts in §4, stop: M5 is now the prerequisite, resume M4
after it. (No `--predictable`, no JIT-disable flags — the gate command is
the plain command, or it isn't the gate.)

### M5 — Speed gate (prerequisite for M6, conditional for M4) · size M–L

Cheap wins first, each measured on `loop.c` (M0) and re-run against M3:
1. **Skip `sigsetjmp` on the validated fast path** — `rd_mem/wr_mem`
   reinstall the fault handler per access (`:78-87`) while `CHECK_MEM`
   (`:77`) is a no-op. If the address is in a known region, plain `memcpy`;
   arm the handler only for unvalidated accesses.
2. **`in_regions`→O(1)-ish:** cached last region + sorted intervals;
   today it is a linear scan per instruction (`:1009`) and per memory
   access (via `mem_ok` `:76`).
3. **Hash lookups:** `guest_sym_lookup` (`:111`) and `import_name_for_pc`
   (`:154`) are linear scans over up to 200k / 4k entries — hash by name
   and by fn-pointer (preserving first-match/dyld-order semantics).
Then the decision: if effective speed on `node -e` still projects M6
wall time >1 h, implement the decoded block cache (agents/19 Phase 2:
predecode + threaded dispatch, hash-validated invalidation) — measured
exit criterion ≥3× on `loop.c` with byte-identical outputs and step
counts on `make test`. A hand JIT (agents/19 Phase 4) is explicitly out
of scope for this plan.

**Acceptance:** MIPS table before/after (loop guest, 200M steps, no
trace); M3/M4 outputs byte-identical; recorded node wall times.

### M6 — `npm --version` · size L

Node startup (M4) + `npm-cli.js` resolution from the install prefix +
loading npm's module graph from disk (host `open/read` — fast) + parsing
and running that JS in V8-Ignition interpreted by `tl` (slow — the whole
point of M5). Ordered work: guest-path resolution for argv\[0\]/realpath
through the `tl-run` symlink name (argv\[0\] as typed is preserved today,
`:2301-2303` — verify npm's `../lib` derivation lands in the bottle, not
the `tl` prefix); any `execve`-adjacent host call → loud log (npm
`--version` must not exec); JS-engine gaps per log as in M4.4.

**Acceptance (the gate):**
```sh
timeout 3600 env TL_MAX_STEPS=100000000000 TL_TRACE_IMPORTS=1 \
  ./tl-run "$NPM" --version >out.txt 2>err.log; echo exit=$?
diff <native-golden npm --version> out.txt  # exact, exit 0, ×3
```
Record steps/wall/MIPS. **Honest-failure clause:** if, after M5, measured
projection puts M6 beyond the 3600 s watchdog at plausible step counts
(§4), the milestone outcome is "infeasible on the naive/block-cache
interpreter; requires agents/19 Phase 4 JIT" — recorded with numbers,
not passed by raising the watchdog again.

## 4. Interpreter speed and step budgets

### 4.1 What a step budget means today (and its flaws)

`TL_MAX_STEPS` counts *guest instructions in one `run_interp()` call*:
the counter is a local reset per invocation (`:991`, checked `:1007`), so
each dep initializer, each guest thread, and each `run_guest_fn2` callback
gets a fresh budget, and host-call time is uncounted. Exit 124 on exceed.
Until M2.5 lands the cumulative counter, budgets below are *per-segment
ceilings* and wall-clock watchdogs are the real bound on total time.
`TL_TRACE=1` (per-instruction) must never be used at Node scale — sampled
step lines only (agents/13).

### 4.2 How many instructions does Node startup need? (estimates, to be replaced by measurements)

Order-of-magnitude reasoning, anchored on native startup (~tens of ms for
`--version`, i.e. roughly 10⁸ native instructions at full IPC, of which
libSystem runs *natively* under `tl` and only guest-image code is
interpreted — guest share is the majority for V8/ICU/uv init):

| Stage | Est. guest instructions | Basis | Naive wall @ 5–30 MIPS* |
|---|---|---|---|
| All dep initializers (M2) | 10⁷–10⁸ total, per-init ≪ that | ~40 images × 1–20 inits; ICU/OpenSSL inits are the heavy tail | seconds–1 min |
| `node --version` total (M3) | 10⁸–10⁹ | V8 isolate+snapshot deserialize (blob ~MBs touched repeatedly) + Node process init; no JS | ~10 s–3 min |
| `node -e` total (M4) | 5×10⁸–5×10⁹ | M3 + JS bootstrap under Ignition (guest C++ bytecode loop) + env setup | ~1–15 min |
| `npm --version` total (M6) | 3×10⁹–3×10¹⁰ | M4 + npm module-graph JS parse/execute; mostly V8-runtime guest code, I/O native | ~5 min–1.5 h |

\* agents/19 §1 expects 5–30 MIPS for a plain switch interpreter; current
`tl` may be below that band until M5.1–5.2 (per-access `sigsetjmp` +
linear region scans). **These ranges are pre-calibration estimates to set
ceilings 5–10× above expectation; they are not pass criteria.** At each
gate, replace the estimate with the bisected minimum succeeding
`TL_MAX_STEPS` (binary-search the budget: smallest N that exits 0) and the
measured wall time — that pair, not this table, is the recorded result.

### 4.3 Budget/watchdog policy

- Set `TL_MAX_STEPS` as a *ceiling* (tables in M1–M6), never as the goal;
  a run that needs the ceiling to pass is a bug (usually a spin).
- Watchdog = 2× the previous milestone's measured wall (or the §3 number
  where none exists yet). Step-budget exhaustion (124) with the trace
  showing a tight PC loop → guest logic spin (often atomics/TLS); watchdog
  kill with zero step progress → host-call block (mutex/futex/condvar).
  The two signatures must be distinguished in every failure report.
- Report for every gate: steps-to-exit (bisected), wall, implied MIPS,
  host-call count (`TL_TRACE_IMPORTS` lines). No gate is "passed" on a
  single lucky run — ×3 consecutive, identical stdout.

## 5. Definition of done

M6's three commands print byte-identical output to the native pinned
bottle, exit 0, three runs each, `make test` green throughout, with the
step/wall/MIPS table published per gate. Anything less — in particular
M6 declared infeasible-with-numbers under the honest-failure clause — is
reported as such, with the block-cache/JIT follow-up priced separately.

## 6. Risk register

| # | Risk | L×I | Mitigation / kill criterion |
|---|---|---|---|
| R1 | **Wrong hypothesis fixed.** `host+1` has ≥7 plausible mechanisms (§2); a confident-but-wrong bind "fix" can shift the crash one initializer later and burn days. | H×H | M0 classification is a hard gate; M1 items skipped only with dump evidence. Any M1 fix that doesn't move the M0 crash signature is reverted/reclassified, not stacked. |
| R2 | **Guest C++ exceptions.** Node/V8/deps throw; host libc++abi host-called with guest exception objects/personality unwinds through interpreter frames → unrecoverable host crash. | M×H | M2.3 intercepts `__cxa_throw` loudly. Kill criterion: a *required* throw on the `--version`/`-e` path stops the plan for a re-plan (guest libc++abi as dep vs. EH emulation) — not a stub. |
| R3 | **Signal-handler collision.** `tl` recovers guest faults via its own `SIGSEGV` handler (`:54`); V8/uv install guest handlers for stack guards/far jumps via host `sigaction`. One clobbers the other. | H×M | M4.3 audit+chain intercept; log every guest handler. If V8's SEGV-driven stack-overflow path is required for `-e`, that's a designed sub-project, not a surprise. |
| R4 | **Atomics approximation.** Per-thread exclusive reservation is not hardware-exact under true-parallel guest threads; lock-free algorithms (V8, uv) can livelock or corrupt. | M×H | `__atomic_*` on the operations themselves (exact); reservation only for `STXR` success. Gate: M2.1 contention fixture exact under thread stress ×100 runs. Failure → host-side global lock around exclusive sequences (correct, slower). |
| R5 | **Callback re-entrancy.** `run_guest_fn2` uses one global handler stack (`:779`); `pthread_once` dispatch holds its lock across the guest handler (`:820`). Guest threads + callbacks concurrently → corrupted stacks/deadlock. | M×H | Thread-local handler stacks + lock audit before M4 threadpool acceptance; stress fixture (concurrent `pthread_once`+`qsort` comparators from 4 guest threads). |
| R6 | **Silent cap truncation.** Regions/imports/inits/syms/libs caps drop entries silently (`:64-68` pattern); at Node scale several will trip mid-run with symptoms far from the cause (bad-PC 126, wrong-name dispatch). | H×M | M0 cap audit; every cap becomes dynamic or loud-fatal; load log prints count-vs-cap per table. |
| R7 | **Step-budget semantics.** Per-segment reset (`:991`) makes budgets meaningless as totals; a spinning initializer gets a fresh budget each — and each of ~40 of them. | H×M | M2.5 cumulative counter is a prerequisite for trusting any §4 number; until then watchdogs are the bound. |
| R8 | **Speed wall at npm.** JS-in-V8-in-`tl` double interpretation may put M6 at hours even after M5 cheap wins; block cache may not suffice. | H×M | M5 decision gate with measured MIPS; M6 honest-failure clause with numbers. JIT is a separate RFC (agents/19 Phase 4), never smuggled in. |
| R9 | **V8 JIT code pages.** V8 may generate arm64 code (builtins/tiering) into `mmap`'d pages; `tl` interprets them only if the region is registered and survives `mprotect` flips (`:846` intercepts `mmap` only, not `mprotect/munmap` bookkeeping). | M×M | M3.3 region lifecycle (register on `mmap`, deregister on `munmap`); SMC-aware invalidation if block cache lands (agents/19 §2). `node -e` trivial script should stay in Ignition — if tier-up appears in logs, that's a finding, not a failure. |
| R10 | **Environment drift.** Homebrew bottle updates change dep closure/version mid-plan; `@@HOMEBREW_PREFIX@@` placeholders (`:2144-2145`) tie resolution to extraction layout. | M×M | M0 pins sha256+layout; goldens from the pinned bottle only; re-pin is a new M0. |
| R11 | **Flat host resolution lies.** Ordinal-ignoring `dlsym` (`:123`) can bind a symbol from the wrong host library (collisions across libSystem/libc++/Security…); guest-first lookup (`:127`) helps only for guest-exported names. | M×M | M1.4 load log (symbol → provider); per-library handle scoping (agents-app/14) if a collision is observed — evidence-triggered, not pre-built. |
| R12 | **Resource-path lies.** dyld/`_NSGetExecutablePath` host answers point into the `tl` prefix; Node/ICU/npm then look for data/blobs in the wrong tree and fail as "file not found" far from the cause. | M×M | M3.1 loader-state answers; acceptance includes `err.log` grep for guest-path `ENOENT` storms. |
| R13 | **TLS scope creep.** Full `__thread`+dynamic-TLS emulation is a project; building it when pthread-key usage would have sufficed wastes the M2 budget. | M×M | M2.2 is evidence-triggered (MRS log) with an explicit skip outcome. |
