# 23 — Expected execution path for `node --version` under `tl`

Agent 23/50. Scope: the step-by-step path from the `tl` host launcher to
the version string on stdout for the pinned arm64 Node fixture of
[20](../agents-node/20-integration-plan.md) (`$NODE`, M3 gate), marking every
`tl` interaction and the likely failure point at each step. References:
[06](../agents-node/06-v8-startup.md) (V8/Node startup phases, host-interaction
list §5, gaps §7) and [20](../agents-node/20-integration-plan.md)
(milestones M0–M3, crash hypotheses §2, budgets §4, risks §6); bottle facts
(33 KiB launcher stub + `libnode.147.dylib`, build flags off) from
[14](../agents-node/14-node-snapshot.md), ICU linkage from
[04](../agents-node/04-icu-init.md). `tl` line numbers are current
`src/tl.c` unless noted.

## 0. Bottom line — including a correction to 20

The real `--version` path is **shorter than 20 §M3 describes**:

```
tl host main → load $NODE + ~40 deps → binds → dep initializers (incl. libnode)
  → main-image initializers → LC_MAIN/crt1 → launcher main()
  → libnode node::Start → StartInternal
  → PlatformInit → arg parse (+ ICU init) → print_version: printf, early return
  → StartInternal returns 0 → crt1 returns to tl (pc==0) → tl atexit drain → exit 0
```

Verified against `nodejs/node` v26.0.0 `src/node.cc`:
`InitializeOncePerProcessInternal` checks `cli_options->print_version`
(after `PlatformInit` and `InitializeNodeWithArgsInternal`, which includes
ICU init) and does `printf("%s\n", NODE_VERSION); early_return = true;
return;`. **OpenSSL init, `v8_platform.Initialize`, `cppgc::InitializeProcess`,
`V8::Initialize`, the wasm trap handler, `LoadSnapshotData`, isolate
creation, both snapshot deserializations, and all JS are not reached.**
06 Phase 1 item 4 / Milestone 1 ("validates Phases 0–1, no V8") is correct;
20 M3's first sentence ("V8 isolate creation incl. snapshot deserialize →
option parse → print") and its §4.2 estimate (10⁸–10⁹ steps, deserialize
included) overstate the gate. §9 reconciles the two and §8 lists what the
not-taken continuation would have needed. The long pole for M3 remains
M2 (dep initializers), which sits *before* the launcher ever runs.

Conventions: **T** = generic host trampoline (valid only under identity
mapping), **W** = `tl` wrapper/intercept in `host_call_dispatch`, **E** =
must emulate (host answer wrong), **—** = pure guest code, no host call.
Exit codes: `0` pass, `124` step budget, `126` unsupported/bad-PC/load,
`139` guest fault (20 §3 conventions).

## 1. Step-by-step path

### S0 — Host `tl` launcher: `main` → `run_mode` (`src/tl.c:2734, 2652`)

| # | Action | tl interaction | Likely failure / discriminator |
|---|---|---|---|
| S0.1 | Mode dispatch (`tl-run` by argv[0] or default run), `resolve_app_path($NODE)` | host-only | Wrong fat slice selected → later garbage/126 far from cause. Check `tl-info $NODE`: arm64 slice, cpusubtype `arm64` not `arm64e` (06 §8.1) |
| S0.2 | `load_file` + `map_guest`: reserve span `PROT_NONE`, per-segment `MAP_FIXED` RW, copy `filesize` bytes, `mprotect` to initprot, `add_region` | host `mmap/mprotect` (tl's own, not guest dispatch) | `@@HOMEBREW_PREFIX@@`/`@rpath` resolution falling through to basename search (04 §5); a segment copied short → blob/checksum canaries fail much later (14 §6.6). Pick up `load failed` rc 126 here, not later |
| S0.3 | `realpath` → `g_guest_exec_path`; `register_exports_current` for main image | host libc only | Path lies (R12): everything downstream that derives resource paths from argv[0]/exec path inherits this value |

### S1 — Dep closure load + export registration (`load_guest_deps`, `dep_phase1`)

| # | Action | tl interaction | Likely failure |
|---|---|---|---|
| S1.1 | BFS over `LC_LOAD_DYLIB`, `realpath` dedup; per image: map segments, walk exports trie into `g_guest_syms` (libnode alone ≈14,737 exports, 20 §1) | host file I/O + guest-image mapping; imports resolved **guest-first**, else host `dlsym` (`resolve_symbol`) | Library ordinal ignored — same bare name in two deps resolves first-wins across images (20 R11/H2); data symbol registered as callable (20 H7) |
| S1.2 | Unresolved names fall back to one shared `host_stub` returning 0 (`src/tl.c:146, 246`) | **W (defective)** | Silent wrong behaviour instead of load-time fatal for strong binds (20 M1.4). Any `--version` run log must show **zero** `unresolved import … -> stub returning 0` for strong binds (M3 acceptance grep). `MAX_IMPORTS` is now 200 000 (`:143`) — audit counts vs caps per 20 M0.2/R6 rather than trusting old numbers |

### S2 — Binds (`apply_image_binds`, two-phase: all dep images mapped before binds)

| # | Action | tl interaction | Likely failure |
|---|---|---|---|
| S2.1 | Chained fixups (formats 2/3/6/12) + classic rebase/bind streams per image; main-image binds rc-checked in `run_mode` (`:2665`) | loader writes resolved host/guest values into guest GOT slots | **The current `host+1` crash lives here or in S3** (20 §2, hypotheses H1–H7): double-counted import+pointer addend, stale classic-stream addend, shared-stub aliasing, guest-symbol `+1`, partially-bound image still initialized. Discriminator is the M0 dump (ordinal/symbol/addends/raw word/GOT contents vs `otool -dyld_info`), not a guess |
| S2.2 | `__mod_init_func` pointers for deps captured in `dep_phase1` *before* phase-2 binds (20 H6); `__init_offsets` entries are slide-based and unaffected | loader | Pre-bind word taken as a runtime pointer → branch to garbage at S3 for older-style deps. libnode uses `__init_offsets` (248 entries, 14 §6.2), so the snapshot ctor entry itself is not exposed to H6 — its *imports* are |

### S3 — Dep initializers run interpreted (`run_mode` init loop, `:2702–2725`) — **first long pole**

tl collects dep inits, then (bug-prone order, 20 M1.6) iterates: save `Cpu`,
`pc = init`, `x30 = 0` sentinel, `run_interp()`, require `pc == 0` on return,
restore `Cpu`. This is dyld's job done by hand; every instruction of every
ctor is guest code under the interpreter.

| # | Action (guest) | tl interaction | Likely failure |
|---|---|---|---|
| S3.1 | libc++/libSystem static ctors of each dep; `__cxa_guard_*` one-time inits | imports → `host_call_dispatch` [T generic; `pthread_once` **W** `:1013` runs the guest routine nested via `run_guest_handler`] | Unsupported instruction → `undef` path 126 (06 §6.3/G6): bitfield ops, DP-1 (`CLZ/REV`), conditional select, LSE atomics/exclusives, inlined NEON `q` copies in guest `memcpy`/hash code. Log already names PC+opcode — fix per-log, fixture-backed (20 M2) |
| S3.2 | C++ `thread_local` / `__thread` machinery in libc++ and libnode ctors | `__tlv_bootstrap` **W** (`:1002`), `__tlv_atexit` **W** (`:1006`); `MRS TPIDR_EL0` returns a tl TCB block (`:1267`), other `MRS` reads 0 (`:1263`) | Partially mitigated vs 06 G2 (written when TLS was absent): failure mode now is *wrong* template/block contents or per-thread block not seeded from `__thread_data/__thread_bss` — symptom is zero/garbage thread-locals, not a clean fault. Verify by log if any ctor misbehaves |
| S3.3 | libnode snapshot ctor `___cxx_global_var_init.10` (one of its 248 `__init_offsets`): builds the `SnapshotData` static — ~31 KiB stack frame, `operator new(0xf68)` + 3,944 B `memcpy`, hundreds of `std::string`/`PropInfo` ctors, `__cxa_atexit` registration (14 §2.1) | `operator new`/`memcpy` [T generic — host heap pointer stored in guest object, valid only while `rd_mem` stays permissive, 14 §6.4.3]; `__cxa_atexit` **W** (`:1084`, guest fn stored, never host-registered); `__chkstk_darwin` → stub-0/unresolved is *correct* | **`inits[512]` cap (`:2704`) silently truncates**: libnode contributes 248, ~19–40 deps contribute theirs; overflow is silent (`ninits<512`). If the snapshot ctor (or a ctor it needs) is cut, `SnapshotData` stays zeroed — harmless for `--version` (never read, §8) but fatal for `-e`. Confirm presence with `TL_DEBUG_INITS=1` regardless; proper fix is 20 M1/M2, not raising the cap blind |
| S3.4 | ICU/OpenSSL/libuv/abseil dep ctors | mixed [T/W]; OpenSSL `OPENSSL_cpuid_setup` may probe `sysctlbyname("hw.optional.arm.FEAT_*")` | `sysctlbyname` intercept (`:981–1000`) answers a small guest-profile table and **falls through to the host** for everything else (comment `:1000`) — host x86 answers/ENOENT. For cpuid bits the safe answer is honest miss → software fallback (06 §3); a lying `1` before the decoder covers FEAT_SHA512/SHA3 is a landmine |
| S3.5 | Any ctor that throws (C++ exception) | `__cxa_throw`/`_Unwind_*` → host libc++abi [T] | **Kill criterion (20 R2/M2.3)**: host unwinder walking interpreter frames = unrecoverable host crash, no 126. Intercept loudly with guest PC; if a *required* throw is on this path, stop and re-plan (guest libc++abi as dep) — do not stub |

Init-order note: tl's queue order is BFS recording order, dyld's is
post-order DFS over the `LC_LOAD_DYLIB` graph (20 M1.6). An order bug
masquerades as a bind bug (dep B reads state dep A was to initialize).
`TL_DEBUG_INITS=1` per-initializer line (20 M0.3) is the discriminator.

### S4 — Main-image initializers + LC_MAIN entry setup (`run_mode` `:2667–2701, 2726`)

| # | Action | tl interaction | Likely failure |
|---|---|---|---|
| S4.1 | Guest stack: host `mmap` 8 MiB + guard page, `add_region`; argv/envp **strings and arrays copied onto the guest stack** from host `environ` (verbatim, cap 200 env entries) | host `mmap/mprotect` [tl's own] | Stack guard fault → tl fault handler (139) with no guest diagnostic; hostile `NODE_OPTIONS`/`DYLD_*` in host env inherited by guest (see S7) |
| S4.2 | `cpu.x0=argc, x1=argv, x2=envp, x3=apple, x30=0; pc=g_entry_pref` (LC_MAIN `entryoff` + image base) | loader state | Entry resolved against wrong slice/base → first guest instruction garbage. `x30=0` sentinel is what makes S10's return detectable |
| S4.3 | Main image's own `__init_offsets`/`__mod_init_func` (collected post-bind here — the correct pattern, `:2707–2717`) run like S3 | as S3 | Same classes as S3; main-image inits for the 33 KiB stub are trivial — anything heavy here means the binary under test is not the Homebrew stub (cf. §2) |

### S5 — crt1 → launcher `main` → `node::Start` (pure guest, [—], both hops)

Darwin crt1 in the main image calls the stub's `main(argc, argv, envp,
apple)`. The Homebrew stub's `main` is a few instructions: call the imported
`node::Start` from `libnode.147.dylib` (04 §1). Because `Start` is a
**guest-exported** symbol, its GOT value is a guest VA: the `br x16` lands
in-region and the interpreter simply keeps interpreting — no
`host_call_dispatch`, no trampoline. Failure point: this bind is exactly
where a guest-symbol `+1` addend (20 H4) produces an unaligned guest PC
that `in_regions` short-circuit fetches as an instruction → garbage/`undef`
126 instead of dispatch. Upstream single-binary builds have no hop: crt1
and `node::Start` are in the same image.

### S6 — `node::Start` → `StartInternal` (libnode guest code, [—] + small [T])

1. `sea::FixupArgsForSEA` — compiled out/no-op for this bottle
   (`--disable-single-executable-application`, 14 §4.1). Failure would be
   argv mutation; none expected.
2. `uv_setup_args(argc, argv)` — guest libuv copies argv strings
   (`malloc`/`strdup` imports [T]). Host-heap pointers stored back into
   guest-visible argv are the 06 §5.17/G2 trap in miniature: fine today
   under identity mapping, breaks if `rd_mem` is ever tightened to
   registered-regions-only before guest malloc moves to the guest arena.

### S7 — `InitializeOncePerProcessInternal`: `PlatformInit` first (06 Phase 1.1)

Order matters: this runs **before** arg parsing, so its failures precede
any version output. All calls are guest→import→`host_call_dispatch`.

| # | Guest action | tl interaction | Likely failure |
|---|---|---|---|
| S7.1 | `atexit(ResetStdio)` | **W** (`:1083`): stored in tl's list, run as guest code at S10 | If it were generic [T], host would call a guest VA natively at exit — check it stays intercepted |
| S7.2 | `setvbuf(stdout/stderr, NULL, _IONBF, 0)` | [T] host stdio on host `FILE*` globals bound as data symbols | Data-symbol bind wrong → `stdout` NULL/garbage inside guest libc++ glue; symptom: version printed to nowhere (S9.2) |
| S7.3 | `fstat(0..2)`; on `EBADF`, `open("/dev/null", O_RDWR)` + `dup2` | [T] generic | **`struct stat` layout**: host x86_64 `stat` writes a guest buffer that guest code later reads at arm64 offsets (04 §4 hazard, generalized). On the happy path (fds valid) only `st_dev/st_ino` are recorded for S10's same-file check — wrong offsets corrupt that check, surfacing at exit drain, not at print |
| S7.4 | `ResetSignalHandlers`: for nr=1..~63, `sigaction(nr,&old)` query, then reset `SIG_IGN`→`SIG_DFL`, SIGPIPE/SIGXFSZ→`SIG_IGN` | **[W required; currently generic [T]** — `sigaction` has no intercept; guest handler addresses are installed as native host handlers (03 §6.3) | Two-sided: (a) dormant unless a signal arrives — then host jumps into guest bytes; (b) **active hazard**: the loop also resets SIGSEGV/SIGBUS to `SIG_DFL`, clobbering tl's own fault handler installed at every `run_interp` entry (`:1224–1225`) — a later guest fault then kills the host process instead of producing exit 139 + diagnostics. 06 G3 / 20 R3. SIGPIPE→`SIG_IGN` only helps if host `write` paths honour it — generic forwarding does install it host-side, so this one works by accident |
| S7.5 | `pthread_sigmask` block SIGUSR1; `RegisterSignalHandler(SIGINT/SIGTERM, SignalExit)` | [T] / as S7.4 | Same delivery bomb as S7.4, dormant on a clean `--version` run (no signal expected; watchdog SIGKILL/SIGTERM from the harness *would* detonate it — use SIGKILL-only watchdogs, cf. 20 M3 note) |
| S7.6 | `fcntl(F_GETFL)` per fd; `uv_guess_handle` → `tcgetattr` if tty | [T] variadic (`fcntl` fixed=2 table must stay, 03 §4.1) | Dropped variadic table entry → garbage flags, `CHECK_NE(flags,-1)` abort (SIGABRT, host-visible) |
| S7.7 | `getrlimit`/`setrlimit(RLIMIT_NOFILE)`: binary search toward `min(rlim_max, 1<<20)` | [T] | Must return the host's real `rlim_max` or the loop spins under interpretation → step-budget 124 at a tight PC loop in `PlatformInit` (20 §4.3 signature). This is the one spin the budget *can* diagnose |

### S8 — `InitializeNodeWithArgsInternal`: parse, then ICU (06 Phase 1.2)

| # | Guest action | tl interaction | Likely failure |
|---|---|---|---|
| S8.1 | Config-file flags (`config_reader.GetNamespaceFlags`), then CLI parse (`options_parser::Parse`): sets `print_version=true` for `--version`/`-v`; collects V8 flags; `V8::SetFlagsFromCommandLine` (stores into V8's flag registry — guest code in libnode, **no** `V8::Initialize`, no `mmap`); implicit flags appended | [—] mostly; file probes [T/W] stdio; `getenv("NODE_OPTIONS")` [W] | Env copy-out (06 §5.6/G7): guest inherits host `environ` via S4.1 stack copy — a stray x86-harness `NODE_OPTIONS=--hash-seed=…` is honoured (correct), an unknown option → error path S10 prints `argv0: Bad option…`, exit ≠ 0, **no version**. Discriminator: diff stderr against native golden for the same env |
| S8.2 | dyld queries used along the way (resource location): `_dyld_image_count/get_image_header/get_image_vmaddr_slide`, `_NSGetExecutablePath` | **W** (`:960–971`, `:949`) answered from loader state; `proc_pidpath` **W** (`:972`) | Host-dlsym answers would point into the `tl` prefix (R12) → ICU/config file-not-found far from cause. Unknown-name `sysctlbyname` falling through to host (S3.4) is the same class |
| S8.3 | ICU: `SafeGetenv("NODE_ICU_DATA")`; optional `fopen(NODE_ICU_DEFAULT_DATA_DIR/icudt79l.dat,"rb")` probe → close; `i18n::InitializeICUDirectory(dir)`; `metadata.versions.InitializeIntlVersions()` | `getenv` [W]; `fopen/fclose` [T]; the data itself is in guest `libicudata` (04 §1–2) | **The `--version`-specific mask**: this runs *before* the print (S9), so ICU failure suppresses the version entirely. (a) `_icudt79_dat` must bind to libicudata's guest export (`slide+0xb50`), not host/stub — wrong bind → header validation garbage → `Could not initialize ICU…` on stderr, exit `kInvalidCommandLineArgument`, no stdout. (b) File probe must fail *cleanly* `ENOENT` (06 §5.8): a stubbed empty success poisons init. (c) Only if `NODE_ICU_DATA`/`--icu-data-dir` is set does the `open+stat+mmap` .dat path (04 §4, stat-layout hazard) engage — keep both unset for the gate |
| S8.4 | argv[0]-derived title etc. (`--title` absent here) | [—] | — |

### S9 — Version decision and print

| # | Guest action | tl interaction | Likely failure |
|---|---|---|---|
| S9.1 | `--run` (task runner) check: false. `print_version`: `printf("%s\n", NODE_VERSION)` where the literal lives in libnode `__TEXT,__cstring`; `exit_code=kNoFailure; early_return=true` | `printf` [T] generic variadic: format pointer is a guest VA into a mapped segment (identity-valid), host `printf` writes fd 1 | (a) Variadic stack-arg remarshal bug — format-only call is the benign case; (b) `stdout` FILE* data bind wrong (S7.2) → silent no-output with exit 0 — a false pass if only the exit code is checked, which is why 20 M3 diffs stdout byte-exactly ×3 |
| S9.2 | Buffering: none — S7.2 set `_IONBF`, so the print hits the fd immediately | — | If S7.2 failed, buffered output could be lost on the S10 `_exit` paths — symptom: correct code, empty stdout |

### S10 — Return unwinding (guest returns; tl does the exit work)

1. `StartInternal`: prints each `result->errors_` entry as
   `"%s: %s\n"`, argv[0] + error, to stderr (guest `FPrintF` → host
   `fprintf` [T]); empty list here. Returns `exit_code` (0) →
   `node::Start` returns → stub `main` returns → crt1 `ret`s to the
   `x30=0` sentinel → `run_interp` breaks on `pc==0` (`:1227`).
2. `run_mode` then drains `atexit` (`:2727`): the guest `ResetStdio`
   handler from S7.1 runs *as guest code* (`run_guest_handler`):
   `fstat`/`fcntl(F_GETFL/F_SETFL)`, `tcsetattr` [T]. Failure here —
   notably the S7.3 stat-layout mismatch — prints **after** a correct
   version line but turns exit into 126/139. Gate on stdout *and* exit.
3. `drain_tlv_dtors`, host `main` returns `rc`. The other exit shape —
   guest calls `exit()`/`_exit()` anywhere above — is intercepted [W]
   (`:1086–1092`: drain atexit, `fflush(NULL)`, host `_exit(code)`),
   bypassing step 2's order; do not confuse the two in logs.
4. Budgets: `TL_MAX_STEPS` counts one `run_interp` segment only (counter
   is a local, `:1223`, checked `:1255`); each initializer and the
   LC_MAIN run get fresh budgets (20 §4.1/R7). A hang inside a host call
   (condvar/mutex) trips neither budget nor interpreter — watchdog kill +
   `TL_TRACE_IMPORTS` tail is the diagnostic.

## 2. Expected trace signature (what a passing run's log shows)

```sh
timeout 900 env TL_MAX_STEPS=5000000000 TL_TRACE_IMPORTS=1 TL_DEBUG_INITS=1 \
  ./tl-run "$NODE" --version >out.txt 2>err.log; echo exit=$?
diff <native-golden --version> out.txt   # exact, exit 0, ×3 (20 M3)
```

Assert in `err.log`:

- every initializer rc=0, count per image matches the M0 closure, then the
  LC_MAIN-entry marker (20 M0.3/M2 acceptance); libnode snapshot-ctor
  address present in the init list (S3.3);
- zero `unresolved import … -> stub returning 0` for strong binds;
- **no** `pthread_create` for `node-V8Worker`/`node-MainThread`, no
  TB-scale (or even GB-scale) guest `mmap`, no `getentropy` in an
  OpenSSL-seeding context — any of these means execution left the
  `--version` path (§3) and the binary/argv must be investigated;
- `sigaction` calls from S7.4/S7.5 present but no delivery (if the
  watchdog fires SIGTERM, see S7.5);
- at most small dep-ctor `sysctlbyname` probes (S3.4), each either in tl's
  answer table or honestly `ENOENT`;
- stdout is exactly the pinned bottle's golden (`v<major>.<minor>.<patch>\n`
  — capture natively, never invent, 20 M0), stderr empty.

Instruction budget for the gate: S3 total 10⁷–10⁸ (20 §4.2, per-init ≪
that) + S6–S9 a few ×10⁶ of guest code (06 §6.1 phases 0–1 ≈ 25–100 M
ceiling). Bisect the minimum succeeding `TL_MAX_STEPS` per segment and
record steps/wall/MIPS (20 §4.3); a run needing the ceiling is a spin bug.

## 3. Not taken on this path — the V8 continuation (for `-e`, M4)

If `print_version` were false (plain `node`, `-e`, embedder with
`kNoPrintHelpOrVersionOutput`), execution continues in
`InitializeOncePerProcessInternal` in exactly this order (06 Phases 1.3–9),
and **that** is where 06's heavy machinery lives:

1. OpenSSL: `OPENSSL_init_crypto(LOAD_CONFIG)` (clean `ENOENT` on missing
   `openssl.cnf` required), CSPRNG seed `CHECK` [`getentropy`/`/dev/urandom`
   must be real [T], never constant — 06 §5.7], `V8::SetEntropySource`
   registration (guest lambda stored, not yet called).
2. `v8_platform.Initialize`: `uv_thread_setname("node-MainThread")`, then
   `NodePlatform` spawns delayed-scheduler + `parallelism−1` workers via
   guest `uv_thread_create` → [W] `pthread_create` intercept (`:1096-1107`,
   attr/stack sizes ignored today — 06 G8); constructor blocks on a
   mutex/condvar handshake. Deadlock hazard: guest atomics/LSE (S3.1)
   under tl's per-thread interpreter loops (06 §5.19).
3. `cppgc::InitializeProcess`, then `V8::Initialize` (state machine
   `kIdle→…→kInitialized`, hard `FATAL` on re-entry), `CpuFeatures::Probe`
   (no syscalls on macOS arm64 — features hard-coded true, 06 §3), and —
   **upstream builds only** — `Sandbox::InitializeDefaultOncePerProcess`:
   the ~1.32 TB `PROT_NONE` reservation + halving fallback (06 §4.1/§5.11,
   gap G1). **The Homebrew bottle sets `v8_enable_sandbox=0`,
   `v8_enable_pointer_compression=0`, `v8_enable_external_code_space=0`
   (14 §5.1), so no TB reservation is expected even at M4** — classic
   GB-class `mmap`/`mprotect` registry work (14 §6.5) instead. tl's current
   `mmap` intercept (`:1049–1070`: strip `PROT_EXEC`/`MAP_JIT`, `MAP_FIXED`
   containment check, return host VA + `add_region`; `mprotect` is a
   registry-only no-op `:1071`) is shaped for the classic case, not G1.
4. Wasm trap handler: `sigaction(SIGSEGV/SIGBUS, SA_SIGINFO)` [E required,
   gap G3] — direct collision course with tl's fault handler (S7.4).
5. `LoadSnapshotData` → embedded `SnapshotData::Check()` (zeroed static
   if S3.3's ctor was truncated → startup-snapshot failure), then
   `NodeMainInstance` → isolate creation → V8 `Snapshot::Initialize`
   (64-byte version `strncmp` + Adler-32-with-init-0 checksum, 14 §3.2 —
   either mismatch is a guest `FATAL`) → RO/shared/startup deserializers →
   Node context from snapshot → JS bootstrap → `internal/main/run_main_module`
   → event loop. None of this may be stubbed to reach `--version`.

## 4. Reconciliation: 06 vs 20 on `--version`

| Claim | 06 | 20 | Verdict |
|---|---|---|---|
| `--version` exits before V8 exists | Phase 1.4, Milestone 1 | — (contradicted by M3 text) | **06 correct** (v26.0.0 source, §0). Move isolate/deserialize/sandbox work from M3's critical path to M4's preconditions |
| `--version` = isolate + snapshot deserialize, 10⁸–10⁹ steps | — | M3 ¶1, §4.2 table | Overstated; replace the M3 row with S3+S6–S9 (§2). M2 (dep inits) remains the long pole either way |
| 1.32 TB sandbox `mmap` at startup | §4.1, G1 (upstream defaults) | R9 mentions JIT pages only | Correct for upstream single-binary; **not applicable to the pinned Homebrew fixture** (`sandbox=0`, 14 §5.1). Do not gate M3 (or M4) on TB-scale reservation emulation |
| Dep-initializer crash is the current blocker | Phase 0/G4 (exceptions) | §1–3, H1–H7 | Agreed, ordered before everything above: S2/S3 failures precede launcher `main` entirely |
| ICU probed before version print | Phase 1.2 | M3.2 (feature probes, unspecified timing) | Both needed at S8.3; failure masks the print — add “ICU error on stderr, empty stdout” to the M3 failure signatures |

## 5. Likely failure points, ranked for the M3 gate

1. **F1 — `host+1` bind crash in a dep initializer (20 H1–H7).** Before
   launcher `main`; symptom exit 126 with tl's `nearest_import` hint
   (`:1251`). Classify per 20 M0 before fixing anything.
2. **F2 — Initializer list wrong**: silent 512-cap truncation (S3.3),
   partially-bound image initialized (20 H5/M1.1), BFS-vs-dyld order (M1.6).
   Symptom: crash moves one initializer later after each “fix” (20 R1).
3. **F3 — Unsupported instruction in a ctor** (atomics/bitfield/NEON,
   06 G6): `undef` 126 naming PC+opcode. Most likely in libnode/ICU/OpenSSL
   ctors; implement per-log with fixtures (20 M2.1).
4. **F4 — C++ throw through interpreted frames**: host crash, no clean
   exit (20 R2 kill criterion). Intercept `__cxa_throw` loudly first.
5. **F5 — TLS contents wrong** (`__tlv_get_addr`/TPIDR, S3.2): silent
   zero/garbage `thread_local` state in libc++ machinery.
6. **F6 — `sigaction` clobber/delivery** (S7.4/5): guest resets overwrite
   tl's SIGSEGV/SIGBUS handler → later fault = host death, not 139;
   SignalExit installed natively → delivery executes guest bytes as x86.
   Dormant on a quiet run; detonated by harness SIGTERM.
7. **F7 — ICU linked-in bind wrong or `.dat` probe poisoned** (S8.3):
   clean stderr error, exit ≠ 0, no version line. Check
   `TL_TRACE_IMPORTS` for `_icudt79_dat` → guest, and unset
   `NODE_ICU_DATA`/`--icu-data-dir`/`ICU_DATA`.
8. **F8 — `struct stat`/`termios` layout mismatch** (S7.3/S7.6, S10.2):
   version prints, exit drain faults. Signature: stdout correct, exit
   126/139 after the print.
9. **F9 — Spin**: `RLIMIT_NOFILE` search against a lying `getrlimit`
   (S7.7), or a dep ctor spinning on an atomic/TLS primitive. 124 with a
   tight PC loop = guest spin; watchdog kill with zero step progress =
   blocked host call (20 §4.3). Never raise the budget to “pass” a spin.
10. **F10 — False pass**: `printf`/`stdout` bind broken (S7.2/S9.1) →
    exit 0, empty/garbage stdout. The byte-exact golden diff ×3 is the
    only accepted evidence (20 M3 acceptance).

Not failure points on this path (common misdiagnoses): sandbox/TB `mmap`
(G1), snapshot version/checksum `FATAL`s, `pthread_create` for V8 workers,
`getentropy` seeding — all live in §3's continuation. If any appear in a
`--version` log, the run is not executing the code path in §1: stop and
check argv/binary identity (S5) before touching V8 code.
