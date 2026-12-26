//! Slice 97 — build wiring: delegate the `tl` build from Automake to Cargo.
//!
//! Build sources analyzed (read in full for this slice; nothing else edited):
//! - `Makefile.am` (37 lines): `AM_CFLAGS` (L1, `-O2 -g -Wall -Wextra
//!   -Wno-unused-parameter -arch x86_64 -isysroot $(SDK)`), `bin_PROGRAMS = tl`
//!   + `tl_SOURCES` + `tl_LDADD = host_call.o` (L3-5), the `host_call.o`
//!   assembly rule (L7-8), `all-local` + the `tl-run`/`tl-info`/
//!   `tl-list-imports` copies (L10-13), `install-exec-hook` (L15-16),
//!   `clean-local` (L18-19), `TESTS_ENVIRONMENT`/`TESTS` + `test: check`
//!   (L21-25), `guests` (L27-30) and `app` (L32-37).
//! - `configure.ac` (8 lines): `AC_PREREQ([2.71])`, `AC_INIT([amdora]
//!   [0.5.0], ...)`, `AM_INIT_AUTOMAKE([foreign -Wall -Werror
//!   subdir-objects])`, `AC_PROG_CC`, `SDK=$(xcrun --sdk macosx
//!   --show-sdk-path ...)`, `AC_SUBST([SDK])`, `AC_CONFIG_FILES([Makefile])`,
//!   `AC_OUTPUT`.
//! - `.gitignore` (29 lines): `/tl`, `/tl-run`, `/tl-info`,
//!   `/tl-list-imports` (L1-4), `*.o` (L24), and the Automake-generated
//!   files block (L9-23) noting regeneration via `autoreconf -fi`.
//! - Consumers checked so the proposal does not break them:
//!   `tests/run-tests.sh` (uses `$BUILDDIR/tl` and `$BUILDDIR/tl-run`
//!   L12-22, and its own `xcrun` L3 — independent of `$(SDK)`),
//!   `Formula/amdora.rb` (`system "make", "all"` then installs `tl`,
//!   `tl-run`, `tl-info`, `tl-list-imports` from the build root, L14-15).
//! - Current tree state: `src/` still holds the C sources
//!   (`memory.c loader.c interp.c hostcall.c main.c tl.h`, `host_call.s`,
//!   `macho.h trampoline.h vm.h`); there is no `Cargo.toml`, `build.rs`,
//!   or `Cargo.lock` anywhere in the tree yet — creating the crate is a
//!   sibling slice's job, this slice only designs the wiring to it.
//!
//! What this file is: (a) the proposed `Makefile.am` / `configure.ac` /
//! `.gitignore` diffs, written as documentation below, and (b) a small,
//! real, std-only Rust helper (`cargo_build` module) for locating
//! `cargo` and the macOS SDK — the same lookups `configure.ac` and the
//! Makefile recipes perform in shell. It is NOT wired into any build
//! yet (see TODO 1). `Makefile.am` itself is deliberately not edited.
//!
//! ---------------------------------------------------------------------------
//! Proposed `Makefile.am` changes (cargo-delegating, transitional)
//! ---------------------------------------------------------------------------
//!
//! Design in one paragraph: Automake stops compiling/linking C for `tl`.
//! `all-local` gains a `cargo-build` step that runs Cargo with an
//! explicit manifest path, target dir under the *build* dir, and the
//! pinned host triple, then copies Cargo's binary to `./tl` in the
//! build root. Everything downstream of `./tl` — the three copies, the
//! install hook's copy loop, `TESTS`, `guests`, `app`, `test` — is kept
//! verbatim so existing scripts (`run-tests.sh`, the Homebrew formula)
//! see identical file names in identical places.
//!
//! Line-by-line disposition of the current `Makefile.am`:
//! - L1 `AM_CFLAGS`: KEPT, but now only for the transitional
//!   `host_call.o` rule (L7-8) and the first `guests` loop (L29), which
//!   both still consume it. It no longer applies to `tl` itself (Cargo
//!   profiles replace `-O2 -g`; see "flags parity" below). End state
//!   (TODO 5): inline its tokens into those two recipes or drop the
//!   variable with the assembly port.
//! - L3 `bin_PROGRAMS = tl`: REMOVED. Automake's C link rule is exactly
//!   what is being delegated away; keeping `bin_PROGRAMS` would make
//!   Automake try to link `tl` from `tl_OBJECTS`. Consequence: nothing
//!   installs `./tl` any more, so the `install-exec-hook` (L15-16) gains
//!   one install line (below) — its copy loop is unchanged.
//! - L4 `tl_SOURCES`: REMOVED from Automake; replaced by Cargo's
//!   `[[bin]] name = "tl"` (assumed crate shape below). The Rust sources
//!   must be added to `EXTRA_DIST` so `make dist` ships them (TODO 3).
//! - L5 `tl_LDADD = host_call.o`: REMOVED at the Automake level.
//!   Transitional link of the still-assembly `src/host_call.s` moves to
//!   Cargo's `build.rs`, fed the object path via the `TL_HOST_CALL_O`
//!   env var (below); end state deletes both when the asm is ported.
//! - L7-8 `host_call.o` rule: KEPT verbatim (transitional). `cargo-build`
//!   depends on it, so ordering is still Make's, not Cargo's.
//! - L10 `all-local`: gains `cargo-build` as first prerequisite.
//! - L12-13 copies (`cp tl $@`): KEPT verbatim.
//! - L15-16 `install-exec-hook`: KEPT, plus one prepended install pair
//!   (`MKDIR_P` + `INSTALL_PROGRAM`) because `bin_PROGRAMS` removal
//!   means `$(DESTDIR)$(bindir)/tl` no longer exists to copy from.
//!   `make install` depends on `all-am` first, so `./tl` (with copies)
//!   exists by hook time even from a clean tree.
//! - L18-19 `clean-local`: EXTENDED with `cargo clean` and removing
//!   `./tl`/`host_call.o` (see snippet; `|| true` guards a missing
//!   manifest/lock acquired mid-transition).
//! - L21-22 `TESTS_ENVIRONMENT`/`TESTS`: KEPT verbatim. `make check`
//!   builds `all-am` (hence `all-local`, hence Cargo) before running
//!   `tests/run-tests.sh`, which needs `$BUILDDIR/tl` + `tl-run`.
//! - L24-25 `test: check`, `.PHONY`: KEPT; add `cargo-build` to `.PHONY`.
//! - L27-30 `guests`: KEPT verbatim (bare `clang`, `$(SDK)`,
//!   `$(AM_CFLAGS)`). Pre-existing quirk flagged, NOT fixed here: the
//!   first loop passes `-target arm64-apple-macosx13.0` *and*
//!   `$(AM_CFLAGS)`, which contains `-arch x86_64`; which flag wins is
//!   clang-driver behaviour worth verifying in its own slice (TODO 7).
//! - L32-37 `app`: KEPT verbatim (bare `clang`, `$(SDK)`, `codesign`).
//!   Its closing hint `./tl-run build/MiniApp.app` still works because
//!   `all-local` still produces `./tl-run`.
//!
//! Proposed replacement/addition text (recipe lines start with a TAB in
//! the real file; shown indented here):
//!
//! ```text
//! AM_CFLAGS = -O2 -g -Wall -Wextra -Wno-unused-parameter -arch x86_64 -isysroot $(SDK)
//! # AM_CFLAGS now only serves host_call.o (transitional) and guests;
//! # the tl binary itself is built by Cargo (see cargo-build below).
//!
//! CARGO ?= @CARGO@
//! TL_RUST_TARGET ?= x86_64-apple-darwin
//! TL_CARGO_PROFILE ?= release
//! CARGO_TARGET_DIR = $(abs_builddir)/target
//! # CARGO_TARGET_DIR uses '=' (not '?=') on purpose: the default must
//! # follow the build dir for VPATH/out-of-tree builds, while a
//! # command-line override (`make CARGO_TARGET_DIR=...`) still wins.
//! # Quoting below matters: this repo may live under a path with spaces.
//!
//! # bin_PROGRAMS / tl_SOURCES / tl_LDADD deleted; no Automake C link.
//!
//! host_call.o: src/host_call.s
//!     $(CC) $(AM_CFLAGS) -c $(srcdir)/src/host_call.s -o $@
//!
//! .PHONY: cargo-build
//! cargo-build: host_call.o
//!     TL_HOST_CALL_O=$(abs_builddir)/host_call.o SDKROOT=$(SDK) \
//!       "$(CARGO)" build --manifest-path "$(srcdir)/Cargo.toml" \
//!       --target-dir "$(CARGO_TARGET_DIR)" \
//!       --target $(TL_RUST_TARGET) --profile $(TL_CARGO_PROFILE)
//!     cp "$(CARGO_TARGET_DIR)/$(TL_RUST_TARGET)/$(TL_CARGO_PROFILE)/tl" tl
//!
//! all-local: cargo-build tl-run tl-info tl-list-imports
//!
//! tl-run tl-info tl-list-imports: tl
//!     cp tl $@
//!
//! install-exec-hook:
//!     $(MKDIR_P) $(DESTDIR)$(bindir)
//!     $(INSTALL_PROGRAM) tl $(DESTDIR)$(bindir)/tl
//!     for b in tl-run tl-info tl-list-imports; do cp $(DESTDIR)$(bindir)/tl $(DESTDIR)$(bindir)/$$b; done
//!
//! clean-local:
//!     rm -f tl-run tl-info tl-list-imports tl host_call.o
//!     "$(CARGO)" clean --manifest-path "$(srcdir)/Cargo.toml" --target-dir "$(CARGO_TARGET_DIR)" 2>/dev/null || true
//!
//! TESTS_ENVIRONMENT = SRCDIR='$(abs_srcdir)' BUILDDIR='$(abs_builddir)'
//! TESTS = tests/run-tests.sh
//!
//! test: check
//! .PHONY: test guests app cargo-build
//!
//! EXTRA_DIST = Cargo.toml Cargo.lock build.rs \
//!     src/main.rs src/host_call.s
//! # ^ incomplete placeholder: list EVERY Rust source here (or
//! #   generate the list) before relying on `make dist` (TODO 3).
//! ```
//!
//! Why `--profile` instead of `--release`: `--release` is shorthand for
//! `--profile release`; spelling the profile makes the output path a
//! pure function of `TL_CARGO_PROFILE`, so overriding the profile can
//! never silently copy from the wrong directory. `cargo-build` is
//! `.PHONY`: Cargo itself decides whether anything is stale (it does
//! not touch the binary on a no-op build), and the copy is idempotent —
//! same net behaviour as today's `cp tl $@` on every build.
//!
//! Assumed crate shape (owned by the crate-creation slice, recorded
//! here because the Makefile depends on every name in it):
//!
//! ```text
//! [package]
//! name = "amdora"
//! version = "0.5.0"          # must match AC_INIT version (TODO 8)
//! edition = "2021"
//!
//! [[bin]]
//! name = "tl"
//! path = "src/main.rs"
//!
//! [profile.release]
//! debug = true               # retains -g parity (see flags parity)
//! ```
//!
//! Flags parity: `-O2 -g` (L1) has no exact Cargo equivalent — release
//! defaults to `opt-level = 3`, and `debug = true` in the release
//! profile restores symbols without affecting optimisation. Confirm
//! binary size/behaviour once at integration (TODO 4); do not add
//! `-C opt-level=2` via `RUSTFLAGS` in the Makefile, keep it in
//! `Cargo.toml` where Cargo caches it correctly.
//!
//! The triple is pinned (`x86_64-apple-darwin`) because L1's
//! `-arch x86_64` and the formula's `depends_on arch: :x86_64` both
//! require an Intel host binary even when a developer's default target
//! is `aarch64-apple-darwin`. `rustup target add x86_64-apple-darwin`
//! is a prerequisite on arm64 dev machines (TODO 6).
//!
//! `SDKROOT=$(SDK)` keeps one source of truth: `configure.ac`'s xcrun
//! probe feeds both the clang recipes and Cargo/rustc's linker, which
//! otherwise re-derives the SDK itself. If `SDK` is empty (no xcrun),
//! Cargo still works via rustc's own SDK lookup, but `guests`/`app`
//! break exactly as they do today — unchanged behaviour, see
//! configure.ac notes.
//!
//! VPATH/out-of-tree: `--manifest-path $(srcdir)/...` reads sources
//! from the source tree while `--target-dir $(abs_builddir)/target`
//! and the `./tl` copy land in the build tree, mirroring how
//! `TESTS_ENVIRONMENT` already splits `SRCDIR`/`BUILDDIR`. In-tree
//! builds (current practice, and the formula's) make the two coincide.
//!
//! ---------------------------------------------------------------------------
//! Proposed `configure.ac` adjustments
//! ---------------------------------------------------------------------------
//!
//! ```text
//! AC_PREREQ([2.71])
//! AC_INIT([amdora],[0.5.0],[https://github.com/flakesonnix/Amdora/issues])
//! AM_INIT_AUTOMAKE([foreign -Wall -Werror subdir-objects])
//! AC_PROG_CC
//! AC_PATH_PROG([CARGO],[cargo])
//! AS_IF([test -z "$CARGO"],[
//!   AC_MSG_ERROR([cargo is required to build tl; install Rust (e.g. via rustup)])
//! ])
//! AC_SUBST([CARGO])
//! SDK=$(xcrun --sdk macosx --show-sdk-path 2>/dev/null)
//! AC_SUBST([SDK])
//! AC_CONFIG_FILES([Makefile])
//! AC_OUTPUT
//! ```
//!
//! - `AC_PROG_CC`: KEEP, for now. It is no longer needed to compile
//!   `tl`, but three things still want a configured C compiler:
//!   (1) the transitional `host_call.o` rule uses `$(CC)` (L8);
//!   (2) rustc's final link on macOS drives `cc`, and a `build.rs`
//!   using the `cc` crate (the likely end-state for `host_call.s`)
//!   reads `CC`/`TARGET_CC` from the environment — failing at
//!   configure time beats failing deep inside Cargo;
//!   (3) dropping it is a behaviour change to test separately
//!   (Automake substitutes its own `CC=cc` default in some paths, and
//!   the `guests`/`app` recipes use bare `clang`, not `$(CC)`, so they
//!   neither need nor benefit from it today). Dropping `AC_PROG_CC`
//!   becomes a clean follow-up once TODO 5 (assembly port) lands.
//! - `AC_PATH_PROG([CARGO],...)` + hard error: new. `CARGO` is
//!   substituted as `@CARGO@` for the Makefile's `CARGO ?=` default,
//!   so a non-PATH cargo (rustup shims, `~/.cargo/bin`) is found the
//!   same way the shell finds it. Failing at configure time matches
//!   how a missing `clang` would surface today (late, at first recipe).
//! - Rust target presence (`x86_64-apple-darwin` installed): NOT
//!   checked in configure, deliberately. `rustc --print target-list`
//!   lists *known* targets, not *installed* ones, so a configure probe
//!   would false-pass. Cargo's own error ("can't find crate for
//!   `std` ... needs rust-std component") is clearer than anything
//!   shell can cheaply produce. The helper below still exposes
//!   `rust_target_installed()` (sysroot `lib/rustlib/<triple>/lib`
//!   existence) for a future `build.rs`/xtask check.
//! - `SDK` substitution: KEEP VERBATIM, assignment and `AC_SUBST`
//!   alike. Still consumed by `guests` (L29-30), `app` (L34), the
//!   transitional `host_call.o` rule via `AM_CFLAGS`, and now Cargo via
//!   `SDKROOT=$(SDK)`. Dropping it would silently change `guests`/
//!   `app` to "whatever `clang` defaults to" — an unreviewed behaviour
//!   change hiding inside a build-wiring slice. Its current
//!   empty-on-failure semantics (no `xcrun`) are likewise preserved;
//!   adding an `AC_MSG_WARN` for empty `SDK` is safe polish (TODO 6).
//! - `subdir-objects`: now unused (no C objects in subdirs once `tl`
//!   is Cargo's), but harmless to keep during transition; remove with
//!   the same follow-up that drops `AC_PROG_CC` (TODO 5).
//! - `AC_INIT` version `0.5.0` duplicates the assumed Cargo package
//!   version. Nothing substitutes one from the other today; keep both
//!   literals until a single-sourcing slice decides (TODO 8).
//! - After editing either file: regenerate with `autoreconf -fi`
//!   (per `.gitignore` L9). `Makefile.in`, `configure`, `aclocal.m4`
//!   are generated and gitignored — never hand-edit them (TODO 2).
//!
//! ---------------------------------------------------------------------------
//! Proposed `.gitignore` additions
//! ---------------------------------------------------------------------------
//!
//! Append (deliberately just one line, anchored at the repo root):
//!
//! ```text
//! # Cargo build output (Makefile delegates tl to Cargo; rust-port/97)
//! /target/
//! ```
//!
//! - `/target/` anchored, not `**/target/`: only this project's
//!   in-tree build dir should be ignored; nested checkouts/agents
//!   trees keep their own rules.
//! - Out-of-tree builds put the target dir under the builddir, outside
//!   the repo — nothing to ignore there.
//! - `Cargo.lock` is NOT ignored: this is a binary crate, and the
//!   lockfile is what makes `make` reproducible across machines.
//! - Existing lines already cover the rest: `/tl*` (L1-4) for the
//!   copies in the build root, `*.o` (L24) for transitional
//!   `host_call.o`. A future `rust-toolchain.toml` pin file should
//!   likewise be committed, not ignored.
//!
//! ---------------------------------------------------------------------------
//! TODOs (integration)
//! ---------------------------------------------------------------------------
//! 1. This helper module is unwired by design. Its eventual home is a
//!    `build.rs` or `xtask`-style binary (it must not be linked into
//!    `[[bin]] tl`); the functions are written so that move is a copy.
//! 2. Apply the diffs above, run `autoreconf -fi && ./configure`, then
//!    verify from clean: `make`, `make check` (tests), `make guests`,
//!    `make app`, `make install DESTDIR=...` (hook copies), `make
//!    clean` (target dir gone), plus one VPATH build. `Makefile.am` /
//!    `configure.ac` were not edited by this slice.
//! 3. `EXTRA_DIST`: enumerate every committed Rust source (and
//!    `build.rs`, `Cargo.lock`) or `make dist` ships a crate that
//!    cannot build. A `$(shell find ...)` list works but is opaque;
//!    prefer an explicit list maintained with the crate slice.
//! 4. Flags parity check: `[profile.release] debug = true` vs old
//!    `-O2 -g`; compare size/symbols once, keep the decision in
//!    `Cargo.toml`, not in `RUSTFLAGS`.
//! 5. End state after the `host_call.s` port: delete the `host_call.o`
//!    rule + `TL_HOST_CALL_O` plumbing, inline/drop `AM_CFLAGS` (mind
//!    `guests` L29), drop `AC_PROG_CC` and `subdir-objects`, re-verify
//!    TODO 2's list. Alternative transitional shape: assemble via the
//!    `cc` crate in `build.rs` and delete the Make rule immediately —
//!    pick one path at integration, don't keep both.
//! 6. Prerequisites/docs: `rustup target add x86_64-apple-darwin` on
//!    arm64 dev machines; optional empty-`SDK` warning in configure.
//!    Also: `Formula/amdora.rb` needs `depends_on "rust"` (or
//!    equivalent) once `make all` invokes Cargo — out of this slice.
//! 7. `guests` L29 `-arch x86_64` vs `-target arm64-...` ordering
//!    quirk: verify actual guest arch produced; fix in its own slice,
//!    not here (proposal above preserves tokens verbatim).
//! 8. Single-source the `0.5.0` version (`AC_INIT` vs `[package]`).
//! 9. Verified at authoring time with the rustup toolchain found
//!    under `~/.rustup/toolchains/` (not on the default `PATH`):
//!    `rustc --edition 2021 --test 97-makefile-cargo.rs` builds clean
//!    (also as `--crate-type lib`, no warnings) and all 6 in-file
//!    tests pass. Re-run that as the first integration step.

/// Build-tool location helpers mirroring the shell logic in
/// `configure.ac` (`SDK=$(xcrun --sdk macosx --show-sdk-path ...)`),
/// the proposed Makefile (`CARGO ?=` + `SDKROOT=$(SDK)`), and Cargo's
/// own conventions (`$CARGO` env var, `<target-dir>/<triple>/<profile>/tl`
/// output layout). Std-only so it can live in a `build.rs` unchanged.
///
/// Precedence, matching the wiring proposed above:
/// - cargo: `$CARGO` (when it names an existing file) → `cargo` on `$PATH`.
/// - SDK: `$SDKROOT` → `$SDK` (the configure-substituted value, passed
///   through the environment by Make) → `xcrun --sdk macosx
///   --show-sdk-path`. Empty env values count as unset — configure
///   substitutes an empty `SDK` when `xcrun` is absent, and treating
///   `""` as a path would be a bug the shell version does not have.
///   Directory existence is required for env-provided SDKs.
pub mod cargo_build {
    use std::env;
    use std::ffi::{OsStr, OsString};
    use std::fmt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// Host triple of the `tl` binary. Pinned, not `env!("TARGET")`:
    /// it must match `Makefile.am` L1's `-arch x86_64` and the
    /// formula's `arch: :x86_64` requirement even when the developer
    /// machine's default target is `aarch64-apple-darwin`.
    pub const HOST_TRIPLE: &str = "x86_64-apple-darwin";
    /// Binary name in Cargo.toml's `[[bin]]` and in the Makefile copies.
    pub const BINARY_NAME: &str = "tl";
    /// `xcrun` SDK selector, as in `configure.ac` L5.
    pub const MACOS_SDK: &str = "macosx";
    /// Default Cargo profile directory (`--profile release`).
    pub const DEFAULT_PROFILE: &str = "release";

    /// Why a tool/SDK lookup failed. The shell originals fail silently
    /// (empty `SDK`, recipe `command not found`); callers in Rust get
    /// the three distinct causes instead.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum LocateError {
        /// Neither `$CARGO` nor a `cargo` on `$PATH` named a real file.
        CargoNotFound,
        /// `xcrun` ran but exited non-zero / could not be spawned.
        XcrunFailed(String),
        /// `xcrun` output had no non-empty line.
        EmptySdkOutput,
        /// A value was found but is not an existing directory.
        NotADirectory(PathBuf),
    }

    impl fmt::Display for LocateError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                LocateError::CargoNotFound => write!(
                    f,
                    "cargo not found: set $CARGO or put cargo on $PATH \
                     (install Rust, e.g. via rustup)"
                ),
                LocateError::XcrunFailed(why) => {
                    write!(f, "xcrun --sdk {MACOS_SDK} --show-sdk-path failed: {why}")
                }
                LocateError::EmptySdkOutput => {
                    write!(f, "xcrun printed no SDK path")
                }
                LocateError::NotADirectory(p) => {
                    write!(f, "{} is not an existing directory", p.display())
                }
            }
        }
    }

    impl std::error::Error for LocateError {}

    /// Non-empty env value. Empty string ⇒ `None` (see module docs:
    /// configure substitutes `SDK` as empty when `xcrun` is missing).
    pub fn env_nonempty(name: &str) -> Option<OsString> {
        env::var_os(name).filter(|v| !v.is_empty())
    }

    /// First `program` that is a regular file, searching `path`
    /// (`PATH`-format). A `program` containing a path separator is
    /// checked directly instead of via the search path. Returns the
    /// candidate as constructed (no canonicalization), mirroring how
    /// a shell resolves a command name.
    pub fn find_on_path(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
        let program_path = Path::new(program);
        if program_path.components().count() > 1 {
            return program_path.is_file().then(|| program_path.to_path_buf());
        }
        let path = path?;
        env::split_paths(path)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
    }

    /// Cargo resolution with injected env values (testable core of
    /// [`locate_cargo`]): `$CARGO` first if it names a file, then a
    /// `$PATH` search for `cargo`.
    pub fn locate_cargo_from(
        cargo_env: Option<&OsStr>,
        path: Option<&OsStr>,
    ) -> Result<PathBuf, LocateError> {
        if let Some(cargo) = cargo_env.filter(|v| !v.is_empty()) {
            let candidate = PathBuf::from(cargo);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        find_on_path("cargo", path).ok_or(LocateError::CargoNotFound)
    }

    /// Locate `cargo`: `$CARGO` env, else `$PATH`. (Cargo itself sets
    /// `$CARGO` for build scripts; Make's `CARGO ?=` covers the rest.)
    pub fn locate_cargo() -> Result<PathBuf, LocateError> {
        locate_cargo_from(env_nonempty("CARGO").as_deref(), env::var_os("PATH").as_deref())
    }

    /// Parse `xcrun --show-sdk-path` stdout: first non-empty line,
    /// trimmed. `xcrun` prints exactly one path; taking the first
    /// line also tolerates any warning noise on later lines.
    pub fn parse_xcrun_output(raw: &str) -> Result<PathBuf, LocateError> {
        raw.lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(PathBuf::from)
            .ok_or(LocateError::EmptySdkOutput)
    }

    /// SDK resolution with injected values (testable core of
    /// [`locate_macos_sdk`]): `$SDKROOT`, then `$SDK`, each required
    /// to be an existing directory; finally the `xcrun` output passed
    /// in. `None` for env values means "unset or empty".
    pub fn locate_macos_sdk_from(
        sdkroot: Option<&OsStr>,
        sdk: Option<&OsStr>,
        xcrun_output: Option<&str>,
    ) -> Result<PathBuf, LocateError> {
        for value in [sdkroot, sdk].into_iter().flatten() {
            if value.is_empty() {
                continue;
            }
            let candidate = PathBuf::from(value);
            if candidate.is_dir() {
                return Ok(candidate);
            }
            return Err(LocateError::NotADirectory(candidate));
        }
        match xcrun_output {
            Some(raw) => parse_xcrun_output(raw),
            None => Err(LocateError::XcrunFailed(
                "no $SDKROOT/$SDK and xcrun was not consulted".to_string(),
            )),
        }
    }

    /// Locate the macOS SDK: `$SDKROOT` → `$SDK` → `xcrun`.
    /// The `xcrun` invocation is byte-identical to `configure.ac` L5.
    pub fn locate_macos_sdk() -> Result<PathBuf, LocateError> {
        let sdkroot = env_nonempty("SDKROOT");
        let sdk = env_nonempty("SDK");
        // Short-circuit the subprocess when the env already answers:
        // keeps `xcrun` (slow, and absent off-macOS) off the hot path.
        if let Ok(found) = locate_macos_sdk_from(sdkroot.as_deref(), sdk.as_deref(), None) {
            return Ok(found);
        }
        if [sdkroot.as_deref(), sdk.as_deref()]
            .into_iter()
            .flatten()
            .any(|v| !v.is_empty())
        {
            // An env value was set but rejected above; surface that
            // error verbatim instead of masking it with xcrun output.
            return locate_macos_sdk_from(sdkroot.as_deref(), sdk.as_deref(), None);
        }
        let output = Command::new("xcrun")
            .args(["--sdk", MACOS_SDK, "--show-sdk-path"])
            .output()
            .map_err(|e| LocateError::XcrunFailed(e.to_string()))?;
        if !output.status.success() {
            return Err(LocateError::XcrunFailed(format!(
                "exit status {}",
                output.status
            )));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        locate_macos_sdk_from(None, None, Some(&text))
    }

    /// Path of the built `tl` binary:
    /// `<target_dir>/<triple>/<profile>/tl` — the copy source in the
    /// proposed Makefile's `cargo-build` recipe. Keeping this as data
    /// (not string formatting) means paths with spaces survive: the
    /// argv builder below passes `PathBuf`s, never a shell string.
    pub fn cargo_binary_path(target_dir: &Path, triple: &str, profile: &str) -> PathBuf {
        target_dir.join(triple).join(profile).join(BINARY_NAME)
    }

    /// `cargo build` argv for the proposed recipe, as `OsString`s so
    /// no quoting is needed anywhere:
    /// `cargo build --manifest-path <m> --target-dir <d>
    ///            --target <triple> --profile <profile>`
    /// `--profile` (not `--release`) so the output path is a pure
    /// function of `profile` — see module-level design notes.
    pub fn cargo_build_argv(
        cargo: &Path,
        manifest_path: &Path,
        target_dir: &Path,
        triple: &str,
        profile: &str,
    ) -> Vec<OsString> {
        [
            cargo.as_os_str(),
            OsStr::new("build"),
            OsStr::new("--manifest-path"),
            manifest_path.as_os_str(),
            OsStr::new("--target-dir"),
            target_dir.as_os_str(),
            OsStr::new("--target"),
            OsStr::new(triple),
            OsStr::new("--profile"),
            OsStr::new(profile),
        ]
        .into_iter()
        .map(OsString::from)
        .collect()
    }

    /// `<sysroot>/lib/rustlib/<triple>/lib` — the directory whose
    /// existence proves `rustup target add <triple>` was run. This is
    /// the probe `configure.ac` deliberately does NOT do in shell
    /// (see slice docs); exposed here for a future build.rs check.
    pub fn rust_lib_dir(sysroot: &Path, triple: &str) -> PathBuf {
        sysroot.join("lib").join("rustlib").join(triple).join("lib")
    }

    /// True iff the standard library for `triple` is installed under
    /// `sysroot` (as printed by `rustc --print sysroot`).
    pub fn rust_target_installed(sysroot: &Path, triple: &str) -> bool {
        rust_lib_dir(sysroot, triple).is_dir()
    }
}

/// Convenience re-export at crate root (the file is compiled
/// standalone in the rust-port tree, so callers/tests use
/// `cargo_build::...` or these aliases interchangeably).
pub use cargo_build::{
    cargo_binary_path, cargo_build_argv, find_on_path, locate_cargo, locate_cargo_from,
    locate_macos_sdk, locate_macos_sdk_from, parse_xcrun_output, rust_lib_dir,
    rust_target_installed, LocateError, BINARY_NAME, DEFAULT_PROFILE, HOST_TRIPLE, MACOS_SDK,
};

#[cfg(test)]
mod tests {
    use super::cargo_build::*;
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;

    /// Unique-ish scratch dir under the system temp dir; caller
    /// removes it. Test names are folded in so parallel tests using
    /// different labels do not collide.
    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "amdora-slice97-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[test]
    fn xcrun_output_is_trimmed_to_first_nonempty_line() {
        let parsed = parse_xcrun_output("  /sdk/MacOSX.sdk \n\n").unwrap();
        assert_eq!(parsed, PathBuf::from("/sdk/MacOSX.sdk"));
        assert_eq!(
            parse_xcrun_output(" \n\t\n"),
            Err(LocateError::EmptySdkOutput)
        );
    }

    #[test]
    fn sdk_precedence_sdkroot_then_sdk_then_xcrun() {
        let dir = scratch_dir("sdk");
        // A real directory passes for both env slots.
        assert_eq!(
            locate_macos_sdk_from(
                Some(dir.as_os_str()),
                Some("/nonexistent-sdk".as_ref()),
                Some("/from/xcrun\n"),
            )
            .unwrap(),
            dir
        );
        // Empty SDKROOT is skipped (configure-empty case), SDK wins.
        assert_eq!(
            locate_macos_sdk_from(
                Some("".as_ref()),
                Some(dir.as_os_str()),
                Some("/from/xcrun\n"),
            )
            .unwrap(),
            dir
        );
        // Neither set: xcrun output is used.
        assert_eq!(
            locate_macos_sdk_from(None, None, Some("/from/xcrun\n")).unwrap(),
            PathBuf::from("/from/xcrun")
        );
        // Set-but-missing env value is an error, not a silent fallthrough.
        assert!(matches!(
            locate_macos_sdk_from(
                Some("/definitely/not/here".as_ref()),
                None,
                Some("/from/xcrun\n"),
            ),
            Err(LocateError::NotADirectory(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cargo_env_wins_then_path_search() {
        let dir = scratch_dir("cargo");
        let fake_cargo = dir.join("cargo");
        fs::write(&fake_cargo, b"").unwrap();
        let path_var = std::env::join_paths([&dir]).unwrap();
        // $CARGO naming a real file wins over $PATH.
        assert_eq!(
            locate_cargo_from(Some(fake_cargo.as_os_str()), None).unwrap(),
            fake_cargo
        );
        // No usable $CARGO: PATH search finds it.
        assert_eq!(
            locate_cargo_from(Some("".as_ref()), Some(path_var.as_os_str())).unwrap(),
            fake_cargo
        );
        // Neither: the configure.ac-style hard error, as data.
        let empty_path = std::env::join_paths([std::env::temp_dir()]).unwrap();
        assert_eq!(
            locate_cargo_from(None, Some(empty_path.as_os_str())),
            Err(LocateError::CargoNotFound)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_on_path_handles_direct_paths() {
        let dir = scratch_dir("path");
        let tool = dir.join("my-tool");
        fs::write(&tool, b"").unwrap();
        assert_eq!(
            find_on_path(tool.to_str().unwrap(), None),
            Some(tool.clone())
        );
        assert_eq!(find_on_path("/definitely/not/here/tool", None), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_path_and_argv_match_the_makefile_recipe() {
        let target_dir = PathBuf::from("/build dir/target"); // space on purpose
        assert_eq!(
            cargo_binary_path(&target_dir, HOST_TRIPLE, DEFAULT_PROFILE),
            PathBuf::from("/build dir/target/x86_64-apple-darwin/release/tl")
        );
        let argv = cargo_build_argv(
            &PathBuf::from("/home/u/.cargo/bin/cargo"),
            &PathBuf::from("/src/Cargo.toml"),
            &target_dir,
            HOST_TRIPLE,
            DEFAULT_PROFILE,
        );
        let expected: Vec<OsString> = [
            "/home/u/.cargo/bin/cargo",
            "build",
            "--manifest-path",
            "/src/Cargo.toml",
            "--target-dir",
            "/build dir/target",
            "--target",
            "x86_64-apple-darwin",
            "--profile",
            "release",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(argv, expected);
    }

    #[test]
    fn rust_target_installed_checks_lib_rustlib_layout() {
        let dir = scratch_dir("rustlib");
        assert!(!rust_target_installed(&dir, HOST_TRIPLE));
        fs::create_dir_all(rust_lib_dir(&dir, HOST_TRIPLE)).unwrap();
        assert!(rust_target_installed(&dir, HOST_TRIPLE));
        assert!(!rust_target_installed(&dir, "aarch64-apple-darwin"));
        let _ = fs::remove_dir_all(&dir);
    }
}



