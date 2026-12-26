# 41 — `process.execPath` correctness + `child_process` spawn of arm64 guest binaries under `tl`

| | |
|---|---|
| Agent | 41/50 — execPath / spawn spec |
| Owns | (1) Making the guest-visible executable path correct on every API Node/libuv/guest C actually calls; (2) making a spawn of an arm64 binary — trivially, of `process.execPath` itself — work under `tl`, including `fork`/`exec` interception options and `#!` handling. **Spec only; no code in this doc.** |
| Inputs | `agents-node/17-npm-cli.md` (§2 step 2/7, §5, §6-G1, §7-M4 — primary), `agents-node/18-node-syscalls.md` §4.3, `agents-node/06-v8-startup.md` §1, `agents-node/03-libuv-init.md` (spawn watcher, `pthread_atfork` bomb), `agents-node/13-signals.md` §6, `agents/13-cli.md`, `src/tl.c` (`host_call_dispatch`, `run_mode`, `svc_emulate`) |

**Verdict in one paragraph:** both halves are broken today for two *independent*
reasons, each verified below with a live probe (§1). `process.execPath` is
wrong because the dyld/`_NSGetExecutablePath` fakes in `host_call_dispatch`
never fire (name-mismatch dead code) *and* because they model one string where
Darwin natively returns three different strings. Spawn is wrong because every
guest `posix_spawn`/`execve` is generically forwarded to the host kernel,
which correctly refuses arm64 targets (`EBADARCH`, probe §1.3). The fix is
one mechanism, not two: correct the path fakes (§2), then intercept
`fork`/`execve`-family/`posix_spawn{,p}` in `host_call_dispatch`, classify the
target host-side (§5), and re-enter `tl` only for the arm64 cases (§6–§8).
A PATH shim alone (17 §5.3 option 1) is necessary eventually for *host*
children that escape `tl` (§8.3) but cannot fix in-guest
`spawn(process.execPath, …)`; in-process exec emulation (reload the new guest
image inside the forked copy) is rejected for v1 (§4, option O4).

---

## 1. Current state, verified

Probes below were run at spec time against the tree as-is (host = x86_64
macOS; `tl-run` = the x86_64 host binary in this repo). Reproduction commands
are in §9.1; results are load-bearing for §2/§5 decisions.

### 1.1 Native Darwin semantics: the three APIs disagree with each other

A host x86_64 C probe printing `_NSGetExecutablePath`,
`_dyld_get_image_name(0)`, `proc_pidpath(getpid())`, invoked three ways
(symlink path, relative `./link`, bare name via `PATH`), all against target
`…/sub/probe` reached through symlink `…/probe-link`:

| API | symlink invocation | relative `./probe-link` | `PATH` invocation (`argv[0]=probe`) |
|---|---|---|---|
| `argv[0]` | `…/probe-link` (as typed) | `./probe-link` | `probe` |
| `_NSGetExecutablePath` | `…/probe-link` — **symlink preserved, absolutized** | `…/probe-link` | `…/sub/probe` |
| `_dyld_get_image_name(0)` | `…/sub/probe` — **resolved** | `…/sub/probe` | `…/sub/probe` |
| `proc_pidpath(self)` | `…/sub/probe` — **resolved** | `…/sub/probe` | `…/sub/probe` |

So "the guest executable path" is not one string. Absolutization is native
(rel./`PATH` forms become absolute); symlink resolution is per-API.
`_NSGetExecutablePath` is the only symlink-preserving one — which is exactly
the form a prefix derivation wants (§2.1).

### 1.2 Under `tl` today: the fakes for `_NSGetExecutablePath`/`_dyld_*` never fire

Same probe cross-compiled `-target arm64-apple-macosx13.0`, run via
`tl-run` both absolutely through a symlink and relatively (`./arm64-link`):

```
argv0=…/arm64-link
NSGetExecutablePath r=0 path=/Users/lucy/Documents/Default Project/TranslationLayer/tl-run   ← host image
dyld_image_name0=/Users/lucy/Documents/Default Project/TranslationLayer/tl-run  count=44     ← host list
proc_pidpath self n=91 path=…/arm64probe                                                      ← fake works
```

Root cause (code-read, confirmed by `TL_TRACE_IMPORTS=1` generic-call lines):
Mach-O symbols carry one extra leading `_` over the C name, and for the dyld
family the C name itself starts with `_`. `resolve_symbol` strips exactly one
`_` (`"__NSGetExecutablePath"`→`"_NSGetExecutablePath"`,
`"__dyld_get_image_name"`→`"_dyld_get_image_name"`), while the dispatch cases
compare against `"NSGetExecutablePath"` / `"dyld_get_image_name"` /
`"dyld_image_count"` (`src/tl.c` `host_call_dispatch`, ~l.949ff at writing).
No match → generic host call → host answers describe `tl-run`. `proc_pidpath`
(C name has no leading `_`, so one strip lands exactly) is the lone working
case. `agents-node/17` §6-G1 and `agents-node/18` §4.3 both prescribe these
fakes as if live; they are dead code until the naming is fixed (§2.4).

Two further latent defects in the (dead) fake code, to fix in the same pass:

- **One string for three APIs.** `g_guest_exec_path` is set once in
  `run_mode` (`realpath(path) ?: strdup(path)`, ~l.2660) and would serve all
  three APIs the *resolved* form — contradicting §1.1 for
  `_NSGetExecutablePath` and contradicting 17 §6-G1's "as passed, not
  realpath'd" for the `uv_exepath` consumer. §2.3 stores both forms.
- **Inconsistent image table.** `dyld_image_count` returns
  `1+g_dep_images_count` while `dyld_get_image_name/header/slide` return
  guest values only for index 0 and `NULL/0` beyond. A consumer looping over
  the advertised count gets `NULL` names at exactly the indices the count
  promised. §2.4 clamps-or-serves; pick clamp for phase 0.

### 1.3 Spawn today: generic forwarding to a kernel that must refuse

Arm64 C probe doing `posix_spawn(&pid, target_arm64, …)` then
`fork()`+`child: execv(target_arm64)`+`waitpid`, run under `tl-run`:

```
posix_spawn r=86 (Bad CPU type in executable) pid=0        ← EBADARCH from host kernel
forkexec wait status=32512 exited=1-exit code=127           ← execv failed silently in child
```

No `execve`/`execv`/`posix_spawn`/`fork` case exists in `host_call_dispatch`
or `svc_emulate` (grep: zero hits in `src/tl.c`); all ride the generic path.
`fork()` "works" only in the degenerate sense that nobody registered a guest
`pthread_atfork` handler yet — libuv registers one at loop init
(`agents-node/03` §6.2), at which point host `fork` runs arm64 bytes as
x86_64 in the child. Any spawn work that ignores the atfork bomb will appear
to work in a C probe and crash inside Node.

---

## 2. `process.execPath` correctness

### 2.1 Who consumes it, and why the symlink form matters

Chain (17 §2 steps 2/7, `agents-node/06` §1, `agents-node/18` §4.3):
Node bootstrap calls libuv `uv_exepath()` → cached as `process.execPath`.
Downstream derivations are purely lexical on that string:

- npm `@npmcli/config`: `globalPrefix = dirname(dirname(process.execPath))`
  (17 §6 row 3; masked for `npm --version` only by Homebrew's generated
  builtin `npmrc`, which is why M3 survives G1 today).
- Node's own install-prefix/module-root detection (`../lib/node_modules`,
  `lib/node` relative to the executable).
- `child_process.spawn(process.execPath, …)` / `fork()` (default module =
  execPath) / corepack shims / `NODE = process.execPath` exported into npm
  lifecycle env (17 §2 step 7).

The Homebrew case makes the policy concrete: installed
`$PREFIX/bin/node` is a *symlink* to `../Cellar/node/<ver>/bin/node`.
Symlink-preserving absolutized form ⇒ prefix = `$PREFIX` ✔ (how native
Homebrew npm works). Resolved form ⇒ prefix = `…/Cellar/node/<ver>` ✘.
This corroborates `agents-node/06`/`18` (`uv_exepath` uses
`_NSGetExecutablePath` on Darwin) over 17 §2's "`uv_exepath()` →
`_dyld_get_image_name(0)`" shorthand — the sibling docs disagree; §2.3 serves
both forms correctly per-API so the disagreement becomes moot, and the M2b
probe (§9, P0) pins which one the pinned libuv actually calls by tracing
imports during `node -p process.execPath` on a symlinked invocation.

`process.execPath` ≠ `process.argv[0]`. Native `argv[0]` is whatever the
exec'er passed (typed form, may be bare `node` via `PATH`, may be custom via
`execve` argv). Under `tl`, guest argv[0] = the binary argument to `tl-run`
verbatim (`main`: `gargv=argv+start`; `agents/13-cli` §2), with one existing
exception: `.app` paths are rewritten by `resolve_app_path` in `main`
before `run_mode`, so argv[0] becomes the resolved `CFBundleExecutable`.
Keep both behaviours; §2.5 adds the argv[0] override channel spawn needs.
The execPath fakes must be independent of argv[0] (a custom-argv0 exec must
not change execPath — that is the whole point of the API pair).

### 2.2 Requirements

- **E1 Absolute, always.** Relative typed path (`./node`, `node` via a
  hypothetical `PATH` search — `tl-run` itself does no `PATH` search today;
  `load_file(path)` is cwd-relative) → absolutize against the cwd *captured
  at `tl` startup*, before any guest `chdir`. Store once, immutable
  thereafter (guest `chdir`/`execve`-in-place §6.2 must not mutate it; a
  *new* `tl` image re-derives it).
- **E2 Per-API form.** `_NSGetExecutablePath` → absolutized-as-invoked,
  symlinks preserved, `.`/`..` lexically normalized. `_dyld_get_image_name(0)`
  and `proc_pidpath(self)` → fully resolved (symlinks followed,
  `/tmp`→`/private/tmp` etc. — i.e. today's `realpath()`).
- **E3 Available before guest code runs.** Both forms captured in `run_mode`
  before dep initializers execute (~l.2660 today is already correctly placed:
  after `map_guest`, before `load_guest_deps`/binds/inits). Dep `__init`
  code calling `uv_exepath`-equivalents must see guest identity.
- **E4 Inherited across guest `fork`** (same process image ⇒ same strings;
  §6.3 needs no special case) and **re-derived across nested `tl`** (§6/§8:
  interceptor passes an absolute target path as the nested `tl-run` binary
  argument, so E1/E2 recompute identically).

### 2.3 Storage

Replace the single `g_guest_exec_path` (`src/tl.c` ~l.199) with:

```c
static char *g_guest_exec_ns;        /* E2 symlink-preserving absolutized */
static char *g_guest_exec_resolved;  /* E2 realpath() */
static char *g_host_tl_path;         /* realpath of THIS tl executable, for
                                        the spawn loop guard (§8.4) */
```

Capture algorithm in `run_mode` (host-side C, once):

```
resolved = realpath(path) or absolutize-fallback
ns       = path if absolute else getcwd() + "/" + path,
           then lexical normalize of "." / ".." components only
           (do NOT resolve symlink components; getcwd() is already physical)
```

`g_host_tl_path`: host code calls the real `_NSGetExecutablePath`/`realpath`
on itself at startup (this is host C code, unaffected by dispatch naming) —
needed by §6.2 in-place exec (exec target for nested `tl`) and §8.4.

### 2.4 Dispatch fixes (phase 0, gates all spawn debugging — 17 §5.2)

1. **Underscore normalization.** In the dyld-family comparisons, additionally
   accept the stored name with its one remaining leading `_`
   (`_NSGetExecutablePath`, `_dyld_get_image_name`, `_dyld_image_count`,
   `_dyld_get_image_header`, `_dyld_get_image_vmaddr_slide`). Robust form:
   strip one leading `_` from the dispatch key before comparing against the
   existing underscore-free table. Audit sweep: every other dispatch case
   whose C name begins with `_` is broken the same way today; the dyld family
   is the known set.
2. **Serve the right string per API** (E2): `NSGetExecutablePath` →
   `g_guest_exec_ns`; `dyld_get_image_name(0)` → `g_guest_exec_resolved`;
   `proc_pidpath(self)` → `g_guest_exec_resolved`. Size/return semantics per
   current code with fixes: `_NSGetExecutablePath` too-small ⇒ `*size=need`
   (incl. NUL), return −1 ✔ (keep); success ⇒ copy + NUL (host probe shows
   Darwin leaves `*size` unchanged on success — libuv tolerates either;
   keep current `*szp=need` but note it). `proc_pidpath` too-small ⇒ return
   0 with `errno=ENAMETOOLONG` (current code returns −1, no errno — fix).
3. **Image table consistency.** Phase 0: clamp `dyld_image_count()` to 1;
   indices >0 return `NULL`/`0`. (18 §4.3: Node's crash handler tolerates
   missing frames better than wrong ones; looping consumers of a count they
   can trust beat `NULL` names.) Serving real dep-image names/headers is a
   stretch item if a consumer is found (`TL_TRACE_IMPORTS` during later
   gates); do not build it speculatively.
4. `_dyld_get_image_name(0)` returns a `tl`-owned string pointer (shared
   address space makes this readable by guest code today). Keep, but
   document: never freed, may be cached by guest code for process life.
   (Copying into guest memory would need a guest allocation `tl` doesn't
   have at this layer; the shared pointer is the in-process reality.)

### 2.5 argv[0] override channel for nested `tl`

Spawn preserves the *caller's* argv[0] (libuv `args[0]`, `execve` argv[0],
possibly custom — busybox-style multicall, `-sh` login shells, Node `fork`
setting argv[0]=execPath). Nested `tl-run <target> <args…>` would otherwise
force guest argv[0] = target path, losing custom argv[0]. Mechanism
(decision): internal env var **`TL_GUEST_ARGV0`**, set by the interceptor on
the `execve` that launches nested `tl` (envp it constructs), consumed in
`run_mode` as guest argv[0], then **scrubbed from the guest environment**
before the guest envp array is built (guest must not observe it; `main`'s
`gargv` is overridden only when the var is present). Alternatives rejected:
a `--guest-argv0` host flag (visible in `ps`, conflicts with 13-cli's
"options only before binary" surface — acceptable as fallback if the env
channel proves leaky through `spawn` env-merging in JS, since Node's spawn
`env` option replaces env wholesale and the interceptor re-adds the var
after copying guest envp — the interceptor, not JS, owns the final envp).
Also scrub `TL_GUEST_ARGV0` from any *pass-through* native exec env (a
host binary must never see it either — §6 applies the scrub in the child
env for every exec flavour).

Propagation policy for other `TL_*` into nested `tl` (decision table):

| Var | Nested behaviour |
|---|---|
| `TL_TRACE`, `TL_TRACE_IMPORTS` | inherit (diagnostics continuity; nested lines prefix-identical) |
| `TL_MAX_STEPS` | inherit unchanged; budget is per-process (each nested guest gets a fresh budget — document; sum is unbounded by design, as native processes have no such budget) |
| `TL_NO_SPAWN` (§8.4 kill switch) | inherit (policy propagates down the tree) |
| `TL_NEST_DEPTH` | internal counter, incremented by interceptor, scrubbed from guest env, cap 32 → `ELOOP` (§8.4) |
| `TL_GUEST_ARGV0` | §2.5, scrubbed |

Note: today `TL_*` vars are *not* scrubbed from the guest environment at
all (`run_mode` copies `environ` wholesale) despite 13-cli §2 prescribing
consumption — pre-existing divergence; this spec only requires scrubbing
the two internal vars above, not a general `TL_*` cleanup.

---

## 3. The spawn surface, and why the kernel cannot be the interception point

There is no `binfmt_misc` on Darwin and no way to register an interpreter
for “arm64 Mach-O” with the host kernel. Any *host* process doing
`execve(arm64_path)` fails in-kernel before `tl` exists. Interception is
therefore only possible where the guest's own libc call enters `tl` — i.e.
in `host_call_dispatch` (guest libuv/libc imports) and `svc_emulate` (raw
guest traps). Execs by processes that have *escaped* `tl` (host `/bin/sh`
from `system()`, `make`, a host `python3`) are unreachable by construction;
§8.3 covers them with the PATH-shim adjunct, explicitly as a lesser tier.

Guest call chains that must work (17 §5):

| Guest call | Path to the kernel API `tl` sees |
|---|---|
| Node `spawn` / `spawnSync` / `execFile{,Sync}` | `internalBinding('spawn_sync')` → libuv `uv_spawn` → host `posix_spawn{,p}` (usual case) or `fork`+`execve` (libuv fallback for privileged/detach options) |
| Node `fork` | same `uv_spawn` core + IPC fd (fd 3 via stdio actions) + `process.execPath` as file |
| Node `exec` / guest `system`/`popen` | `/bin/sh -c …` — host shell escapes (§6.4) |
| Guest C `execl*`/`execv*`/`execve`/`execle` | direct libc imports; `execvp`-family adds `PATH` search + shell-on-`ENOEXEC` fallback *inside libc* |
| Guest C `fork`/`vfork` then `exec` | fork-continue semantics (§6.3) composed with §6.2 |
| Shell scripts under spawn | `uv_spawn` of the script path → kernel `#!` handling, today host-side only (§8) |

The interceptor must handle both the `posix_spawn` and `fork`+`exec` libuv
routes identically; which one libuv picks is its internal choice and must
not change observable behaviour.

---

## 4. Options considered

| Option | What it is | Covers | Misses / costs | Verdict |
|---|---|---|---|---|
| **O1. PATH shim only** (17 §5.3.1) | Host `sh` script named `node` first on `PATH`: `exec tl-run <bottle>/bin/node "$@"` | Host-shell routes B/C (17 §1); escaped host children (§8.3); `spawn('node')` if guest env `PATH` includes shimdir | Absolute-path spawns (`spawn('/abs/arm64bin')`, `spawn(process.execPath)`) bypass `PATH` entirely; mutates observable `PATH`; per-binary shims don't generalize | **Adjunct, not the fix.** Ship/document for shells; never sufficient alone |
| **O2. `tl` dispatch interception** (17 §5.3.2, this spec) | Intercept `posix_spawn{,p}` + `execve` family + `fork`/`vfork` in `host_call_dispatch`; classify target (§5); fork-child (spawn) or in-place exec (`execve`) into nested host `tl-run` for arm64, native pass-through for host, rewrite for scripts (§8) | All in-guest spawns incl. absolute paths and `process.execPath` respawn; fds/cwd/env/signal actions applied faithfully (§6) | Escaped host children (§8.3); `posix_spawn` actions-object parsing risk (§6.1); nested-`tl` startup cost per spawn | **Primary. Build this.** |
| **O3. Staged tree rewrite** | Copy/symlink a bottle tree with `bin/*` replaced by `tl-run` wrapper scripts or rewritten `#!` lines | Host-side invocation of a staged tree without `PATH` surgery | Breaks signatures/layout assumptions; prefix derivations (§2.1) shift; whack-a-mole per tool; doesn't help in-guest spawn of the real path | Rejected except as O1 variant for a known tree |
| **O4. In-process exec** | On guest `execve(arm64)`, fork + *reload* the new guest image inside the forked copy of `tl` (reset CPU/regions/imports, `run_mode` fresh) instead of host-exec'ing nested `tl` | Preserves pid exactly for spawn too; no second `tl` load | Forked copy carries mutated globals (dep images, import cache, atexit list, slide/state); guest mappings collide with the new image's reservation; fork cost on V8-sized reservations (19 R8); weeks of state-reset surgery for a faster spawn | **Rejected for v1.** Revisit only if measured nested-startup cost (§9 P2 timing) is a gate failure. Note §6.2 gets pid-preservation for `execve` *without* O4 via in-place host exec |
| **O5. Host `DYLD_INSERT_LIBRARIES` shim** | x86_64 dylib injected into `tl` intercepting host libc `exec*`/`posix_spawn` | Equivalent reach to O2 for calls `tl` forwards generically | Wrong layer: misses dispatch-level argv/envp copies O2 needs anyway; `posix_spawn` actions already host-side structs by then; injection into nested guests is another surface to police | Rejected |

Kernel-level “transparent arm64 exec” (Rosetta-style domain registration) is
not listed as an option: no such registration API exists on an Intel host
kernel for a userland translator to hook.

---

## 5. Target classifier (single helper, all interceptors)

One host-side helper, called with an already-resolved absolute path
(resolution per §6 per-API rules) plus the spawn envp (for `PATH` cases):

```
classify(path) -> ARM64 | HOST | SCRIPT | ERR(code)
```

Decision order (errno parity with the Darwin kernel matters more than
speed — guest code branches on it; see §10):

1. `stat`/`access` failures first, kernel-style: not found → `ENOENT`;
   non-directory component → `ENOTDIR`; directory → `EACCES`; exists but
   not executable by uid → `EACCES`; symlink loop → `ELOOP`. (Do not let
   the classifier's own `open` errors leak different codes.)
2. Open `O_RDONLY`, read the head (≤ 4 KiB covers fat headers + `#!` line):
   - **Thin Mach-O** (`MH_MAGIC_64` LE): `cputype==CPU_TYPE_ARM64`
     (incl. arm64e subtype — `tl` strips PAC in `strip` mode, README) →
     `ARM64`. `CPU_TYPE_X86_64` → `HOST`. Any other cputype (i386, armv7,
     ppc) → `ERR(EBADARCH=86)` — kernel parity, probe §1.3 (`posix_spawn`
     returned 86, not `ENOEXEC`).
   - **Fat Mach-O**: enumerate arches. Contains arm64/arm64e → `ARM64`
     (decision: prefer the arm64 slice under `tl` even when an x86_64 slice
     exists — guest-visible `hw.machine`/arch must stay arm64; native-slice
     preference would silently change the program the guest asked for).
     Only x86_64 → `HOST`. Neither → `ERR(EBADARCH)`.
   - **`#!` text** → `SCRIPT` (parse in §8.1; the interpreter is classified
     recursively, §5 depth bound).
   - Anything else (ELF, raw text without `#!`, empty file) →
     `ERR(ENOEXEC=8)` for `execve`/`posix_spawn` purposes. The
     `execvp`-family shell fallback is an *API-layer* decision on top of
     this result (§6.2), not a classifier result.
3. Script-interpreter recursion and nested-`tl` recursion share one depth
   budget (§8.4): total rewrites per exec ≤ 8, then `ELOOP`.

Reuse `src/macho.h` parsing where shape matches; the classifier is a
read-only head-inspector and must never `load_file` (no side effects, no
dep resolution) — a malformed arm64 Mach-O classifies `ARM64` and fails
*later* in nested `tl` with exit 126 (observable difference vs native
`EBADARCH` for a truncated header: accepted, documented in §10).

TOCTOU: classify-then-exec re-opens the path. A same-uid guest racing its
own spawn target is already fully trusted (README safety note); accept and
document. (Opening once and handing nested `tl` an fd via `/dev/fd` is a
possible v2 hardening; not required now.)

---

## 6. Interception design per API

All interceptors live in `host_call_dispatch` (name-normalized per §2.4.1)
except `fork` prerequisites (§7) and `svc` cases (§6.5). Common rules:
copy guest argv/envp strings host-side with bounds *before* any fork
(guest memory is host memory, but the child must not depend on parent
guest state after fork); log one `TL_TRACE_IMPORTS` line per spawn
(`tl-run: spawn posix_spawn <path> -> arm64|host|script …`, stderr only);
never write to guest stdout.

### 6.1 `posix_spawn` / `posix_spawnp` (the Node/libuv lane — build first)

Signature shape: `int posix_spawn(pid_t*, const char *path, const
posix_spawn_file_actions_t*, const posix_spawnattr_t*, char *const argv[],
char *const envp[])` — returns `0` or an errno **number** (not −1/`errno`);
on success `*pid` written to guest memory is the host pid of the child
(nested `tl` pid) so libuv's `EVFILT_PROC` exit watcher and guest
`waitpid` work unchanged (`agents-node/03` §3 step 7/§4).

1. **Resolve.** `posix_spawn`: path as-is (relative ⇒ against guest cwd =
   host cwd ✔). `posix_spawnp`: if no `/` in file, search `PATH` from
   **envp** (not host `environ`): empty element = cwd, unset `PATH` =
   `confstr(_CS_PATH)`. Aggregate like `execvp`: remember first `EACCES`,
   keep searching; only `ENOENT` if no element yields a file. (Libuv may
   hand us `posix_spawn` with a pre-resolved path — the `p` logic is then
   a no-op pass-through; keep both correct regardless.)
2. **Classify in the parent, pre-fork** (§5). All errors return
   synchronously as the `posix_spawn` return value — matching Darwin,
   where §1.3's `EBADARCH` came back from `posix_spawn` itself, and
   matching libuv's expectation that `ENOENT` spawn failures surface
   immediately (Node `error` event, not a phantom-child exit 127).
3. **Fork once.** Child applies, in order: file actions (open/close/dup2/
   chdir — see parsing note below), attr effects (`SETSID`/`SETPGROUP`,
   `SETSIGMASK`/`SETSIGDEF`, `RESETIDS`/`SETUID` targets — **deny
   setuid/setgid spawns loudly** (`EPERM` return + trace; `tl` must not
   silently drop privilege semantics), default CLOEXEC behaviour),
   signal reset (caught → `DFL` for 1..NSIG per `agents-node/13` §6;
   `IGN` preserved — kernel does this at exec anyway, but nested `tl`
   startup relies on it), then execs:
   - `ARM64` → `execve(g_host_tl_path, [tl, resolved_target,
     argv[1..]], envp+TL_GUEST_ARGV0/TL_NEST_DEPTH)`;
   - `HOST` → `execve(resolved, argv, envp)` verbatim (scrub internal vars);
   - `SCRIPT` → §8 rewrite, then same choice by interpreter class.
   Child exec failure after fork (race-only post-classification) →
   `_exit(127)` with a trace line; parent sees exit 127, not a hang.
   Child must reset `tl`'s own locks in its copy before any `tl` logging
   allocates (the §6.3 reset list) — a fprintf in the child before reset
   can deadlock on a lock the forking thread held.
4. **Actions-object parsing (the one structural risk).** On Darwin the
   file-actions and attr objects libuv manipulates are created by
   *host* libc functions forwarded generically (`posix_spawn_file_actions_init/adddup2/…`,
   `posix_spawnattr_init/setflags/…`) — i.e. they are host heap objects
   whose pointer the guest merely holds, readable host-side in `tl`.
   Parse them via the host SDK's opaque layout; **version-pin**: record
   the SDK/layout assumption, and if the object's shape doesn't validate
   (counts/sanity), fail `ENOSYS` loudly rather than misapplying actions.
   Fallback design if the layout proves unversionable: spawn a fixed host
   trampoline (`/bin/sh -c 'exec …'`) as the `posix_spawn` file so the
   host machinery applies actions before the trampoline re-execs the real
   target — simpler actions handling at the cost of `sh`-added env noise
   (`PWD`, `_`, `OLDPWD`). Parse-first; trampoline only on evidence.

### 6.2 `execve` family (`execve`, `execv/e`, `execl*`, `execvp*` — normalize to `execve`)

On success these never return; on failure return −1 with guest `errno`.
Normalization: the interceptor reads guest argv/envp arrays itself
(`execl` varargs arrive on the guest stack per Darwin AAPCS — `tl`'s
existing variadic marshaling rules apply); `p`-variants do §6.1's `PATH`
search, then:

- `HOST` → generic native `execve` forward. Never returns on success.
- `ARM64` / script-rewrite → **in-place host `execve(g_host_tl_path, …)`**
  from the `tl` process itself. This is the pid-preserving answer to the
  execve pose problem: `execve` semantics are “this process image is
  replaced, pid and non-CLOEXEC fds survive, other threads vanish,
  atexit handlers do **not** run, caught signals reset” — in-place exec
  gives *all* of it for free, including composition with §6.3 (a
  forked guest child that `execve`s replaces itself correctly).
  Preconditions the interceptor owes:
  - `fflush(NULL)` first (guest stdio is host stdio; buffered guest
    output must reach the fd before the image — and its buffers — vanish).
    Do **not** run the guest atexit list (correct for exec; contrast the
    `exit` dispatch case which drains it).
  - No `tl` host `atexit` handler may assume it runs post-exec; audit
    registrations (none should exist) so in-place exec is clean.
  - CLOEXEC audit: fds `tl` opened for itself (trace-to-file if ever
    added, signal self-pipe per `agents-node/13` §6) must be `FD_CLOEXEC`
    so they don't leak into the nested image; guest-opened non-CLOEXEC
    fds *should* survive — that is parity, not leakage.
- Failure to classify/exec → return −1/`errno` in guest, guest continues
  (e.g. shell `fork`+`exec`-fail-`_exit(127)` patterns keep working).
- **`execvp`-family only:** classifier `ENOEXEC` on a text file without
  `#!` ⇒ POSIX shell fallback `execve("/bin/sh", [sh, path, argv[1..]])`
  (in-place or child per context). `execve` (non-`p`) gets plain
  `ENOEXEC`. Whether Darwin `posix_spawnp` does the shell fallback is an
  open probe (§9 P6); default: no fallback in §6.1 lane.

### 6.3 `fork` / `vfork` (guest continues in child)

`fork` returns twice: child guest code continues at the same PC with
return 0. Implementation: intercept, host `fork()`, then child-side reset:

- Reinit `tl` locks in the child copy: `g_regions_lock`, `g_imports_lock`,
  `g_threads_lock`, `g_atexit_lock`, `g_pthread_once_lock` (+ depth),
  and any sibling-owned locks added since (grep `PTHREAD_MUTEX_INITIALIZER`
  at coding time — list is explicitly open-ended).
- Prune `g_threads` to the calling thread's `ThreadCtx` (host threads
  other than the caller do not exist post-fork; `cpu` is `_Thread_local`
  (~l.263) so the caller's CPU state copied correctly by the host `fork`).
- Clear pending-signal state and recreate the signal self-pipe per
  `agents-node/13` §6; replay guest `pthread_atfork` child handlers
  (§7 — prerequisite, not optional).
- Guest mutexes held by vanished threads stay locked in the child —
  identical to native POSIX fork; document, don't fix.
- `vfork`: implement as `fork` (superset semantics; the only divergence
  is guest code illegally touching shared memory between `vfork` and
  `exec` — the classic `alloca`-in-child trick — accepted loss, noted).
- Cost warning: forking a `tl` process carrying a V8-scale reservation is
  slow (`agents-node/19` R8). The `posix_spawn` lane (§6.1) avoids guest
  `fork` entirely and is therefore the preferred Node path; explicit guest
  `fork()` of Node-sized processes is accepted-cost, traced under
  `TL_TRACE_IMPORTS`. Do not gate §6.1 on solving this.

### 6.4 `system` / `popen` — deliberate pass-through

Generic forward to host `/bin/sh -c` / `popen` machinery. Do **not**
string-rewrite the command (shell parsing is not safely reversible), and
do not pretend inner arm64 commands work: they need the §8.3 shim tier.
Host commands via `system()` already work today through the generic path;
this spec changes nothing here except documenting the boundary.

### 6.5 Raw `svc` guests

`svc_emulate` today handles `exit`/`read`/`write` only. Add BSD
`execve` (and `fork` if the guest ABI traps it rather than importing it)
sharing §5/§6.2 logic over guest-stack argv/envp, or fail `ENOSYS` loudly.
Never fall through to executing arm64 bytes as host code. (Exact syscall
number per `agents/08` table at coding time — verify, don't trust memory.)

---

## 7. `fork` prerequisites (coordination, not duplication)

§6.3 is unsafe until guest atfork handlers stop being registered with host
libpthread as native fn pointers. Owners: `agents-node/03` §6.2 (libuv
`uv__signal_global_reinit`), `agents-node/05` (OpenSSL DRBG reseed),
`agents/05`-app (dyld `__register_atfork` family). This spec's requirement
on that work, for the integrator:

- `pthread_atfork` (and dyld equivalents) intercepted in `host_call_dispatch`:
  record `{prepare,parent,child}` guest triples in a `tl` table; register
  **one** host atfork handler with real libpthread that replays them via
  the `run_guest_handler` machinery (`pthread_once` precedent).
- Replay order in §6.3's child reset: `prepare` (parent, pre-fork —
  replayed by `tl` before host `fork` from the interceptor, since the
  interceptor *is* the fork site) → host fork → `parent` (parent side) /
  `child` (child side, after lock resets, before returning 0/pid to guest).
- Gate: §6.3 guest-visible `fork` does not ship before this lands; §6.1
  (`posix_spawn`, internal host fork whose child immediately execs) may
  ship earlier because its child never replays guest code — but it must
  still not *leave* a corrupt guest atfork list in the parent image.

---

## 8. Shebang handling

### 8.1 Kernel `#!` rules the rewrite must mirror

First line: `#!` then optional spaces, interpreter path, then the rest of
the line as **one** optional argument. Rules to implement (Darwin kernel
parity; probe-verify the starred ones in §9 P6):

- Interpreter path must be absolute; relative ⇒ `ENOEXEC` (*).
- Interpreter arg is a single string (spaces inside are part of it — the
  classic `#!/usr/bin/env node` works because the *interpreter* is `env`
  and `node` is that single arg; `#!/bin/sh -e` passes `-e` as one arg).
- Line length bound (kernel buffer) ⇒ truncate/ignore beyond it (*).
- Trailing `\r` (CRLF script) is **not** stripped — kernel looks up
  `…node\r` and fails `ENOENT`. Mirror; do not “fix” scripts.
- Resulting effective argv (kernel construction) for
  `execve(script, [a0, a1…])` with `#!interp optarg`:
  `[interp, (optarg)?, script_path_as_given_to_execve, a1…]` — note
  `a0` is dropped, `interp` becomes argv[0]. The nested-`tl` argv[0]
  channel (§2.5) carries `interp` so the interpreter guest sees this argv.

### 8.2 Rewrite table (after §5 classifies `SCRIPT` and parses the line)

| Interpreter case | Action |
|---|---|
| `interp` = arm64 Mach-O | nested `tl`: `execve(g_host_tl_path, [tl, interp, script, optarg?, args…])` with §2.5 argv[0]=`interp` |
| `interp` = host Mach-O (not `env`, not `tl` itself) | native `execve(interp, constructed_argv, envp)` — host kernel redoes nothing; we already parsed |
| `interp` = `/usr/bin/env` (basename `env`, absolute) | §8.2.1 |
| `interp` = `g_host_tl_path` (script already targets `tl`) | native pass-through (host `tl` runs the script's target itself) — subject to §8.4 loop guard |
| `interp` missing / relative / non-exec | `ENOENT` / `ENOEXEC` / `EACCES` per §10 (kernel parity — notably an `env` that doesn't exist is `ENOENT`, not a `tl` 126) |
| `interp` itself a `#!` script | recurse (§5 depth budget) |

#### 8.2.1 `env` emulation

Tokenize the remainder after `env`: flags subset `-i` (empty env),
`-u NAME`, `--`, then `NAME=VALUE` assignments, then program + its args.
`-S <string>` (split-string, macOS ≥ Ventura `env`): basic whitespace
split support; exotic quoting ⇒ fall back to handing the whole thing to
host `env` untouched *only if* the result classifies `HOST` (below) —
never guess-split an arm64 case.

Resolution uses the **spawn envp's** `PATH` (post `-i`/assignments), never
host `environ` — the two differ exactly when Node `spawn(env:…)` or
`posix_spawn(envp)` is in play. Then:

- Resolved program `ARM64` ⇒ nested `tl` exec of the resolved absolute
  path, guest argv = `[program_token_as_typed, script, args…]` via §2.5
  (env sets argv[0] to the token, not the resolved path — but the nested
  guest's *execPath* fakes derive from the resolved path passed to
  `tl-run`, E1/E2 — both observations coexist correctly, §2.1);
  child env = envp with `-i`/`-u`/assignments applied.
- Resolved program `SCRIPT` ⇒ recurse §8.2 on it with the env-modified envp.
- Resolved program `HOST` ⇒ **decision: pass the original
  `execve("/usr/bin/env", …)` through untouched.** Host `env` redoes the
  identical lookup with the identical envp; byte-parity for free, zero
  emulation risk. (Our pre-lookup exists only to *find* the arm64/script
  cases; if it's host, we were never needed.)
- Program not found ⇒ `ENOENT` (host `env` would exit 127 — but that exit
  happens in a child image semantics differ §10: for `posix_spawn` the
  synchronous `ENOENT` return is the Darwin/libuv-expected surface, probe
  §1.3 pattern; for `execve` −1/`errno`).

This is the 17 route-B fix (`bin/npm` → `#!/usr/bin/env node` →
bottle `node`): with `PATH` containing the bottle `bin/` (or a `node`
shim dir, §8.3), an in-guest `spawnSync($NPM, ['--version'])` and a
`tl`-mediated shell exec of `bin/npm` both land in nested `tl` running
bottle Node on `npm-cli.js`. Host-shell `$B/bin/npm` *without* `tl`
involved still depends on the §8.3 shim — the kernel there is not ours.

### 8.3 Escaped host children: the shim tier (explicit limitation)

Scripts with host interpreters (`#!/bin/sh`, `#!/bin/bash`, host
`python3` scripts) and all `system()`/build-tool children run *outside*
`tl`; their inner execs of arm64 binaries fail in the host kernel exactly
as 17 §5.2 describes. No `tl` interceptor can see them. Supported answer,
in descending order of preference:

1. Documented manual PATH shim dir (17 §5.3.1) for the known tool
   (`node` shim → `exec tl-run <bottle-node> "$@"`). Works because fds/
   cwd/env inherit naturally through the shim's exec. This is the
   supported route for `make`-driven and shell-driven arm64 tools.
2. `tl`-assisted variant (stretch, only if 1 proves painful in M4):
   when the interceptor passes a *script with a host interpreter* through
   natively, optionally prepend a `tl`-generated shimdir to the child
   envp's `PATH` (opt-in `TL_EMBED_SHIM_PATH=1`). Shims are generic
   two-line scripts per *name* that `exec tl-run` on a same-named file in
   a configured guest bin dir (`TL_GUEST_BIN`). Observable `PATH`
   mutation ⇒ opt-in only, echo the shim into `TL_TRACE_IMPORTS`.
3. Rewriting shell script *contents* to substitute commands: rejected
   (unsafe, unbounded).

State this limitation in user-facing terms at the end: “`tl` makes
in-guest spawn transparent; host shells and build tools need the shim
dir on `PATH`.”

### 8.4 Loop guards and kill switch

- **Self-respawn guard.** If the resolved target `realpath` equals
  `g_host_tl_path`: inspect argv — if `argv[1]` exists and classifies
  `ARM64`, this is an explicit `tl-run <arm64>` invocation ⇒ native
  pass-through (correct and needed). Otherwise (`argv` looks like guest
  program args, e.g. `-e …`) this is the §2 execPath bug respawning `tl`
  as the payload ⇒ fail `ENOEXEC` + loud trace, never loop. (Post-§2 fix
  this should be unreachable from `process.execPath` spawns; the guard is
  for stale shims/caches.)
- **Depth cap.** `TL_NEST_DEPTH` (§2.5) incremented on every nested-`tl`
  exec (spawn and in-place alike); scripts' interpreter recursion (§5)
  counts against the same budget via the argv construction depth. Cap 32
  ⇒ `ELOOP` + trace.
- **Kill switch.** `TL_NO_SPAWN=1` in the guest-spawn env ⇒ all
  interceptors fail `ENOSYS` (spawn lanes) / −1 `ENOSYS` (exec lanes);
  `fork`-continue still allowed (it creates no new image). Default off —
  `tl` already runs the guest binary unsandboxed (README safety note);
  the switch exists for embedders who want the old failure surface back
  without rebuilding. Propagates to nested `tl` (§2.5).

---

## 9. Milestones and probes

Variables as in 17 §7 (`B`, `N=$B/bin/node`, `NPM=…/npm-cli.js`). Interpreter
slowdown applies per nested process; allow generous timeouts — a hang is a
failure, a slow pass is not. Record nested-spawn wall time at P2 (feeds the
O4 revisit condition, §4).

### 9.1 Reproduction of §1 (pre-fix baselines, re-runnable)

```sh
# C probe printing argv0/_NSGetExecutablePath/_dyld_get_image_name(0)/proc_pidpath(self);
# build host + arm64, symlink both, invoke each way → §1.1/§1.2 tables.
clang -arch x86_64 -o probe probe.c
clang -target arm64-apple-macosx13.0 -o arm64probe probe.c
ln -sf arm64probe arm64-link
./tl-run ./arm64-link            # today: NSGet/dyld = host tl-run path, count=44
TL_TRACE_IMPORTS=1 ./tl-run ./arm64probe   # shows generic-call fallthrough for dyld fns

# C spawn probe: posix_spawn(arm64) + fork/execv(arm64) + waitpid
./tl-run ./arm64spawn ./arm64probe  # today: r=86 EBADARCH; forkexec exit 127
```

### 9.2 Acceptance ladder (each gate presupposes the previous)

| Gate | Command (guest unless noted) | Expected | Proves |
|---|---|---|---|
| **P0** execPath (17 M2b, extended) | `tl-run $N -p 'process.execPath'` with `$N` invoked (a) directly, (b) via symlink `bin2/node → $N`, (c) relatively `./bin/node` | (a)(c) absolutized bottle `bin/node`; (b) symlink-preserving `bin2/node` if libuv uses `_NSGetExecutablePath` (expected per §2.1) — pin whichever the pinned libuv does, traced via `TL_TRACE_IMPORTS` import lines; additionally C probe §9.1 under `tl` now prints guest paths per §2.4 table (NSGet symlink form, dyld/proc resolved form, count=1) | E1–E3, §2.4 fixes |
| **P1** posix_spawn lane | §9.1 spawn probe (C guest) under `tl` | `posix_spawn r=0`, child output visible, `wait` status exited/0; fork+exec branch likewise 0 | §6.1+§6.2+§6.3 composition, §5 classifier |
| **P2** Node spawnSync(execPath) (17 M4) | `tl-run $N -e 'const{spawnSync}=require("child_process");const r=spawnSync(process.execPath,["-e","console.log(2)"],{encoding:"utf8"});process.stdout.write(r.stdout);console.error(r.error\|\|r.status)'` | stdout `2\n`, status 0 | execPath→spawn end-to-end (the §5.2 compounding bug, closed); record wall time |
| **P3** argv0 fidelity | C guest: `execve(arm64probe, ["custom-name", …])` after `fork`; and Node `spawnSync()` of the probe with custom argv0 if the pinned Node supports the option | probe prints `argv0=custom-name`; execPath APIs unaffected (§2.1) | §2.5 channel, in-place exec pid preservation (probe also prints `getpid()` pre/post at fork point) |
| **P4** shebang (17 route B) | (i) in-guest `spawnSync($NPM,["--version"],{encoding:"utf8",env:{…process.env,PATH:"$B/bin:"+process.env.PATH}})`; (ii) `tl-run $B/bin/npm --version`; (iii) host shell `$B/bin/npm --version` with §8.3 shim `node` on `PATH` | all print exact npm version, exit 0; (i) must pass *without* shim (interceptor env-branch §8.2.1), (iii) is the shim-tier definition of done | §8.1/§8.2 incl. env lookup under spawn-envp `PATH` |
| **P5** fork-continue | C guest: `fork()` → child prints + `_exit(3)`, parent prints pid relations + `waitpid` status 3; repeat after libuv loop-init guest (Node `-e` with `uv_loop` init then `child_process.fork` of a trivial module) | child/parent lines both appear once; IPC `fork` child answers a `process.send` ping | §6.3 + §7 atfork replay (libuv/OpenSSL handlers survive a real fork) |
| **P6** host pass-through & errors | Node `spawnSync` of: `/usr/bin/true` (0), `/nonexistent` (synchronous `ENOENT` error event, no hang), `echo hi` via `PATH`, an i386 Mach-O (EBADARCH surface per §10), a text file without `#!` via `spawn` and via C `execvp` (shell-fallback divergence §6.2), CRLF-`#!` script (`ENOENT`), script chain depth >8 (`ELOOP`) | per §10 table; any *hang* instead of an error event is an automatic fail | §5 errno parity, §8.1 edge rules, guard rails |
| **P7** fat binary | `lipo` a fat x86_64+arm64 probe (prints `hw.machine` via `sysctlbyname`); spawn it from arm64 guest | runs arm64 slice: prints `arm64` (the `tl` sysctl fake), not `x86_64` | §5 fat preference |

17's M4 items beyond spawn (`Worker` probe, `npm --versions`,
`config get prefix`) remain that doc's gates; P4(ii) is the useful overlap
here (`config get prefix` will also finally exercise §2.1's derivation
against the bottle's builtin-`npmrc` override — expect the npmrc value, per
17 §6 row 3, and treat a *different* output as a §2 regression signal, not
an npm result).

---

## 10. Error surface (return-value contract)

| Condition | `posix_spawn{,p}` | `execve` family | `fork` |
|---|---|---|---|
| Target missing | return `ENOENT` | −1, `errno=ENOENT` | — |
| Found in PATH search, never executable | return `EACCES` | −1, `errno=EACCES` | — |
| Not a directory component / is a directory | `ENOTDIR` / `EACCES` | same via errno | — |
| Mach-O, wrong arch only | return `EBADARCH` (86) | −1, `errno=EBADARCH` | — |
| Non-Mach-O, non-`#!` | return `ENOEXEC` | −1 `ENOEXEC` (`execvp*`: shell fallback instead, §6.2) | — |
| `#!` interpreter missing / relative | `ENOENT` / `ENOEXEC` | same via errno | — |
| Symlink loop / depth cap | `ELOOP` | −1 `ELOOP` | — |
| `TL_NO_SPAWN=1` | `ENOSYS` | −1 `ENOSYS` | fork-continue unaffected |
| arm64 Mach-O classified, nested `tl` load fails (truncated/corrupt deps) | child exits 126, stderr carries nested `tl-run:` line — parent sees *exit status*, not spawn error (accepted divergence, §5; native dyld failure is likewise a post-exec exit) | same (in-place: process *becomes* the failing nested `tl`, exit 126 — correct-ish: the exec succeeded, the image is bad) | — |
| setuid/setgid spawn requested | `EPERM` + trace (§6.1) | n/a (guest already same-uid) | — |
| host `fork()` fails | (spawn return `EAGAIN`/`ENOMEM`) | — | −1, `errno` set |

errno is host `errno` (same process/thread reality as today, `agents-node/18` §4.2); interceptors must set it *after* the last internal libc call before returning to guest code.

---

## 11. Work list for the integrator (ordered; this doc writes no code)

1. **Phase 0 — execPath (§2).** `src/tl.c`: two-form storage + capture
   timing in `run_mode`; underscore-normalized dyld-family dispatch serving
   per-API forms; `dyld_image_count` clamp; `proc_pidpath` errno fix;
   `g_host_tl_path` + `TL_GUEST_ARGV0`/`TL_NEST_DEPTH` consume-and-scrub.
   Gate: P0 + §9.1 probe tables flip to guest values.
2. **Phase 1 — classifier (§5)** in `src/tl.c` (head-inspection only; reuse
   `src/macho.h` shapes). Gate: unit-by-probe via P6 conditions that don't
   need spawn yet (classifier is exercised through phase 2/3 traces).
3. **Phase 2 — `posix_spawn{,p}` lane (§6.1)** incl. actions/attr parsing
   with `ENOSYS`-loud fallback and child lock-reset. Gate: P1 (posix half),
   P2, P6 spawn rows.
4. **Phase 3 — `execve` family (§6.2)** in-place exec + CLOEXEC audit of
   `tl`-owned fds; `svc_emulate` exec case (§6.5). Gate: P1 (fork/exec
   half), P3, P7.
5. **Phase 4 — shebang/`env` rewrite (§8.1–§8.2)** on top of phases 2–3
   (spawn lane first, since P4(i) is in-guest). Gate: P4(i)(ii), P6 script rows.
6. **Phase 5 — guest `fork`/`vfork` (§6.3) gated on §7 atfork recording**
   (coordinate with the `pthread_atfork` intercept owner per
   `agents-node/03` §6.2/`05`). Gate: P5.
7. **Phase 6 — shim tier docs/tooling (§8.3)**: document the manual shim;
   `TL_EMBED_SHIM_PATH` only on evidence from P4(iii) pain. Gate: P4(iii).

New guest probes belong in `tests-src/` following the existing pattern
(probe sources in §9.1 are the starting points); `make test` extension is
the integrator's call, not this spec's.

## 12. Non-goals and open questions

Non-goals: execs by escaped host processes beyond the §8.3 shim tier;
rewriting `/bin/sh` script contents; O4 in-process exec; serving dep
entries in the dyld image table (§2.4.3 stretch only); setuid/setgid
spawn semantics (denied, §6.1); Windows-style `PATHEXT` resolution
(Darwin `PATH` search only); sandboxing spawned guests beyond
`TL_NO_SPAWN` (spawned arm64 code is as trusted as the guest itself —
README safety note covers the whole tree).

Open questions to resolve by probe during implementation (each is stated
inline where it bites): exact pinned libuv `uv_exepath` API (P0 trace);
Darwin `posix_spawnp` `ENOEXEC` shell fallback (P6); kernel `#!` line
length and interpreter-chain depth on the target macOS (P6); whether the
host SDK `posix_spawn` actions layout is stable enough to parse or the
§6.1 trampoline fallback is needed (phase-2 spike, timeboxed).

---

## References

- `agents-node/17-npm-cli.md` — §5 (spawn failure analysis, bring-up options),
  §6-G1 (execPath fake requirement; §2.3 here refines its string policy),
  §7 M2b/M4 probes (adopted/extended in §9), §8 G1/G2 work items (phases 0/2–4 here).
- `agents-node/18-node-syscalls.md` §4.3 — `_NSGetExecutablePath`/
  `proc_pidpath`/`_dyld_*` emulation table (naming bug §2.4.1 is new evidence).
- `agents-node/06-v8-startup.md` §1 — fake dyld APIs at startup load-order.
- `agents-node/03-libuv-init.md` §6.2 — `pthread_atfork` bomb (§7 prerequisite).
- `agents-node/13-signals.md` §6 — fork/exec signal-state rules (§6.1/§6.3).
- `agents/13-cli.md` §2 — `tl-run` argv/env contract (§2.5 extends it for nested exec).
- `src/tl.c` — `host_call_dispatch` dyld cases, `run_mode` path capture,
  `svc_emulate`, `pthread_create` intercept (patterns reused in §6).
