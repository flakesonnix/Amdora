# 20 — Integration & Packaging Plan

> **Owner:** Agent 20/20 (integration). **Scope:** tie the loader,
> interpreter/execution engine, and trampolines together; define the repo
> layout, M1–M5 milestones with acceptance tests, packaging (CLI first,
> optional `.app` wrapper second), the README outline, and the risk register.
> **Non-goals:** re-specifying instruction semantics, Mach-O parsing details,
> or individual libSystem wrappers — those belong to Agents 01–19. This file
> *consumes* their contracts, in particular: Agent 08 (libSystem/trampoline
> tiers, pointer-identity rule, stub fallback) and Agent 13 (CLI commands,
> env vars, exit codes). Where this file names an interface shape, the
> realised version goes in `include/tl/*.h` and freezes at M1.

---

## 1. Assumptions (confirm or amend at M1 kickoff)

| # | Assumption | Source / if wrong |
|---|---|---|
| A1 | Host is x86_64 Intel macOS (Agents 18/19 verified dev host: i7-9750H, macOS 15.8.5, `uname -m` → `x86_64`); guest is arm64 Mach-O loaded **in-process** and executed via translation (interpreter first, Agent 08 §Scope allows later native/JIT modes; Apple-Silicon hosts are a portability requirement, not the first target). | If execution is ever out-of-process, Agent 08's identity checks become copy-in/copy-out everywhere — §3.3 already budgets for that. |
| A2 | Guest format in v1: arm64 Mach-O (executable for `tl-run`; `tl-info` also reports ELF files). No guest `dyld` is executed; TL binds imports itself. | Loader scope in §2.1 step 1–3. |
| A3 | v1 execution = interpreter behind an `Engine` interface, per Agent 19's roadmap (interpreter → decoded-block cache → optional Unicorn backend → hand JIT to x86_64 last, each behind the same interface so CLI/trampolines don't change). JIT/native translation is post-v1 (it changes codesign/W^X and pointer-identity guarantees). | R2/R13 in §10. |
| A4 | CLI is exactly Agent 13: `tl-run`, `tl-info`, `tl-list-imports`; control via `TL_*` env vars, not flags. No config files, no JSON output in v1. | §8 is a restatement of Agent 13 — if Agent 13 changes, change §8 in the same commit. |
| A5 | Build = single `Makefile` per Agent 18: `make`, `make test`, `make smoke`, `make dist`, `make app`. Host tools are **x86_64 only** (Intel host); test guests are plain `arm64` (not `arm64e` — a distinct ABI via pointer authentication); a fat `x86_64`+`arm64` fixture exists only to exercise fat-header parsing. No universal2 host binary in v1. | §6. |
| A6 | Test guests are tiny purpose-built arm64 binaries checked into `tests/fixtures/` with source + build recipe + golden output. Real-world guests join only at M4, pinned. | §7.1. |

## 2. System overview

```
                  ┌──────────────────────────────────────────────────┐
   arm64 guest    │  CLI (src/cli) — Agent 13                         │
   Mach-O binary  │  tl-run / tl-info / tl-list-imports               │
        │         └───────┬──────────────────────┬───────────────────┘
        │                 │ parsed image         │ inspect-only
        │         ┌───────▼────────┐             │ (no execution:
        │         │  LOADER        │             │  tl-info path)
        │         │  parse Mach-O, │◄────────────┘
        │         │  map segments, │
        │         │  region registry│
        │         └───────┬────────┘
        │                 │ GuestMemory + bind sites (__stubs / lazy ptrs)
        │         ┌───────▼─────────────────────────────┐
        │         │  EXECUTION ENGINE (src/interpreter)   │
        │         │  arm64 GuestContext {x0–x30, sp, pc,  │
        │         │  nzcv}; fetch/decode/execute;        │
        │         │  TL_MAX_STEPS budget; TL_TRACE hook  │
        │         └───────┬───────────────────┬──────────┘
        │   guest calls   │                   │  import / stub hit
        │         ┌───────▼───────────────────▼─────────┐
        └────────►│  TRAMPOLINES (src/trampoline)         │
                  │  Agent 08 tiers T / W / E; pointer-   │
                  │  identity check; copy-in/out fallback;│
                  │  guest errno cell; FILE* table;       │
                  │  stub→0 fallback + TL_TRACE_IMPORTS   │
                  └──────────────────┬───────────────────┘
                                     │ host calls (dlsym'd libSystem)
                              host process / libSystem.B.dylib
```

### 2.1 Runtime lifecycle (the integration spine)

Every `tl-run`, regardless of milestone, follows this sequence — it is the
contract the subsystems integrate against:

1. **Validate & parse** — CLI enforces Agent 13 rules (exactly one binary,
   unknown options/env values → exit 2; missing file → 127; exists but not
   arm64/loadable → 126, one `tl-run:` line on stderr, nothing on stdout).
   Loader parses Mach-O headers/load commands and returns image info
   (`tl-info` prints exactly this, Agent 13 §3).
2. **Reserve & map** — loader reserves the guest VA range and maps segments
   (`__TEXT` RX, `__DATA` RW, `__LINKEDIT` R) into it, zero-fills `__bss`,
   and registers every range in the **region registry** (Agent 08 §2).
   Whether mappings are identity-mapped (host VA == guest VA) is recorded
   in the registry per range — checked, never inferred from addresses.
3. **Bind imports** — for each bound/lazy symbol (`__stubs` / lazy symbol
   pointers), resolve in Agent 08 order: (1) TL emulation wrapper,
   (2) real host symbol via trampoline (`dlsym` on the host libSystem
   handle, never `RTLD_DEFAULT`), (3) generic scalar-passthrough fallback,
   (4) stub returning 0. **Loading never aborts on an unresolved import**
   (Agent 08 fallback): it installs the 0-stub and, under
   `TL_TRACE_IMPORTS=1`, warns once per symbol. Weak imports stub silently.
   Resolution is cached per slot and must be thread-safe (lazy binding races).
4. **Initialise context** — engine builds `GuestContext`: pc = entry point,
   sp = loader-supplied guest stack, x0… filled per guest ABI
   (argc/argv/envp arrangement owned by the loader/runtime agents),
   `TL_*` vars stripped from the guest-visible environment (Agent 13 §2).
5. **Execute** — engine loop runs with the `TL_MAX_STEPS` budget
   (exceeding it stops the guest, exit 124, Agent 13 §5); guest→host calls
   go *only* through trampoline/wrapper stubs; trace output honours
   `TL_TRACE` (steps sampled every 100,000; imports once per symbol) and
   goes to stderr only.
6. **Exit/teardown** — guest `exit` runs guest `atexit` handlers and flushes
   guest streams before terminating (Agent 08, tier E); `tl-run` forwards
   the guest exit code 0–255 unchanged, or re-raises the guest's signal on
   itself (Agent 13 §5). Mappings unregistered/unmapped, trampoline arena
   freed, no state leaks into the next run — the per-test isolation rule.

### 2.2 Ownership rules (prevents the classic integration bugs)

| Resource | Owner | Integration rule |
|---|---|---|
| Guest VA reservation, segment mappings, region registry | Loader | Engine/trampolines may consult the registry; only the loader mutates it (Agent 08 identity check reads it). |
| `GuestContext` (x0–x30, sp, pc, nzcv, guest errno cell) | Engine + runtime | Trampolines read args from it, must preserve all guest registers except ABI return regs; guest errno is TL-owned and synced at every trampoline boundary (Agent 08 #29) — never hand guest code the host `__error` cell. |
| Bind sites, thunk table, stub slots | Trampolines | Loader enumerates bind sites; trampolines own resolution, caching, patching. Loader never writes stub bytes/pointers itself. |
| Guest-visible host state (`FILE*` table, guest `atexit` list, guest heap policy) | Trampoline wrappers (tier E/W) | Host `FILE*`/handlers are mapped, never exposed directly (Agent 08 #4, #21). |
| Process exit code / signal death / stdout | CLI (`main`) | Subsystems return statuses; only the CLI decides exit 0/1/2/124/126/127 or signal re-raise (Agent 13 §5). Subsystems never call `exit()` on the translator's behalf except tier-E guest `exit` emulation, which routes through teardown. |

## 3. Frozen contracts (freeze at end of M1)

Exact layouts are owned by Agents 01–19; the *shapes* below are what
integration pins in `include/tl/*.h`. Post-freeze header changes require an
integration review + milestone-note update (R11).

### 3.1 Loader → rest: image info + region registry

- Image: path as given, format (`mach-o|elf`), arch, bits, type, entry pc,
  `min_os`, linked libraries, import/export counts — i.e. precisely the
  `tl-info` fields (Agent 13 §3), so `tl-info` is a thin printer over this.
- Bind sites: list of `{library, symbol, slot address, lazy?, weak?}`.
- Region registry: list of `{guest_base, host_base, length, prot,
  identity_mapped}` — the single source Agent 08's pointer check (§3.3)
  trusts. `mmap` emulation (tier E/W) registers/deregisters here too.

### 3.2 Engine: `GuestContext` + run loop

- `GuestContext` (Agent 19's `GuestState` contract, every backend must
  honour): `x[31]` (x0–x30, x29=fp, x30=lr), sp, pc, nzcv, opaque extension
  state (e.g. q0–q31 / system regs when the instruction subset needs them).
- API: `engine_init(ctx, entry)`, `engine_step(ctx)`, `engine_run(ctx,
  step_budget)`; budget 0 = unlimited (host runs), tests always set
  `TL_MAX_STEPS`.
- Trace hook: null unless `TL_TRACE` requests it; step traces sampled
  (every 100,000 steps), import traces once per symbol (Agent 13 §6).

### 3.3 Trampolines: resolution + dispatch (Agent 08 restated as contract)

- `trampoline_bind(image, registry, &table)`: resolves every bind site from
  §3.1 in Agent 08 order (wrapper → host trampoline → generic fallback →
  0-stub), caches per slot, thread-safe for lazy binding.
- Tier rule: **T** direct trampoline only for scalar/host-fd signatures
  passing the identity check; **W** wrapper when the boundary differs
  (varargs, pointers, structs, flags, `FILE*`); **E** full emulation for
  guest-state semantics (`exit`, `mmap` guest VA, `__error`, `atexit`).
  When in doubt, drop a tier (T→W→E).
- Pointer rule: guest ptr == host ptr **iff** registry says the range is
  inside a recorded, identity-mapped, correctly-permissioned, aligned
  guest mapping (Agent 08 §2, all five checks). Otherwise copy-in/copy-out;
  strings scanned bounded by the containing mapping, never unbounded.
  Struct-layout identity is separate from address identity (stat/timespec).
- Stub contract: unresolved → return 0 in int/vector/sret registers as
  applicable; weak imports silent; `TL_TRACE_IMPORTS` gating per Agent 08
  (`1` = once per symbol, `2` = every call). Loading never aborts.

### 3.4 Common: statuses, logging, output purity

- CLI-visible outcomes are Agent 13 §5 exactly: guest code passthrough
  (0–255), `1` translator internal error, `2` usage/bad env, `124`
  `TL_MAX_STEPS`, `126` not executable/wrong-arch/bad-format/load failure,
  `127` not found; guest signal death is re-raised (fallback `128+signum`).
- Diagnostics/trace: stderr only, prefixed `tl-run:` / `tl-info:` /
  `tl-list-imports:`, one line per event, no colour/timestamps/stack traces.
  Guest stdout during `tl-run` is byte-for-byte the guest's (Agent 13 §6).
  Tests assert on stdout, so this is a hard rule.
- Env control plane (Agent 13 §4): `TL_TRACE`
  (`off|steps|imports|all`, `1`≡`all`), `TL_TRACE_IMPORTS`, `TL_MAX_STEPS`;
  invalid values → exit 2 before anything runs; consumed vars are removed
  from the guest environment.

## 4. Integration sequence

1. **Headers first (M1).** Land §3 shapes in `include/tl/` with stub
   implementations returning translator-error, plus fakes: a fake host
   resolver (canned symbols incl. a deliberately-missing one) so trampoline
   logic integrates before real libSystem binding exists.
2. **Loader alone** behind `tl-info`/`tl-list-imports` — testable with zero
   engine code.
3. **Engine alone** against hand-built in-memory guest images / fixture
   binaries with the fake resolver — testable with zero loader.
4. **Trampolines against the fake resolver**, driven by synthetic guest
   calls into `__stubs` slots (incl. pointer-at-mapping-edge cases).
5. **Wire the spine (§2.1) in `src/cli/main.c` only.** No subsystem calls
   another directly; `main` sequences loader → bind → engine → teardown.
6. **Swap fake → real host libSystem resolution** (Agent 08 order, first-30
   table: `_exit`/`exit`/`abort`/`atexit`, `write`/`read`/`open`/`close`/
   `lseek`, `malloc` family, `mem*`/`str*`, `printf` family, `mmap`/`munmap`,
   `getpid`/`getenv`/`__error`/`perror`) — never in the same commit as a
   spine change.

Each step lands with its tests (§7); done = passing from a clean tree
(`make clean && make test`), not merely compiling.

## 5. File layout

Relative to the project root (`TranslationLayer/`):

```
TranslationLayer/
├── README.md                     # §11 outline; stub at M1, complete at M5
├── Makefile                      # build/test/smoke/dist/app targets (A5)
├── LICENSE                       # chosen before first public tarball (R10)
├── include/tl/
│   ├── loader.h                  # §3.1 image info + region registry
│   ├── engine.h                  # §3.2 GuestContext, run loop
│   ├── trampoline.h              # §3.3 bind/dispatch, tiers
│   ├── hostbridge.h              # host libSystem resolution seam (fakeable)
│   └── status.h                  # internal statuses → Agent 13 exit codes
├── src/
│   ├── cli/main.c                # the spine (§2.1); 3 commands (Agent 13)
│   ├── loader/                   # Mach-O parse, segment mapping, registry
│   ├── interpreter/              # arm64 fetch/decode/execute, trace hook
│   ├── trampoline/               # tiers T/W/E, stubs, FILE*/errno/atexit state
│   ├── runtime/                  # guest stack/argv setup, context lifecycle
│   └── host/
│       ├── libsystem.c           # real dlsym(resolution, first-30 wrappers)
│       └── fake.c                # canned resolver for tests
├── tests/
│   ├── unit/                     # per-subsystem; fake resolver; no guest files
│   ├── fixtures/                 # arm64 guests + .c sources + recipe + .expected goldens
│   └── run.sh                    # single test entry (or Makefile targets — pick one)
├── scripts/
│   ├── run-guest.sh              # convenience: build + run a fixture (§9.3)
│   └── make-app.sh               # §9.2 .app assembly (optional, M5)
├── packaging/
│   ├── Info.plist.in             # template with @VERSION@ placeholders
│   └── TranslationLayer.app/     # GENERATED by make-app.sh; not hand-edited
├── dist/                         # generated tarballs (gitignored)
└── agents/                       # design docs 01–20 (this file lives here)
```

Rules: `include/tl/` is the only cross-subsystem surface (no `src/`→`src/`
includes except `cli/main.c` → public headers); generated artefacts
(`.app`, `dist/`, objects) are gitignored and reproducible from a clean
tree; fixture binaries are never rebuilt implicitly by `make` — rebuild is
an explicit documented step in `tests/fixtures/README`.

## 6. Build & test entry points (CI / milestone-gate contract)

| Command | Must do |
|---|---|
| `make` | Build `build/tl-run`, `build/tl-info`, `build/tl-list-imports` (one multi-call binary + links/copies is fine — decide at M1). Zero warnings (`-Wall -Wextra`) on the host compiler. |
| `make test` | Unit + integration tests for the current milestone. No network/root; deterministic (`TL_MAX_STEPS` set, fake resolver where needed); minutes, not hours. |
| `make smoke` | Smallest end-to-end proof: `tl-info` a fixture + run hello, byte-exact stdout (M2+). Fast enough for every commit. |
| `make dist` | §9.1 tarball (M5 gate). |
| `make app` | §9.2 `.app` wrapper (M5; must not break `make dist`). |

## 7. Milestones M1–M5 with acceptance tests

A milestone passes only if **all** its tests pass from a clean tree on the
primary host. Exit codes below are Agent 13 §5 — do not invent new ones.

### M1 — Contracts, skeleton, loader-inspect

**Deliverables:** §3 headers frozen; stub subsystems; fake resolver;
real loader parse behind `tl-info`/`tl-list-imports`; §7.1 fixtures
(`hello`, malformed set); `make test` harness.

```sh
make clean && make && make test
build/tl-info tests/fixtures/hello            # labelled lines, Agent 13 §3 order
build/tl-list-imports tests/fixtures/hello    # "<library> <symbol>" per line
build/tl-info /bin/ls                          # wrong arch → stderr 1 line, exit 126, stdout empty
build/tl-info tests/fixtures/truncated         # exit 126 (not a crash)
build/tl-info tests/fixtures/does-not-exist    # exit 127
build/tl-info                                # exit 2 (usage)
build/tl-info tests/fixtures/hello --bogus     # exit 2 (unknown option, never ignored)
TL_MAX_STEPS=abc build/tl-run tests/fixtures/hello   # exit 2 before running (Agent 13 §4)
```

Pass = exits exactly as above, no signal death on malformed input,
`tl-info` field order stable for diff-based tests.

### M2 — Engine core, single-image guests end-to-end

**Deliverables:** arm64 fetch/decode/execute for the agreed core subset;
loader mapping + registry + guest stack (§2.1 steps 2–4); imports resolved
*only* via fake resolver + 0-stubs; `TL_TRACE=steps`, `TL_MAX_STEPS`.
Unicorn, where installed, is used as a differential-testing oracle for the
interpreter (Agent 19 phase 1) — a test aid, never a required build/runtime
dependency of `tl-run`.

```sh
make test
build/tl-run tests/fixtures/hello                       # exact golden stdout, exit 0
build/tl-run tests/fixtures/hello -- guest-a -x guest-b # args after binary verbatim (incl. -x)
build/tl-run tests/fixtures/exit42                      # exit 42 (guest passthrough)
build/tl-run tests/fixtures/loop hello-arg              # (control) busy guest, no limit set in harness
TL_MAX_STEPS=1000 build/tl-run tests/fixtures/loop      # exit 124, one tl-run: line on stderr
build/tl-run tests/fixtures/not-executable              # exit 126
build/tl-run tests/fixtures/missing                     # exit 127
TL_TRACE=steps build/tl-run tests/fixtures/hello 2>trace.log   # stdout still exact; sampled trace on stderr
```

Pass = goldens byte-exact; step-limit and error exits exact; guest env
observed by fixture does **not** contain `TL_*` vars (fixture asserts).

### M3 — Trampolines + real host libSystem (Agent 08 first-30)

**Deliverables:** `trampoline_bind` in Agent 08 resolution order; tiers
T/W/E for the first-30 table; pointer-identity check + copy fallback;
guest errno cell, `FILE*` table, guest `atexit`; stub→0 + `TL_TRACE_IMPORTS`.

```sh
make test
build/tl-run tests/fixtures/hello-printf        # printf/puts golden == host-run golden
build/tl-run tests/fixtures/file-io             # open/write/lseek/read/close round-trip, content exact
build/tl-run tests/fixtures/alloc-churn         # malloc/realloc/calloc/free incl. realloc growth
build/tl-run tests/fixtures/edge-pointers       # buffers at last byte of a mapping: no host crash
build/tl-run tests/fixtures/exit-handler        # guest exit(3): atexit ran, flushed, exit 3
TL_TRACE_IMPORTS=1 build/tl-run tests/fixtures/unknown-import 2>warn.log
                                                # runs, returns 0, exactly one warning line
build/tl-run tests/fixtures/unknown-import 2>/dev/null   # silent stubbing when unset
TL_TRACE_IMPORTS=1 build/tl-run tests/fixtures/weak-import   # defined-0, NO warning
```

Pass = Agent 08 smoke checks 1–6 (§"Smoke checks") green; fake-resolver
unit tests still pass untouched; nothing translator-originated on stdout.

### M4 — Real-world arm64 guests, robustness

**Deliverables:** coverage driven by a pinned corpus (2–3 small real arm64
programs; source + build recipe in `tests/fixtures/`); next-batch symbols
as needed (`fopen` family, `stat` family, `pipe`, `dup`…); any
threads/signals scope *only* if Agents 01–19 scoped it — otherwise clean,
documented behaviour (never hang/host-crash).

```sh
make test
for f in tests/fixtures/corpus/*; do TL_MAX_STEPS=50000000 build/tl-run "$f"; done
# each: exit status == recorded, stdout == golden .expected
build/tl-run tests/fixtures/hello          # regression: M2/M3 goldens still exact
# malformed-input sweep: 100 truncated/bit-flipped fixtures
#   → all exit 126 (or guest-signal re-raise where the guest itself traps), never
#     translator crash signatures; record any 128+signum fallbacks explicitly
```

Pass = corpus goldens match on primary host; sweep shows zero translator
crashes (distinguish guest-signal re-raise, which is correct Agent 13
behaviour, from translator SIGSEGV/SIGABRT — harness must tell them apart,
e.g. by the `tl-run:` stderr line). Perf sanity (steps/sec on a loop
fixture) recorded in the milestone note; no threshold gate in v1.

### M5 — Packaging & release

**Deliverables:** §9.1 tarball; §9.2 `.app`; complete README (§11);
`tl-run --version` real version; `LICENSE`; M1–M4 notes + known-limitations.

```sh
make clean && make && make test && make smoke
make dist && tar tzf dist/TranslationLayer-*.tar.gz
tar xzf dist/TranslationLayer-*.tar.gz -C /tmp/tl-check
/tmp/tl-check/*/bin/tl-run tests/fixtures/hello        # standalone, no build tree → exact stdout
make app
TranslationLayer.app/Contents/MacOS/TranslationLayer tests/fixtures/hello   # == bare CLI stdout+exit
codesign --verify --deep TranslationLayer.app          # ad-hoc signature valid (local gate)
build/tl-run --help; build/tl-run --version            # exit 0, sane output
```

Pass = tarball runs in an empty dir (catches build-path leakage, the #1
packaging bug); `.app` shim output/exit identical to CLI; README complete.

### 7.1 Minimum fixture set (built at M1, extended per milestone)

| Fixture | Purpose | Milestone |
|---|---|---|
| `hello` | fixed-stdout arm64 guest | M1/M2 |
| `hello-args`, `hello-env` | argv verbatim; `TL_*` stripped from guest env | M2 |
| `exit42` | exit-code passthrough | M2 |
| `loop` | `TL_MAX_STEPS` → 124 | M2 |
| `truncated`, `wrong-arch`, `not-executable` | 126 paths; `does-not-exist` → 127 | M1 |
| `fat` (`lipo` x86_64+arm64) | fat-header parsing in `tl-info` (Agent 18) | M1 |
| `hello-printf`, `file-io`, `alloc-churn` | Agent 08 first-30 surface | M3 |
| `edge-pointers` | mapping-edge buffers, identity check | M3 |
| `exit-handler` | guest `atexit` + flush + exit 3 | M3 |
| `unknown-import`, `weak-import` | stub→0, `TL_TRACE_IMPORTS` counts | M3 |
| `corpus/*` (2–3 pinned real guests) | golden regression | M4 |

Each ships arm64 source + one-line build recipe (`tests/fixtures/README`)
and a `.expected` golden. Host-run goldens must be produced on an arm64
host or recorded as the known-good output — never generated by `tl-run`
itself (that would make the test tautological).

## 8. CLI specification (Agent 13, restated as the integration contract)

| Command | Purpose |
|---|---|
| `tl-run <arm64-binary> [args...]` | Run under translation. Options only before the binary; `--` accepted/stripped; everything after the binary is verbatim guest argv (leading `-` included). |
| `tl-info <binary>` | Static info, `key: value` lines (file/format/arch/bits/type/entry/min_os/linked/imports/exports), stdout, no execution. |
| `tl-list-imports <binary> [--lib <library>]` | `<library> <symbol>` per line, file order, dupes kept; empty → no output, exit 0. |

Rules that integration tests depend on: `--help`/`-h` and `--version` →
stdout, exit 0; unknown options → exit 2; no binary from stdin (`-` invalid);
guest argv[0] = path exactly as given; guest stdin/stdout/stderr inherited
untouched; control plane is env-only (`TL_TRACE`, `TL_TRACE_IMPORTS`,
`TL_MAX_STEPS` — invalid values exit 2 pre-run, vars stripped from guest env).

Exit codes: guest 0–255 passthrough; `1` translator internal error;
`2` usage/invalid env; `124` step limit; `126` exists-but-unloadable;
`127` not found; guest signal death re-raised on `tl-run` itself
(fallback `128+signum`).

## 9. Packaging

### 9.1 CLI tarball (primary deliverable, M5)

`dist/TranslationLayer-<version>-<host-arch>.tar.gz`:

```
TranslationLayer-<version>-<host-arch>/
├── bin/tl-run  bin/tl-info  bin/tl-list-imports
├── share/translation-layer/     # any runtime text/data (omit if empty)
├── README.md  LICENSE  VERSION
```

`make dist` stages from the build tree only (no `src/`), stamps
`@VERSION@`, and self-verifies: unpack to a temp dir, run `hello`, grep the
staged tree for the build-machine absolute path (must be absent).

### 9.2 Optional `.app` wrapper (M5, thin by design)

No second implementation: `Contents/MacOS/TranslationLayer` is a shim that
`exec`s `../Resources/bin/tl-run "$@"`. Deleting the `.app` loses nothing.

```
packaging/TranslationLayer.app/        (generated)
└── Contents/
    ├── Info.plist          # from Info.plist.in: bundle id/name/executable,
    │                       #   CFBundleShortVersionString=@VERSION@, min OS
    ├── MacOS/TranslationLayer        # shim: exec ../Resources/bin/tl-run "$@"
    └── Resources/bin/tl-{run,info,list-imports}
```

`scripts/make-app.sh`: stage `bin/`, render `Info.plist`, write+chmod the
shim, `codesign --force --deep -s - …` (ad-hoc for local use). Developer-ID
signing/notarization, if ever needed, sit behind `TL_SIGN_ID` and are
**not** an M5 local gate.

### 9.3 Launching the `.app` — `open -a` caveats (verify at M5, state in README)

```sh
# Preferred (argv, stdout, exit code all exact — use this in scripts/tests):
TranslationLayer.app/Contents/MacOS/TranslationLayer tests/fixtures/hello

# Convenience only:
open -a TranslationLayer --args tests/fixtures/hello arg1
```

- `open -a … --args …` forwards args but **does not return the guest exit
  code** and detaches stdout — useless for tests/scripts, and guest signal
  deaths cannot re-raise through it. This is inherent to `open(1)`, not a
  shim bug; document it, don't chase it.
- `--args` parsing is `open`'s; guest args resembling `open` flags may be
  misparsed. The direct-path launch avoids this entirely.
- Finder double-click launches with **no guest argument**: the shim must
  print usage to stderr and exit 2 (Agent 13 usage), never hang silently.
  Drag-and-drop/`CFBundleDocumentTypes` for guest binaries is post-v1.
- Gatekeeper: ad-hoc-signed local `.app` runs; redistributed builds need
  Developer ID + notarization or users face right-click-open friction.

## 10. Risks

| ID | Risk | L×I | Mitigation / contingency |
|---|---|---|---|
| R1 | arm64 ISA surface (incl. SIMD/FP) larger than M2 estimates; slip. | M×H | Fixture-driven subset (§7.1); unsupported instructions trap cleanly, never silently mis-execute. Re-scope at M2 exit review. |
| R2 | Post-v1 JIT/native mode (Agent 19 phases 2–4: block cache → Unicorn backend → hand JIT to x86_64) hits W^X + hardened-runtime `allow-jit`/library-validation; JIT'd code + identity mapping assumptions break (Agent 08 flags out-of-process/shared-heap caveats). | M×H | v1 is interpreter-only (A3) behind the `Engine` interface, so later backends slot in without CLI/trampoline changes. Any JIT phase must redo Agent 08 pointer checks and codesign testing **before** milestones promise it; block-cache semantics must stay identical to the interpreter's. |
| R3 | Host drift: arm64-native hosts (guest==host arch) make interpreter tests meaningless there; OS updates change libSystem. | M×M | Primary gate host pinned in milestone notes; host-specifics isolated in `host/` + loader tables. |
| R4 | Guest/host struct-layout divergence (`stat`, `timespec`, `off_t` widths) corrupts data despite pointer identity. | H×M | Agent 08: verify layout per type, copy field-by-field when different; add layout fixtures at M3/M4 (R-corpus). |
| R5 | Varargs (`printf` family, `open`/`O_CREAT`) mistranslated across arm64→x86_64 ABIs. | H×M | Wrappers only (tier W, never T); dedicated `hello-printf` + varargs fixtures at M3. |
| R6 | Lazy-binding races: two threads hit an unresolved `__stubs` slot simultaneously. | M×H | Resolution cached + thread-safe (§3.3) even in v1 single-threaded guests; stress fixture if guest threading lands. |
| R7 | Identity-mapping collisions: identity-mapped guest VA range collides with host allocations/loader mappings. | M×H | Loader owns reservation order (§2.1 step 2); registry is authoritative; `mmap` emulation honours guest VA via `MAP_FIXED_NOREPLACE` only inside the reservation (Agent 08 #25). |
| R8 | `malloc` trampolined to host heap (T†) while guest later gets its own arena → `free` of foreign pointers corrupts heap. | M×M | T† flagged shortcut (Agent 08): `free` guards non-heap pointers;arena-mode switch is an M4+ design decision, not a tweak. |
| R9 | Real guests expect `dyld` behaviour (e.g. `LC_RPATH`, weak binds, initializer order) that TL binding only approximates. | M×M | Corpus-driven (M4); weak-import semantics per Agent 08; document divergences as known limitations rather than emulating dyld in v1. |
| R10 | Licence/provenance of fixtures or copied headers. | L×H | Fixtures built from own source with recipes (§7.1); goldens never generated by `tl-run`; `LICENSE` chosen by M5 (stub decision at M1). |
| R11 | Contract drift between agent docs and code (§3 shapes, Agent 13 exit codes). | M×H | Freeze at M1 in `include/tl/`; header/exit-code changes need integration review; §8/§3.4 changelog note per milestone. |
| R12 | `.app`/`open -a` expectations: users file "exit code lost" / argv mangling as TL bugs. | M×M | CLI-first messaging (§9.3); shim is exec-only; README states inner limits up front. |
| R13 | Performance expectations with no JIT (100× slowdowns on real guests). | H×L | README says interpreted-only from day one; record steps/sec at M4; JIT is a separate RFC (see R2). |
| R14 | Signal-death transparency: harness confuses correct guest-signal re-raise with translator crash (or vice versa). | M×M | M4 sweep harness distinguishes via `tl-run:` stderr line + `wait` status (§7 M4); keep re-raise behaviour frozen (Agent 13 §5). |

## 11. README outline (stub at M1, complete at M5)

```markdown
# TranslationLayer
Pitch: run arm64 Mach-O binaries under translation on this host. Interpreted
(no JIT in v1), in-process, libSystem trampolines. Milestone/status line.

## Quick start          make && make smoke; build/tl-run tests/fixtures/hello
## Usage                §8 table, env vars (TL_TRACE/TL_TRACE_IMPORTS/TL_MAX_STEPS),
                       exit-code table incl. 124/126/127 + signal re-raise.
## Installing           tarball layout (§9.1); .app: what it is/isn't (§9.3).
## Building from source prerequisites; make/test/smoke/dist/app targets (§6).
## How it works         §2 diagram + §2.1 lifecycle in prose; links to agents/.
## Known limitations    unsupported instructions/symbols, struct-layout notes,
                       no JIT, dyld divergences, .app/Gatekeeper/open -a caveats.
## Testing              make test/smoke; fixture table (§7.1); adding fixtures
                       (goldens from a real arm64 host, never from tl-run).
## Troubleshooting      126 vs 127 vs 124 cheatsheet; TL_TRACE/TL_TRACE_IMPORTS
                       for missing imports; wrong-arch guests.
## Project layout       §5 tree; include/tl/ is the frozen integration surface.
## Licence              (selected by M5, R10)
```

## 12. Integration checklist (sign-off per milestone)

- [ ] `make clean && make && make test` green on the primary host, clean tree.
- [ ] §2.1 lifecycle unchanged, or the milestone note explains the delta.
- [ ] Guest→host calls only via trampoline tiers; no direct host-lib calls
      from engine/loader (grep-able; exceptions only in `src/host/`).
- [ ] Registry consulted for every guest pointer (Agent 08 checks); no
      address-equality shortcuts.
- [ ] stdout purity: diagnostics/trace/warnings on stderr only (M2/M3 tests).
- [ ] Exit codes/signals exactly Agent 13 §5; `TL_*` vars stripped from guest env.
- [ ] Malformed fixtures exit 126, missing exit 127, limit exits 124 —
      zero translator crashes in the sweep set.
- [ ] Fixture/golden changes carry source + recipe (§7.1); goldens not
      self-generated by `tl-run`.
