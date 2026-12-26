# 19 — Execution Roadmap: Interpreter → Block Cache → JIT (or Unicorn Hybrid)

Status: planning doc only. Assumes the rest of the plan (guest = arm64 Mach-O/ELF,
CLI `tl-run`, see agent 13) and a **primary host of x86_64 Intel macOS** — verified
on the dev machine: `uname -m` = `x86_64`, Intel i7-9750H, macOS 15.8.5.
Guest→host is therefore **ARM64 → x86_64**, and any hand JIT means hand-*encoding*
x86_64. Apple-Silicon hosts are treated as a portability requirement (§5), not the
first target.

## 0. TL;DR recommendation

1. **Interpreter first, Unicorn as oracle.** Build a small naive interpreter
   behind an `Engine` interface (step / run-to-PC / memory / import-call). Use
   Unicorn, if installed, only as a *reference backend* for differential testing
   in this phase — it settles "who is right?" faster than any hand-written test.
2. **Then a decoded-block cache on top of the interpreter** (same semantics, no
   generated code). This code is never thrown away: it becomes the JIT's block
   discovery, the fallback path for untranslated instructions, and the
   single-step/debug path.
3. **Then an optional Unicorn product backend** if measurements show the target
   workloads are already fast enough — same `Engine` interface, so the CLI and
   syscall layer do not change.
4. **Hand JIT to x86_64 last, incrementally**, translating one block at a time
   and exiting to the interpreter for anything not yet translated. Never
   big-bang. Gate it on measured interpreter profiles (which opcodes/blocks
   actually execute), not on enthusiasm.

The interpreter-first order is not caution theatre: every later phase needs (a) a
correct semantic reference, (b) a list of guest registers/memory/imports the
engine must expose, and (c) `TL_MAX_STEPS`/trace counting in *guest* instructions.
A JIT built before those exist has nothing to be correct against.

## 1. Phase 1 — Naive interpreter (MVP engine)

Fetch → decode → execute, one instruction at a time:

```c
struct GuestState {          // the contract every backend must honour
    uint64_t x[31];          // x0..x30 (x29=fp, x30=lr)
    uint64_t sp, pc;
    uint32_t nzcv;
    /* q0..q31 (128-bit), TPIDR/system regs: add when an instruction needs them */
};
```

- Memory: a flat guest address space behind one `MemRead/MemWrite(addr,len)`
  interface. Starts as a malloc'd buffer; the interface is what later allows
  mmap-backed memory, guard pages, and Unicorn's `uc_mem_map`.
- Imports/syscalls: calls into unimplemented space exit the interpreter loop to
  a host handler keyed by import/svc number (agents for loader/syscalls own the
  table; the engine only needs "exit to host with reason R, resume at PC").
- Counting: a step counter incremented per *guest* instruction, checked against
  `TL_MAX_STEPS` (agent 13: exit 124). This exact counter must survive into the
  JIT (§4.4) or `TL_MAX_STEPS`, traces, and timeouts silently change meaning.
- Decode: table-driven by top-level ARM64 encoding classes
  (data-processing immediate/register, branches, loads/stores, SIMD/FP).
  Implement in dependency order: MOV/ADD/SUB/CMP/logical/shift, ADR/ADRP,
  LDR/STR (immediate offsets), B/BL/BR/RET/CBZ/TBZ/B.cond, loads/stores of
  pair, then FP/NEON, atomics/exclusives, system instructions last.

Expected speed: **~5–30 MIPS** (million guest instructions/sec) for a plain
C switch-dispatch loop on ALU-heavy code; less when every memory access is a
callback. Slow — and exactly right for bring-up, fuzzing, and as the oracle
and fallback for everything later phases cannot translate.

Exit criteria: hello-world-class guests run end-to-end (loader + imports from
their agents); a corpus of small hand-assembled snippets passes; step/trace
output matches agent 13's format.

## 2. Phase 2 — Decoded block cache (still no generated code)

A *translation block* (TB) = guest instructions from one entry (fall-through,
branch target, or call target) to the next control-flow instruction.
QEMU/Unicorn call this the TB; here phase 2 caches *decoded* form, not host code:

- Cache key: guest PC. Value: predecoded IR/uops for the whole block, branch
  target(s), guest-instruction count, and a hash/version of the source bytes.
- Loop: look up PC → execute cached IR with a tight dispatch (computed goto /
  threaded code) → on miss, decode the block once and insert.
- Invalidation: self-modifying code is the only correctness hazard. Detect it
  by (a) hashing the block's guest bytes on lookup (cheap, always safe — start
  here), or later (b) write-watching guest code pages. Eviction: simple
  bounded hash table with LRU/round-robin replacement; unbounded growth is a
  leak guests will find.
- `TL_MAX_STEPS` still works: blocked execution adds the block's guest count
  and checks the limit at block exits (a guest cannot be stopped mid-block —
  document that granularity, it also applies to phases 3–4).

Expected speed: **~3–10× the naive interpreter (~20–100 MIPS)** — decode is
amortised, dispatch is not. This is the cheapest large win and it produces the
TB discovery, invalidation, and profiling machinery the JIT reuses verbatim.

Exit criteria: same corpus as Phase 1 passes byte-identically (outputs, exit
codes, step counts); SMC test (code that rewrites itself) passes; cache-hit
rate and MIPS measured on at least one ALU-loop and one memory-loop guest.

## 3. Phase 3 — Hybrid backend on Unicorn (if available)

Unicorn (https://www.unicorn-engine.org) is a CPU-emulator library built on
QEMU's TCG (Tiny Code Generator): **despite its step-like API, it is internally
a block-translating JIT** — it caches TBs translated to host code exactly as in
§4, with direct block chaining. Using it means adopting a finished JIT, not an
interpreter, plus its integration costs:

- Availability on this host (checked): `brew info unicorn` → stable **2.1.4**
  (bottled), licence **GPL-2.0-only AND GPL-2.0-or-later**. **Not currently
  installed** (`brew list`, pkg-config, and the Python module all absent).
  Install: `brew install unicorn` → headers under
  `$(brew --prefix unicorn)/include/unicorn/`, `libunicorn` dylib to link or
  bundle. Treat "available" as a build-time option, never an assumed dependency:
  CI/dev machines must either install the bottle or skip the backend.
- API shape: `uc_open(UC_ARCH_ARM64, UC_MODE_LITTLE_ENDIAN, &uc)`; map guest
  memory with `uc_mem_map`; run with `uc_emu_start(begin, until, count,
  timeout)`; hooks (`UC_HOOK_CODE`, `UC_HOOK_MEM_*`, `UC_HOOK_INTR`) for
  imports/syscalls/step counting. One engine instance per guest thread;
  engines are not thread-safe sharing objects.
- Integration costs to budget honestly:
  - **Hooks are the hot path.** A `UC_HOOK_MEM`/`UC_HOOK_CODE` callback per
    access/instruction throws away most of TCG's speed (back toward interpreter
    numbers). Design so hooks fire only at import/syscall boundaries
    (e.g. map import stubs at magic addresses, hook those only, use
    `uc_emu_start` count/timeout for `TL_MAX_STEPS`).
  - No syscall/OS emulation: every svc/import, signal, thread-create, and
    fault still needs our host layer — Unicorn replaces the CPU core only.
  - Control limits: no mid-block guest-step precision, weak control over
    TB invalidation/cache size, error surface is `uc_err` codes + optional
    crash of the host process on engine bugs.
  - **Licensing is a project decision, not a technicality.** GPL-2.0 linking
    obligations must be reviewed before shipping a binary linked (even
    dynamically) against libunicorn; plan a legal check as a Phase-3 gate.
  - Bundling: a shipped `tl-run` must carry, sign, and notarize the dylib
    itself (§5.4) — "works on my machine after `brew install`" is not shippable.

Expected speed: **~50–300 MIPS** on integer code when hooks are kept off the
hot path (≈10–50× naive; workload-dependent, memory/syscall-bound guests
collapse all engines toward equality). Correctness coverage (FP/NEON, system
regs, obscure flags behaviour) is far better than any interpreter we write in
Phase 1 — which is why Unicorn is also the Phase-1 oracle even if it never ships.

Exit criteria (if adopted as a backend): differential harness (§6) green
against the Phase-2 engine; hook-free inner loop confirmed by profiling;
licence + bundling decision recorded; `TL_MAX_STEPS`/trace semantics preserved
via count-based stops.

## 4. Phase 4 — Hand JIT: encode ARM64 → x86_64 ourselves

Only after Phases 1–2 exist and measurements justify it. Structure it as a
*second code generator for the same TBs*:

### 4.1 Emitter (write this first, test it hardest)

A tiny byte emitter, not a general assembler library:

```c
void emit1(uint8_t b); void emit32(uint32_t v);          // stream
void emit_rex(int w,int r,int x,int b);
void emit_modrm(int mod,int reg,int rm);                  // + SIB when needed
/* named helpers built on the above, each unit-tested: */
void emit_mov_r64_r64(int dst,int src);
void emit_add_r64_r64(...); emit_cmp_r64_imm(...); emit_jmp_rel32(...); ...
```

Each helper gets a golden-bytes test (expected encoding checked in) — the
encoder is where silent, catastrophic mis-encodings live, and golden bytes are
reviewable in a way register-allocation cleverness is not. (Evaluating an
external JIT-assembler library later is fine; the golden tests must still be
able to pin the output bytes. Do not let the emitter API leak x86 details into
the TB/IR layer.)

### 4.2 Translation strategy for the MVP subset

- Guest state lives in a `GuestState` struct; keep a host pointer to it in a
  pinned callee-saved register (e.g. `r12`) for the whole translated block.
  Start with **spill-everything**: every guest register is loaded from/stored
  to its struct slot around each operation. Slow (maybe only interpreter-class
  speed) but trivially correct; optimisation (pinning hot guest regs in
  `rbx/r13–r15`, allocating per-block) comes after correctness, driven by
  profiling (§2's counters tell us which blocks matter).
- **Flags are the #1 correctness trap.** ARM64 `NZCV` ≠ x86 `EFLAGS`:
  x86 `PUSHF`/`POPF` does not give ARM semantics (notably C/V for wider ops,
  and NZCV is often consumed by a later conditional branch/select).
  MVP approach: materialise NZCV into the struct at every flag-setting op and
  every flag-consuming op (simple, always available); optimise later with
  lazy flags (keep x86 flags live across a block, translate only at
  consumption points, with a per-op table of which x86 flags map to which
  ARM64 bits).
- Memory: guest load/store → host load/store via the pinned state pointer plus
  a guest-base register, scaled/indexed as needed. MVP: bounds-check against
  the guest mapping and exit to the host fault path. Later: rely on guard
  pages + a SIGSEGV handler that longjmps out of JIT code to the fault path
  (requires the block to be restartable — see exit points below).
- Control flow: block ends at branch/call/return. MVP exits to a **dispatcher**
  (host code) which looks up the next TB — same lookup as Phase 2, no patching.
  Caching translated blocks in the same hash table keyed by PC (direct block
  chaining — patching a block's exit to jump straight to the successor's host
  code — is a later optimisation, and needs invalidation hooks in SMC handling).
- Calls to imports/syscalls and **any untranslated instruction** exit via a
  trampoline to host code with the full guest state saved. The interpreter then
  executes that one instruction/block and JIT resumes. This "exit to
  interpreter" rule is what makes incremental JIT coverage safe: unknown ⇒ slow,
  never wrong.
- Alignment: keep the stack 16-byte aligned at every host call per SysV ABI;
  JIT entry/exit must save/restore all callee-saved registers it touches
  (`rbx, rbp, r12–r15`) or the host process corrupts silently.

### 4.3 Coverage order (by executed-instruction frequency, from Phase 2 traces)

MOV (wide/imm), ADD/SUB/CMP immediate+register, logical/bitwise, MADD,
ADR/ADRP, LDR/STR (unsigned imm, pre/post-index), LDP/STP, B/BL/BR/RET,
B.cond, CBZ/CBNZ/TBZ/TBNZ, conditional select, shifts/rotates, sign/zero
extends. Defer: FP scalar, all NEON/SIMD, atomics/exclusives
(LDAR/STLR/LSE), barriers, system-register accesses, unaligned specifics —
each is its own mini-project with its own flag/memory semantics.

### 4.4 Cross-cutting obligations (easy to forget, expensive to retrofit)

- **Step counting:** each TB carries its guest-instruction count; exiting the
  block adds it and re-checks `TL_MAX_STEPS`. Mid-block stops are impossible —
  same documented granularity as §2.
- **SMC/flush:** writing guest code invalidates affected TBs (host memory
  freed/quarantined, §5.3); never execute a block another thread may be in.
- **Signals/faults:** a fault inside JIT code must land in host code with a
  consistent `GuestState` (all registers spilled at every potential fault
  point in MVP) — no half-updated state visible to the fault handler.
- **Threads:** per-thread TB caches or a shared cache with refcounts/epoch
  reclamation; freeing host code still being executed is the classic JIT crash.

Expected speed: MVP (spill-everything, dispatcher exits) may only match
Phase 2 — that is acceptable for a correctness milestone. Mature (pinned
registers, lazy flags, direct chaining, no per-access checks): **~100–500 MIPS**
integer, i.e. roughly native-class for ALU code and still memory-bound
elsewhere. Budget honestly: MVP ≈ several focused weeks, mature ≈ months;
Unicorn reaches similar numbers in days *if* its licence/bundling costs are
acceptable — which is why §3 is gated before §4 starts.

## 5. macOS W^X and JIT restrictions (applies to §3 and §4)

Generated code on macOS is governed by code-signing policy, not just page
permissions. Getting this wrong does not produce any `errno` — the process is
**SIGKILLed ("Code Signature Invalid")** the first time it jumps into
JIT-generated code. Plan for it from day one; test it before optimising anything.

### 5.1 Concepts: CS_SIGNED / CS_VALID / CS_RUNTIME vs entitlements

- `CS_SIGNED`, `CS_VALID`, `CS_ADHOC`, `CS_RUNTIME` are **kernel code-signing
  flags** on the *process* (XNU `cs_blobs.h`; **not a public SDK API** — do not
  code against the constants). Roughly: `CS_SIGNED` = the Mach-O carries a
  signature blob, `CS_VALID` = it validated, `CS_ADHOC` = signed with `-`
  (local identity), `CS_RUNTIME` = Hardened Runtime is on. They are observable
  via `codesign -d -v` output, not something our code sets.
- Crucial misconception to avoid: signing our binary (even Developer ID)
  makes the *binary* `CS_VALID`; it does **not** sign pages we generate at
  runtime. Runtime-generated code has no signature and, under Hardened
  Runtime, executing it is killed — unless an **entitlement** carved out the
  exception. Ad-hoc signing satisfies local execution requirements but grants
  no JIT exception by itself.
- Entitlements live in the main executable's signature, embedded at sign time:

  ```xml
  <key>com.apple.security.cs.allow-jit</key><true/>
  <!-- broader alternative, only if needed: -->
  <key>com.apple.security.cs.allow-unsigned-executable-memory</key><true/>
  ```

  Prefer `allow-jit` (scoped to `MAP_JIT` regions). `allow-unsigned-executable-memory`
  permits RWX/`PROT_EXEC` unsigned mappings more broadly — take it only with a
  written reason, as reviewers (and notarization scrutiny) will ask.
  (Legacy `disable-executable-page-protection` exists; do not adopt it for new code.)

  ```sh
  # entitlements must be applied in the same codesign invocation, last:
  codesign -s "Developer ID Application: …" --timestamp --options runtime \
           --entitlements entitlements.plist tl-run
  codesign -d --entitlements :- tl-run    # verify what actually landed
  ```
  Re-signing later without `--entitlements` silently strips them — a classic
  "worked yesterday" JIT death. (Local equivalent: `codesign -s - -f …
  --options runtime --entitlements …`.)

### 5.2 Intel x86_64 host (primary target)

- Without Hardened Runtime, plain `mmap(PROT_READ|PROT_WRITE|PROT_EXEC)` /
  `mprotect` works — this is the painless development path, and why JIT
  bring-up is best done **unsigned/ad-hoc first**.
- With Hardened Runtime (`--options runtime`, required for notarization since
  macOS 10.15), the same RWX mapping is killed. What works: allocate with
  `MAP_JIT` (needs `allow-jit`, above), write code, flip to `PROT_EXEC`
  (not W), then execute. Notarization itself accepts `allow-jit`; the App
  Store is a separate, much stricter gate and is out of scope — assume
  Developer-ID distribution outside the store.

### 5.3 Apple Silicon host (portability requirement)

- W^X is enforced **always**, hardened or not, via per-thread APRR toggles.
  Required pattern: `mmap(..., MAP_JIT)` under `allow-jit`; toggle with
  `pthread_jit_write_protect_np(0/1)` *on the writing thread only*
  (guard with `pthread_jit_write_protect_supported_np()` — on Intel it returns
  false and the same code should fall back to plain `mprotect`, so write one
  allocator that abstracts both).
- Hardened variant (recommended when feasible): `pthread_jit_write_with_callback_np()`
  with callbacks allowlisted via `PTHREAD_JIT_WRITE_ALLOW_CALLBACKS_NP` plus
  entitlement `com.apple.security.cs.jit-write-allowlist`
  (`…-freeze-late` if callbacks can live in `dlopen`ed images). Note the
  allowlist entitlement *disables* the plain toggle API — pick one pattern per
  binary, deliberately. Callbacks must not throw/longjmp out (would leave the
  region writable) — validate inputs before touching JIT memory.
- Apple's docs state **one `MAP_JIT` region** per process under `allow-jit`.
  Design for it regardless of OS updates: one large arena (order 64–256 MiB,
  tune by measurement) suballocated into blocks, never a mmap per TB.
- After writing the generated bytes, flip
  W→X and flush the instruction cache (`__builtin___clear_cache` /
  `sys_icache_invalidate` as the platform requires) before first execution.
- Block lifecycle: freed blocks go to a quarantine list, reused only when no
  thread can still be executing them (epoch/refcount), and re-entering W^X
  toggling is a per-region operation — batch writes, then flip once.

### 5.4 If libunicorn is bundled (§3)

- Under Hardened Runtime, a bundled dylib must be signed with the same Team ID
  and pass library validation, else add
  `com.apple.security.cs.disable-library-validation` (weaker posture, extra
  review) — decide with the licence question, then sign the dylib first, the
  main binary (with entitlements) last, and notarize both.
- Unicorn's internal TCG cache is subject to exactly the same rules as our own
  JIT — it does not exempt the host process from §5.2/5.3. Test the signed,
  hardened build early; unsigned-dev works ≠ notarized works.

## 6. Comparison

Relative performance vs naive interpreter = 1× (order-of-magnitude, integer
code, hooks off the hot path; all engines converge on syscall/memory-bound guests).

| Approach | Perf (est.) | Complexity / effort | Correctness surface | macOS JIT signing (§5) | Role |
|---|---|---|---|---|---|
| A. Naive interpreter (§1) | 1× · ~5–30 MIPS | Low–med · weeks for MVP subset | Small: decode table; our bug = our fault, easy to single-step | None — generates no code | Bring-up, oracle, fallback, debug |
| B. Decoded block cache (§2) | 3–10× A · ~20–100 MIPS | Med · builds on A | + SMC invalidation, cache eviction | None | Permanent core; JIT's TB machinery & profiler |
| C. Unicorn / TCG hybrid (§3) | 10–50× A · ~50–300 MIPS | Low code, high integration · days–weeks + licence/bundling review | Huge coverage (FP/NEON/sysregs) but opaque; hooks can silently tank perf | Same rules as D (internal JIT) + dylib/library-validation & GPL-2.0 review | Oracle now; candidate shipped backend |
| D. Hand JIT → x86_64 (§4) | A-class at MVP; 20–100× A mature · ~100–500 MIPS | Highest · weeks (MVP) to months (mature) | Largest: encoder, flags, faults, threads, SMC×threads | Full §5 burden: `allow-jit`, `MAP_JIT` arena, W→X flips, icache flush | Long-term own-native engine, only if justified |

No row is "wrong": A+B are needed before C or D can be trusted, C is the
fastest path to a performant product *if* licence/bundling allow, and D is the
only row fully under our control (licence, syscall/thread fidelity, no hooks).

## 7. Roadmap and decision gates

| Step | Deliverable | Gate to proceed |
|---|---|---|
| 0 | `Engine` interface + `GuestState`/memory/import contracts; differential harness (§8) skeleton | Interfaces reviewed by loader/syscall agents; no backend assumptions in CLI |
| 1 | Naive interpreter, MVP subset (§1) | Corpus green; `TL_MAX_STEPS`/trace correct |
| 2 | Decoded block cache (§2) + opcode/block profiler | Byte-identical vs step 1; SMC test green; profile shows where time goes |
| 3a | Unicorn as dev-only oracle (`brew install unicorn`, not shipped) | Differential fuzz interpreter-vs-Unicorn clean on corpus |
| 3b | **Decision:** ship Unicorn backend? | Licence review OK + bundling/notarization spike (§5.4) OK + measured ≥5× over B on target guests → ship C, defer D indefinitely. Else → step 4 |
| 4 | JIT MVP: emitter + golden tests, spill-everything, dispatcher exits, interpreter fallback (§4.2) | Differential vs B on corpus; signed+hardened test (§5) green on Intel; no-RWX invariant holds |
| 5 | JIT optimisation pass, driven by §2 counters: pinned regs, lazy flags, direct chaining, coverage growth (§4.3) | Each optimisation behind its own differential re-run; MIPS measured, not assumed |
| 6 | Apple-Silicon host port of the allocator/JIT backend | `pthread_jit_write_protect_np` path (§5.3) tested on real arm64 hardware |

Explicit anti-patterns: JIT before interpreter; per-TB `mmap`; RWX anything in a
hardened build; translating FP/NEON before integer flags semantics are proven;
letting `TL_MAX_STEPS` count host blocks instead of guest instructions at any phase.

## 8. Testing strategy (applies to every phase)

- **Differential testing is the whole game:** same guest, same inputs, compare
  stdout/stderr/exit code/final `GuestState` across backends (interpreter vs
  block cache vs Unicorn vs JIT). Random-block fuzzing (generate random valid
  ARM64 blocks, run under two engines, compare) catches flags/edge cases —
  especially NZCV — faster than directed tests.
- Encoder golden tests (§4.1) run in seconds and must be in CI.
- A **signed-build smoke test** (ad-hoc + `--options runtime` + entitlements,
  §5.1) runs the hello-world guest: this is the only test that catches
  `allow-jit` mistakes, and it must run on every JIT-affecting change.
- Benchmarks fixed per phase: ALU loop, memory loop, branch-heavy, syscall-
  heavy (echo/imports). Report MIPS = `TL_MAX_STEPS` value ÷ wall time, hooks
  and tracing noted — a number without its configuration is not a result.

## 9. References (names, not endorsements)

- Apple, "Porting just-in-time compilers to Apple silicon" (developer.apple.com)
  — `MAP_JIT`, `pthread_jit_write_protect_np`, write-callback allowlists.
- Apple docs: `com.apple.security.cs.allow-jit`,
  `com.apple.security.cs.allow-unsigned-executable-memory` entitlements.
- Homebrew formula `unicorn` 2.1.4 (bottled; GPL-2.0) — `brew install unicorn`.
- QEMU TCG translator-internals docs — TBs, direct block chaining, physically
  indexed caches (the model Unicorn inherits and §2/§4 copy).
- Local SDK headers checked on the dev host: `sys/mman.h` (`MAP_JIT`),
  `pthread/pthread.h` (`pthread_jit_write_protect_np`,
  `pthread_jit_write_with_callback_np`, allowlist macros/entitlement notes).
