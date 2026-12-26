# 49 — Executable checklist: current dep-init crash → `node --version` prints

| | |
|---|---|
| Agent | 49/50 — node-version checklist (`agents-next`) |
| Owns | The ordered, runnable gate sequence from the `host+1` dep-initializer crash to `tl-run $NODE --version` printing the exact expected string. Executor ticks boxes in order; no gate is skipped without the evidence its box names. |
| Parent plan | `agents-node/20-integration-plan.md` (M0–M3 synthesised here; M4 `node -e`, M5 speed, M6 `npm` are **out of scope** except where a stop-rule points at them). Crash anatomy: `agents-node/01-got-plusone.md` (H1–H7), `agents-node/02-dep-initializers.md` (init order). |
| Baseline | `cb7819c` per 20, plus the **uncommitted working tree** in `src/tl.c` at time of writing (atomics/stat/sysctl/TLS/dep-capture/region changes below are in `git diff`, not yet in HEAD — re-verify with `git diff --stat` before trusting any gate result; G8 records the tree state the pass was measured on). |
| Stop condition | G7: three consecutive runs, exit 0, stdout byte-identical to the pinned bottle's golden, zero strong unresolved imports. Anything else is a named failure signature (§9), not a pass. |

**How to use:** run §0 once, then G0→G8 in order. Every gate carries its
timeout and `TL_MAX_STEPS` budget up front. Budgets are inherited from 20
§3/§4 (M0 100M/60s, M1 200M/180s, M2 200M-per-init/600s, M3 5B/900s) with
the deviations noted inline. **Semantics warning that applies to every
number below:** `TL_MAX_STEPS` today counts guest instructions in *one*
`run_interp()` call — `steps` is a local reset per invocation (`src/tl.c`
`run_interp`), host-call time is uncounted, and the cumulative counter
(20-M2.5) has **not** landed. Budgets are therefore per-segment ceilings;
the watchdog is the real bound on total time. If a cumulative counter
lands mid-checklist, every budget becomes a total and G6's bisection
must be redone — record which semantics each result was measured under.

---

## 0. Setup (once, ~1 min)

```sh
cd "$(git rev-parse --show-toplevel)"          # TranslationLayer repo root
git rev-parse HEAD; git diff --stat            # record baseline in the log header
export RUN=build/node-check; mkdir -p "$RUN/fixture"
export NODE=/ABSOLUTE/PATH/TO/PINNED/node      # G0 pins this; there is no default
export EXPECTED_VERSION='vXX.Y.Z'              # from the bottle name; see G0
export SDK="$(xcrun --sdk macosx --show-sdk-path)"
export CC="clang -target arm64-apple-macosx13.0 -isysroot $SDK -O2 -Wall"

# Portable watchdog (GNU timeout/gtimeout if present, else background+kill).
# Kills with rc=137 after N seconds; a 137 with zero step progress means a
# blocked host call, NOT a spin (see §9) — do not answer it with more steps.
run_timed() {
  local secs=$1; shift
  if command -v gtimeout >/dev/null 2>&1; then gtimeout "$secs" "$@"; return $?
  elif command -v timeout >/dev/null 2>&1; then timeout "$secs" "$@"; return $?
  fi
  "$@" & local pid=$!
  ( sleep "$secs"; kill -9 $pid 2>/dev/null ) & local wd=$!
  wait $pid; local rc=$?; kill $wd 2>/dev/null; wait $wd 2>/dev/null
  [ $rc -eq 137 ] && echo "watchdog: killed after ${secs}s" >&2
  return $rc
}

timeout_cmd() { run_timed "$@"; }              # shorthand used below
```

Exit-code conventions (20 §3): `0` pass · `124` step budget · `126`
unsupported/bad-PC/load failure · `137` watchdog · `139` guest fault.
Never use `TL_TRACE=1` (per-instruction) at Node scale.

---

## 0.5 Current state vs `agents-node/20-integration-plan.md` (updated)

Verified in the working tree at time of writing. "Done" means code present;
the G-gate that *proves* it is named in the right column — do not tick a
20-item off on code presence alone.

| 20 item | State now | Evidence / residual gap | Proven at |
|---|---|---|---|
| M0 pin + classify `host+1` | **OPEN** | No classification recorded in-repo; cap audit partially superseded (below). `run_interp` now logs `nearest_import=%s+%#llx` on the bad-PC path, which is the missing discriminator. | G0, G1 |
| M1.2 read `__mod_init_func` **after** binds | **DONE** | `dep_phase2` collects inits into the per-snap list only after `apply_image_binds()==0`; main image already did this. | G2, G3 |
| M1.1 never run inits on a partially bound image | PARTIAL | A failed snap contributes zero inits, but `load_guest_deps` still ignores `dep_phase2`'s return and other images proceed against the unbound dep. No loud per-image bind failure. | G2 |
| M1.3 addend arithmetic (double-count, sign-extend) | OPEN | No dump-vs-`otool` evidence in repo. H1 (20 §2) still live until G1's dump rules it in/out. | G1, G2 |
| M1.4 registration completeness | PARTIAL | `MAX_IMPORTS` 4096→200000. But overflow still returns `fn` unrecorded (H2 at >200k), and every unresolved import — strong or weak — still binds the one shared `host_stub` returning 0 (H3 live). | G2, G5 |
| M1.5 dispatch hardening | PARTIAL | Tagged/`pc-1` path now dispatches the *canonical registered* `fn`, not `pc&~1`, and only when `pc` is outside guest regions. Guest+1 (H4) is still fetched as an instruction, not diagnosed; shared-stub aliasing cannot be dispatched by value at all. | G1, G2 |
| M1.6 init order = dyld order | PARTIAL | Reverse-BFS load order (`load_guest_deps`), **not** DFS post-order, no per-image records/flags. Indistinguishable on a chain; wrong on the 02-§1.1 diamond. | G3 |
| M2.1 atomics/exclusives/LSE | **DONE\*** | CAS/CASP, LDXR/STXR+LDAXR/STLXR (per-thread reservation + global store-gen), LDAR/STLR, SWP/LDADD/LDCLR/LDEOR/LDSET/LDMAX/LDMIN-family, LDAPR — all on guest memory via host `__atomic_*`. \*Residual: `LDXP/STXP` pair exclusives → `undef`; `CLREX` is a barrier-NOP and does not clear the reservation. | G4 |
| M2.2 TLS | **DONE (minimal)** | `MRS TPIDR_EL0` → per-thread calloc'd TCB; `_tlv_bootstrap` (per-image template copy + `__thread_init` fns), `__tlv_atexit`/`__cxa_thread_atexit` drained at thread/main exit, `scan_tlv_image` per image post-bind. | G4 |
| M2.3 C++ runtime sweep | OPEN | No `__cxa_throw`/`_Unwind_*` intercept found; host libc++abi binds flat. Kill criterion (20 R2) applies at G4/G5. | G4, G5 |
| M2.4 host→guest callbacks | PARTIAL (pre-existing) | `pthread_once`/`qsort`/`bsearch`/`atexit` via `run_guest_fn2`; its single global handler stack is unchanged (20 R5). | G4 |
| M2.5 cumulative step counter | OPEN | Still per-`run_interp` local (see header warning). | G6 |
| M3.1 dyld queries | PARTIAL | Index-0 only: `dyld_image_count` returns `1+g_dep_images_count` while name/header/slide return `NULL/0` for index>0; `_NSGetExecutablePath`, `proc_pidpath` present. Full registry is `agents-next/22`. | G5 |
| M3.2 feature probes / sysctl | **DONE\*** | `sysctlbyname` intercept: `hw.machine*`→`"arm64"`, `hw.optional.arm64/neon/floatingpoint`→1, `hw.cputype`→`0x0100000C`, `hw.cpusubtype`→0, `hw.optional.sse*/avx*`+`machdep.cpu.*`+`kern.crypto.*`→ENOENT. \*Residual: OID-form `sysctl()` not intercepted; unlisted keys fall through to the x86_64 host (incoherent-mixture risk, `agents-node/08` §3.3); `MRS ID_AA64*` still reads 0. | G4, G5 |
| stat family (20: resource-path faithfulness) | **DONE\*** | `stat/fstat/lstat/fstatat/statfs/...` remapped to their `$INODE64` host names at resolve. \*Residual: no guest-struct translation intercept in `host_call_dispatch`; layout equivalence is assumed, not proven — G4 checks the fields a guest actually reads. | G4 |
| M3.3 allocator regions | DONE/PARTIAL | Sorted merged registry, cap 256→65536 (loud 126 at cap), `munmap` deregisters, `mprotect` is registry-only returning 0, `mmap` strips `PROT_EXEC`/`MAP_JIT` and guards `MAP_FIXED`; `rd_mem`/`wr_mem` validated fast path; guest-sym hash (20-M5.1/M5.2 cheap wins, already in). \*Unverified: V8's ~TB `PROT_NONE` reservation reaching the host unchanged (`agents-node/06` §5.11, `07`, `19`) — G5 audits it. `import_name_for_pc` is still a linear scan (`agents-next/30`). | G5 |
| Caps still silent (20 R6) | PARTIAL | `dep_snaps[64]` overflow frees the snap; flat `g_dep_inits[512]`, per-image `inits[256]`, `g_libs[32]` truncate silently. Any pinned-bottle count at/over a cap is an M1 fix, not a footnote. | G0 |

---

## G0 — Pin the fixture, baseline green · maps 20-M0.1/M0.2

**Budget:** timeout 300s (`make test`) · `TL_MAX_STEPS=100000000` (exported, so every `tl` child in the Makefile gets it)

```sh
make test >"$RUN/g0.make-test.log" 2>&1; echo "make test rc=$?"   # expect rc=0, trailing OK
test -x "$NODE" && file "$NODE"                                    # expect arm64 Mach-O slice
./tl info "$NODE" >"$RUN/node.info" 2>&1; echo "tl info rc=$?"     # stub binary: info never interprets
otool -L "$NODE" >"$RUN/node.otool-L.txt" 2>&1                     # dep closure, recorded verbatim
shasum -a 256 "$NODE_BOTTLE_TARBALL" >"$RUN/node.sha256"           # set NODE_BOTTLE_TARBALL at pin time
printf '%s\n' "$EXPECTED_VERSION" >"$RUN/expected.txt"
```

- [ ] `make test` green, `EXPECTED_VERSION` cross-checked two ways (bottle
      dir/file name **and**, if an arm64 Mac is reachable, native
      `"$NODE" --version` there — the x86_64 `tl` host cannot run it
      natively, so a golden invented on this host is worthless).
- [ ] Recorded in `$RUN/node.info`: cpusubtype (arm64 vs arm64e decides
      whether PAC formats matter at all), dep count from `otool -L`
      (20's `cb7819c` pin had ~40 guest deps; a static/system-only pin
      may have ~0 — either is fine, but G1's crash gate applies to
      whatever closure is actually pinned), init count per image.
- [ ] Cap audit filled: every count vs its cap (`MAX_REGIONS 65536`,
      `MAX_IMPORTS 200000`, snaps 64, flat inits 512, per-image 256,
      `g_libs` 32). Any count ≥ cap → stop, that cap is an M1 fix (20 R6).
- [ ] `git rev-parse HEAD` + `git diff --stat src/tl.c` saved to `$RUN/`.

**Fail:** `make test` red → fix regressions first; nothing below means
anything on a red baseline.

## G1 — Reproduce the dep-init crash deterministically, classify it · maps 20-M0.3, §2 H1–H7

**Budget:** timeout 120s/run (20 said 60s; 120 allows load+inits of a
~40-lib closure at interpreter speed) · `TL_MAX_STEPS=100000000`/segment · ×3 runs

```sh
for i in 1 2 3; do
  s=$(date +%s)
  run_timed 120 env TL_MAX_STEPS=100000000 TL_DEBUG_INITS=1 TL_TRACE_IMPORTS=1 \
    ./tl-run "$NODE" --version >"$RUN/g1.$i.out" 2>"$RUN/g1.$i.err"; rc=$?
  echo "run$i rc=$rc wall=$(( $(date +%s) - s ))s"
  grep -E 'initializer .* failed|not in guest memory|nearest_import|undef:|TL_MAX_STEPS' "$RUN/g1.$i.err" | head -5
done
```

- [ ] Same crash 3/3: same initializer index/image, same `pc`, same
      `nearest_import` offset. (If it now sails past the old crash, record
      the *new* first-failure point and jump to the matching gate — the
      checklist is a loop, not a formality.)
- [ ] Classification filled from the dump (20 §2 table): for the crashing
      slot record `pc, pc-1, x16, x30, sp`, GOT slot addr+contents, intended
      symbol+library via `otool -Iv "$DEP"` / `xcrun dyld_info -fixups "$DEP"`
      (set `$DEP` from the `TL_DEBUG_INITS` log), decoded addends, and whether
      `pc-1` is a host import, the shared stub, or a guest address. Winning
      hypothesis H1–H7 named, with the dump attached to the gate log.
- [ ] Every M1 item skipped later in G2 cites this dump (20 §2 rule).

**Fail:** non-deterministic crash (3 different signatures) → fix the
instrumentation/logging first; do not guess at binds.

## G2 — Bind layer: kill the `host+1` class · maps 20-M1.1–M1.5

**Budget:** timeout 180s · `TL_MAX_STEPS=200000000`/segment

Two-image fixture (chained-fixup dep, `__mod_init_func` capture, data-symbol bind):

```sh
cat >"$RUN/fixture/dep.c" <<'EOF'
int dep_flag = 0;
__attribute__((constructor)) static void dep_init(void) { dep_flag = 42; }
int get_dep_flag(void) { return dep_flag; }
EOF
cat >"$RUN/fixture/main.c" <<'EOF'
#include <stdio.h>
extern int dep_flag; int get_dep_flag(void);
int main(void){ int ok = (dep_flag==42 && get_dep_flag()==42);
  printf("dep_flag=%d %s\n", dep_flag, ok?"PASS":"FAIL"); return ok?0:1; }
EOF
XC="clang -target arm64-apple-macosx11.0 -isysroot $SDK -O2 -Wall"   # 11.0: __mod_init_func form
$XC -dynamiclib -o "$RUN/fixture/libdep.dylib" "$RUN/fixture/dep.c"
$XC -o "$RUN/fixture/main" "$RUN/fixture/main.c" -L"$RUN/fixture" -ldep -Wl,-rpath,@loader_path
run_timed 60 env TL_MAX_STEPS=50000000 ./tl-run "$RUN/fixture/main"; echo "fixture rc=$?"  # expect: dep_flag=42 PASS, rc=0
```

- [ ] Fixture passes on **both** targets (repeat with `macosx13.0` /
      `__init_offsets`): dep init ran exactly once, before `main`, post-bind.
- [ ] Addend audit (H1): for the G1 slot, dump shows
      `resolved + import_addend + ptr_addend` term-by-term vs `otool`; any
      `+1` term fixed at the named sub-case (no double-count fmt2/3,
      sign-extended ptr64 addend, auth-bind addend verified vs spec).
- [ ] `dep_phase2` failure propagates loudly (image+stream+opcode) and that
      image's inits never run (M1.1); threaded/lazy bind opcodes are
      implemented or loud-126, never silent.
- [ ] Unresolved accounting: `grep -c 'unresolved import.*stub'` on the G1 log
      listed by name; strong binds fatal at load or proven-resolved, weak→0
      logged once (M1.4). Any remaining shared-stub dispatch-by-value case
      (H3) is sized as its own sub-milestone (per-import stub identities)
      before G4 — it cannot be waved through.
- [ ] Node-directed: re-run the G1 command (timeout 180, steps 200M).
      Pass = log progress **past** the G1 crashing initializer, and zero
      `not in guest memory` lines with `nearest_import` diff == `0x1`.

## G3 — Initializer order = dyld order · maps 20-M1.6, `agents-node/02`

**Budget:** timeout 120s · `TL_MAX_STEPS=200000000`/segment (fixtures need far less; budget is for the Node re-run)

Diamond fixture `main→A→C→E, main→B→D, A→D` (dyld post-order: `E C D A B main`;
reverse-BFS would print `E D C B A main` — the two are distinguishable here):

```sh
for L in E C D A B; do
  printf '#include <stdio.h>\n__attribute__((constructor)) static void i(void){ puts("init %s"); }\n' "$L" \
    >"$RUN/fixture/lib$L.c"
done
printf '#include <stdio.h>\nint main(void){ puts("main"); return 0; }\n' >"$RUN/fixture/dmain.c"
XC11="clang -target arm64-apple-macosx11.0 -isysroot $SDK -O2 -Wall -dynamiclib -Wl,-rpath,@loader_path"
$XC11 -o "$RUN/fixture/libE.dylib" "$RUN/fixture/libE.c"
$XC11 -o "$RUN/fixture/libC.dylib" "$RUN/fixture/libC.c" -L"$RUN/fixture" -lE
$XC11 -o "$RUN/fixture/libD.dylib" "$RUN/fixture/libD.c"
$XC11 -o "$RUN/fixture/libA.dylib" "$RUN/fixture/libA.c" -L"$RUN/fixture" -lC -lD
$XC11 -o "$RUN/fixture/libB.dylib" "$RUN/fixture/libB.c" -L"$RUN/fixture" -lD
clang -target arm64-apple-macosx11.0 -isysroot "$SDK" -O2 -Wall -o "$RUN/fixture/dmain" \
  "$RUN/fixture/dmain.c" -L"$RUN/fixture" -lA -lB -Wl,-rpath,@loader_path
run_timed 60 env TL_MAX_STEPS=50000000 TL_DEBUG_INITS=1 ./tl-run "$RUN/fixture/dmain" \
  >"$RUN/g3.diamond.out" 2>"$RUN/g3.diamond.err"; echo "rc=$?"
printf 'init E\ninit C\ninit D\ninit A\ninit B\nmain\n' >"$RUN/g3.expected"
diff "$RUN/g3.expected" "$RUN/g3.diamond.out" && echo ORDER-OK
```

- [ ] Exact dyld post-order, each image exactly once, on both
      `macosx11.0` (`__mod_init_func`) and `macosx13.0` (`__init_offsets`)
      builds. (Known state: reverse-BFS in tree ⇒ expect `FAIL` with
      `E D C B A`; that is a real G3 failure — record it, fix to DFS
      post-order over the recorded `LC_LOAD_DYLIB` graph, or log a signed
      deviation proving Node's actual closure is order-insensitive at G4.
      A silent pass-by-chain-fixture is not acceptable.)
- [ ] `TL_DEBUG_INITS` prints the *execution* order with per-image grouping;
      a fatal init names image+index, not just an address.

## G4 — All dep initializers complete; atomics/stat/sysctl/TLS proven · maps 20-M2

**Budget:** timeout 600s total (Node run) · `TL_MAX_STEPS=200000000`/**per init segment**

```sh
s=$(date +%s)
run_timed 600 env TL_MAX_STEPS=200000000 TL_DEBUG_INITS=1 TL_TRACE_IMPORTS=1 \
  ./tl-run "$NODE" --version >"$RUN/g4.out" 2>"$RUN/g4.err"; rc=$?
echo "rc=$rc wall=$(( $(date +%s) - s ))s"
grep -E 'initializer .* failed|undef:|not in guest memory' "$RUN/g4.err" | head   # expect: empty
grep -c 'unresolved import.*stub' "$RUN/g4.err"                                    # record; strong==0 required by G7
```

Sub-gates (each: timeout 60s, `TL_MAX_STEPS=200000000`, ×3 for atomics):

```sh
# G4a atomics: 4 threads x stdatomic fetch_add + CAS spinlock, exact totals, x10
cat >"$RUN/fixture/atomic.c" <<'EOF'
#include <stdio.h>
#include <stdatomic.h>
#include <pthread.h>
static _Atomic long ac; static long plain; static pthread_mutex_t lk = PTHREAD_MUTEX_INITIALIZER;
static void *w(void *a){ (void)a;
  for (int i=0;i<250000;i++) atomic_fetch_add_explicit(&ac,1,memory_order_seq_cst);
  for (int i=0;i<250000;i++){ long e=0; while(!__atomic_compare_exchange_n(&plain,&e,e+1,1,__ATOMIC_SEQ_CST,__ATOMIC_SEQ_CST)){} }
  return 0; }
int main(void){ pthread_t t[4];
  for (int i=0;i<4;i++) pthread_create(&t[i],0,w,0);
  for (int i=0;i<4;i++) pthread_join(t[i],0);
  long a=atomic_load(&ac); printf("atomic=%ld plain=%ld %s\n",a,plain,(a==1000000&&plain==1000000)?"PASS":"FAIL");
  return !(a==1000000&&plain==1000000); }
EOF
$CC -o "$RUN/fixture/atomic.arm64" "$RUN/fixture/atomic.c"
for i in $(seq 1 10); do run_timed 60 env TL_MAX_STEPS=200000000 ./tl-run "$RUN/fixture/atomic.arm64" || echo "ATOMIC FAIL run$i"; done
./tl-run testdata/thread_test.arm64   # pre-existing pthread fixture still green

# G4b stat: guest reads fields through the $INODE64 remap
printf 'x%.0s' $(seq 1 12345) > "$RUN/fixture/known.bin"   # exactly 12345 bytes
cat >"$RUN/fixture/statprobe.c" <<'EOF'
#include <stdio.h>
#include <sys/stat.h>
int main(int argc,char**argv){ struct stat st;
  if (argc<2 || stat(argv[1],&st)!=0){ puts("stat FAIL"); return 1; }
  printf("size=%lld reg=%d mode777=%03o %s\n",(long long)st.st_size,!!S_ISREG(st.st_mode),
         (unsigned)(st.st_mode&0777), (st.st_size==12345&&S_ISREG(st.st_mode))?"PASS":"FAIL");
  return !(st.st_size==12345&&S_ISREG(st.st_mode)); }
EOF
$CC -o "$RUN/fixture/statprobe.arm64" "$RUN/fixture/statprobe.c"
run_timed 30 env TL_MAX_STEPS=10000000 ./tl-run "$RUN/fixture/statprobe.arm64" "$RUN/fixture/known.bin"

# G4c sysctlbyname + TLS: arm identity, honest ENOENT, per-thread thread_local
cat >"$RUN/fixture/sysprobe.c" <<'EOF'
#include <stdio.h>
#include <string.h>
#include <sys/sysctl.h>
#include <pthread.h>
static __thread int tls_var = 7;
static void *w(void *a){ (void)a; tls_var++; printf("tls=%d\n",tls_var); return 0; }
int main(void){ char buf[64]={0}; size_t len=sizeof buf; unsigned v=0; size_t vl=sizeof v;
  sysctlbyname("hw.machine",buf,&len,0,0);
  sysctlbyname("hw.optional.neon",&v,&vl,0,0); int neon=(v==1); vl=sizeof v;
  int sse_rc = sysctlbyname("hw.optional.sse",&v,&vl,0,0);
  pthread_t t1,t2; pthread_create(&t1,0,w,0); pthread_create(&t2,0,w,0);
  pthread_join(t1,0); pthread_join(t2,0);
  int ok = !strcmp(buf,"arm64") && neon && sse_rc==-1;
  printf("machine=%s neon=%d sse_rc=%d %s\n",buf,neon,sse_rc,ok?"PASS":"FAIL"); return !ok; }
EOF
$CC -o "$RUN/fixture/sysprobe.arm64" "$RUN/fixture/sysprobe.c"
run_timed 30 env TL_MAX_STEPS=50000000 ./tl-run "$RUN/fixture/sysprobe.arm64"   # expect two tls=8 lines + PASS
```

- [ ] Node run: every dep initializer rc=0 (count per image = G0 closure),
      then main-image inits, no 126/139/`undef:` in `$RUN/g4.err`. (Per-segment
      budgets: report the max single-segment steps consumed — that is the
      only honest "steps" number until M2.5 lands.)
- [ ] G4a exact totals ×10, zero `undef:` — note explicitly whether
      `LDXP/STXP`/`CLREX`-clear was hit; if hit, implement (09 P-person)
      rather than noting-and-passing.
- [ ] G4b `size=12345 reg=1 … PASS` — if fields are shifted/garbage, the
      `$INODE64` remap alone is **not** done: add a guest-stat translation
      intercept and re-run.
- [ ] G4c machine/neon/sse exactly as asserted; each worker thread sees its
      own `tls_var` (two `tls=8`, never a shared 9).
- [ ] Triage-only items, only if the log hits them: `__cxa_guard_*` verified
      under identity mapping; **any required guest `__cxa_throw` crossing
      interpreted frames = STOP, re-plan per 20-R2** (guest libc++abi as dep
      vs EH emulation — not a stub); callback concurrency (20-R5) stress
      before trusting any threaded callback path.

## G5 — Node process bring-up: dyld state, signals, V8 reservations · maps 20-M3.1–M3.4

**Budget:** timeout 900s (Node rehearsal) · `TL_MAX_STEPS=5000000000`/segment · fixtures ≤60s/50M

```sh
# G5a dyld queries answer from loader state (index 0), never the host
cat >"$RUN/fixture/dyldprobe.c" <<'EOF'
#include <stdio.h>
#include <string.h>
#include <mach-o/dyld.h>
int main(void){ char path[1024]={0}; unsigned sz=sizeof path;
  _NSGetExecutablePath(path,&sz);
  printf("count=%u name0_ok=%d slide0=%#lx hdr_nonnull=%d\n", _dyld_image_count(),
         !strcmp(_dyld_get_image_name(0),path),
         (unsigned long)_dyld_get_image_vmaddr_slide(0), _dyld_get_image_header(0)!=0);
  return 0; }
EOF
$CC -o "$RUN/fixture/dyldprobe.arm64" "$RUN/fixture/dyldprobe.c"
run_timed 30 env TL_MAX_STEPS=10000000 ./tl-run "$RUN/fixture/dyldprobe.arm64"

# G5b mmap/munmap/mprotect region lifecycle
cat >"$RUN/fixture/mmapprobe.c" <<'EOF'
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
int main(void){ size_t n=64UL<<20; char *p=mmap(0,n,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  if (p==MAP_FAILED){ puts("mmap FAIL"); return 1; }
  strcpy(p,"first"); strcpy(p+n-16,"last");
  int ok = !strcmp(p,"first") && !strcmp(p+n-16,"last") && mprotect(p,4096,PROT_READ)==0;
  munmap(p,n); char *q=mmap(0,n,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  ok = ok && q!=MAP_FAILED; printf("mmap %s\n", ok?"PASS":"FAIL"); return !ok; }
EOF
$CC -o "$RUN/fixture/mmapprobe.arm64" "$RUN/fixture/mmapprobe.c"
run_timed 60 env TL_MAX_STEPS=50000000 ./tl-run "$RUN/fixture/mmapprobe.arm64"
```

Node rehearsal + audits (this run *may* already print the version — G7 is
still required for the ×3/exact/-no-trace verdict):

```sh
run_timed 900 env TL_MAX_STEPS=5000000000 TL_TRACE_IMPORTS=1 \
  ./tl-run "$NODE" --version >"$RUN/g5.out" 2>"$RUN/g5.err"; echo "rc=$?"
grep -E 'call (sigaction|signal)\(' "$RUN/g5.err" | head    # any SIGSEGV/SIGBUS install = STOP item below
grep -E 'call mmap\(' "$RUN/g5.err" | sort | uniq -c | sort -nr | head  # look for TB-scale lengths / ENOMEM
grep -c 'region registry full' "$RUN/g5.err"                # expect 0
grep -E 'call sysctl\(' "$RUN/g5.err" | head                # OID form = unintercepted, log it
```

- [ ] G5a: `name0_ok=1`, header non-null; index>0 behaviour recorded
      (known: count includes deps, queries return 0 — acceptable for a
      system-only Node pin, a defect otherwise; `agents-next/22` owns the fix).
- [ ] G5b PASS. Node log shows no registry-full exit 126 and no stale-region
      false positives after `munmap`.
- [ ] **Signal audit (hard gate):** if the guest installs `SIGSEGV`/`SIGBUS`
      via host `sigaction` (Node's `ResetSignalHandlers` loops signals at
      startup — `agents-node/06` §2), `tl`'s fault handler is clobbered.
      Intercept guest `sigaction`/`signal`, chain through `tl`'s handler,
      log every installation (`agents-node/13`), *before* G7. No log line
      at all may also mean the call never happened — state which.
- [ ] **Reservation audit:** largest `mmap` lengths in the log recorded; an
      `ENOMEM` on a TB-scale V8 sandbox reservation is the known
      `agents-node/06`-item-11/`07`/`19` gap (guest-VA reservation
      emulation), not a reason to raise the watchdog.
- [ ] errno: failed host calls set the *guest* errno cell only (spot-check
      the G4c ENOENT path returns through guest `___error` coherently).

## G6 — Single clean run + step bisection · maps 20-§4.2/4.3

**Budget:** timeout 900s/run · ceiling `TL_MAX_STEPS=5000000000`/segment

```sh
s=$(date +%s)
run_timed 900 env TL_MAX_STEPS=5000000000 ./tl-run "$NODE" --version \
  >"$RUN/g6.out" 2>"$RUN/g6.err"; rc=$?
echo "rc=$rc wall=$(( $(date +%s) - s ))s"; diff "$RUN/expected.txt" "$RUN/g6.out" && echo G6-OK
```

- [ ] Exit 0, stdout exact, **without** `TL_TRACE_IMPORTS` (trace-only
      success does not count).
- [ ] Bisected minimum: binary-search `TL_MAX_STEPS` between the largest
      failing (124) and smallest passing value; record the pair
      `(steps, wall)` and implied MIPS = steps/wall. Each probe is a full
      run — cap total bisection wall time in advance and record "minimum
      found within budget", never an invented exact minimum. (Per-segment
      semantics: this number is the binding segment's ceiling, labelled as
      such until M2.5 lands.)
- [ ] If G6 wall projects G7's ×3 beyond the session budget, stop: that is
      the 20-M5 decision point (`agents-next/33` block-cache decision),
      not a licence to shrink the gate to ×1.

## G7 — FINAL GATE: `node --version` prints, ×3 · maps 20-M3 acceptance

**Budget:** timeout 900s/run · `TL_MAX_STEPS=5000000000`/segment · ×3 consecutive

```sh
: >"$RUN/g7.summary"; fail=0
for i in 1 2 3; do
  s=$(date +%s)
  run_timed 900 env TL_MAX_STEPS=5000000000 TL_TRACE_IMPORTS=1 \
    ./tl-run "$NODE" --version >"$RUN/g7.$i.out" 2>"$RUN/g7.$i.err"; rc=$?
  echo "run$i rc=$rc wall=$(( $(date +%s) - s ))s" | tee -a "$RUN/g7.summary"
  [ $rc -eq 0 ] || fail=1
  diff "$RUN/expected.txt" "$RUN/g7.$i.out" || fail=1
done
cmp "$RUN/g7.1.out" "$RUN/g7.2.out" && cmp "$RUN/g7.2.out" "$RUN/g7.3.out" || fail=1
echo "unresolved-stub lines: $(grep -c 'unresolved import.*stub' "$RUN/g7.1.err")"
[ $fail -eq 0 ] && echo GATE-VERSION-PASS || echo GATE-VERSION-FAIL
```

- [ ] All three: rc=0, stdout byte-identical to `$RUN/expected.txt` and to
      each other, no `TL_TRACE` anywhere.
- [ ] Zero unresolved **strong** imports in the trace (classify weak vs
      strong against `$RUN/node.info`; a nonzero count with a weak-only
      proof attached is the only acceptable exception).
- [ ] Honest-failure clause (20-M6 pattern, applied here): if ×3 cannot
      complete inside 3×900s at the G6-measured step counts, the recorded
      outcome is "infeasible at current MIPS; needs M5/block-cache" with
      the numbers — never a quietly raised watchdog.

## G8 — Lock-in: regression + record · maps 20-§5

**Budget:** timeout 300s (`make test`) + one 900s Node run · `TL_MAX_STEPS=100000000` / `5000000000`

```sh
run_timed 300 env TL_MAX_STEPS=100000000 make test >"$RUN/g8.make-test.log" 2>&1; echo "make test rc=$?"
run_timed 900 env TL_MAX_STEPS=5000000000 ./tl-run "$NODE" --version \
  >"$RUN/g8.out" 2>"$RUN/g8.err"; echo "rc=$?"; diff "$RUN/expected.txt" "$RUN/g8.out" && echo G8-OK
git rev-parse HEAD >"$RUN/g8.rev"; git diff --stat >>"$RUN/g8.rev"
```

- [ ] `make test` green after all bring-up fixes; thread/atomics/stat/sysctl
      fixtures from G4 still pass (re-run the three fixture commands).
- [ ] Results table published in the gate log, one row per gate:
      `gate | timeout | TL_MAX_STEPS (semantics: per-segment|cumulative) |
      bisected steps | wall s | MIPS | host calls (wc -l of call lines) |
      unresolved count`. No row without its log file.
- [ ] Annotate `agents-node/20-integration-plan.md` §3 M0–M3 with gate
      outcomes (separate edit, by the executor — this checklist file is
      the only file 49 writes).
- [ ] Out of scope, explicitly not claimed: `node -e` (20-M4), `npm`
      (20-M6), JIT (20-M5/`agents/19` Phase 4).

---

## 9. Failure signatures → return to gate

| Signature | Meaning | Go to |
|---|---|---|
| `124` with a tight PC loop in trace | Guest spin (atomics/TLS/lock) | G4 (check the named lock's atomics/TLS), never raise steps blindly |
| `137` watchdog, zero step progress | Blocked in a host call (mutex/futex/condvar/`pthread_once` holding its lock across a guest handler) | G4/G5 audit of the last `call …` line in the log |
| `126` `undef:` with opcode | Missing instruction (check `LDXP/STXP` first) | G4a; implement per `agents-node/09`/`16`, fixture-backed |
| `126` `not in guest memory … nearest_import=X+0x1` | The original `host+1` class, unfixed | G1/G2 (addend or shared-stub — the dump decides) |
| `126` `region registry full` | Cap reached mid-run (20-R6) | G0 cap audit; raise/make dynamic + loud |
| `139` guest fault | Bad guest pointer (incl. pre-bind init target, stale regions) | G2 (capture timing) / G5b (region lifecycle) |
| Silent wrong output (zero globals, no crash) | Init-order read-before-init | G3 |
| `__cxa_throw` reaching host frames with guest objects | Guest EH required (20-R2 kill criterion) | STOP — re-plan, do not stub |

## 10. Definition of done (for this checklist)

G7 passed ×3 on the pinned bottle with the recorded tree state (G8 table),
`make test` green, and every "DONE" row in §0.5 either proven at its gate
or carrying its residual gap in writing. `node -e` and `npm --version`
remain future work under 20-M4/M6 and are not implied by this pass.
