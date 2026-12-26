# 27 — OpenSSL provider loading under `tl`: built-in `default`, guest `legacy`, config path translation

| | |
|---|---|
| Agent | 27/50 — `agents-next`, OpenSSL provider loading under `tl` |
| Scope | Provider activation for a guest-interpreted Homebrew `openssl@4` libcrypto (Model A, `agents-node/05-openssl-init.md` §1.3): (1) the statically-linked built-in `default` provider — what `tl` must *not* do to it; (2) external providers (`legacy.dylib`, any other `ossl-modules/*.dylib`) loaded by guest libcrypto via its `_dlopen` import, through the guest-`dlopen` intercept specified by agent 21; (3) translation of compiled-in config/cert paths (`/opt/homebrew/etc/openssl@4/…` on an Intel host) in the file-open host-call path |
| Inputs | `agents-node/05-openssl-init.md` §1–§4, §6–§8 (hereafter **node05**; init lifecycle, `pthread_once`, and the Model A/B decision are node05's, not re-specified here); current `src/tl.c` (anchors in §6 — line numbers drift, quoted behaviour does not); agent 21's guest-`dlopen` intercept (contract in §3.1 — this doc does not re-specify general guest `dlopen`) |
| Output | The provider rules (§2–§4), the path-translation tables (§4–§5), the `tl` change list (§7), and acceptance tests (§8). No code in this doc except illustrative fragments. |

**Verdict up front**

1. **The `default` provider needs nothing from `tl` and must be left
   alone.** It is statically linked into guest libcrypto, activated
   implicitly on first fetch or explicitly by a `[provider_sect]`
   entry, and never touches `dlopen` or the filesystem (node05 §4.1,
   probe-verified there). The only `tl` obligation is negative:
   never route its activation through the provider-`dlopen` path,
   and never let a missing/translated-away module directory break
   it (`OPENSSL_MODULES=/nonexistent` must still fetch SHA-256).
2. **External providers are the whole job, and they are guest code.**
   `legacy.dylib` (Mach-O `MH_BUNDLE`, exports `_OSSL_provider_init`,
   imports its algorithms back from libcrypto) must be mapped,
   bound, and initialized by `tl` as an arm64 guest image, then
   entered via a handle-aware `dlsym`. Loading the host's x86_64
   `legacy.dylib` — which *exists* on this host at
   `/usr/local/Cellar/openssl@4/4.1.1/lib/ossl-modules/` — is the
   one forbidden shortcut: its dispatch callbacks would call guest
   function pointers as x86_64 (node05 §4.2, the no-mixing rule).
3. **Config paths and provider paths need opposite translations.**
   Config/cert *contents* are arch-independent, so
   `/opt/homebrew/etc/openssl@4/openssl.cnf` is rewritten to the
   host brew prefix's copy. Provider *binaries* are arch-specific,
   so `/opt/homebrew/Cellar/…/ossl-modules/legacy.dylib` is rewired
   to the arm64 file in the bottle tree (preferably as the sibling
   of the already-loaded guest libcrypto), **never** to the
   `/usr/local/…` host file. One helper must not be reused for both.
4. **Everything keys off Model A.** If guest libcrypto was loaded
   and interpreted, provider loads are guest-only and config
   translation is on. If node05's Model B (host libcrypto fallback)
   was chosen instead, this entire spec stands down (§2.3).

---

## 1. Ground facts

Bottle layout and compiled-in paths (node05 §1.1, re-probed here on
this Intel x86_64 host; arm64 bottle is the same source with
`/opt/homebrew` prefixes):

```
/opt/homebrew/opt/openssl@4/lib/libcrypto.4.dylib
                 lib/libssl.4.dylib
                 lib/ossl-modules/legacy.dylib      ← only external provider module
                 etc/openssl@4/openssl.cnf          (+ cert.pem, certs/, misc/, …)

OPENSSLDIR  (arm64 bottle): "/opt/homebrew/etc/openssl@4"
MODULESDIR  (arm64 bottle): "/opt/homebrew/Cellar/openssl@4/<ver>/lib/ossl-modules"
OPENSSLDIR  (this host):    "/usr/local/etc/openssl@4"          (exists, verified)
MODULESDIR  (this host):    "/usr/local/Cellar/openssl@4/4.1.1/lib/ossl-modules"
```

Host facts verified for this doc (all commands run, this machine):

- `/opt/homebrew` **does not exist at all** on this host — every
  compiled-in arm64 path is dangling until `tl` translates or
  resolves it. `/usr/local/etc/openssl@4/{openssl.cnf,cert.pem,
  certs/,misc/}` and the host `legacy.dylib` do exist.
- `openssl version -m` (host binary): `OPENSSLDIR`/`MODULESDIR`
  as above.
- `file legacy.dylib` → `Mach-O 64-bit bundle x86_64`; `otool -hv`
  → filetype `BUNDLE`, `TWOLEVEL`. Guest counterpart is an arm64
  bundle. (`tl`'s loader does not check `filetype` — grep finds no
  `MH_BUNDLE`/`MH_DYLIB` test in `src/tl.c` — so a bundle loads
  through `dep_phase1` provided agent 21 does not add a DYLIB-only
  gate; §3.2 requirement R2.)
- `nm` on the host `legacy.dylib`: exports `_OSSL_provider_init`;
  imports `_BF_*`, `_CAST_*`, `_DES_*`, … `(from libcrypto)`.
  `nm` on libcrypto: exports `_OSSL_PROVIDER_load`, imports
  `_dlopen`, `_dlsym`. I.e. the load chain is entirely inside
  guest code except for the final `dlopen`/`dlsym` imports.
- Stock `openssl.cnf`: `config_diagnostics = 1`, `[provider_sect]`
  lists only `default = default_sect` (`# activate = 1` commented);
  `legacy` and `fips` are commented/absent. Consequence (§2.2):
  translating the config file does **not** load `legacy` — nothing
  in the stock bottle configuration asks for it.

Guest-side entry points that reach a provider load (all guest
libcrypto code, node05 §2–§4, §6):

| Trigger | When | Reaches `dlopen`? |
|---|---|---|
| Implicit activation on first algorithm fetch, no provider explicitly loaded | e.g. first `EVP_MD_fetch` | No — built-in `default` (§2.1) |
| `[provider_sect] default = default_sect` in a loaded config | inside the `OPENSSL_init_crypto` once-body (node05 §2.3 step 4) | No — built-in `default` (§2.1) |
| `[provider_sect] legacy = legacy_sect`, or explicit `module = …` config pointing at a `.dylib` | config load, same once-body | Yes — `$MODULESDIR/legacy.dylib` (§3) |
| `OSSL_PROVIDER_load(ctx, "legacy", NULL)` / `OSSL_PROVIDER_load_ex` from the guest app | any time after init | Yes — `$MODULESDIR/legacy.dylib` (§3) |
| `OSSL_PROVIDER_load(ctx, "default", …)` | any time | No — built-in `default` (§2.1) |

## 2. The built-in `default` provider: do nothing, break nothing

### 2.1 Why it works today (Model A)

In OpenSSL 3+/4 the `default` provider's implementations are
statically linked into `libcrypto.4.dylib`. Activation — implicit
on first fetch, explicit via config, or via
`OSSL_PROVIDER_load("default")` — is pure guest code over guest
data structures: no file open, no `dlopen`, no `dlsym`. Under
interpreted guest libcrypto none of it crosses into host code, so
it works in `tl` today (node05 §4.1, §8 probes:
`EVP_MD_fetch(NULL,"SHA256",NULL)` succeeds with
`NO_LOAD_CONFIG`, with a missing config, and with
`OPENSSL_MODULES=/nonexistent`).

### 2.2 Requirements on `tl` (negative, but load-bearing)

- **D1. No interception of `default`.** The §3 classifier must not
  treat the string `"default"` (or a config `[provider_sect]`
  entry naming it) as a module to find on disk. In practice this
  is automatic — libcrypto never issues a `dlopen` for `default` —
  but acceptance test T1 (§8) pins it: the trace must show zero
  provider-`dlopen` activity for default-provider fetches.
- **D2. A bogus modules directory must not degrade `default`.**
  If `OPENSSL_MODULES=/nonexistent` (or the modules dir was
  translated/resolved to nothing), default algorithms keep
  fetching. This falls out of guest code's own logic *provided*
  `tl` does not turn a failed *legacy* `dlopen` into a fatal
  (exit 126) — failure must come back as `NULL` + `dlerror` so
  libcrypto queues its OpenSSL error and carries on (§3.4).
- **D3. Config translation must not change `default` policy.**
  The translated stock cnf names `default` with activation
  commented out (implicit activation). `tl` rewrites the *path*,
  never the *contents* (§5.3). A user config that explicitly
  activates only `legacy` makes `default` unavailable — that is
  the guest's pinned policy taking effect, correctly.
- **D4. `provider_sect` present ≠ provider loaded.** With the
  stock cnf, `OSSL_PROVIDER_available("legacy")` is `0` until an
  explicit load. Acceptance tests must not expect config
  translation alone to enable legacy algorithms (MD4 etc.).

### 2.3 Model B stand-down

If libcrypto was *not* guest-loaded and imports fell back to the
host x86_64 libcrypto (node05 Model B), then host providers,
host `OPENSSLDIR`/`MODULESDIR`, and host `dlopen` are all mutually
consistent and **correct**, and this spec's intercepts must not
fire. `tl` needs the explicit model flag node05 §7.1 already
calls for (set at load: `libcrypto*.dylib` resolved via
`find_guest_lib` → guest-model on). Provider spec keys off that
single flag, call it `g_openssl_guest_model`:

- flag on → §3 (guest provider load) + §5 (config translation);
- flag off → passthrough everywhere (today's behaviour), except
  node05 §3.3's Model-B `getenv` rewrite for a guest-pinned
  `OPENSSL_CONF=/opt/homebrew/…`, which is node05's item, not
  this one's.

Mixing is the only forbidden state (§4 of node05): guest
libcrypto + host provider, or host libcrypto + guest provider,
crashes in `OSSL_CORE_DISPATCH` callbacks. The flag exists to
make the mix unreachable, not to detect it after the fact.

## 3. External providers (`legacy` and friends): guest `dlopen`

### 3.1 The chain, and where `tl` cuts in

```
guest app / config load
  → guest libcrypto: OSSL_PROVIDER_load / config [provider_sect]
  → guest libcrypto constructs "$MODULESDIR/legacy.dylib"
      ($OPENSSL_MODULES env if set, else compiled-in MODULESDIR — node05 §3.1)
  → guest import _dlopen(path, RTLD_NOW|…)          ◀── agent 21 intercept
  → guest import _dlsym(handle, "OSSL_provider_init") ◀── agent 21, handle-aware
  → guest libcrypto calls OSSL_provider_init(handle, in, …
```

`tl` today: `host_call_dispatch` intercepts `dlsym` only
(`src/tl.c:1169–1174`), and that intercept **ignores its handle
argument**, resolving by name in the global first-wins guest
table (`resolve_symbol`, `src/tl.c:202–251` →
`guest_sym_lookup`). There is no `dlopen`/`dlclose`/`dlerror`
intercept at all, so a guest provider `dlopen` host-calls through
to host dyld with the literal guest path — on this host,
`/opt/homebrew/Cellar/…/legacy.dylib` does not exist, and if the
path were "helpfully" pointed at the `/usr/local/…` copy, host
dyld would load x86_64 code whose callbacks into guest dispatch
tables are the §2.3 crash. Node05 §4.2–§4.3 specified the fix
shape; agent 21 owns the general mechanism. This section is the
OpenSSL-specific contract agent 21's intercept must satisfy for
provider modules to work.

**Contract required from agent 21** (the minimal subset; if
agent 21's spec names differ, this list is the reconciliation
point):

| # | Requirement | Why OpenSSL needs it |
|---|---|---|
| C1 | Intercept `_dlopen` in `host_call_dispatch` before the generic host-call fallthrough, for paths resolving to an arm64 Mach-O. Return a stable opaque handle; same realpath ⇒ same handle, refcounted. | libcrypto passes the handle straight back to `dlsym`/`dlclose`; identity by realpath gives dyld's dedup |
| C2 | `dlsym(handle, name)` on a guest handle answers **from that image's exports only** (try `name` and `_name`); miss ⇒ `0` + `dlerror`. `RTLD_DEFAULT` keeps today's global behaviour; `RTLD_SELF` ⇒ the calling image (global lookup is an acceptable approximation, documented). | Two provider modules both export `_OSSL_provider_init`; today's global first-wins (`guest_sym_add`, `src/tl.c:183–197`) returns the wrong one. This is node05 §4.3 step 4, still unimplemented |
| C3 | The image's initializers (`__init_offsets` / `S_MOD_INIT_FUNC_POINTERS` / `LC_ROUTINES`, as harvested by `dep_phase2`) run **synchronously before `dlopen` returns**, exactly once per realpath per process, via `run_guest_fn2`/`run_guest_handler` (precedent: the `pthread_once` body at `src/tl.c:1024`, the `qsort` thunk at :911). | dyld semantics; libcrypto calls `dlsym` immediately after. Double-run is the agent-02 §3.2 registry-corruption hazard |
| C4 | `dlclose` on a guest handle: decrement refcount; at zero, run the image's `__cxa_finalize(dso)` through the existing filtered atexit drain (`src/tl.c:1085`, drain at :894–909), then **leak the mapping and exports** (never unmap). Return `0`. | Provider code pointers may outlive the unload in libcrypto's store; node05 §4.3 step 5. A later `dlopen` of the same path returns the same handle without re-running inits (documented divergence from dyld; OpenSSL tolerates a kept-loaded provider, and re-runs `OSSL_provider_init` itself on reload) |
| C5 | Failure (absent file, wrong arch, malformed, unbindable) ⇒ return `0`, set a `dlerror` string retrievable via intercepted `_dlerror` (cleared on read, per POSIX), **never** exit 126 or `host_stub`. | Provider failure must surface as an OpenSSL error queue entry (`OSSL_PROVIDER_load` → `NULL`), not a `tl` fatal (node05 §4.3 step 6, §2.2/D2 above) |
| C6 | Per-image export lists are retained per loaded image (not only the global `g_guest_syms` table), and late images are counted in `g_dep_images_count` consistently with the `dyld_image_count` intercept (`src/tl.c:968–971`). | C2 needs the per-image list (the global table is first-wins and lossy); image-count consistency avoids guest introspection seeing a handle whose image `dyld_image_name` denies exists |
| C7 | Loading is reentrant from within guest execution: the intercept runs on a guest thread, nested inside (e.g.) libcrypto's `CRYPTO_THREAD_run_once` config-load body, with the loader's global snapshot state (`LoaderSnap`, `src/tl.c:2480–2557`) saved/restored around `dep_phase1`/`dep_phase2`. | `dep_phase1`/`dep_phase2` already snapshot-juggle for load-time deps (`src/tl.c:2518–2557`); the dlopen-time path must do the same mid-interpretation. Nested `pthread_once` on the same thread is already depth-tracked (`tl_once_depth`, `src/tl.c:1013–1032`); cross-thread join-through-once deadlock is node05 §5.4's residual, out of scope here |

What agent 21 does **not** need for this spec: general guest
`dlopen` of arbitrary libraries, `RTLD_LOCAL` visibility rules
beyond C2, lazy binding modes, `dladdr`/`dlinfo`. Provider
modules are addressed only through their own handle.

### 3.2 OpenSSL-layer requirements on top of agent 21

- **R1 — Classify by path, load any provider name.** The guest-only
  rule (never host-`dlopen`, never arch-substitute) applies to
  every path matching `*/ossl-modules/*.dylib`, plus a bare
  module name resolved under the modules dir (§4.2 step b). It is
  **not** keyed to the literal name `legacy`: a `fips.dylib` or a
  user provider must get the identical treatment. Conversely a
  non-provider guest `dlopen` of an arm64 Mach-O goes through
  agent 21's general path (C1–C7 apply there too, by agent 21's
  design, not by this spec).
- **R2 — Accept `MH_BUNDLE`.** Gate on "arm64 slice present"
  (fat header with an arm64 member, or thin `CPU_TYPE_ARM64`),
  not on filetype `MH_DYLIB`. `legacy.dylib` is a bundle
  (§1). A file with no arm64 slice ⇒ C5 failure, even if an
  x86_64 file exists at a translated path (§4.2 is explicit).
- **R3 — Binds must land in guest libcrypto.** `legacy.dylib`
  links `libcrypto.4.dylib` (install name) and imports `_BF_*`,
  `_CRYPTO_malloc`, … from it. `dep_phase2`'s bind pass resolves
  via the global guest table first (`resolve_symbol`), which is
  correct *if* guest libcrypto's exports are already registered
  (they are, post-`load_guest_deps`) — but if any `OPENSSL_*` /
  `OSSL_*` / `CRYPTO_*` / `EVP_*` import of the provider image
  is unsatisfiable from guest symbols, the load must **fail**
  (C5), not fall through to host `dlsym`/`host_stub`. Mechanically:
  after `apply_image_binds` for a provider image in guest-model
  mode, any such import bound to a host address is a load error.
  This is node05 §7.1's explicit-model rule applied to the
  provider image; `libSystem` imports keep host-binding as usual.
- **R4 — Record the guest libcrypto's real home.** When
  `load_guest_deps` resolves `libcrypto*.dylib` as a guest dep
  (realpath at `src/tl.c:2622–2623`), stash the realpath (and
  its directory, call it `D`). §4.2 step (b) needs `D` to locate
  the version-matched provider sibling; `find_guest_lib`'s
  recursive basename search (`src/tl.c:2581–2606`, root derived
  at :2609) is the fallback, not the primary.
- **R5 — Inits run, then `OSSL_provider_init` is looked up, then
  guest libcrypto calls it.** Nothing provider-specific for `tl`
  beyond C2/C3: the `in`/`out` dispatch tables are guest memory
  holding guest function pointers throughout, which is exactly
  why the provider had to be guest code. Self-test
  (`OSSL_PROVIDER_self_test`) is thereafter ordinary guest
  execution over the provider's algorithms.

### 3.3 Sequence (legacy, Model A, config- or app-triggered)

1. Guest libcrypto (in the init once-body or an explicit
   `OSSL_PROVIDER_load`) calls `_dlopen("$MODULESDIR/legacy.dylib")`.
2. Agent-21 intercept (guarded by `g_openssl_guest_model` — §2.3):
   resolve the path per §4.2 → arm64 `legacy.dylib` in the bottle
   tree; arch-check (R2); dedup by realpath (C1).
3. `dep_phase1` maps it and registers exports (per-image list
   retained, C6); `dep_phase2` applies binds with R3 enforcement;
   run its initializers now (C3).
4. Return synthetic handle. Guest libcrypto `dlsym`s
   `OSSL_provider_init` → C2 answers from this image only.
5. Guest libcrypto calls the provider init with its core dispatch
   table; provider registers BF/CAST/DES/MD4/RC2/RC4/SEED/…
   implementations (whichever the bottle built). Fetches for
   legacy-only algorithms now succeed.
6. `OSSL_PROVIDER_unload` (refcount → 0) → guest `_dlclose` →
   C4 finalizes-and-leaks. Process continues; default provider
   unaffected throughout.

### 3.4 Failure shape

Every failure in steps 2–3 (file absent under all of §4.2's
steps, x86_64-only, bundle malformed, R3 bind failure) collapses
to: `dlopen` → `0`, `dlerror` set (C5). Libcrypto then returns
`NULL` from `OSSL_PROVIDER_load` with `ERR_R_PROVIDER_ALGORITHM`
queued; with `config_diagnostics = 1` a config-requested legacy
makes init report the error but — per node05 §3.2's probes —
config loading is best-effort and `OPENSSL_init_crypto` still
returns `1` in the missing-file cases. Either way: no `tl` exit,
no host code executed from the provider path, default-provider
algorithms unaffected (D2). Test T3 pins this.

## 4. Path resolution: two different rewrites, never confused

### 4.1 Config/cert paths (data files) — prefix-swap translation

Compiled-in or env-pinned paths under the *other* brew prefix do
not exist on this host (§1). Contents (cnf, PEM, certs hash
dir, `ct_log_list.cnf`, `misc/`) are arch-independent text/data,
so reading the host bottle's copies is semantically right
(version skew between guest libcrypto and host cnf is the
residual risk; both are 4.1.1 here, and the cnf format is stable
across 3.x/4.x — if versions ever diverge, a diagnostic-bearing
cnf fails loudly, which is the correct failure).

**Translation rule** (`tl_openssl_config_path(guest) → host | none`):

1. If `guest` exists on the host as-is (`access(F_OK) == 0`),
   no translation. (Real Apple-Silicon host running an arm64
   guest: identity. This also protects a user who created
   `/opt/homebrew` on an Intel box deliberately.)
2. Else, if `guest` is under `<other-brew>/etc/openssl@4/…` or
   `<other-brew>/opt/openssl@4/etc/openssl@4/…` — where
   `<other-brew>` is `/opt/homebrew` when the host prefix is
   `/usr/local` and vice versa — form
   `<host-brew>/etc/openssl@4/<rest>` (the `/opt/<formula>`
   segment is normalized away; the host's canonical copy lives
   under `<prefix>/etc/`). If that candidate exists, translate.
3. Else no translation: the host call proceeds with the literal
   path and fails exactly as it would natively (best-effort
   config: init still succeeds, node05 §3.2).

Host brew prefix is a compile-time property of `tl` itself
(`__x86_64__` → `/usr/local`, `__arm64__` → `/opt/homebrew`) —
never derived from the guest string. Scope is deliberately
only these two well-known shapes: `tl` does **not** become a
general Homebrew-prefix translator in this change (other trees
under `/opt/homebrew` — bin, include, other formulae — have
their own specs/agents).

| Guest path | Action |
|---|---|
| `/opt/homebrew/etc/openssl@4/openssl.cnf` (compiled-in default, `OPENSSL_CONF` unset) | Step 2 → `/usr/local/etc/openssl@4/openssl.cnf` on this host |
| `…/etc/openssl@4/cert.pem`, `…/certs/<hash>`, `…/private/…`, `…/ct_log_list.cnf` (`X509_get_default_cert_file/dir`, CT log, etc.) | Step 2, identically |
| `OPENSSL_CONF=/opt/homebrew/etc/openssl@4/openssl.cnf` (user pinned the arm64 path when launching `tl`) | Step 2 — reaches the same helper via `fopen`; no `getenv` intercept needed in Model A (§5.2) |
| `OPENSSL_CONF=/etc/ssl/openssl.cnf`, `/etc/ssl/cert.pem` (explicit guest choice) | **Never translate** — leave, and log once per run under `TL_TRACE_IMPORTS=1` (node05 §3.3 row 3). The host file is macOS's minimal req-only cnf: init succeeds silently, no providers from config, default algorithms still work. Divergence, not error; silently substituting the Homebrew cnf would override TLS/provider policy the user pinned |
| `OPENSSL_CONF=/nonexistent/…`, relative paths, `~`, `$ENV::` substitutions | Untouched. Missing config is best-effort (init returns 1, node05 §3.2); relative `.include` targets resolve against cwd exactly as natively (§5.1) |
| Anything else under `/opt/homebrew/…` (other formulae, `bin/`, …) | Untouched by this spec |

### 4.2 Provider paths (binaries) — locate the guest file, never swap arch

The guest `dlopen` argument is a *binary* path; step-2-style
prefix swapping to `/usr/local/Cellar/…` would select the host's
x86_64 bundle — the §2.3 crash. Resolution (in agent 21's
`dlopen`, provider-classified per R1) in order:

| Step | Candidate | Condition |
|---|---|---|
| (a) | The path as given | Exists and has an arm64 slice (R2) |
| (b) | `D/ossl-modules/<basename>` where `D` = directory of the loaded guest libcrypto (`lib/`, sibling layout of every bottle) | Exists and is arm64. **Version-matched by construction** — this is the primary path for the compiled-in `MODULESDIR` case, whose literal `/opt/homebrew/Cellar/…` string matches nothing on this host |
| (c) | Basename recursive search under the bottle root (the `find_guest_lib` machinery, `src/tl.c:2581–2606`; root as derived at :2609), parent directory named `ossl-modules` | Exists and is arm64 |
| (d) | — | Fail per C5. In particular: **do not** fall back to a same-basename file under the host brew prefix (x86_64), and do not host-`dlopen` anything |

Rules and edge cases:

- **Brew-prefix-shaped paths only get (b)/(c) rescue.** Rescue
  (steps b–c) fires when the requested path is under either
  known brew prefix (`/opt/homebrew/…` or `/usr/local/…`) — that
  is the signature of a compiled-in `MODULESDIR` (or an
  `OPENSSL_CONF`-sibling `OPENSSL_MODULES` pointing at the other
  prefix). If `OPENSSL_MODULES=/some/other/absent/dir`, step (a)
  fails and the load fails — node05's probe behaviour
  (`OPENSSL_MODULES=/nonexistent` ⇒ `legacy` load `NULL`,
  default fine) is preserved on purpose: an explicitly-bogus dir
  is a debugging choice, not a prefix mismatch. A user who sets
  `OPENSSL_MODULES=/opt/homebrew/…/ossl-modules` on this Intel
  host gets rescue via (b) — indistinguishable from the
  compiled-in case, and the desired outcome.
- **Config `module = <path>` directives** reach the same
  `dlopen`, so they resolve by this same table. A config naming
  an absolute host-arch path deliberately (Model B thinking) in
  Model A fails at R2 — correct: it cannot be executed.
- **Bare names** (`dlopen("legacy.dylib")`, no slash): try (b)
  with the name as basename. (OpenSSL itself always constructs
  the full `MODULESDIR` path before calling `dlopen`, so this
  is defensive only.)
- **Fat binaries** with both slices: step (a)/(b) arch check
  passes on the arm64 member; the loader's existing slice
  selection handles the rest. An x86_64-only file at step (a)
  does **not** fall through to host loading — it is a C5 failure
  for provider paths (R1), even though the same file would be a
  fine host `dlopen` target in Model B.

### 4.3 What is *not* translated

- File **contents** of translated configs/certs (§5.3).
- Env strings themselves: `OPENSSL_CONF`/`OPENSSL_MODULES`/
  `SSL_CERT_FILE` values pass through `getenv` untouched in
  Model A; translation happens at the `fopen`/`dlopen` callsite
  on the resulting path string. (Model B's `getenv` rewrite,
  node05 §3.3, is the exception that proves the rule — there the
  *host* libcrypto does the opens with its own compiled-in
  paths, so only the env strings need fixing.)
- Paths not matching §4.1's two shapes, including other-brew
  paths for other formulae, and `/etc/ssl/…` (§4.1 table).

## 5. Interception points in `tl`

### 5.1 Config/cert opens: rewrite the path argument, fall through

Today there is no `fopen`/`open`/`getenv` intercept in
`host_call_dispatch` (only the generic variadic table lists
`open`/`openat` for marshaling, `src/tl.c:150`); guest calls
host-call through with identity-mapped strings. Config loading
in guest libcrypto is `BIO_new_file` → `fopen`
(`CONF` module, `.include` handling: the *guest parser* resolves
relative includes against cwd/OPENSSLDIR and then `fopen`s —
so an absolute included path still arrives as a plain `fopen`
argument string, covered by §4.1 without CONF-specific hooks).
Cert-store reads are likewise guest `fopen`/`opendir` over
`X509_get_default_cert_*` strings.

Implementation: at the top of `host_call_dispatch`
(`src/tl.c:948`), before any existing intercept:

```c
/* path-taking calls whose first path arg may need §4.1 translation */
arg0_is_path: fopen(x0) open(x0) opendir(x0)
arg1_is_path: openat(x1)                                  /* dirfd in x0 */
if (name matches && guest_model_on) {
    read guest string (rd_mem loop, as the dlsym intercept :1170);
    if (tl_openssl_config_path(g, out)) { cpu.x[argidx] = (uint64_t)out; trace-log; }
}
/* fall through: do NOT return — generic marshaling below handles
   variadic open(mode)/openat correctly with the substituted pointer */
```

Notes:

- **Fall-through, not direct host call.** `open` is variadic
  (mode argument under `O_CREAT`); the generic path already
  implements Darwin arm64 varargs marshaling (`src/tl.c:1190–1204`).
  Substituting `cpu.x[argidx]` with a host-owned buffer and
  falling through reuses it. The buffer (thread-local static)
  must only outlive the dispatch — `fopen`/`open`/`opendir` do
  not retain the path pointer — so a per-thread scratch buffer
  is safe and leak-free.
- **Model-A gate.** In Model B the host libcrypto opens its own
  `/usr/local/…` paths, which §4.1 step 1 (exists-as-is) already
  leaves alone; the flag is belt-and-braces and keeps the
  translator's blast radius legible in traces.
- **`stat`/`access` are deliberately excluded from v1.** If
  acceptance T4's trace shows the guest stat-ing the config
  before opening it (a miss would short-circuit before `fopen`
  is ever reached), extend the arg-index table with
  `access(x0)`, `stat(x0)`/`lstat(x0)`, `faccessat(x1)`,
  `fstatat(x1)` — same substitution trick. Do not speculate-add
  them now; the trace decides.
- **`opendir` is included** because certs-dir enumeration
  (`X509_load_cert_dir` → `opendir(readdir)`) must find
  `<host-brew>/etc/openssl@4/certs`. `readdir` itself needs no
  intercept: it operates on the host `DIR*` via generic calls.

### 5.2 Env vars: no intercept (Model A)

Guest `getenv("OPENSSL_CONF")` etc. resolve as generic host
calls against the environment `tl` inherited (and guest
`setenv` host-calls stay consistent — node05 §6). Translation
at the eventual `fopen`/`dlopen` makes env rewriting
unnecessary. The one behavioural consequence to document for
users: `OPENSSL_CONF` must name a path valid *after* §4.1
translation — which is precisely the brew-prefix paths in the
table, so the common cases all work.

### 5.3 No content editing

`tl` never edits `openssl.cnf` text (no provider injection, no
`activate` flipping) and never synthesizes a config when none
is found. If neither the literal nor the §4.1-translated path
exists, guest code sees the native `ENOENT` and OpenSSL's
best-effort semantics apply (node05 §3.2). A synthesized
fallback cnf would silently change `config_diagnostics` and
provider policy — the thing §4.1's `/etc/ssl` row exists to
avoid.

## 6. Current `tl.c` anchors (verified for this doc)

Line numbers as of writing; behaviour is the contract.

| Site | Behaviour today | Relevance |
|---|---|---|
| `resolve_symbol` :202–251; `guest_sym_lookup` :173–182; `guest_sym_add` :183–197 | Guest-first, then host `dlsym`, then `host_stub`; guest table is flat and **first-wins** | R3; why C2 (per-image `dlsym`) cannot reuse the global table |
| `dlsym` intercept :1169–1174 | Reads name (256-byte buffer), **ignores `cpu.x[0]` handle**, global lookup; no `dlerror` | C2/C5 modify in place |
| `dlopen` / `dlclose` / `dlerror` | **Absent** — generic host fallthrough at :1187–1207 | Agent 21 adds; §3 |
| `pthread_once` :1013–1032 | Shadow table (`ctrl→done`), `tl_once_depth` nesting, but one global host mutex held across the body on the outermost frame | Provider load nests inside the init once-body (C7); full fix is node05 §5.4, out of scope |
| `__cxa_finalize` :1085; `drain_atexit_filtered` :894–909 | Filtered drain by dso exists | C4 reuses it |
| `variadic_fixed` table :147–157 | `open`/`openat` marshaled generically | §5.1 fall-through design |
| `dep_phase1` :2518–2532; `dep_phase2` :2533–2557 | Snapshot-juggled map+exports, then binds + init harvest (`!= 256` cap per image — plenty for one bundle entry) | §3.2/R2 loader reuse |
| `find_guest_lib` :2581–2606; `load_guest_deps` :2607–2650 (root :2609, realpath :2622) | Absolute, `@@HOMEBREW_*@@`, `@rpath`, recursive basename search | §4.2 step (c); R4 stash point |
| `register_exports_current` :2422–2439 | Dumps exports trie into global table (both `_` spellings) | C6: per-image list must be retained alongside |
| `dyld_image_count` :968–971 | `1 + g_dep_images_count` | C6: late provider images bump the count |

Host-side probes run for this doc: `openssl version -m`
(OPENSSLDIR/MODULESDIR), `file`/`otool -hv`/`nm` on
`legacy.dylib` (bundle, `_OSSL_provider_init`, imports from
libcrypto) and libcrypto (`_OSSL_PROVIDER_load` exported,
`_dlopen`/`_dlsym` imported), `ls` of both brew-prefix etc
trees (`/opt/homebrew` absent; `/usr/local/etc/openssl@4`
complete), stock cnf `[provider_sect]` contents. Node05 §8
probes (default-provider fetches under missing config /
`/nonexistent` modules / `NO_LOAD_CONFIG`; legacy load returning
`NULL` under `OPENSSL_MODULES=/nonexistent`) are inherited, not
repeated.

## 7. `tl` change list (this agent)

1. **Guest-model flag + libcrypto home** (shared with node05
   §7.1): set `g_openssl_guest_model` and stash the guest
   libcrypto realpath/dir (`D`) when it is guest-loaded
   (`load_guest_deps`). Gates everything below.
2. **Agent-21 dependency**: guest-`dlopen` intercept satisfying
   C1–C7 (§3.1), with the OpenSSL additions — provider-path
   classification (R1), `MH_BUNDLE` acceptance (R2), provider
   bind enforcement (R3), §4.2 resolution order.
3. **Handle-aware `dlsym`** modification at `src/tl.c:1169`
   (C2) + `dlerror` buffer (C5). Small, but it is the piece that
   makes two providers coexist.
4. **`tl_openssl_config_path()`** (§4.1) + dispatch-top
   substitution for `fopen`/`open`/`openat`/`opendir` (§5.1):
   thread-local scratch buffer, `TL_TRACE_IMPORTS` line per
   translation (`tl-run: openssl path <guest> -> <host>`), and
   a once-per-run note for untranslated `/etc/ssl/openssl.cnf`
   or `cert.pem` opens.
5. **Nothing for `default`, nothing for libssl.** Explicitly:
   no preload of providers at startup, no config synthesis
   (§5.3), no libssl-side work (providers are libcrypto's;
   TLS ciphersuites fetch from the default store as ordinary
   guest code).

Out of scope: FIPS provider *policy* (mechanism is identical —
`fips.dylib` under `ossl-modules/` via R1 — but FIPS mode
semantics/bootstrapping are a future agent's); general
`dlopen` beyond agent 21; `pthread_once`/`pthread_key` fixes
(node05 §5); Model B `getenv` rewriting (node05 §3.3).

## 8. Acceptance tests

Fixture: an arm64 guest program linked against the arm64
`openssl@4` bottle's libcrypto/libssl (node05 §8's fixture),
exercising `EVP_MD_fetch`/`RAND_bytes`/`OSSL_PROVIDER_load`,
run under `./tl-run` with `TL_TRACE_IMPORTS=1`. All tests in
Model A unless stated.

| # | Test | Pass condition |
|---|---|---|
| T1 | `EVP_MD_fetch("SHA256")` + `RAND_bytes`, `OPENSSL_MODULES=/nonexistent`, `OPENSSL_CONF` unset | Both succeed; trace shows **no** provider `dlopen` (D1/D2) |
| T2 | `OSSL_PROVIDER_load("legacy")`, then `EVP_MD_fetch("MD4")` (legacy-only) | Load non-NULL; MD4 fetch succeeds; trace: guest `dlopen` resolved via §4.2(b) to the bottle's arm64 `legacy.dylib`, `dlsym(handle,"OSSL_provider_init")` answered image-locally; inits ran once, before the handle returned |
| T3 | T2 with the bottle's `legacy.dylib` renamed away (host x86_64 copy still present at `/usr/local/…`) | `OSSL_PROVIDER_load` → `NULL`, OpenSSL error queued, **process exits normally** (no 126, no crash); SHA-256 still fetches. Trace must show no host-`dlopen` of the `/usr/local` bundle (§4.2(d)) |
| T4 | `OPENSSL_CONF` unset | Trace shows `openssl path /opt/homebrew/etc/openssl@4/openssl.cnf -> /usr/local/etc/openssl@4/openssl.cnf`; a config-only marker (e.g. a custom `oid_section` entry read back via `OBJ_sn2nid`, or explicit `default` activation observable via `OSSL_PROVIDER_available`) proves the translated file is the one parsed. Also grep the trace for `stat`/`access` on the cnf path — decides the §5.1 v1-exclusion question |
| T5 | `OPENSSL_CONF=/etc/ssl/openssl.cnf` | Init succeeds, one trace note, path untranslated, default algorithms work (node05 §3.3 row 3) |
| T6 | `OPENSSL_CONF=/opt/homebrew/etc/openssl@4/openssl.cnf`, and separately `OPENSSL_CONF=/nonexistent/x.cnf` | T6a behaves identically to T4 (env path translated at `fopen`). T6b: init returns 1, default fetches OK (§4.1 step 3) |
| T7 | Load `legacy` twice; unload fully; load again | Second load: same handle, inits **not** re-run (C1/C3). After unload: `dlclose` returned 0, process healthy, default fetches OK. Reload succeeds and MD4 fetches (C4 leak semantics) |
| T8 | Synthetic second provider module (stub bundle exporting its own `_OSSL_provider_init`, placed in the bottle's `ossl-modules/`) loaded alongside `legacy` | Each `dlsym(handle,…)` returns its own image's `OSSL_provider_init` (C2); neither provider's algorithms resolve through the other |
| T9 | 8 guest threads race first fetch + explicit legacy load | No deadlock, no crash; legacy loaded exactly once (C3/C7). (Cross-thread `pthread_once` join exposure is node05 §5.4's known residual — a hang here is filed against node05, not this spec, but must be reported, not silently dropped) |
| T10 | Model B guest (no guest libcrypto found; host fallback) | Host `legacy` loads via host `dlopen`; §4.1 translation does not fire on host `/usr/local/…` opens (§2.3 stand-down) |

Failing T3 by loading the host bundle (or crashing) and failing
T2/T8 by returning the wrong image's `OSSL_provider_init` are
the two named regression shapes — they correspond to the two
bugs node05 §4 identified (`dlopen` absent → host fallthrough;
global first-wins `dlsym`), and both must stay fixed if agent
21's general `dlopen` or the import resolver changes shape
later.
