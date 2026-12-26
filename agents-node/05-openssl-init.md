# 05 — openssl@4 libcrypto initialization under TL

| | |
|---|---|
| Agent | 05/20 — openssl@4 initialization |
| Owns | `OPENSSL_init_crypto` / `OPENSSL_cleanup` lifecycle for a Homebrew `openssl@4` (4.1.1 observed) guest: dyld constructors, `atexit` registration, lazy init, `pthread_once`, config-file loading (`OPENSSL_CONF`, compiled-in `OPENSSLDIR`, `/etc/ssl/openssl.cnf`), provider loading (`ossl-modules/*.dylib`) |
| Inputs | Host probe of `/usr/local/opt/openssl@4/lib/libcrypto.4.dylib` (x86_64 slice, same source/build as the arm64 bottle slice) via `nm -m` / `otool`; host execution probes (§9); current `src/tl.c` behaviour (§1.2) |
| Output | The model decision (§1), sequence (§2), config/provider path rules (§3–§4), `pthread_once` audit (§5), TL change list (§7) and acceptance tests (§8). No code in this doc. |

**Headline findings**

1. **libcrypto has no `OPENSSL_init_crypto` constructor.** Its
   `__TEXT,__init_offsets` contains exactly two entries —
   `__GLOBAL_init_65535`, which only registers the cleanup destructor
   with `__cxa_atexit`, and `OPENSSL_cpuid_setup`. Real initialization
   is *lazy*: the first `OPENSSL_init_crypto` call (explicit, or via
   `OPENSSL_init_ssl` in libssl, or internally on first EVP fetch)
   runs a `CRYPTO_THREAD_run_once` body that loads the config file
   and activates providers (§2).
2. **TL currently picks one of two mutually exclusive libcrypto
   instances, and must never mix them:** if the arm64
   `libcrypto.4.dylib` is found as a guest dependency it is
   *interpreted* (guest-symbol lookup precedes host `dlsym`); only if
   it is not found do imports fall back to the host x86_64 libcrypto
   via `dlopen` (§1.2). Guest libcrypto + host x86_64 provider (or
   vice versa) crashes: provider `OSSL_CORE_DISPATCH` tables contain
   function pointers of the wrong architecture (§4).
3. **Providers are the broken part of the guest model.** The default
   provider is compiled into libcrypto and needs no `dlopen`; the
   `legacy` provider (`ossl-modules/legacy.dylib`, plus any
   config-requested provider) is loaded with a guest `dlopen()` call
   that TL does not intercept — it falls through to the *host*
   `dlopen`, which fails on the arm64 path/file (§4).
4. **Config paths are compiled in, not `/etc/ssl`.** A Homebrew
   macOS build's default config is
   `<brew-prefix>/etc/openssl@4/openssl.cnf`
   (`/usr/local/etc/openssl@4` on Intel, `/opt/homebrew/etc/openssl@4`
   on Apple Silicon). `/etc/ssl/openssl.cnf` only enters if the
   *guest* sets `OPENSSL_CONF` (or hardcodes the Linux path) — and on
   this host that path is macOS's minimal req-only file, which
   loads silently *without* any provider section (§3).
5. **TL's `pthread_once` emulation works for the common
   single-threaded init but is not safe in general:** one global
   lock for all controls (held across the init body) deadlocks on
   nested `pthread_once` or on an init body that joins a thread
   which calls `pthread_once`; its `0/1/2` encoding clobbers the
   Darwin signature word `0x30B1BCBA` (§5).

Spelling note: Mach-O names carry one leading `_` (`OPENSSL_init_crypto`
→ `_OPENSSL_init_crypto`). Names below are C spellings unless quoted
from tool output.

---

## 1. Which libcrypto runs: the two models

### 1.1 The guest artifact

Homebrew `openssl@4` 4.1.1 ships:

```
/opt/homebrew/opt/openssl@4/lib/libcrypto.4.dylib      (arm64 bottle; /usr/local/… on Intel)
                 lib/libssl.4.dylib
                 lib/ossl-modules/legacy.dylib         (the only external provider module)
                 etc/openssl@4/openssl.cnf             (+ cert.pem, certs/, private/)
```

`otool -L` on the host build: `libcrypto.4.dylib` depends only on
`libSystem.B.dylib`; `libssl.4.dylib` depends on `libcrypto.4.dylib`;
`legacy.dylib` depends on `libcrypto.4.dylib`. Compiled-in paths
(probe-verified, §9):

```
OPENSSLDIR:  "/usr/local/etc/openssl@4"                       → openssl.cnf, cert.pem live here
MODULESDIR:  "/usr/local/Cellar/openssl@4/4.1.1/lib/ossl-modules"
```

(arm64 bottle: `/opt/homebrew/etc/openssl@4` and
`/opt/homebrew/Cellar/openssl@4/4.1.1/lib/ossl-modules`.)

### 1.2 What TL does today (code-measured)

- **Guest deps are loaded and interpreted.** `load_guest_deps`
  (`src/tl.c:2164`) walks every non-system `LC_LOAD_DYLIB`
  (`is_system_libname`, `src/tl.c:2115` — libcrypto is not exempt),
  locates the arm64 file (`find_guest_lib`, `src/tl.c:2138`), maps it
  (`dep_phase1`, `src/tl.c:2080`), registers its exports
  (`register_exports_current`) and harvests its initializers into
  `g_dep_inits` (`src/tl.c:2088-2099`: `LC_ROUTINES` address plus
  `S_INIT_FUNC_OFFSETS` / `S_MOD_INIT_FUNC_POINTERS` sections).
- **Guest symbols win resolution.** `resolve_symbol` checks
  `guest_sym_lookup` *before* any host `dlsym` (`src/tl.c:127-133`
  vs `135-144`). So a guest binary importing `_OPENSSL_init_crypto`
  binds to the **interpreted arm64 libcrypto** whenever the arm64
  dylib was found under the bottle tree.
- **Host fallback otherwise.** If no guest file was found, resolution
  falls to `dlopen` of the host libraries listed in `g_libs`
  (`src/tl.c:140`), i.e. host x86_64 `libcrypto.4.dylib` runs its own
  constructors under host dyld and TL never interprets it. Guest
  pointers still work because guest VA == host VA in TL's
  in-process model.
- **Initializers run deps-first.** `run_mode` executes `g_dep_inits`
  before the main image's own (`src/tl.c:2251-2271`), each as an
  interpreted call returning to the `lr=0` sentinel.
- **Guest `atexit`/`__cxa_atexit` are TL-owned** (`src/tl.c:851-853`,
  list at `772-811`): `atexit_push(fn, arg, dso)`, drained LIFO at
  guest `exit` (`src/tl.c:854-859`) or at return from `main`
  (`src/tl.c:2273`), via `run_guest_handler` on a scratch handler
  stack (`src/tl.c:785-796`).

### 1.3 Decision required

| Model | When it happens today | Init path | Providers | Verdict |
|---|---|---|---|---|
| **A. Guest-interpreted libcrypto** | arm64 `libcrypto.4.dylib` found by `find_guest_lib` | TL runs its `__init_offsets`; `OPENSSL_init_crypto` interpreted; config read by guest code via host file calls | default (built-in) **works**; `legacy.dylib`/config providers **fail** — guest `dlopen` not intercepted (§4) | Correct long-term model; needs the §4 `dlopen` intercept and §5 `pthread_once` fix |
| **B. Host-native substitution** | guest dylib not found; host `/usr/local/opt/openssl@4` resolves | host dyld runs constructors; `OPENSSL_init_crypto` is a marshaled host call | host providers work, using *host* `OPENSSLDIR`/`MODULESDIR` | Works today for default+legacy, but only by accident of path overlap; breaks if guest code pins arm64 paths (§3.3) |

The two models must not share state: an `OSSL_LIB_CTX`, EVP object or
`pthread_once_t` created by one must never be touched by the other.
TL's current first-match guest-symbol table (`src/tl.c:115-121`)
makes the choice silently per-symbol — a bottle that ships
`libcrypto` but not `libssl`, say, could bind `OPENSSL_*` to guest
code and `SSL_*` to host code while `OPENSSL_init_ssl` crosses
between them. **Recommendation:** make the choice explicit at load —
if `libcrypto.4.dylib` resolved as a guest dep, mark all
`OPENSSL_*`/`OSSL_*`/`CRYPTO_*`/`EVP_*`/`SSL_*` imports
guest-only (fail loudly, exit 126, if a symbol has no guest
definition); never fall through to `dlsym` for them. The inverse
(host libcrypto chosen) needs the §3.3 path translation. This doc
specifies Model A in detail and flags B divergences where they
differ.

---

## 2. Initialization sequence (Model A, per library)

### 2.1 Load-time constructors — what dyld/TL actually runs

`libcrypto.4.dylib` `__TEXT,__init_offsets` (host-probe bytes
`4d b1 11 00 c0 94 11 00`, §9) decodes to two offsets:

| # | Target | What it does | TL handling today |
|---|---|---|---|
| 1 | `__GLOBAL_init_65535` (0x11b14d) | Tail-calls the `___cxa_atexit` stub with `rdi=&ossl_cleanup_destructor, rsi=0, rdx=0` (verified disassembly, §9) | Runs as a dep init (`src/tl.c:2092-2094` harvest, `2265-2271` execute); its `__cxa_atexit` import is TL-intercepted (`src/tl.c:852`) → node `(ossl_cleanup_destructor, 0, 0)` at list head. **Correct — this is the load-bearing registration for §2.4.** |
| 2 | `OPENSSL_cpuid_setup` (0x1194c0) | Populates the CPU capability words (`OPENSSL_ia32cap` on x86; the arm64 build sets its own capability block) | Runs immediately after #1; reads hardware features through ordinary host calls (`sysctlbyname` etc.). Identity-mapped pointers make this safe as-is |

`libssl.4.dylib` has **no** `__init_offsets` section and no
constructors; `legacy.dylib` has one entry (its provider-init glue
registers nothing global). Note `OPENSSL_cleanup` is *not* called
from a constructor — it runs only through the destructor registered
in row 1, or an explicit guest call.

### 2.2 Lazy init — `OPENSSL_init_crypto(opts, settings)`

`OPENSSL_init_crypto` (defined in libcrypto, `_OPENSSL_init_crypto`)
is **not** a constructor in OpenSSL 3.x/4.x. apps call it directly,
libssl's `OPENSSL_init_ssl` calls it, and internally the first
algorithm fetch (`EVP_MD_fetch`, `RAND_bytes`, …) triggers the same
init path. Semantics TL must preserve:

- **Once-only.** The body is guarded by
  `CRYPTO_THREAD_run_once(&ossl_init_once, …)` (`crypto/init.c`):
  a `static CRYPTO_ONCE` (= Darwin `pthread_once_t`,
  `CRYPTO_ONCE_STATIC_INIT` = `PTHREAD_ONCE_INIT`,
  `openssl/crypto.h:618-622` in the 4.1.1 headers). Subsequent calls
  with different `opts` do **not** re-run the body (only the
  `OPENSSL_INIT_ATFORK` registration and similar side registrations
  still apply — in practice apps set opts once, typically via the
  `OPENSSL_INIT_*` macros in `evp.h`/`ssl.h`).
- **Opts that matter here** (`openssl/crypto.h:547-559`):
  `OPENSSL_INIT_LOAD_CONFIG` (`0x40`) vs
  `OPENSSL_INIT_NO_LOAD_CONFIG` (`0x80`) — config loading (§3);
  `OPENSSL_INIT_LOAD_CRYPTO_STRINGS` (`0x2`) — error-string tables
  (no I/O); `OPENSSL_INIT_NO_ATEXIT` (`0x80000`) — suppresses
  init's *own* `atexit(OPENSSL_cleanup)` registration but cannot
  suppress the constructor's `__cxa_atexit` (§2.1 row 1), so cleanup
  still happens at exit; `OPENSSL_INIT_ATFORK` (`0x20000`) —
  registers `pthread_atfork` handlers to tear down per-thread DRBG
  state in the child (§5.3). `ADD_ALL_CIPHERS/DIGESTS` are no-ops
  under the provider model and need nothing from TL.
- **Return:** `1` on success, `0` with an error queued
  (`ERR_get_error`) on failure — config diagnostics (§3.2) are the
  only realistic failure source at this point. A returned `0` that
  guest code checks must not be masked by a TL stub: `OPENSSL_*`
  symbols must never bind to `host_stub` (`src/tl.c:94,148`).

### 2.3 Inside the once body

In order (OpenSSL 4 `crypto/init.c` behaviour):

1. `OPENSSL_cpuid_setup` if the constructor somehow did not run —
   under TL it already ran (§2.1); the body's own guard makes a
   second run harmless.
2. Memory/thread callbacks: installs `CRYPTO_THREAD` primitives
   backed by host-callable pthread functions (§5.2) and per-thread
   error-queue storage via `pthread_key_create` (§5.3).
3. `OPENSSL_INIT_ATFORK` handling if requested (§5.3).
4. Config load if `LOAD_CONFIG` set and `NO_LOAD_CONFIG` clear
   (§3) — the only body step that can block on files or `dlopen`.
5. `atexit(OPENSSL_cleanup)` unless `NO_ATEXIT` — a second cleanup
   registration in addition to §2.1 row 1; both are idempotent
   (`OPENSSL_cleanup` on an uninitialized/re-cleaned library is a
   no-op), and TL's LIFO drain runs them in registration-reverse
   order, both before `_exit` (`src/tl.c:856-858`).

### 2.4 Teardown

- Guest `exit`/return-from-`main` → TL drains its atexit list LIFO
  (`src/tl.c:2273`) → `ossl_cleanup_destructor` (guest) →
  `OPENSSL_cleanup` (guest): drops the default `OSSL_LIB_CTX`
  providers, frees DRBG/RAND state, error stacks. **TL must run
  this before host `exit`** — it does (`src/tl.c:2273` precedes the
  host process exit in `run_mode`).
- Explicit guest `OPENSSL_cleanup()` mid-run followed by more
  crypto calls **re-initializes lazily** (the once control is reset
  by cleanup). TL's `pthread_once` emulation must therefore tolerate
  the control returning to its initial value and running the body
  again — §5's shadow-table fix must key on the *current* guest
  bytes, not on a TL-side "already ran" latch that cleanup cannot
  clear. (Current 0/1/2 emulation has the mirror-image bug here:
  cleanup resets the guest control to `PTHREAD_ONCE_INIT`; TL
  writes `2` over the signature (§5.1), so the reset works only
  because TL re-reads the word each time.)
- `libssl` teardown is `SSL_CTX_free` etc. per object; there is no
  separate libssl atexit. `OPENSSL_cleanup` is libcrypto's.

---

## 3. Config-file loading

### 3.1 Which file: precedence actually implemented by libcrypto

For `OPENSSL_init_crypto(OPENSSL_INIT_LOAD_CONFIG, settings)` /
`OSSL_LIB_CTX_load_config` / deprecated `OPENSSL_config(appname)`:

1. **Explicit settings** — `OPENSSL_INIT_set_config_filename(settings, path)`
   (`openssl/crypto.h:591`) wins over everything.
2. **`OPENSSL_CONF` environment variable** if set (and non-empty):
   the file it names. (`OPENSSL_CONF_INCLUDE` similarly extends the
   search for `.include` directives. Both strings verified present
   in the 4.1.1 binary, §9.)
3. **Compiled-in default:** `$OPENSSLDIR/openssl.cnf` where
   `OPENSSLDIR` is the build-time prefix (§1.1) —
   `/opt/homebrew/etc/openssl@4/openssl.cnf` for the arm64 bottle,
   **not** `/etc/ssl/openssl.cnf`.

A guest binary that hardcodes `/etc/ssl/openssl.cnf` (Linux-ported
code, `OPENSSL_CONF=/etc/ssl/openssl.cnf` in its environment) takes
path 2 with a Linux path — §3.3 covers what that hits on the host.

### 3.2 Failure behaviour (probe-verified, §9)

- Missing config file (`OPENSSL_CONF=/nonexistent/…`) and the
  minimal host `/etc/ssl/openssl.cnf` both let
  `OPENSSL_init_crypto` return `1` with an empty error queue on
  4.1.1: config is best-effort unless diagnostics are strict
  (`config_diagnostics=1`, which the Homebrew cnf sets — it only
  takes effect when that file actually loads).
- Loading the minimal host `/etc/ssl/openssl.cnf` (745 bytes,
  `[req]`-only, no `[openssl_init]`/`[provider_sect]`) therefore
  *succeeds silently* while skipping every setting the guest's
  real config would have applied (requested providers, FIPS
  module directives, `ssl_conf` cipher/TLS settings). The default
  provider still auto-loads on first fetch (§4.1), so the failure
  mode is divergence, not an error.

### 3.3 Path translation TL should (and should not) do

Guest file opens reach the host untranslated (generic host-call
path for `fopen`/`open`/`opendir`, `src/tl.c:970-974`). Rules:

| Guest path | Host reality | TL action |
|---|---|---|
| `/opt/homebrew/etc/openssl@4/openssl.cnf` (Model A default) | absent on Intel host; present only as bottle-extraction tree | **Translate** the arm64 prefix component to the host prefix (`/usr/local/etc/openssl@4/…`) for `openssl.cnf`, `cert.pem`, `certs/` reads — file *contents* are arch-independent. Apply only to well-known openssl paths under the prefix, not globally |
| `/opt/homebrew/Cellar/openssl@4/<ver>/lib/ossl-modules/legacy.dylib` (Model A provider load) | host x86_64 file exists at `/usr/local/Cellar/…` | **Do not translate** — that file must be loaded as *guest* code by the §4 intercept, from the bottle tree. Translating to the host dylib is the Model-B mixing crash (§4.2) |
| `/etc/ssl/openssl.cnf`, `/etc/ssl/cert.pem` (explicit guest choice) | host files exist (minimal macOS variants) | **Leave untranslated** and log once under `TL_TRACE_IMPORTS=1`: the guest explicitly asked for this path. Silently substituting the Homebrew cnf would change TLS/provider policy the user pinned |
| `OPENSSL_CONF` pointing into the bottle tree (`…/etc/openssl@4/openssl.cnf`) | as row 1 | Same prefix translation as row 1 |

In Model B (host libcrypto), translation is unnecessary and
harmful to add: the host library uses its own compiled-in
`/usr/local/…` paths; only a guest-pinned `OPENSSL_CONF=/opt/homebrew/…`
needs row-1 translation before the host `getenv` sees it — under
Model B, intercept `getenv("OPENSSL_CONF")`/`OPENSSL_MODULES`
returns and rewrite the arm64 prefix in the returned string.

Cert-store defaults follow the same paths
(`X509_get_default_cert_file()` → `$OPENSSLDIR/cert.pem`,
`…_cert_dir()` → `$OPENSSLDIR/certs`; `SSL_CERT_FILE`/`SSL_CERT_DIR`
env overrides verified in binary strings): row-1 translation covers
them identically.

---

## 4. Providers: built-in default vs guest `dlopen` modules

### 4.1 Default provider — no `dlopen`, works today

In OpenSSL 3+/4 the `default` provider is **statically linked into
libcrypto** (`providers/implementations/…` objects in
`libcrypto.4.dylib`). It is activated implicitly the first time an
algorithm fetch needs it and no provider was explicitly loaded
(probe: `EVP_MD_fetch(NULL,"SHA256",NULL)` succeeds with
`NO_LOAD_CONFIG`, with a missing config, and with
`OPENSSL_MODULES=/nonexistent` — §9). Under Model A this all works
unter TL today: no file or loader calls are involved.

### 4.2 External providers — the `dlopen` gap

`legacy` (and any provider named in a config `[provider_sect]`, or
loaded via `OSSL_PROVIDER_load`) is a separate Mach-O:

```
$MODULESDIR/legacy.dylib        $MODULESDIR = $OPENSSL_MODULES env, else compiled MODULESDIR
```

`OSSL_PROVIDER_load` → guest code → **guest `dlopen(path, flags)`
import**. TL has no `dlopen` intercept (only `dlsym`,
`src/tl.c:937-942`), so the call falls through to the generic host
path (`src/tl.c:972`): host `dlopen` receives the guest string
(identity-mapped, readable) and host dyld tries to load e.g.
`/opt/homebrew/Cellar/openssl@4/4.1.1/lib/ossl-modules/legacy.dylib`
on an Intel host → file absent, or wrong-arch on an Apple-Silicon
host → load fails → `OSSL_PROVIDER_load` returns `NULL` with
`ERR_R_PROVIDER_ALGORITHM` queued. Probe (§9): even on a native
host, `OPENSSL_MODULES=/nonexistent` makes `legacy` load return
`NULL` while default-provider algorithms keep working — exactly
the Model-A failure shape. Algorithms that live only in `legacy`
(BF, CAST, IDEA, MD4, RC2/RC4, SEED, MD2/whirlpool where built)
then fail to fetch, and configs with
`config_diagnostics=1` naming `legacy = legacy_sect` fail harder.

**Substituting the host x86_64 `legacy.dylib` is not a fix under
Model A:** libcrypto calls the provider's `OSSL_provider_init`
with an `OSSL_CORE_HANDLE` and dispatch tables full of *guest*
function pointers; host provider code calling back through them
executes arm64 bytes as x86_64. (The reverse mix is equally
invalid.) This is the §1.3 no-mixing rule applied to providers.

### 4.3 Required TL support: guest `dlopen` for provider modules

Intercept `dlopen`/`dlclose` in `host_call_dispatch` (next to the
existing `dlsym` intercept, `src/tl.c:937`), scoped tightly:

1. **Trigger:** `dlopen` whose path matches the provider pattern
   (`*/ossl-modules/*.dylib`, or `OPENSSL_MODULES`-relative names)
   *and* whose file is an arm64 Mach-O. Other guest `dlopen` calls
   keep today's behaviour (documented divergence, other agent).
2. **Load:** reuse the dep machinery — `dep_phase1` (`src/tl.c:2080`)
   maps the image, registers exports, harvests `__init_offsets`;
   `dep_phase2` applies binds. Run the module's initializers
   immediately via the existing guest-call helper (`run_guest_fn2`,
   `src/tl.c:785`) — a provider constructor must complete before
   `dlopen` returns, matching dyld.
3. **Handle:** the `dlopen` return value is guest-visible only as an
   opaque token passed back to `dlsym`/`dlclose`. Return a
   synthetic handle (e.g. image base | tag bit, encoded so it cannot
   collide with a host pointer — on this host a guest address is
   already unambiguous). §4.3 step 4 is mandatory: today's `dlsym`
   intercept ignores its handle argument entirely and resolves by
   name globally (`src/tl.c:937-942` → `resolve_symbol`), which
   returns the *first* registered `OSSL_provider_init` — wrong as
   soon as two provider modules exist.
4. **`dlsym(handle, name)`:** if `handle` is a synthetic guest
   handle, answer from that image's exports only; return 0 with
   `dlerror` text for unknown names. `RTLD_DEFAULT` keeps current
   global behaviour. (`OSSL_provider_init` is the symbol libcrypto
   actually looks up.)
5. **`dlclose`:** run `__cxa_finalize` for the module's dso handle
   through TL's existing filtered drain (`src/tl.c:797-811,853`)
   and then **leak the mapping** (never unmap): TL has no
   guest-unload path, provider unloads are rare, and OpenSSL
   itself tolerates a provider being kept loaded. Returning 0
   without firing finalizers would skip §2.1-style destructors in
   the module.
6. **Failure path:** if the module file is absent/wrong-arch,
   return 0 exactly as host `dlopen` would and set TL's `dlerror`
   string — provider-load failure must surface as an OpenSSL error,
   not a TL fatal.

Performance/scope note: this is a small, contained use of the dep
machinery (no snapshot juggling beyond one `LoaderSnap`); it does
not require general guest `dlopen` support.

---

## 5. `pthread_once` and friends

### 5.1 Current TL emulation (`src/tl.c:816-829`)

```c
static pthread_mutex_t g_pthread_once_lock = PTHREAD_MUTEX_INITIALIZER;
if(!strcmp(name,"pthread_once")){
    uint64_t ctrl=cpu.x[0];
    pthread_mutex_lock(&g_pthread_once_lock);
    uint64_t st=rd_mem(ctrl,8);
    if(st!=2){ wr_mem(ctrl,1,8); run_guest_handler(cpu.x[1],0); wr_mem(ctrl,2,8); }
    pthread_mutex_unlock(&g_pthread_once_lock);
    cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
}
```

Audit against what OpenSSL (and Darwin) require:

| Property | Reality | TL today | Consequence |
|---|---|---|---|
| Control layout | Darwin `pthread_once_t` is 16 bytes: `{ long sig = 0x30B1BCBA (_PTHREAD_ONCE_SIG_init), opaque[8] }` (`pthread_impl.h:48`); size/value probe-verified (§9) | Reads/writes only the first 8 bytes as `0/1/2` — **overwrites the signature** with `1`, then `2` | Pure-guest use works (TL re-reads its own encoding). Any passage of the same control to a *host* `pthread_once` (Model B, or a guest binary calling a host-resolved `CRYPTO_THREAD_run_once`) sees a corrupted signature — undefined behaviour in libpthread |
| Locking granularity | Per-control; other controls and other threads' progress are independent | **One global mutex for every control, held across `run_guest_handler`** | (a) Nested `pthread_once` inside an init body (config load → provider load → `CRYPTO_THREAD_run_once` chains are realistic in OpenSSL) deadlocks on the non-recursive host mutex. (b) An init body that creates and joins a thread which calls any `pthread_once` deadlocks. (c) Unrelated init serializes (perf only) |
| Waiters | Threads block on the control, then observe "done" | Waiters block on the global host mutex, then observe `2` | Correct outcome, wrong mechanism — same deadlock exposure as above |
| Failure inside body | POSIX: state is unspecified if the routine does not return normally (`longjmp`/`exit` out of it) | State left at `1`; next caller re-runs the body | Acceptable; OpenSSL bodies do not longjmp out in practice, but §2.4 re-init after `OPENSSL_cleanup` depends on the *cleanup* resetting the control — see next row |
| Reset by `OPENSSL_cleanup` | Cleanup re-initializes its static control to `PTHREAD_ONCE_INIT` (guest bytes) | TL re-reads the word each call, so a reset to the Darwin sig value reads as `!= 2` → body re-runs | Works *because* of the encoding clobber; a shadow-table fix (§5.4) must preserve this by validating entries against current guest bytes |

`CRYPTO_THREAD_run_once` itself is guest libcrypto code
(`_CRYPTO_THREAD_run_once`, exported) wrapping the `pthread_once`
import — TL needs no `CRYPTO_*`-specific handling beyond fixing
`pthread_once`. All of OpenSSL's once-guarded inits
(`ossl_init_once`, provider store init, DRBG instantiation,
`OPENSSL_init_ssl`'s once) funnel through it.

### 5.2 Mixed-model prohibition restated

Under Model B the host `CRYPTO_THREAD_run_once` calls host
`pthread_once` on the guest control pointer with correct Darwin
encoding — that path is fine and must stay pure. The bug is only
the *crossing*: a control written `1/2` by TL's emulation must
never reach host libpthread, and a control written by host
libpthread must never be read by TL's emulation as `0/1/2`
(host "done" state is opaque internals, not `2`). §1.3's
explicit-model enforcement is what keeps this unreachable; the
§5.4 fix additionally stops TL from scribbling on guest bytes.

### 5.3 Adjacent thread primitives OpenSSL init touches

- **`pthread_key_create` / `setspecific` / `getspecific`**
  (`CRYPTO_THREAD_init_local`, per-thread error queues, async
  context): guest `pthread_key_create` currently host-calls
  through, registering the *guest* cleanup pointer as a host TLS
  destructor. When the host thread exits natively (TL's
  `guest_thread_entry` returns, `src/tl.c:1890-1912`, with no
  TLS-destructor drain), host libpthread invokes that arm64
  address as x86_64 → crash. **Must-fix alongside §5.4:**
  shadow keys in TL whose host destructor is a TL trampoline that
  runs the guest cleanup via `run_guest_fn2` — invoked from
  `guest_thread_entry` before returning, while the interpreter
  context is still live. This is the same class of bug as
  `__cxa_atexit` (§2.1) and is load-bearing for multi-threaded
  OpenSSL use (error stacks are per-thread).
- **`pthread_atfork`** (`OPENSSL_INIT_ATFORK`, §2.2): TL has no
  intercept — a guest registration host-calls through and stores
  guest pointers in host libpthread's atfork list. Any host
  `fork` then calls arm64 code natively. Intercept: record the
  triple in a TL table (to be fired by TL's own fork support when
  it exists) and return 0; document that in the interim, children
  of a guest `fork` do not get OpenSSL's DRBG reseeding.
- **`pthread_mutex/rwlock`** used by `CRYPTO_THREAD_lock_*`:
  host-callable as-is (control structs in identity-mapped guest
  memory) — no change. **ERR state and `OPENSSL_thread_stop`** are
  ordinary guest code over the §5.3 keys.

### 5.4 Fix specification for `pthread_once`

Replace the single-mutex/byte-scribble emulation with a per-control
shadow implementation in `host_call_dispatch`:

1. Table keyed by control address → `{ state: INIT|RUNNING|DONE,
   owner_thread, cond }`. On lookup, if the guest bytes no longer
   match the Darwin initial pattern *and* no table entry exists,
   treat as `INIT` (handles first use, BSS-zeroed controls, and
   §2.4 resets: if the within-guest signature word equals
   `_PTHREAD_ONCE_SIG_init`/0 while the table says `DONE`, reset
   the entry to `INIT`).
2. Do **not** write `1/2` into guest memory. Leave the control
   byte-identical so Model-B crossings (should they ever occur)
   see a valid Darwin control.
3. Run the body (`run_guest_handler(cpu.x[1],0)`) **without**
   holding the table lock or any per-control lock: mark `RUNNING`
   + owner, release, run, then mark `DONE` + broadcast. Nested
   `pthread_once` on a *different* control then proceeds; same
   control from the owner thread is POSIX-undefined — detect and
   run the body inline once more rather than deadlock, logging
   under `TL_TRACE_IMPORTS=1`.
4. Waiters block on the per-control condvar. A body that joins a
   thread needing a different control now makes progress.
5. Address-keyed only: a control copied by value (`memcpy` of
   `pthread_once_t`) will not alias — acceptable (POSIX forbids
   copying a once control), and OpenSSL uses static addresses.

---

## 6. Symbol inventory (init-relevant)

Mach-O names as bound from the guest binary / libcrypto's own
imports. "Guest" = the symbol is arm64 libcrypto code and must be
interpreted (Model A); a host bind is a §1.3 violation to be caught
at load, not a fallback.

| Symbol | Defined in | TL class | Notes |
|---|---|---|---|
| `_OPENSSL_init_crypto` | guest libcrypto | guest-interpreted; **never host-stub** | Lazy init entry (§2.2); runs config load + `CRYPTO_THREAD_run_once` |
| `_OPENSSL_init_ssl` | guest libssl | guest-interpreted | Sets libssl string opts, then calls `OPENSSL_init_crypto`; same once |
| `_OPENSSL_cleanup` / `ossl_cleanup_destructor` | guest libcrypto | guest-interpreted | Reached via §2.1 atexit registration + explicit calls; idempotent |
| `_OPENSSL_config`, `_OPENSSL_load_config`-equivalents (`OSSL_LIB_CTX_load_config`) | guest libcrypto | guest-interpreted | Deprecated `OPENSSL_config` still exported in 4.1.1; same §3 path resolution |
| `_OSSL_PROVIDER_load`, `_OSSL_PROVIDER_load_ex`, `_OSSL_PROVIDER_self_test` | guest libcrypto | guest-interpreted | `legacy` load reaches guest `dlopen` → §4.3 intercept |
| `_CRYPTO_THREAD_run_once` | guest libcrypto | guest-interpreted | Wraps `pthread_once` import → §5.4 |
| `_pthread_once` (libcrypto import) | libSystem | **must-emulate** (§5.4) | Never host-call with TL-written bytes; shadow table |
| `_pthread_key_create` (+ `setspecific`/`getspecific`) | libSystem | **must-emulate** (§5.3) | Guest cleanup pointer must never become a host TLS dtor |
| `_pthread_atfork` | libSystem | **must-emulate** (record only) | §5.3; only reached with `OPENSSL_INIT_ATFORK` |
| `___cxa_atexit`, `_atexit` | libSystem | **must-emulate** (already done, `src/tl.c:851-852`) | §2.1 row 1 and §2.3 step 5 register here |
| `_dlopen`, `_dlsym`, `_dlclose`, `_dlerror` | libSystem | **must-emulate** for provider modules (§4.3); passthrough otherwise | Handle-aware `dlsym` required |
| `_getenv` (`OPENSSL_CONF`, `OPENSSL_MODULES`, `SSL_CERT_*`) | libSystem | safe host-call + §3.3 rewrite (Model B only) | Model A reads host env — which TL inherited as the guest env (`src/tl.c:2221-2226` copies it for the guest stack; `setenv` by guest code host-calls and stays consistent) |
| `_fopen`/`_open`/`_opendir` (config, certs, `.include`) | libSystem | safe host-call + §3.3 prefix translation | Guest parser code does the rest |

Data symbols are unremarkable: `OPENSSL_ia32cap` (arm64: capability
block) is *defined in* guest libcrypto BSS, written by
`OPENSSL_cpuid_setup` (§2.1) and read by guest algorithm code —
no TL involvement beyond identity mapping.

---

## 7. TL change list (this agent)

1. **Explicit crypto model at load** (§1.3): if libcrypto was
   guest-loaded, fail any `OPENSSL_*`/`OSSL_*`/`CRYPTO_*`/`EVP_*`/
   `SSL_*` import that guest-symbol lookup cannot satisfy, instead
   of falling through to host `dlsym`/`host_stub`. (Loader change;
   interacts with the generic resolver at `src/tl.c:123-153`.)
2. **Guest provider `dlopen`** (§4.3): intercept `dlopen`/`dlclose`
   for `ossl-modules` Mach-O paths, synthetic handles, handle-aware
   `dlsym`, `__cxa_finalize`-on-close with mapping leak.
3. **`pthread_once` shadow emulation** (§5.4) replacing
   `src/tl.c:816-829`; no guest-byte writes.
4. **Shadow `pthread_key_*`** with TL-trampoline destructors drained
   from `guest_thread_entry` (§5.3), and **`pthread_atfork`
   record-only** intercept (§5.3).
5. **OpenSSL prefix path translation** (§3.3 row 1) in the file-open
   host-call path, scoped to `<prefix>/etc/openssl@4/…`; log
   `/etc/ssl/*` accesses once per run under `TL_TRACE_IMPORTS=1`.
6. Nothing for libssl specifically: `OPENSSL_init_ssl` rides on
   resets 1–4. (TLS-stack behaviour is the sibling libssl agent's
   scope, if any.)

Items 3–4 are correctness fixes for *any* guest threading use, not
OpenSSL-only cosmetics; they are sequenced here because OpenSSL
init is the first real-world code to hit all three in one call path.

---

## 8. Verification

Observed on this machine (host is Intel x86_64; `/usr/local/opt/openssl@4`,
OpenSSL 4.1.1, `darwin64-x86_64-cc`; arm64 bottle assumed same source
with `/opt/homebrew` prefixes):

- `otool -s __TEXT __init_offsets libcrypto.4.dylib` →
  `4d b1 11 00 c0 94 11 00` = offsets `0x11b14d`
  (`__GLOBAL_init_65535`), `0x1194c0` (`OPENSSL_cpuid_setup`).
  `libssl.4.dylib`: no `__init_offsets`. `legacy.dylib`: one entry.
- Disassembly of `__GLOBAL_init_65535`: loads
  `rdi = &ossl_cleanup_destructor` (0x11aedb), `rsi = 0`, `rdx = 0`,
  tail-jumps to the `___cxa_atexit` stub (§2.1 row 1).
- `nm -m`: `_OPENSSL_init_crypto`, `_OPENSSL_cleanup`,
  `_CRYPTO_THREAD_run_once`, `_OSSL_PROVIDER_load` exported;
  undefined imports include `_pthread_once`, `_pthread_key_create`,
  `_dlopen`, `_dlsym`, `_getenv`, `___cxa_atexit`.
- `openssl version -d -m` → `OPENSSLDIR: "/usr/local/etc/openssl@4"`,
  `MODULESDIR: "/usr/local/Cellar/openssl@4/4.1.1/lib/ossl-modules"`;
  strings confirm `OPENSSL_CONF`, `OPENSSL_CONF_INCLUDE`,
  `OPENSSL_MODULES`, `SSL_CERT_FILE/DIR` are read from the
  environment at runtime.
- Host probe (explicit `OPENSSL_init_crypto(LOAD_CONFIG)`):
  default env → init 1, SHA256 fetch OK, `legacy` loads,
  `default` available. `OPENSSL_CONF=/nonexistent/…` → still init 1,
  fetches OK (best-effort config, §3.2). `OPENSSL_CONF=/etc/ssl/openssl.cnf`
  (host minimal file) → init 1, fetches OK, no providers from
  config. `OPENSSL_MODULES=/nonexistent` → `legacy` load returns
  `NULL`, default-provider SHA256 still OK (the §4.2 failure shape).
  `NO_LOAD_CONFIG` → all fetches OK (built-in default provider).
- Darwin `pthread_once_t`: 16 bytes, `PTHREAD_ONCE_INIT` signature
  bytes `ba bc b1 30` (`0x30B1BCBA`, `pthread_impl.h:48`) — TL's
  8-byte `0/1/2` writes overwrite exactly this word (§5.1).
- TL today (code): guest-dep loading and dep-initializer execution
  present (`src/tl.c:2080-2114, 2164-2202, 2249-2271`); guest-first
  symbol resolution (`src/tl.c:127-133`); `pthread_once` emulation
  as quoted in §5.1; no `dlopen`/`dlclose`/`pthread_key_create`/
  `pthread_atfork` intercepts (grep: absent from
  `host_call_dispatch`).

Acceptance for the §7 implementer:

1. An arm64 guest linked against the arm64 `openssl@4` performs
   `EVP_MD_fetch("SHA256")` + `RAND_bytes` with
   `TL_TRACE_IMPORTS=1` showing: dep constructor →
   `__cxa_atexit` (TL) → `OPENSSL_init_crypto` → guest (not host) →
   clean `OPENSSL_cleanup` at exit, exit code preserved.
2. `EVP_MD_fetch("MD4")` (legacy-only) succeeds after §7.2 and
   fails with a queued OpenSSL error (not a TL crash) before it.
3. 8 guest threads racing their first EVP fetch complete without
   deadlock; nested-once synthetic guest (§5.1) completes.
4. `OPENSSL_CONF=/etc/ssl/openssl.cnf` guest run: init succeeds,
   one `TL_TRACE_IMPORTS` note about the untranslated path, default
   algorithms work. `OPENSSL_CONF` unset: the §3.3-translated
   Homebrew cnf is the one read (verifiable via a config-only
   setting taking effect).
5. Explicit `OPENSSL_cleanup()` then further fetches re-initialize
   (§2.4) under the §5.4 shadow table.
6. A guest thread that used OpenSSL error stacks exits (join and
   detach paths) with no native call into guest code (§5.3) —
   ASan/host-guard clean.
