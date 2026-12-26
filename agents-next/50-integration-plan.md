# 50 — Integration plan (updated): current `tl` → `npm --version`

| | |
|---|---|
| Agent | 50/50 — integration plan, `agents-next` series |
| Owns | The ordered path from today's tree to `tl-run $NODE $NPMCLI --version` (route A, `agents-node/17` §1), the dependency order among the fix items, and the kill criteria. No code in this doc. |
| Supersedes | `agents-node/20-integration-plan.md` §1–§3 baseline and M0–M6 ordering (its §4 budget policy and §6 risk register carry forward, updated). Method follows `agents-app/49-integration-plan.md`: one pinned fixture built once, loud failure over silent stubs, spike/evidence gates before long-pole milestones, no milestone borrows from a later one (49 §9). |
| Inputs | `agents-node/01`–`19` (binds, inits, libuv/ICU/OpenSSL/V8, sysctl, atomics, mutex, TLS, pthread keys, signals, snapshot, abseil, SIMD-detect, npm-cli, syscalls, sandbox); `agents-next/06` (TPIDR/TCB), `13` (SIMD TST/FCM), `21` (guest dlopen), `22` (dyld queries), `25` (kqueue), `29` (abseil waits), `30` (import-lookup perf), `33` (block-cache/JIT decision), `41` (execPath/spawn), `42` (workers) |
| Baseline verified | HEAD `0c2859c` (+ Formula pin `8147697`) plus the **uncommitted working tree** in `src/tl.c` and `agents-next/` at writing. Line numbers below are working-tree; they drift — names do not. |
| Gates | N4: `tl-run $NODE --version` · N5: `tl-run $NODE -e "console.log('tl-ok '+(6*7))"` · N6: `tl-run $NODE $NPMCLI --version`, where `$NPMCLI` is `<bottle>/libexec/lib/node_modules/npm/bin/npm-cli.js` (17 §1, route A only) |

**Decision in one paragraph:** `agents-node/20`'s skeleton (classify →
bind layer → initializers → `--version` → `-e` → speed gate → `npm`)
stands, but its baseline is stale. The foundations it scheduled —
atomics, `stat$INODE64` remap, sysctl synthesis, first-cut TLS,
`mmap`/`mprotect`/`munmap` registry handling, sorted regions and hashed
guest symbols — have **landed in part**, so the remaining critical path
is qualification and repair of those foundations, then the identity
lies and silent corrupters they were supposed to precede: the
execPath/dyld name-mismatch fakes, signals, `pthread_key_*`, errno,
and the LL/SC monitor defect. V8 reservation handling and the perf
decision come after those, because both need measured instruction
counts from a `--version` run that is trustworthy. Every milestone
below states what it depends on; items marked *(evidence-triggered)*
are built only if a trace hits them, per 20 §3-M2 discipline.

---

## 1. Baseline (verified in source + live runs at writing)

Conventions: **Done** = implemented and at least smoke-verified ·
**Partial** = code exists with named defects · **Absent** = no code.
The prompt-level summary "deps load, atomics/stat/sysctl/TLS planned"
is refined as follows — `0c2859c` implemented the first three;
TLS and the perf batch are working-tree first cuts, not yet qualified.

| Area | State | Evidence / defect |
|---|---|---|
| Guest dep loading | ✅ Done, order approximate | BFS closure (`load_guest_deps`), two-phase binds, post-bind init capture in `dep_phase2` (fixes 20-H6), initializers run in **reverse load order** — not the DFS post-order of `agents-node/02` §1.1. `dep_phase2` return value is still ignored by its caller; init caps: 64 snaps / 128 loaded / 512 inits / 256 per image, silent truncation past caps. |
| `host+1` bind crash (20 §2) | ✅ Tagged dispatch fixed | Odd-PC path dispatches the canonical registered `fn`, not `pc&~1` (`run_interp`). Whether the original `cb7819c` crash signature still reproduces on the pinned bottle is **unverified** — N0 re-measures; do not assume. |
| Atomics (09) | ⚠️ Partial | CAS/CASP/LDAR/STLR/LDXR/STXR + AMO (`SWP`/`LDADD`…/`LDAPR`) decode before generic ld/st, execute as host `__atomic_*` SEQ_CST on the identity address. Defects (`agents-next/29` §2.3, probe-verified): successful `STXR` does not bump `g_store_gen` → two threads can both succeed (4-thread LL/SC counter loses ~¾ of updates); `LDAPR` is a plain `rd_mem`; no alignment faults, no fault guard on most forms; pair exclusives `undef`; `DMB/DSB/CLREX` still swallowed by the blanket HINT NOP; host calls do not invalidate the calling thread's reservation. LSE fast paths (abseil/V8) are unaffected. |
| `stat` family (18) | ⚠️ Partial | Resolver remap to `*$INODE64` landed for `stat/fstat/lstat/fstatat` (+`*64` spellings) and `statfs/fstatfs/getfsstat`. Missing per 18 §3.3/§7: **`opendir` remap**, `$UNIX2003`/`$NOCANCEL` suffix-stripped retry. `readdir` translator widens `d_ino` to 8 B (verify against dirent64 probe at N1). |
| `sysctl` (08) | ⚠️ Partial | `sysctlbyname` subset synthesized in `host_call_dispatch`: `hw.machine(_arch)`, `hw.cpu64bit_capable`, `hw.optional.{arm64,neon,floatingpoint}=1`, `hw.cputype/cpusubtype`, `sse/avx` prefixes + `machdep.cpu.*` + `kern.crypto.*` → `ENOENT`. Gaps vs 08 §4: **MIB-form `sysctl()` not intercepted** (leaks x86 answers), `hw.optional.x86_64` etc. get `ENOENT` where 08 wants typed `ZERO`, no `armv8_crypto/crc32` dial (currently falls through to host → `ENOENT` on x86_64: safe-but-slow, and correct *today* because the decoder has no `AESE`/`SHA*`/`CRC32` instructions — grep-verified), forwarded writes not rejected with `EPERM`. Generic MRS now writes `0` (stale-`Rt` bug fixed in working tree); `ID_AA64*` reads still answer 0. |
| TLS (11) | ⚠️ Partial, first cut | Working tree: post-bind `__thread_vars` scan assigns keys, `_tlv_bootstrap`/`__tlv_atexit`/`__cxa_thread_atexit` intercepted, per-thread blocks + dtor drain at thread exit. **Blocking defects:** bootstrap returns the block base, **ignoring `desc->offset`** — every non-first `thread_local` in an image aliases the first; block size ignores `__thread_bss`; blocks are heap `calloc`, never `add_region`ed; `__thread_init` arg convention unverified (11 §7.1); TCB is a lazy 4 KiB `calloc` on first MRS — no eager per-thread allocation, no layout, `MSR TPIDR_EL0` dropped, dead `+8` errno cell (`agents-next/06` is the corrective spec). `___error` still returns the host cell. |
| `pthread_key_*` (12) | ❌ Absent | No intercept: guest destructors register with host libpthread and run as x86_64 at host-thread exit (deferred crash, 12 §1.1). `pthread_exit` host-exits directly, bypassing all tl-side drains. |
| Signals (13) | ❌ Absent | No guest registry: `sigaction`/`signal`/`sigprocmask`/`kill` forward verbatim. Benign only for `SIG_DFL`/`SIG_IGN` values. A guest handler VA installed host-side crashes on delivery (13 §3); a guest `SIGSEGV` registration permanently clobbers `fault_handler` (reinstalled per `run_interp` entry — process-wide `sigaction` from every guest thread). Node startup's reset loop (06 Phase 1) mostly forwards `0`/`1`, so `--version` may survive by luck; `process.on('SIGINT')` / libuv's handler / V8's Wasm trap handler do not. |
| V8 VM surface (06/07/19) | ⚠️ Partial | Guest `mmap` strips host `PROT_EXEC`/`MAP_JIT`, rejects overlapping `MAP_FIXED`, registers the result; `mprotect` is registry-only no-op returning 0; `munmap` forwards + deregisters; `pthread_jit_write_protect_np` returns 1. Gaps: no `madvise` intercept, no prot tracking (interpreter fetch ignores guest prot — acceptable for interpretation, wrong for fault fidelity), **no 4 GiB-alignment guarantee** for the pointer-compression cage reservation and no ownership tracking for sub-commits (06-G1/19 §0). Official Node arm64 ships sandbox **off**, pointer compression on — N0 must confirm from the pinned bottle's first huge-`mmap` trace which population applies before building the 1 TB path (19 §1.1). |
| dyld / execPath identity (18/41/22) | ⚠️ Partial, fakes dead | `NSGetExecutablePath`/`dyld_get_image_*` intercepts compare against names **missing the leading `_`** the stored import name retains (`__NSGetExecutablePath` → strip one `_` → `_NSGetExecutablePath` ≠ `NSGetExecutablePath`): dead code, host answers leak (`agents-next/41` §1.2, probe-verified). Single `realpath()` string stored where Darwin returns two forms (41 §2.2 E2). `_dyld_image_count` returns `1+g_dep_images_count` while name/header/slide return `NULL`/`0` for every index > 0 (22 §1). Guest `dlopen` forwards to host (arm64 target → `EBADARCH` or wrong-arch load); `dlsym` ignores its handle and returns the shared stub on miss (21 §1). |
| errno | ❌ Absent | No guest cell, no sync rule: guest reads host TLS errno, clobberable by any tl-internal libc call between host-call return and guest read (11 §3.5); `svc_emulate` never writes errno. Latent wrong-branch bugs in libuv/V8 error paths. |
| C++ EH (06-G4) | ❌ Absent | No `__cxa_throw`/`_Unwind_*` intercept: a required throw unwinds host libc++abi through interpreter frames. Whether any init/`--version` path throws is an empirical N2 question. |
| Perf (20-M5) | ⚠️ Partial, **regressed** | Working tree landed M5.1 (validated-region fast path in `rd_mem`/`wr_mem`, no per-access `sigsetjmp`) and M5.2 (sorted merged regions, binary search) and hashed `guest_sym_lookup`. **Live result at writing: `make test` fails at `thread_test` (exit 138 = SIGBUS, no diagnostic); all earlier goldens pass. HEAD `0c2859c` passes `thread_test`.** Prime suspects to bisect in N0: fast-path access into stale regions (`guest_thread_entry` `munmap`s the thread stack without `remove_region_range`; neither do handler stacks/TLS blocks), guard-page coverage after region merging. `import_name_for_pc` is still a locked linear scan (`agents-next/30` spec ready). Step counter is still per-`run_interp` local — cumulative accounting (20-M2.5) absent; every callback segment gets a fresh budget. No `loop.c` calibration guest exists. |
| kqueue/libuv loop (25) | ✅ Verified no-op | `kqueue`/`kevent` identity forwarding probe-verified native-identical, incl. `EVFILT_USER` detection and cross-thread wake (`agents-next/25`). Adjacent breaks are `pthread_atfork` registration (forwarded guest fn → host atfork bomb at first fork, latent until spawn) and signals — both N3 items, not kevent wrappers. |
| SIMD gaps (13-next) | ⚠️ Known misdecode | Vector `CMTST` (`opc==17,U==0`) decodes as `CMEQ` — silent wrong answers on ada's `vtstq_*` path (16-next §5); FP compare-vs-zero (`FCMEQ/FCMGT` vs 0.0) is `undef`. Both ~15-line fixes with assembled encodings (`agents-next/13`). Whether `--version` hits them is trace-determined. |

**Baseline verdict:** deps load and the interpreter survives console
guests; Node has not been shown to reach `main` on the pinned bottle
from this tree. The next crash on that bottle is unmeasured — N0
measures it before any fix list below is re-ordered by preference.

---

## 2. Ordered milestones N0–N6

Conventions (from 20 §3 and 49 §2, unchanged): `make test` green
before and after each milestone; acceptance ×3 consecutive, identical
stdout/exit; `TL_TRACE_IMPORTS=1` in the log; external watchdog
separate from `TL_MAX_STEPS` (a guest blocked in a host pthread call
trips neither); exit codes `0`/`124`/`126`/`139` are asserted, and a
bare signal death (128+n with no tl diagnostic) is always a failure,
never a pass. Record for every gate: bisected-minimum steps, wall,
implied MIPS, host-call count (20 §4.3). TL_TRACE=1 is never used at
Node scale.

### Dependency graph

```
N0 baseline ─┬─► N1 identity/binds ──► N2 TLS/keys/errno/atomics ──► N4 V8 → node --version
             │                              │                            │
             │                              └─► N3 signals ──────────────┤
             │                                                           ▼
             └─► perf batch (30) ───────────────────────────────► N5 node -e ──► N6 npm --version
 crawlers: SIMD-13, dlopen-21, dyld-22, spawn-41: evidence-triggered branches off N4/N5 (see kill criteria)
```

### N0 — Restore green, pin the fixture, re-classify · size S

*Depends on: nothing. Blocks: everything. No Node credit is taken
from a tree whose `make test` is red.*

1. **Bisect the working-tree regression.** `thread_test` exit 138
   (SIGBUS, silent) vs HEAD green. First candidates, in order:
   (a) fast-path `memcpy` without fault guard into a region the
   registry believes valid but the host has unmapped — fix by
   deregistering on *every* tl-side `munmap` (guest-thread stacks,
   handler stacks) and/or keeping the guard for regions not proven
   mapped; (b) region-merge covering a `PROT_NONE` guard page.
   Acceptance is `make test` green ×3, not a theory.
2. **Pin the bottle** (20-M0 carried forward): version + sha256 +
   extraction layout; `tl info`, `otool -L`, dep closure (install
   name → realpath → base → init count); cpusubtype; sandbox/
   pointer-compression population determined from the first
   huge-`mmap` trace (19 §8). Native goldens for all three gate
   commands from this bottle only. No bottle is present in-tree at
   writing — obtaining/pinning it is part of N0.
3. **Cap audit** against observed counts (regions, imports, guest
   syms, dep snaps/inits/libs, TLV descs): every silent-drop site
   becomes loud-fatal or dynamic at its milestone; log count-vs-cap
   at load (20-R6).
4. Add `tests-src/loop.c` (pure ALU+memory spin, no I/O) as the MIPS
   calibration guest (20-M0.4 / 33 §3 `V0_loop`); record pre/post
   perf-batch MIPS on it.
5. Reproduce the pinned bottle's first crash 3/3 at the same
   initializer/slot; refresh the 20 §2 hypothesis table against
   today's dispatch (tagged-pointer fix landed — H2/H3/H4 need
   re-evidence, not repetition).

**Acceptance:** `make test` green ×3; fixture pinned with goldens;
first-crash signature recorded with `TL_DEBUG_INITS` + import log;
cap-audit table filled. Watchdog 60 s (crash expected early).

### N1 — Identity and bind truthfulness · size M

*Depends on N0. Blocks N4 (resource paths, execPath) and the N6
prefix derivation. Specs: 41 §2, 22 §3.1, 02, 08 §5, 18 §3.3/§7.*

1. **execPath fakes actually fire:** accept both stored-name forms
   (strip one leading `_` from the dispatch key, 41 §2.4.1); store
   both Darwin forms separately — `_NSGetExecutablePath` =
   absolutized-as-invoked (symlinks preserved), `_dyld_get_image_name(0)`
   / `proc_pidpath(self)` = `realpath()` resolved (41 E1/E2/E3).
   Probe: C guest + `node -p process.execPath`, direct/symlink/
   relative invocation (41 §9.1 P0).
2. **sysctl completion:** intercept MIB-form `sysctl()` through the
   same policy table as `sysctlbyname` (08 §5); `hw.optional.x86_*`
   → typed `ZERO`, `machdep.cpu.*`/`kern.crypto.*` → `ENOENT`;
   forwarded writes → `-1/EPERM`; `armv8_crypto/crc32/lse` dial
   stays `0` until the decoder implements the instructions (08 §4.2
   — claimable bits track the decoder, not the chip). Pagesize
   stays forwarded (08 §3.4). `guest_errno` sync lands in N2; until
   then at minimum preserve host errno across dispatch-internal
   calls (18 §4.2).
3. **`stat` completion:** add `opendir→opendir$INODE64`; retry with
   `$UNIX2003`/`$NOCANCEL`/`$1050` suffixes stripped (18 §3.3);
   re-verify the `readdir` translator no-ops on dirent64.
4. **Bind/inits finish-line (20-M1, remainder):** propagate
   `dep_phase2` failure loudly (image + stream + opcode) — never
   run a partially bound image silently; **DFS post-order init
   execution** over the recorded `LC_LOAD_*` graph, exactly once
   per image, main last (02 §1.1), replacing reverse-BFS;
   unresolved **strong** imports → load-time fatal listing all of
   them (49/06 rule), unresolved weak → slot 0 logged once. This
   retires the shared `host_stub` as a silent-success path
   (per-import unique stubs from 20-M1.5 only if N0 evidence revives
   H3). Evidence-triggered adjuncts: `_dyld_image_count` honesty
   (count only images name/header/slide can describe) per 22 §3.1 —
   until the full 22 registry lands.
5. **Cumulative step counter** (20-M2.5): one `_Atomic uint64_t`
   across all `run_interp` invocations/threads, reported per
   initializer and at exit. Cheap, and every later budget depends
   on it. (If N0-bisect shows the counter is how the regression
   shipped, it still lands here, after green.)

**Acceptance:** C probes print guest execPath per API form; sysctl
fixture (08 §6) passes byname **and** MIB; `stat`/`fstatat`
fixtures (18 §7) exact; two-image init-order fixture (dep runs
once, before dependent `main`, post-bind targets) passes; on the
pinned bottle: log progresses past the N0 crash signature with
init order printed and zero strong-bind stub lines.

### N2 — Guest runtime primitives, qualified · size L

*Depends on N1 (post-bind TLS scan timing, init order). Blocks N4
(V8 `thread_local`s, absl `ThreadIdentity`) and N3 (signal delivery
runs guest code that may touch TLS/keys). Specs: 11, 12, 06-next,
09 §5–§6, 29 §2.3.*

1. **TLS correctness (11 §5, fixing the first cut):** return
   `block + desc->offset`; block size = `__thread_data` +
   `__thread_bss`; template copied **after binds** (already the
   call site — keep); `add_region` every block; publish-before-init
   so recursive bootstrap returns the in-progress block; verify
   the `__thread_init` argument convention and `0x15`/`0x16`
   section forms against a dynamic-init fixture (`thread_local
   std::string`) before freezing (11 §7.1–7.3). Fixtures: 11 §8
   items 1–4, 6, 7 (POD probe, two-thread isolation, cross-image).
2. **TCB/TPIDR completion (06-next):** eager per-thread 4 KiB TCB
   (main in `run_mode` before initializers, workers in
   `guest_thread_entry`), layout `+0` self / `+8` errno cell /
   rest zero, `add_region`ed; `MSR TPIDR_EL0` stores; non-TPIDR
   MRS writes a defined 0 (NZCV packs real flags); `run_guest_fn2`
   preserves `tpidr` across its `memset`.
3. **`pthread_key_*` virtualization (12):** tl-owned 512-entry key
   table + per-guest-thread values; destructors drained by tl via
   `run_guest_fn2` at thread exit (≤4 passes), never registered
   with host libpthread; `pthread_exit` unwinds to the
   `pc==0` sentinel so the epilogue (key drain + TLV dtor drain +
   stack unmap) always runs.
4. **errno discipline (11 §5.5):** `___error` returns the TCB cell;
   host-call `-1` copies host errno into the guest cell only;
   synthetic intercepts preserve it; `svc_emulate` copies on `-1`.
5. **Atomics completion (09 §5.3/§6, 29 §2.3):** bump generation
   on successful `STXR` (3-line fix, closes the probe-verified
   double-success); host calls invalidate the caller's reservation;
   `LDAPR` via host atomic load; alignment → loud fault; fault
   guard on atomic forms; `CLREX` clears reservation, `DMB/DSB`
   emit seq_cst fence — all carved out before the HINT NOP.
   Fixtures: 09 §8 items 2–7 incl. 4-thread contention ×100
   (20-R4 gate), host-import interop exact total.
6. **EH minimum (06-G4):** intercept `__cxa_throw`/`_Unwind_*` to a
   loud diagnostic naming guest PC — *unless* N0/N4 traces prove no
   path throws, in which case record the evidence and keep the
   intercept anyway (it is the only thing standing between a throw
   and host-stack corruption). Full guest-EH unwinding is a
   re-plan (K-EH), never a stub.
7. **Callback re-entrancy audit (20-R5):** `run_guest_fn2` handler
   stack is per-host-thread in the working tree — verify nesting
   (handler calling a host call that callbacks again) cannot
   alias frames; stress fixture: concurrent `pthread_once` +
   `qsort` comparators from 4 guest threads.

**Acceptance:** 11 §8 fixture set green; `make test` green; pinned
bottle log shows all dep initializers rc=0 in DFS order, then the
`LC_MAIN` marker, zero `unresolved … stub` lines for strong binds.

### N3 — Signals and the libuv loop surface · size M

*Depends on N2 (delivery vehicle). Blocks N5 (`-e` with
`process.on(...)`, SIGPIPE-listener path); prerequisite for
*trustworthy* N4 gates under captured pipes (see note), not for a
first `--version` smoke run. Spec: 13 §4 (MVP), 25 (kevent no-op).*

1. **Signal registry MVP (13 §4):** record guest dispositions in
   tl; install tl's own host handler + self-pipe; deliver at safe
   points (loop top, post-host-call, post-unblock) via
   `run_guest_fn2`, depth-1 only, never while fault-armed.
   `SIG_IGN` half-forwarded to the host (13 §4.3 — this is what
   makes guest `write()`→`EPIPE` correct between safe points);
   per-guest-thread blocked/pending masks; guest
   `pthread_sigmask` never reaches the host; `kill`/`raise`/
   `pthread_kill` (self/thread) become pending bits;
   `SIGSEGV/SIGBUS/SIGILL` host dispositions stay tl's forever —
   guest registrations recorded, fault-origin delivery deferred
   and logged (13 §4.6; Option C only via K-SIG).
2. **`pthread_atfork`:** record guest handlers, never register
   them with host libpthread; run them from tl's own fork points
   (03 §6.2). Latent until first guest spawn — cheap now, a
   deferred crash later.
3. Smoke fixtures (13 §7): `SIGPIPE` ignored + `EPIPE` survives;
   handler + `raise` resumes guest; no-listener `SIGINT` →
   signal death with terminal restore (49/29 §3.2 path);
   block/unblock exactly-once; guest null-deref still exits 139
   with PC *after* registering a `SIGSEGV` handler.

**Acceptance:** 13 §7 checklist green; pinned bottle ×3 under
pipe capture (`| head`) with no 141 deaths. *Note:* Node startup
forwards `SIG_DFL`/`SIG_IGN` restores that are benign verbatim, so
an N4 first-smoke may precede N3 — but no gate is *recorded* until
N3 lands, because SIGPIPE disposition is exactly the kind of thing
that passes interactively and dies under capture.

### N4 — V8 bring-up to `node --version` · size L

*Depends on N1+N2 (N3 for recorded gates). Specs: 06, 07, 19, 04,
05, 14, 22, 21, 13-next.*

1. **Reservation/`mmap` hardening scoped to the pinned build**
   (07 §5, 19 §6-v1): determine sandbox on/off + cage size from
   the N0 trace. Implement only what that population needs:
   4 GiB-aligned cage reservation (host `PROT_NONE` reserve +
   alignment handling; sub-commits `MAP_FIXED` **inside owned
   reservations only**, rejected loudly outside); periodic-commit
   arenas via the existing strip-EXEC/MAP_JIT path; `madvise`
   discards forwarded, advice recorded; `mprotect` stays
   registry-only but must not lie on unregistered ranges (`-1/
   ENOMEM`). Full TB-sandbox path only if the pinned build is
   sandbox-on (K-V8RES otherwise).
2. **Startup walk fixes as logged** (06 Phases 1–9): `RLIMIT_NOFILE`
   raise, fd 0–2 ensure, `uv_exepath` (N1-corrected), ICU in-image
   data (04: no `.dat` on the default path — verify, don't build),
   OpenSSL `OPENSSL_init` surface (05). Snapshot deserialize is
   in-image byte work; its instruction gaps are item 3.
3. **Instruction-gap sweep, strictly per-log** (20-M4.4 discipline):
   each `undef` (126) with PC+opcode gets a fixture-backed fix in
   `agents/16` order. Known queued: `CMTST` misdecode split and
   FP compare-vs-zero (13-next, ~30 lines total, do on first hit —
   ada-url is on Node's bootstrap path, 16 §5).
4. **Evidence-triggered branches (build only if traced):**
   full dyld registry + `dladdr` (22) if crash/backtrace paths are
   hit during bring-up; guest `dlopen` (21) if OpenSSL providers
   or ICU plugins `dlopen` on the `--version` path (K-DLOPEN);
   `pthread_attr` stack-size honouring (06-G8) if a V8/libuv
   worker requests a non-default stack. Each branch is a
   sub-milestone with its own fixture, merged back before N4
   acceptance — not inline hacks.

**Acceptance (the gate):**
```sh
timeout 900 env TL_MAX_STEPS=<ceiling> TL_TRACE_IMPORTS=1 \
  ./tl-run "$NODE" --version >out.txt 2>err.log; echo exit=$?
diff <native-golden --version> out.txt   # exact, exit 0, ×3
grep -c 'unresolved import.*stub' err.log  # == 0 (strong binds)
```
Record bisected steps / wall / MIPS. Hang with zero step progress
= blocked host call → watchdog + import-log tail is the diagnostic.

### N5 — `node -e`, then the speed decision · size L

*Depends on N4 + N3. Specs: 20-M4/M5, 30-next, 33-next.*

1. Guest threads in anger: uv threadpool + V8 background threads
   over the N2-qualified substrate (atomics contention fixture is
   the gate; `pthread_once` re-entrancy logged, 20-M4.2).
2. Perf batch completion: import reverse-lookup hash + pc-range
   precheck (`agents-next/30` — deletes the third linear scan on
   the tagged path too); re-measure `loop.c` and `--version`.
3. **Speed decision (33-next §4, thresholds verbatim):** with
   measured `N4` (bisected `--version`/`-e` counts) and `V1_node`:
   stay naive iff `T_A(-e) ≤ 600 s` **and** `T_A(npm) ≤ 1800 s`;
   block cache GO in the grey/hard-miss zone; hand JIT is a
   separate RFC, go only on 33's measured conjuncts. Raising a
   watchdog to pass is never an outcome (33 §5).

**Acceptance (the gate):** plain
`tl-run $NODE -e "console.log('tl-ok '+(6*7))"` → `tl-ok 42`,
exit 0, ×3, plus `--version`/`make test` unchanged. If projected
wall > ~600 s at measured counts, stop: the block-cache build
(33 option B, ≥3× on `loop.c`, byte-identical outputs) becomes the
prerequisite and N5 resumes after it.

### N6 — `npm --version` · size M (post-N5)

*Depends on N5. Spec: 17. Route A only.*

1. argv pathing: `tl-run $NODE $NPMCLI --version` — npm's `../lib`
   derivation lands in the bottle via the N1-corrected execPath;
   Homebrew's generated builtin `npmrc` masks prefix bugs for
   `--version` itself (17 §6-G5), so acceptance includes the side
   probe `node -p process.execPath` == bottle `bin/node`.
2. Startup surface beyond `--version`: compile-cache
   `enableCompileCache()` try/catch, `graceful-fs` patch, CJS
   loader fs walk over the N1-qualified `stat`/`realpath` path,
   `process.title='npm'` sysctl (forwarded, harmless, 17 §2).
3. Assert the negative space: no `execve`/`posix_spawn` on this
   path (trace-grep). If one fires, K-SPAWN triggers — stop and
   sequence `agents-next/41` O2 before resuming N6.

**Acceptance (the gate):**
```sh
timeout 3600 env TL_MAX_STEPS=<ceiling> TL_TRACE_IMPORTS=1 \
  ./tl-run "$NODE" "$NPMCLI" --version >out.txt 2>err.log; echo exit=$?
diff <native-golden npm --version> out.txt  # exact, exit 0, ×3
```
**Honest-failure clause (20-M6, retained):** if measured
projection after the N5 speed decision puts N6 past the 3600 s
watchdog, the outcome is "infeasible at this engine tier" with
numbers published — never a watchdog raise.

---

## 3. Risks and kill criteria

| # | Risk | L×I | Mitigation / kill criterion |
|---|---|---|---|
| R1 | **Working-tree regression ships forward.** `thread_test` SIGBUS at writing proves the perf/TLS batch can break the base suite silently (fast-path access into stale regions). | H×H | N0 bisect gate; `make test` green is entry+exit for every milestone. **Kill:** any milestone merging against a red suite is reverted, not stacked. |
| R2 | **Wrong-hypothesis spend** (20-R1): each remaining crash has multiple mechanisms (bind addend vs aliasing vs init order vs TLS offset). | H×H | Fixture-first per item (N1/N2 acceptance probes reproduce before fixes). A fix that doesn't move the recorded signature is reclassified. |
| R3 | **TLS false confidence.** First-cut bootstrap "works" for single-thread POD probes while offset/bss bugs corrupt multi-var images silently — worse than the current loud crash. | H×H | 11 §8 fixtures are the gate, incl. two-thread isolation + dynamic-init; no Node credit for TLS until they pass. **Kill (K-TLS):** if dynamic-init/`__thread_init` semantics exceed 11 §5 (offsets-form, `___tls_init` chains), stop for a TLS re-spec — do not patch offsets ad hoc. |
| R4 | **Signals:** EINTR-vs-`SA_RESTART` divergence (13 §7.1); V8 Wasm trap handler needs fault-origin `SA_SIGINFO` delivery. | M×H | MVP records + logs deferred deliveries with counters. **Kill (K-SIG):** if `--version` (not just Wasm `-e`) requires fault-origin delivery, Option C (13 §5) becomes a designed sub-project before N4 acceptance — the `SIGSEGV` host disposition is never surrendered meanwhile. |
| R5 | **Atomics approximation** (20-R4): LL/SC monitor races under true parallelism. | M×H | N2.5 fixes the gen-bump defect; contention fixture ×100 exact is the gate. Failure → global lock around exclusives (correct, slower), accepted. |
| R6 | **Identity lies compound:** execPath string form → wrong prefix → “module not found” far from cause (20-R12); dyld count/header incoherence (22). | H×M | N1 two-form storage + per-API probe before any V8 debugging; acceptance greps guest-path `ENOENT` storms. |
| R7 | **Guest EH required.** A throw on the init/`--version` path through host libc++abi corrupts the host process unrecoverably. | M×H | N2.6 loud intercept. **Kill (K-EH):** first *required* throw stops the plan for an EH re-plan (guest libc++abi as dep vs LSDA-walking unwinder) — never a swallow-and-continue stub. |
| R8 | **V8 reservation population surprise.** Sandbox-on pinned build (or alignment refusal) breaks the identity-mmap model. | M×H | N0 trace determines the population; build only its path. **Kill (K-V8RES):** if the required reservation cannot be honoured in-process, decision goes to the `vm.h` window redesign (19 §6-v2) as its own RFC — no `MAP_FIXED` hacks against foreign mappings. |
| R9 | **Speed wall at npm** (20-R8): double interpretation (JS in Ignition in `tl`). | H×M | 33-next measured thresholds decide naive/block-cache/JIT; Unicorn gate (33 §4) can pre-empt the JIT. **Kill (K-PERF):** `T_B(npm) > 3600 s` at bisected counts ⇒ JIT RFC or honest N6 failure — watchdog raises are explicitly not a pass path. |
| R10 | **Step-budget fiction** (20-R7): per-segment resets until N1.5 lands. | H×M | Watchdogs bound wall time until then; budgets are ceilings, a run needing the ceiling is a spin bug (20 §4.3). |
| R11 | **Evidence-triggered scope explosion:** guest `dlopen` (21), full dyld registry (22), spawn (41) each pull loader surgery into the `tl.c` conflict zone. | M×M | Build only on trace evidence, as sequenced sub-milestones. **Kill (K-DLOPEN/K-SPAWN):** if `--version` traces hit either, N4/N6 pauses while the corresponding `agents-next` spec is implemented properly — route assumptions (17 route A, no-spawn) are falsified, re-plan the gate, don't improvise. |
| R12 | **Single-file contention.** `src/tl.c` is one file edited by every parallel agent (30-next flags it as an active conflict zone); the app track (49) shares it. | H×M | Serialize `tl.c` merges; re-verify line anchors per milestone; N0 green-baseline discipline absorbs collisions as conflicts, not corruption. |
| R13 | **Environment drift** (20-R10): bottle updates mid-plan change closure/version. | M×M | N0 pins sha256+layout; goldens from the pinned bottle only; re-pin = new N0. |
| R14 | **Callback re-entrancy** (20-R5): nested `run_guest_fn2` on one handler stack; `pthread_once` lock held across guest code. | M×H | N2.7 audit + stress fixture before threadpool acceptance (N5). |

Deferred by design (post-gate, separately spec'd, never smuggled
into N0–N6): `worker_threads` (42-next — explicitly off the
`npm --version` path, 17 §4), shebang/shim npm routes B/C (17 §1),
in-guest spawn (41-next O2), GUI/AppKit (49 track — shared `tl.c`,
separate milestones), hand JIT (33-next decision).

## 4. Definition of done

N6 prints byte-identical `npm --version` to the native pinned
bottle, exit 0, ×3 runs, with `node --version`, `node -e`, and
`make test` green throughout and the steps/wall/MIPS table
published per gate. The honest-failure outcome at N6 (33-next
thresholds, numbers attached) is a successful execution of this
plan, not a failed gate: it prices the block-cache/JIT follow-up
from measurements instead of guesses.
