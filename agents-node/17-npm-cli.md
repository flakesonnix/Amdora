# 17 — npm CLI startup: what `npm-cli.js` needs from Node beyond `node --version`

Status: **Design / bring-up spec**. Assumption: the arm64 Homebrew `node`
bottle binary and its guest dylib dependencies already load and run under
`tl` (the subject of the sibling `agents-node/` docs). This doc covers only
the next step: running the npm bundled in that bottle far enough to answer
`npm --version`, i.e. what Node must provide *at startup*, where the sharp
edges under `tl` are, and the minimal milestone ladder to prove it.

Out of scope: any real npm command (`install`, `exec`, `run-script`, …),
network/registry access, tarball extraction, lifecycle scripts. Those load
entire extra subsystems (arborist, pacote, fetch) that `--version`
deliberately never touches (see §2, early-exit point).

## 1. Bottle layout and the one supported invocation

Homebrew's `node` formula (current: Node v26.x + npm 11.21.x resource; the
exact versions don't matter to this design — read them from the bottle)
installs npm **twice**, and both copies enter through the same file:

| Path in formula prefix | What it is |
|---|---|
| `libexec/lib/node_modules/npm/` | npm installed during the build (`npm install -g --prefix=#{libexec}`), plus a generated `npmrc` containing `prefix = #{HOMEBREW_PREFIX}` |
| `bin/npm` → `libexec/lib/node_modules/npm/bin/npm-cli.js` | temporary symlink created at build time so `generate_completions_from_executable` can run |
| `$HOMEBREW_PREFIX/lib/node_modules/npm/` | `post_install` copy of the libexec tree |
| `$HOMEBREW_PREFIX/bin/npm` → `../lib/node_modules/npm/bin/npm-cli.js` | final symlink |

In a **raw extracted bottle tarball** (no `post_install` copy), the usable
entry is therefore:

```
<bottle>/libexec/lib/node_modules/npm/bin/npm-cli.js
<bottle>/libexec/lib/node_modules/npm/package.json     # "version": the string `npm --version` must print
<bottle>/libexec/lib/node_modules/npm/npmrc            # contains: prefix = <build-time HOMEBREW_PREFIX>
<bottle>/bin/node                                      # arm64 Mach-O (shared, links bottle deps)
<bottle>/bin/npm -> ../libexec/lib/node_modules/npm/bin/npm-cli.js   # shebang script, NOT a Mach-O
```

`npm-cli.js` itself is one line (npm ≥ 9; older bottles differ only in that
the file was larger — the chain below is the modern shape):

```js
#!/usr/bin/env node
require('../lib/cli.js')(process)
```

Three invocation routes exist, and only the first is the milestone route:

| Route | Form | Spawns before npm starts | Verdict under `tl` |
|---|---|---|---|
| **A. Direct (milestone)** | `tl-run <node> <…/npm-cli.js> --version` | 0 | ✅ Supported form. `tl-run` loads the Mach-O `node`; the script path is a plain argv to guest Node. |
| **B. Shebang symlink** | `tl-run <bottle>/bin/npm --version`, or host shell `<bottle>/bin/npm` | 1 (`/usr/bin/env node …`, by kernel) | ❌ `bin/npm` is text, not Mach-O — `tl-run` rejects it (126). Host-shell exec works only if `env` finds a *host* `node`, or fails `Bad CPU type`/`Exec format error` on the arm64 bottle `node` (§5). |
| **C. Upstream bash shim** | upstream `bin/npm` (bash) | 3, all `node`: `-p 'dirname(process.execPath)'`, `npm-prefix.js`, then `npm-cli.js` | ❌ Not what Homebrew installs (Homebrew replaces it with route B's symlink). Each spawn re-hits the §5 exec problem. Post-milestone stretch goal via a PATH shim (§5.3). |

**Decision:** the gate for this doc is route A only. Routes B/C are gated
separately after `npm --version` works (§7, M4).

## 2. Startup chain from `node npm-cli.js` to printing the version

Numbered, in execution order. Steps marked ⚠️ are where `tl` gaps bite.

1. **`tl-run` loads guest `node`.** Guest argv is `[<node path as typed>, <npm-cli.js>, --version]`;
   environment inherited; guest argv[0] is the path as typed (agents/13-cli).
2. **Node C++ bootstrap (before any JS).** V8 isolate creation, ICU,
   option parsing, event-loop (`uv_loop`) creation, threadpool spin-up,
   signal-handler installation (SIGINT/SIGHUP/SIGTERM via libuv signal
   handles; SIGPIPE ignored), `process` object construction:
   `argv`, `version`, `platform`, `arch`, `execPath`, `cwd()`,
   `stdout/stderr` handles (pipe/file/TTY detection via `uv_guess_handle`
   + `TIOCGETA`/`TIOCGWINSZ` ioctls). ⚠️ `process.execPath` comes from
   `uv_exepath()` → `_dyld_get_image_name(0)` on Darwin — under `tl` today
   that trampolines to the *host* image 0, i.e. the `tl-run` binary itself
   (§4, §6-G1). The builtin JS snapshot is deserialized and every
   `internalBinding(name)` in it is resolved against the C++ binding table
   compiled into the guest binary (§3).
3. **CommonJS loader loads the main script.** `fs.stat`/`readFileSync`,
   **realpath resolution of the main module** (default
   `--preserve-symlinks` off; §6), wrap-and-compile. The shebang line is
   discarded because the file is passed as an explicit script argument —
   no kernel `#!` handling is involved on route A.
4. **`lib/cli.js`** — `try { require('node:module').enableCompileCache() } catch {}`
   (Node ≥ 22.1; failure is swallowed by design), then
   `validateEngines(process, () => require(cliEntry))` which registers
   temporary `uncaughtException`/`unhandledRejection` handlers and lazily
   requires the entry.
5. **`lib/cli/entry.js`** — `process.title = 'npm'` ⚠️ (Darwin:
   `KERN_PROCTITLE` sysctl on the host process — visible host-side, harmless);
   `graceful-fs.gracefulify(require('node:fs'))` monkey-patches global `fs`
   (EMFILE retry queue, cached `process.cwd()` — §6.4) ⚠️; `semver`,
   `ExitHandler` (`process.on('exit'|'uncaughtException'|'unhandledRejection')`),
   `new Npm()`, `proc-log` wiring.
6. **`new Npm()`** — constructs `@npmcli/config` (definitions/shorthands/
   flatten only, no fs yet), `LogFile`, `Timers`, `Display` (constructor
   hooks `process.on('log'|'output'|'input')`, calls
   `stream._handle.setBlocking(true)` on TTYs ⚠️). Module top of
   `lib/npm.js` already did `pkg = require('../package.json')` — the
   version string is a static file read, no registry involved.
7. **`npm.load()` → `config.load()`** (the fs-heavy part — all via
   `fs/promises`, i.e. the libuv threadpool, §4):
   - `loadDefaults()`: `loadGlobalPrefix()` = `dirname(dirname(process.execPath))`
     (POSIX; `PREFIX`/`DESTDIR` env overrides), `loadHome()` = `$HOME`/`os.homedir()`;
     default `prefix` := that global prefix; `require(<npmPath>/package.json).version`.
   - `loadBuiltinConfig()`: `readFile(<npmPath>/npmrc)` — the Homebrew-generated
     file with `prefix = <build-time HOMEBREW_PREFIX>` (§6.3). **This overrides
     the execPath-derived prefix.**
   - `loadCLI()`: `nopt` parses argv — this is where `--version`/`-v` lands
     in the `cli` config layer.
   - `loadEnv()`: scans `npm_config_*`.
   - `loadProjectConfig()` → `loadLocalPrefix()`: `walkUp(cwd)` stat-ing
     `package.json`/`node_modules` in every ancestor (ENOENT expected), then
     `readFile(<localPrefix>/.npmrc)`.
   - `loadUserConfig()` / `loadGlobalConfig()`: `readFile(~/.npmrc)`,
     `readFile(<effective prefix>/etc/npmrc)`.
   - **Every one of these reads tolerates ENOENT** (`#loadObject` only logs
     non-ENOENT errors verbosely). A dangling builtin prefix is therefore
     *not* fatal for `--version`; it only changes which globalconfig path is
     (missing-)read. `setEnvs()` then exports `npm_config_global_prefix`,
     `npm_execpath = <npmPath>/bin/npm-cli.js`, `NODE = process.execPath`, `INIT_CWD`.
8. **Back in `Npm.#load()`:** `config.parsedArgv.remain`, `deref()` the command
   name (none for `--version`; it's a flag, not a command), then
   **`Display.load()`** ⚠️ — `await import('chalk')` + `import('supports-color')`:
   the ESM loader runs even on the `--version` path, plus TTY/colour
   detection (`isTTY`, `FORCE_COLOR`, `NO_COLOR`, `COLORTERM`).
9. **🚪 Early exit (the reason this milestone is small):**
   ```js
   if (this.config.get('version', 'cli')) {
     output.standard(this.version)      // ← prints "11.x.y\n" to stdout
     return { exec: false }
   }
   ```
   Everything after this point is **skipped** for `npm --version`: cache/log
   dir `mkdir`, `LogFile.load`, `Timers.load`, requiring the command class,
   and the `update-notifier` (which is only kicked off when `exec` is true).
   Consequently M3 (§7) needs **no network, no cache dir, no
   `child_process`, and no JS `Worker`** — but steps 2–8 above still need
   the full loader, async fs, timers, and threadpool.
10. **Exit.** `entry.js` sees `exec:false` → `exitHandler.exit()` → flush
    `stdout`/`stderr` with empty writes, then `process.exit(0)`. Node drains
    the loop, runs `process.on('exit')` handlers, and — if compile cache was
    enabled in step 4 — synchronously persists `.cache` files under
    `$TMPDIR/node-compile-cache/<ver>-arm64-<tag>/` ⚠️ (failures here are
    silent; see §4.3).

## 3. `process.binding` / internal modules

**npm userland does not call `process.binding()` on this path — and
`tl` does not implement it.** Facts that matter:

- Public `process.binding(name)` was deprecated in Node 11 and the
  long-standing bindings (`spawn_sync`, `fs`, …) were moved to
  `internalBinding(name)`, available only to Node's own bootstrap JS.
  Userland calls throw. Bundled deps in npm 11 confirm this:
  `graceful-fs@4.2.11` (patched onto `fs` in step 5) is pure JS over the
  public `fs` API — no `process.binding` anywhere in its current source.
- Node's **internal** JS (`lib/` inside the binary, serialized in the
  builtin snapshot) uses `internalBinding(...)` extensively. Those bindings
  are C++ functions *compiled into the guest `node` binary / libnode*; a
  binding lookup is a table lookup in guest code, not a Mach-O import.
  **Under `tl` there is nothing extra to stub**: correct execution of the
  guest binary automatically provides them. What `tl` must get right is
  only what those C++ functions call *outside* the binary: libuv (guest
  dylib in the bottle, itself trampolined to host libSystem), pthreads,
  and syscalls (§4).

Bindings exercised by `npm --version` (route A), grouped by consequence:

| Binding (`internalBinding('…')`) | Used at startup? | Needs from `tl` |
|---|---|---|
| `fs` (`FSReqCallback`, `statValues`, open/read/write, realpath) | ✅ everywhere: loader, config reads, compile cache | Host `open/stat/readlink/realpath` trampolines with correct `errno`; libuv threadpool (§4) |
| `uv` (loop, handles, `uv_cwd`, `uv_os_homedir`, `uv_exepath`, strerror, timers) | ✅ bootstrap + config | ⚠️ `uv_exepath`/`_dyld_get_image_name(0)` must be faked to the guest path (§6-G1) |
| `constants`, `buffer`, `util`, `errors`, `getOptions`, `url`, `string_decoder` | ✅ bootstrap | Pure guest code; no `tl` surface |
| `contextify`/`vm` | ✅ bootstrap (every module compile) | Guest V8; no `tl` surface |
| `async_hooks`, `timers`, `perf_hooks` | ✅ (`proc-log` timing, `setTimeout` in graceful-fs queue) | `hrtime`/`performance.now` via host `clock_gettime` trampoline |
| `stream_wrap`, `pipe_wrap`, `tty_wrap`, `process_wrap`, `signal_wrap`, `fs_event` | ✅ stdout/stderr, TTY ioctls, signal handles | Host fd/ioctl/`sigaction` trampolines; SIGPIPE must end up ignored (§4.4) |
| `worker` | ❌ not on `--version` path (§4.2) | Only for the post-milestone Worker gate |
| `spawn_sync` | ❌ not on `--version` path (route A spawns nothing) | Only for `child_process`, §5 |
| `crypto`, `zlib`, `http_parser`, `inspector`, `diagnostic_channel`, `cpu_profiler`, `icu` | ❌ lazy/not loaded for `--version` (ICU data is inside the guest dylib) | — |

Failure signature if this layer is broken is *not* a missing-import stub:
it's a guest-internal abort (`ERR_INVALID_ARG_VALUE: No such module` from a
binding lookup, or a V8/snapshot fatal) with a Node stack on stderr. With
`TL_TRACE_IMPORTS=1` the tell-tale is different — a flood of `[import-missing]`
stubs from *guest dylib* imports (libuv/libnode calling libSystem symbols
`tl` hasn't mapped), distinguishable from the binding table proper.

## 4. Threads: three different things, only two needed for `--version`

| Thread kind | Created by | Needed for `npm --version`? |
|---|---|---|
| **libuv threadpool** (default 4, `UV_THREADPOOL_SIZE`) | guest libuv, on first async fs/DNS/crypto work | ✅ **Yes.** `fs/promises` stat/readFile in `config.load()` (step 7) all dispatch here. |
| **V8 background threads** (compiler, GC scavenger/mark-compact) | guest V8 platform, at isolate creation | ✅ **Yes**, from `node -e 'console.log(1)'` onward, arguably even for `--version`. |
| **JS `worker_threads.Worker`** (second isolate + own loop) | `new Worker(...)` in user JS | ❌ **No.** Nothing on the route-A `--version` path constructs a `Worker`; `module.enableCompileCache()` persists **synchronously on the main thread at exit** (off-thread flush is a Node TODO, not current behaviour). |

What `tl` provides today (`src/tl.c`): `pthread_create/join/detach/self/equal/exit`
are intercepted; `pthread_create` **ignores `attr`** (host defaults used,
optional trace line only), the new guest thread runs `guest_thread_entry`
on a host pthread with a per-thread guest stack, and the value written to
`*thread` is the cast host `pthread_t`. Known gaps that this milestone
will stress (README "what doesn't work" + agents/09):

1. **`pthread_attr` contents ignored** — guest stack-size requests from
   V8/libuv are dropped. Host default stack (512 KiB–8 MiB depending on
   host pthread creation path) may be too small for deep interpreter
   recursion per guest frame; a guest stack overflow must not present as
   host stack exhaustion. Watch for host crashes with no guest PC.
2. **TLS keys/destructors** — `pthread_key_create` destructor callbacks
   are not yet run (README). V8 and libuv both cache per-thread state
   (isolate pointer, errno, loop pointer) in TLS; if a thread-exit
   destructor isn't invoked, state leaks rather than corrupts — usually
   survivable for short-lived `--version`, fatal eventually for Worker
   churn. **Guest `errno` must be per-thread** (guest TLS cell, sync at
   trampoline boundaries per agents/08 §29) or threadpool completions will
   clobber the main thread's `errno`.
3. **Signal mask inheritance & naming** — secondary threads must inherit
   the creator's mask; Node sets thread names via `pthread_setname_np`
   (Darwin, host-visible only — trampoline pass-through is fine).
4. **Guest `pthread_t` value is the host handle** — safe only while guest
   code treats it as opaque (libuv/V8 do). Never let guest code dereference
   it as a pointer; `tl` writes it into guest memory as an integer.

**Gate consequence:** M2 (`node -e 'console.log(1)'`) is the first milestone
that proves V8 threads; **M3 is the first that proves the libuv threadpool**
(async `fs.promises`). A hang at M3 with M2 green almost certainly means
threadpool completion never posts back to the main loop (uv_async pipe /
SIGCHLD-style wakeup), not an npm bug. Post-milestone Worker gate (§7-M4):
`node -e 'const {Worker}=require("worker_threads"); new Worker("console.log(1)",{eval:true}).on("exit",c=>console.log("exit",c))'`
— second isolate, per-thread V8 TLS, MessagePort pipes. Do not gate M3 on it.

Compile-cache footnote: `enableCompileCache()` (step 4) creates
`$TMPDIR/node-compile-cache/…` with mode 0777-ish `mkdirp` and writes cache
files at exit. On the `--version` path failures are swallowed
(`FAILED` status object ignored by npm), but a *hanging* mkdirp would hang
the milestone — hence `NODE_DISABLE_COMPILE_CACHE=1` for the first M3 run,
removed for the confirmation run (§7).

## 5. `child_process` and spawning shebang scripts

### 5.1 Why `--version` (route A) needs none of this

Route A spawns zero children (§2 step 9: update-notifier, command
execution, and lifecycle scripts are all past the early exit). This is a
deliberate property of the milestone: **do not let a `child_process`
failure block M1–M3.** Bisecting npm startup should never first encounter
`spawn`.

### 5.2 Why everything else needs it, and why it fails today

The moment any other route is used, spawning is unavoidable:

- **Route B (shebang):** kernel `execve(bin/npm)` → interprets
  `#!/usr/bin/env node` → host `/usr/bin/env` (x86_64) searches `PATH` →
  first `node` wins. If that's the bottle's arm64 `node`, the Intel host
  kernel refuses it (`Exec format error` / `Bad CPU type in executable`);
  if it's a stray host `node`, you silently test the wrong runtime. There
  is no `tl` involvement in either outcome — kernel shebang handling
  happens entirely host-side.
- **Route C (bash shim):** bash is host x86_64 running natively; its three
  `"$NODE_EXE" …` execs hit the same kernel refusal. `tl` never sees them.
- **Guest `child_process.spawn*`:** guest libuv `uv_spawn` →
  `posix_spawn`/`fork+exec` trampolined to the **host** kernel with the
  guest's argv strings. Targeting the arm64 bottle `node` (directly, or as
  the `env node` shebang interpreter) fails exactly as above.
  `spawnSync` goes through `internalBinding('spawn_sync')` → same
  `uv_spawn` core. (Historically `process.binding('spawn_sync')` — moved
  to `internalBinding` in Node 11; userland `spawn-wrap`-style tools that
  still call the public form break on modern Node regardless of `tl`.)

Compounding bug: even a *successful* host exec would be of the wrong image
unless `process.execPath` is correct — today it points at the host `tl`
binary (§6-G1), so `spawn(process.execPath, …)` respawns `tl` with Node
argv. Fix G1 before debugging any spawn failure.

### 5.3 Bring-up design (post-M3, pick one)

1. **PATH shim (simplest, covers routes B and C):** put a host shell script
   named `node` first on `PATH` for the test shell:
   ```sh
   #!/bin/sh
   exec /path/to/tl-run /path/to/bottle/bin/node "$@"
   ```
   Kernel shebang (`env node …`) and bash-shim execs then resolve to the
   shim, which re-enters `tl` with the guest binary. Caveat: the shim is a
   *new* `tl` process, so fds/cwd/env must be inherited naturally (they
   are, via normal exec inheritance) and `process.execPath` inside it must
   still be faked (G1) or nested spawns loop.
2. **`tl` exec interception (transparent, harder):** intercept
   `execve/execv(posix_spawn)` when bound from guest libuv/node:
   read the target file host-side; if arm64 Mach-O, fork a host child that
   `execve`s the host `tl-run` binary with `[tl-run, target, argv[1..]]`
   after applying cwd/fd/env actions; if `#!` script, parse the first line
   and rewrite `env node`-style interpreters to the same form; if host
   x86_64 binary, pass through. Parent guest code then waits via the host
   `waitpid` its libuv child-watcher already calls. This is the only form
   that makes `child_process.spawn(shebangScript)` in *user* code work,
   so it is required eventually — but it is not on the M1–M3 path.

First spawn probe (M4, after M3): both forms must print `2\n` and exit 0:
```sh
tl-run "$N" -e 'const {spawnSync}=require("child_process"); const r=spawnSync(process.execPath,["-e","console.log(2)"],{encoding:"utf8"}); process.stdout.write(r.stdout); console.error(r.error||r.status)'
tl-run "$N" -e 'const {spawnSync}=require("child_process"); const r=spawnSync("'$NPM'",["--version"],{encoding:"utf8"}); process.stdout.write(r.stdout)'   # shebang form; env must find the §5.3 shim `node`
```

## 6. `fs.realpath` of the npm prefix — four different paths, don't conflate them

"Realpath of the npm prefix" is not one operation in this startup; there
are four, with different derivations and different `tl` risks:

| # | Path | Derivation | Realpath'd? |
|---|---|---|---|
| 1 | **Main module / `__dirname` chain** | CJS loader resolves `npm-cli.js` → `../lib/cli.js` → … → `lib/npm.js`, whose `__dirname` gives `npmPath` (npm root). `bin/` symlinks (route B) are resolved here. | ✅ Loader realpaths the main module (and each require) unless `--preserve-symlinks{,-main}` / `NODE_OPTIONS` says otherwise. JS `fs.realpathSync` = `lstat`/`readlink` loop in guest JS; `realpathSync.native` = guest libuv → host `realpath(3)` trampoline. |
| 2 | **`process.execPath`** | `uv_exepath()` → `_dyld_get_image_name(0)` (Darwin libuv), cached at bootstrap. | ❌ Lexical as exec'd — *and wrong under `tl` today* (host `tl` image 0). See G1 below. |
| 3 | **`globalPrefix` / effective `prefix`** | `@npmcli/config`: `dirname(dirname(execPath))`, then **builtin `npmrc` (`prefix = <build-time HOMEBREW_PREFIX>`) overrides it**. No `realpath` call in current `@npmcli/config` — purely lexical `path.resolve/dirname/join`. | ❌ Lexical. Dangling prefix is tolerated (ENOENT reads, §2 step 7) but changes which `etc/npmrc` is probed; on the Intel test host `$HOMEBREW_PREFIX` may be the *x86_64* Brew prefix with a real `etc/npmrc`/`lib/node_modules/npm` — route C would then exec the host's npm JS. Route A is immune (it never re-reads prefix to find npm). |
| 4 | **`localPrefix` / `cwd`** | `walkUp(process.cwd())` stat-ing ancestors; `process.cwd()` = host `getcwd(3)` (kernel returns the *physical* path: `/tmp` → `/private/tmp`, symlinks resolved). | ✅ Physical by kernel construction. `graceful-fs` caches the first `cwd()` result and serves it until `chdir` — correct here (no chdir before `--version`). |

Consequences and test hygiene:

- **G1 (must fix for M2-probe/M4, cosmetic for M3):** fake the guest main
  image for `_dyld_get_image_name(0)` / `_dyld_get_image_header` /
  `proc_pidpath(getpid())` in `tl`'s wrapper table: return the guest
  executable path **as passed to `tl-run`, made absolute against cwd, not
  realpath'd** — mirroring what `execve`+dyld would report natively.
  Without this, `process.execPath` = host `…/bin/tl-run`, `globalPrefix`
  derivation (row 3) is garbage (currently masked by the builtin `npmrc`
  override), and every `spawn(process.execPath,…)` respawns `tl`.
  Probe (M2b): `tl-run "$N" -p 'process.execPath'` must print the bottle
  `bin/node` path.
- **Row 1 vs row 2 mismatch is normal:** `npmPath` (realpath'd, libexec…)
  and `execPath`-derived prefix (lexical) legitimately differ. npm only
  requires `npmPath/package.json` to exist (row 1) — it does, in the bottle.
- **Deterministic M3 environment:** run from an empty temp cwd (no
  `package.json`/`.npmrc` in any ancestor — note `/tmp` itself and `$HOME`
  must be clean), `HOME=<empty temp>`, no `PREFIX`/`DESTDIR`/`npm_config_*`
  leakage, `NODE_OPTIONS` unset (a stray `--preserve-symlinks-main` breaks
  row 1; a stray `--require` changes everything). Then every config read
  except the builtin `npmrc` is a tolerated ENOENT, and stdout is exactly
  the version line.
- **`fs.realpathSync` itself** must handle: symlinked dirs (`/tmp`→
  `/private/tmp`, Brew `opt/`→`Cellar/…` links if the bottle is staged
  through them), non-existent suffixes (→ `ENOENT` error object, not a
  crash — the JS loop distinguishes `ENOENT`/`ENOTDIR`/`ELOOP`), and
  pipes/sockets (loop breaks). Both implementations (guest-JS `lstat`
  loop and native host `realpath`) are exercised by the loader on every
  require, so M3 green implies both work at least for regular paths.

## 7. Minimal milestone ladder

Variables: `B` = extracted bottle root (the dir containing `bin/node`),
`N=$B/bin/node`, `NPM=$B/libexec/lib/node_modules/npm/bin/npm-cli.js`.
Expected npm version = `"version"` in `$B/libexec/lib/node_modules/npm/package.json`
(11.x for current bottles). Run from an empty temp cwd with empty `HOME`
(§6) for M3. Interpreter slowdown is ~10–50× (README) — allow generous
timeouts; a *hang* is a failure, a slow pass is not.

| Gate | Command | Expected | Proves (and what M3 still needs beyond it) |
|---|---|---|---|
| **M0** (precondition, static) | `./tl-info "$N"` | arm64 Mach-O, sane imports; `./tl-list-imports "$N"` reviewed for bottle dylibs (`libuv`, `openssl@4`, `icu4c@79`, …) resolvable under the extracted tree | Loader/deps groundwork (sibling docs). Not an npm statement. |
| **M1** | `./tl-run "$N" --version` | `v<major>.<minor>.<patch>` on stdout, exit 0 | Mach-O load + binds, V8/ICU init, compiled-in `process.version`. **Does not prove:** JS execution, event loop, fs, threads beyond isolate creation. `--version` can pass with all of those broken. |
| **M2** | `./tl-run "$N" -e 'console.log(1)'` | `1` on stdout, exit 0 | The prompt's `node -e console.log(1)`: JS parse/compile (V8 background threads), `[eval]` loader, `console`→`uv_write` to a pipe/file, microtask/timer drain, clean `process.exit`. |
| **M2b** (probes, run with M2) | `./tl-run "$N" -p 'process.execPath'`; `./tl-run "$N" -e 'const f=require("fs");console.log(f.realpathSync("."));console.log(f.readFileSync("'$NPM'","utf8").split("\n")[0])'` | execPath = bottle `bin/node` (fails until G1); realpath of `.` = physical cwd; first line = `#!/usr/bin/env node` | execPath faking (G1), sync fs + realpath loop (§6 row 1/4), script read. |
| **M3** ★ | `HOME=<empty> NODE_DISABLE_COMPILE_CACHE=1 ./tl-run "$N" "$NPM" --version` | stdout **exactly** `<npm version>\n`, exit 0, stderr empty, returns (does not hang) | Entire §2 chain: CJS+ESM loaders, graceful-fs patch, `config.load()` async fs on the **libuv threadpool**, `Display.load()` dynamic `import('chalk')`, TTY ioctls, early-exit flush. Then re-run **without** `NODE_DISABLE_COMPILE_CACHE` — must still pass and may populate `$TMPDIR/node-compile-cache/`. |
| **M4** (post-gate, §5) | shebang route B via PATH shim; `spawnSync` probes (§5.3); `Worker` eval probe (§4); `./tl-run "$N" "$NPM" --versions`; `./tl-run "$N" "$NPM" config get prefix` | shim `bin/npm --version` prints same line; spawn probes print `2`; `--versions` (full command path, incl. update-notifier kick-off + forced `process.exit` flush) exits 0; `config get prefix` prints the builtin-`npmrc` prefix | `child_process`/shebang exec (§5), JS Worker (§4), real command loading past the early exit. Explicitly **not** required for M3. |

Bisect kit if M3 fails with M2 green (each step adds exactly one §2 layer;
run with `TL_TRACE_IMPORTS=1`, stderr carries `[import-missing]` stubs):

```sh
./tl-run "$N" -e 'require("fs/promises").stat(".").then(()=>console.log("fs-async ok"))'        # threadpool completion (§4) — hang ⇒ here
./tl-run "$N" -e 'require("'$B'/libexec/lib/node_modules/npm/node_modules/graceful-fs").gracefulify(require("fs"));console.log("gfs ok")'  # step 5 (adjust subpath to bottle's bundled deps layout)
./tl-run "$N" -e 'import("chalk").then(()=>console.log("esm ok"))'                                 # Display.load ESM (§2 step 8)
./tl-run "$N" -e 'const C=require("'$B'/libexec/lib/node_modules/npm/node_modules/@npmcli/config");console.log("config ok")'  # step 7 module load (path varies by bottle)
./tl-run "$N" "$NPM" --version --loglevel=verbose                                                 # verbose config-load file trace on stderr
```

(Note: bundled-dep subpaths under `npm/node_modules/` are bottle-layout
details — confirm with `ls` against the actual extraction before use.)

## 8. `tl` work list implied by this doc (for the integrator)

- **G1 — Fake guest main image** (`_dyld_get_image_name(0)`, image header/
  name by index, `proc_pidpath`): return absolute guest `node` path as
  typed. Blocks M2b and all of §5; M3 alone survives it only because the
  builtin `npmrc` masks the broken prefix derivation. (§6)
- **G2 — Exec interception or PATH shim** for `posix_spawn`/`execve` of
  arm64 Mach-O and `#!` scripts. Blocks route B/C and guest
  `child_process`. Not needed for M1–M3 route A. (§5.3)
- **G3 — Thread hardening:** honour `pthread_attr` stack size at least
  coarsely (clamp to a sane floor/ceiling), per-thread guest `errno`
  sync, TLS key destructors, signal-mask inheritance. M2/M3 will surface
  violations as hangs/crashes; Worker gate (M4) needs all of it. (§4,
  agents/09)
- **G4 — TTY/signal surface:** `TIOCGWINSZ` + `setBlocking` on
  stdout/stderr, SIGPIPE ignored host-side so closed-pipe writes surface
  as `EPIPE` to guest code, `process.title` sysctl pass-through. (§2)
- **G5 — Test hygiene, not a `tl` bug:** builtin `npmrc` prefix is a
  dangling build-machine path in any extracted bottle; keep M3's cwd/HOME
  empty and `NODE_OPTIONS`/`npm_config_*` clean, and never judge M3 by
  `config get prefix` output (that's M4). (§6)

## 9. References

- npm CLI (branch `latest`): `bin/npm-cli.js`, `bin/npm`, `bin/npm-prefix.js`,
  `lib/cli.js`, `lib/cli/entry.js`, `lib/cli/validate-engines.js`,
  `lib/cli/global-prefix.js`, `lib/cli/exit-handler.js`, `lib/npm.js`
  (early `--version` exit in `#load()`), `lib/utils/display.js`
  (`Display.load()` dynamic ESM imports).
- `@npmcli/config@10` (`lib/index.js`, `lib/set-envs.js`): prefix
  derivation, builtin/project/user/global config load order, ENOENT
  tolerance, `walkUp` local-prefix search.
- Homebrew `node` formula: libexec npm install, `bin/npm` symlinks,
  generated `prefix = #{HOMEBREW_PREFIX}` in libexec `npmrc`,
  `post_install` copy to `$HOMEBREW_PREFIX/lib/node_modules/npm`.
- Node.js docs/PRs: `module.enableCompileCache()` (v22.1+, synchronous
  persist at exit, `NODE_DISABLE_COMPILE_CACHE=1`,
  `$TMPDIR/node-compile-cache`); `process.binding` → `internalBinding`
  migration (Node 11 semver-major, incl. `spawn_sync`).
- This repo: `README.md` (loader status, unsupported list),
  `agents/08-libsystem-syscalls.md` (errno/trampoline tiers),
  `agents/09-threads-signals.md` (TLS/thread model), `agents/13-cli.md`
  (`tl-run` argv/env contract), `src/tl.c` (`pthread_create` intercept).
