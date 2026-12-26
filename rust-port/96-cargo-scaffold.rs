// Slice 96: Cargo scaffold — replacing the Autotools build with a Cargo design.
//
// Build sources analyzed:
// - `Makefile.am:1-37`
//   * `:1`     `AM_CFLAGS = -O2 -g -Wall -Wextra -Wno-unused-parameter
//              -arch x86_64 -isysroot $(SDK)` — applies to the host binary
//              AND (by expansion, `:29`) to the arm64 guest fixtures.
//   * `:3-5`   `bin_PROGRAMS = tl`; `tl_SOURCES = src/memory.c src/loader.c
//              src/interp.c src/hostcall.c src/main.c src/tl.h`;
//              `tl_LDADD = host_call.o`.
//   * `:7-8`   `host_call.o: src/host_call.s` built with
//              `$(CC) $(AM_CFLAGS) -c $(srcdir)/src/host_call.s`.
//   * `:10-19` `all-local` copies `tl` to `tl-run`/`tl-info`/
//              `tl-list-imports`; `install-exec-hook` repeats the copies on
//              the installed `tl`; `clean-local` removes the copies.
//   * `:21-25` `TESTS_ENVIRONMENT = SRCDIR=… BUILDDIR=…`,
//              `TESTS = tests/run-tests.sh`, `test: check`.
//   * `:27-30` `guests:` clang-builds every `tests-src/*.c` for
//              `arm64-apple-macosx13.0` (plus `hello`/`fib`/`args` as
//              nostdlib/static `-Wl,-e,__start`) into `testdata/`.
//   * `:32-37` `app:` clang-builds `apps/MiniApp/main.m` (Cocoa) into
//              `build/MiniApp.app`, copies `Info.plist`, best-effort
//              `codesign` (`|| true`).
// - `configure.ac:1-8` — `AC_INIT([amdora],[0.5.0],[…issues URL])`,
//   `AM_INIT_AUTOMAKE([foreign -Wall -Werror subdir-objects])`,
//   `AC_PROG_CC`, and the ONLY substantive check:
//   `SDK=$(xcrun --sdk macosx --show-sdk-path 2>/dev/null)` (`:5`),
//   `AC_SUBST([SDK])`. No header/library/feature checks at all.
// - Cross-checked (dispatch/asm/test contracts the build must preserve):
//   `src/main.c:197-220` (argv0/subcommand dispatch, exit codes 2/126),
//   `src/host_call.s:1-142` (Mach-O x86_64 SysV asm: `_tl_host_call`,
//   `_tl_host_call_fp`, `_tl_imp_trampoline`),
//   `tests/run-tests.sh:3-23` (recomputes SDK via `xcrun` itself, then
//   invokes both `$BUILDDIR/tl info …` and `$BUILDDIR/tl-run …`), and
//   `src/hostcall.c` call sites of the three asm symbols (all referenced,
//   so a single-object archive/`link-arg` cannot be dropped as unreferenced).
//
// Makefile/configure -> Cargo mapping:
//   configure.ac (version/SDK/CC)  -> `[package] version` + `build.rs`/`sdk`
//   Makefile.am tl_SOURCES/LDADD   -> `[lib]` + one `[[bin]]`, std-only,
//                                     `host_call.o` assembled by `build.rs`
//   AM_CFLAGS -O2/-g/-arch x86_64  -> `[profile.release] opt-level=2,
//                                     debug=true` + pinned host target
//                                     `x86_64-apple-darwin` (see (b))
//   all-local/install-exec-hook    -> nothing in Cargo proper; a packaging
//                                     step copies the one `tl` binary to
//                                     `tl-run`/`tl-info`/`tl-list-imports`
//                                     (symlinks would also work). `build.rs`
//                                     must NOT do this: it runs on every
//                                     build and must not write to the source
//                                     tree or an install prefix.
//   TESTS=tests/run-tests.sh       -> `cargo test` for Rust unit tests plus
//                                     an integration harness (below) that
//                                     stages `tl`+copies and exports
//                                     SRCDIR/BUILDDIR for the shell script,
//                                     which is kept initially (its fixtures
//                                     are C by design).
//   guests / app                   -> NOT `build.rs` (no fixture builds as a
//                                     side effect of compiling `tl`); future
//                                     `cargo xtask guests|app`
//                                     (xtask reuses the same `sdk` module).
//
// TODOs (migration):
// - TODO(transition): this is the END state. While `memory.c`/`loader.c`/
//   `interp.c`/`hostcall.c` are still being ported slice-by-slice, a pure
//   `cargo build` would silently drop them. Interim options: keep
//   Autotools until the slices land, or extend the `build.rs` clang
//   `Command` pattern in (c) to `-c` each `.c` and link-arg the objects.
//   Decide explicitly; do not add the `cc` crate, the port is std-only.
// - TODO: pin the host target in `.cargo/config.toml`
//   (`[build] target = "x86_64-apple-darwin"` — that key does not exist in
//   `Cargo.toml`). On an Apple-Silicon host this needs the x86_64 stdlib
//   (`rustup target add x86_64-apple-darwin`) and Rosetta; verify.
// - TODO: `cargo:rustc-link-arg` needs a recent Cargo (stable since
//   1.64); if the MSRV floor is lower, fall back to archiving
//   `host_call.o` into `libhost_call.a` (`ar`) + `rustc-link-lib`.
// - TODO: `guests` expands `$(AM_CFLAGS)`, whose `-arch x86_64` sits next
//   to `-target arm64-apple-macosx13.0`; verify which wins under clang
//   before copying the recipe verbatim into xtask.
// - TODO: replace `tests/run-tests.sh` with a Rust harness (xtask test /
//   integration test) once the C fixtures are built by xtask; until then
//   stage the argv0 copies next to `tl` in the target dir.
// - TODO: packaging: replace `install-exec-hook`/`clean-local` and the
//   Homebrew `Formula/` with `cargo build --release` + copies (or a future
//   `cargo xtask install`). Verify the x86_64 binary is ad-hoc signed and
//   runs under Rosetta.
// - TODO: fill `[package]` metadata this slice deliberately omits
//   (`license`, `repository`); do not invent values — take them from the
//   repo. `publish = false` is the safe default for an application.

/// (a) Proposed `Cargo.toml`, verbatim.
pub const CARGO_TOML: &str = r##"[package]
name = "amdora"
# AC_INIT([amdora],[0.5.0],...) in configure.ac:2 — Cargo.toml is now the
# single version source; there is no configure step.
version = "0.5.0"
edition = "2021"
description = "Translator for arm64 Mach-O guests on x86_64 macOS"
publish = false
build = "build.rs"

# Deliberately no [dependencies]: the port is std-only. The interpreter,
# loader, memory and host-call layers are hand-written slice modules on
# std; symbol resolution uses extern "C" blocks, not binding crates.
# (The host target is pinned in .cargo/config.toml, not here:
#   [build]
#   target = "x86_64-apple-darwin"
# because host_call.s is x86_64 SysV asm calling host libSystem — the
# translator itself must be an x86_64 binary even on Apple Silicon.)

[lib]
# Logic lives here so slices are plain modules (memory, loader, interp,
# hostcall, trampolines, cli) and are unit-testable under `cargo test`.
name = "amdora_tl"
path = "src/lib.rs"

[[bin]]
# Exactly one binary, named as bin_PROGRAMS was. Its argv0/subcommand
# dispatch (src/main.c:197-205) replaces the Makefile's cp copies; see
# the layout rationale below.
name = "tl"
path = "src/main.rs"

# AM_CFLAGS (-O2 -g) without the C-only warning flags; Rust's own
# warnings are on by default. No LTO: the C build had none.
[profile.release]
opt-level = 2
debug = true
"##;

// ---------------------------------------------------------------------------
// (b) Crate layout — RECOMMENDATION: lib + ONE bin with argv0 dispatch.
//
//   Cargo.toml  build.rs  .cargo/config.toml
//   src/sdk.rs                  shared by lib + build.rs via #[path] (see (d))
//   src/lib.rs                  pub mod memory, loader, interp, hostcall,
//                               trampoline, sdk, cli
//   src/main.rs                 fn main() -> ExitCode { cli::main() }
//   src/host_call.s             unchanged; assembled by build.rs
//   tests/run-tests.sh          kept initially (see header TODOs)
//
// Why not lib + 4 bins (tl, tl-run, tl-info, tl-list-imports)?
// 1. It duplicates what already exists: `src/main.c:198-204` IS a single
//    dispatcher — basename(argv0) containing "tl-info" => info, else
//    "tl-list" => imports, else "tl-run" => run, else argv[1] subcommand,
//    else bare `tl <path>` means run. Four bins would either re-implement
//    that logic four times or become four one-line argv0 stubs over a
//    shared lib dispatcher — i.e. the single bin with extra linking,
//    4x binary size (interp+hostcall linked into info/list-imports,
//    which only need the loader), and 4 artifacts to package/sign.
// 2. Compatibility is free this way: `tl info x`, `tl x` (implicit run),
//    and `tl-run x` (argv0) all keep working exactly as the tests and
//    the Makefile copies use them (`tests/run-tests.sh:12-13` uses both
//    spellings). The Makefile's `cp` copies become pure packaging.
// 3. The lib/bin split still gets the testability of separate bins:
//    `cli` dispatch is a pure function over argv (below), and info/
//    imports modes are ordinary lib functions callable from tests.
// Revisit only if splitting ever buys something real (e.g. a tiny
// standalone `tl-list-imports` for CI); the dispatcher makes that a
// local change, not a layout change.

/// CLI modes of the single `tl` binary, mirroring `src/main.c:200-204`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Run,
    Info,
    Imports,
}

/// Pure core of `main`'s dispatch: argv0 basename first, then subcommand.
///
/// Returns the mode and whether `first_arg` was consumed as a subcommand
/// (so the caller starts argv at index 2 vs 1, cf. `start=2` at
/// `src/main.c:203`). `None` means usage error (caller exits 2, as at
/// `src/main.c:205`).
///
/// Precedence and substring matching deliberately match C exactly:
/// `strstr(base,"tl-info")` wins over `strstr(base,"tl-list")`, which
/// wins over `strstr(base,"tl-run")`, and any argv0 *containing* those
/// substrings matches (not only exact equality).
pub fn resolve_mode(argv0: &str, first_arg: Option<&str>) -> Option<(Mode, bool)> {
    let base = argv0.rsplit('/').next().unwrap_or(argv0);
    if base.contains("tl-info") {
        Some((Mode::Info, false))
    } else if base.contains("tl-list") {
        Some((Mode::Imports, false))
    } else if base.contains("tl-run") {
        Some((Mode::Run, false))
    } else {
        match first_arg {
            Some("run") => Some((Mode::Run, true)),
            Some("info") => Some((Mode::Info, true)),
            Some("imports") => Some((Mode::Imports, true)),
            Some(_) => Some((Mode::Run, false)),
            None => None,
        }
    }
}

// ---------------------------------------------------------------------------
// (d) SDK path detection (`configure.ac:5`, `tests/run-tests.sh:3`).
//
// Lives in ONE std-only file usable from both crates that need it:
//   * lib:    `pub(crate) mod sdk;`            -> covered by `cargo test`
//   * build.rs: `#[path = "src/sdk.rs"] mod sdk;`
// A build script cannot import the library crate, and a second copy in
// `build.rs` would drift; the `#[path]` include shares the source. The
// module therefore uses only `std` and no `crate::` paths. (In this
// design slice it is shown as `pub mod sdk` so it compiles standalone.)
pub mod sdk {
    use std::fmt;
    use std::path::PathBuf;
    use std::process::Command;

    /// Failure to locate the macOS SDK. `configure.ac:5` hid all of these
    /// behind `2>/dev/null` and an empty `$(SDK)`; here they are errors
    /// the caller chooses how to handle (see `macos_sdk_path`).
    #[derive(Debug)]
    pub enum SdkError {
        Io(std::io::Error),
        /// `xcrun` ran but exited non-zero (e.g. no Xcode CLT).
        Failed {
            code: Option<i32>,
            stderr: String,
        },
        /// `xcrun` succeeded with empty/whitespace-only output.
        EmptyOutput,
        InvalidUtf8(std::str::Utf8Error),
    }

    impl fmt::Display for SdkError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                SdkError::Io(e) => write!(f, "failed to run xcrun: {e}"),
                SdkError::Failed { code, stderr } => {
                    write!(f, "xcrun failed (status {code:?}): {}", stderr.trim())
                }
                SdkError::EmptyOutput => write!(f, "xcrun returned an empty SDK path"),
                SdkError::InvalidUtf8(e) => write!(f, "xcrun output was not UTF-8: {e}"),
            }
        }
    }

    impl std::error::Error for SdkError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            match self {
                SdkError::Io(e) => Some(e),
                SdkError::InvalidUtf8(e) => Some(e),
                _ => None,
            }
        }
    }

    impl From<std::io::Error> for SdkError {
        fn from(e: std::io::Error) -> Self {
            SdkError::Io(e)
        }
    }

    /// Locate the macOS SDK, mirroring `xcrun --sdk macosx --show-sdk-path`.
    ///
    /// A non-empty `SDKROOT` environment variable wins (explicit user
    /// override, and what clang itself honours); otherwise `xcrun` is
    /// queried exactly as `configure.ac:5` did. Callers decide the policy
    /// on error: `build.rs` warns and assembles without `-isysroot`
    /// (assembling a header-free `.s` does not need it — strictly better
    /// than the Makefile, where an empty `$(SDK)` turned `-isysroot`
    /// into swallowing the next flag), while guest-fixture builds in
    /// xtask should propagate the error.
    pub fn macos_sdk_path() -> Result<PathBuf, SdkError> {
        if let Some(root) = std::env::var_os("SDKROOT") {
            if !root.is_empty() {
                return Ok(PathBuf::from(root));
            }
        }
        query_xcrun()
    }

    /// Run the same command as `configure.ac:5` / `tests/run-tests.sh:3`.
    pub fn query_xcrun() -> Result<PathBuf, SdkError> {
        let output = Command::new("xcrun")
            .args(["--sdk", "macosx", "--show-sdk-path"])
            .output()?;
        if !output.status.success() {
            return Err(SdkError::Failed {
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        parse_xcrun_output(&output.stdout)
    }

    /// Parse `xcrun` stdout: UTF-8, trimmed, non-empty. Pure, for tests.
    pub fn parse_xcrun_output(bytes: &[u8]) -> Result<PathBuf, SdkError> {
        let text = std::str::from_utf8(bytes).map_err(SdkError::InvalidUtf8)?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            Err(SdkError::EmptyOutput)
        } else {
            Ok(PathBuf::from(trimmed))
        }
    }
}

// ---------------------------------------------------------------------------
// (c) Assembling `src/host_call.s` in build.rs — DECISION: invoke clang
// via `std::process::Command` (cc-free: no `cc` crate, std only), NOT
// `core::arch::global_asm!`.
//
// Justification:
// 1. Fidelity: Makefile.am:8 is literally one compiler invocation,
//    `$(CC) $(AM_CFLAGS) -c src/host_call.s -o host_call.o`  with
//    `tl_LDADD = host_call.o`. Command reproduces it argument-for-
//    argument, and `src/host_call.s` stays the byte-for-byte source of
//    truth while hostcall is ported slice-by-slice. `global_asm!`
//    would fork the asm into a Rust string literal that must be kept
//    in sync, and its integrated-assembler/preprocessing model differs
//    from clang's Mach-O `.section __TEXT,__text` handling.
// 2. Linkage: the result is a real `.o` passed to the linker
//    (`cargo:rustc-link-arg`), exactly like `tl_LDADD`. With
//    `global_asm!` the code only exists inside the lib crate being
//    compiled, is gated on `cfg(target_arch = "x86_64")` at every use
//    site, and symbol references (e.g. `_tl_trampoline_handler`,
//    `host_call.s:136`) must be spelled as literals.
// 3. Failure behaviour: clang is already a hard prerequisite of this
//    project (`AC_PROG_CC`, guests, app). A missing/clashing clang
//    fails loudly with its own diagnostics; keeping `-arch x86_64`
//    explicit also stops an Apple-Silicon host clang from silently
//    assembling the SysV asm for arm64.
// Cost accepted: build.rs must track `cargo:rerun-if-changed` for the
// `.s` file (the sketch below does) and recognise `CC`/`TARGET` env vars.
//
// Intended `build.rs` (shown here as the logic the module implements;
// it cannot be compiled from this design slice — it is the template):
//
//     #[path = "src/sdk.rs"]
//     mod sdk;
//     // + host_build module below, copied verbatim
//
//     fn main() {
//         let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
//         let out_dir  = PathBuf::from(env::var_os("OUT_DIR").unwrap());
//         let target   = env::var("TARGET").unwrap();
//         host_build::ensure_supported_target(&target).expect("unsupported target");
//         let source = manifest.join("src/host_call.s");
//         println!("{}", host_build::rerun_if_changed(&source));
//         let sdk = match sdk::macos_sdk_path() {
//             Ok(p) => Some(p),
//             Err(e) => { eprintln!("warning: {e}; assembling without -isysroot"); None }
//         };
//         let cc = host_build::cc_program();
//         let out = host_build::host_object_path(&out_dir);
//         let obj = host_build::assemble_host_call(&host_build::AssembleSpec {
//             cc: &cc,
//             source: &source,
//             out: &out,
//             sdk: sdk.as_deref(),
//         }).expect("assembling host_call.s");
//         println!("{}", host_build::link_arg_directive(&obj));
//     }

/// Clang invocation assembling `host_call.s`; std-only. In the real tree
/// this module is pasted into `build.rs`; here it is a namespace so the
/// slice compiles and its argument building is reviewable/testable.
pub mod host_build {
    use std::fmt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    #[derive(Debug)]
    pub enum AssembleError {
        Io(std::io::Error),
        MissingSource(PathBuf),
        /// clang exited non-zero; carries its stderr (its diagnostics
        /// are the useful part, so they are not swallowed).
        ClangFailed { code: Option<i32>, stderr: String },
    }

    impl fmt::Display for AssembleError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                AssembleError::Io(e) => write!(f, "failed to run the assembler: {e}"),
                AssembleError::MissingSource(p) => {
                    write!(f, "asm source not found: {}", p.display())
                }
                AssembleError::ClangFailed { code, stderr } => {
                    write!(f, "assembling host_call.s failed (status {code:?}):\n{stderr}")
                }
            }
        }
    }

    impl std::error::Error for AssembleError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            match self {
                AssembleError::Io(e) => Some(e),
                _ => None,
            }
        }
    }

    impl From<std::io::Error> for AssembleError {
        fn from(e: std::io::Error) -> Self {
            AssembleError::Io(e)
        }
    }

    /// Everything `assemble_host_call` needs; explicit paths (no env
    /// reads) keep it usable/testable outside a real build script.
    pub struct AssembleSpec<'a> {
        /// Compiler driver; see `cc_program`.
        pub cc: &'a str,
        /// `src/host_call.s` (Makefile.am:8; `$(srcdir)` is the package
        /// root in Cargo's in-tree build model).
        pub source: &'a Path,
        /// Output object, conventionally `$OUT_DIR/host_call.o`.
        pub out: &'a Path,
        /// `Some` to pass `-isysroot <path>` (AM_CFLAGS, Makefile.am:1).
        pub sdk: Option<&'a Path>,
    }

    /// `CC` env var (Makefile.am:8 uses `$(CC)`), else `clang`.
    ///
    /// `clang`, not `cc`: the guests/app recipes already hard-code clang
    /// (Makefile.am:29-34) and Mach-O asm needs a Mach-O-capable driver.
    /// Limitation: a multi-word `CC` ("ccache clang") is word-split by
    /// make's shell but not by `Command::new`; take the first word and
    /// warn in build.rs if more follow (TODO if ccache is ever needed).
    pub fn cc_program() -> String {
        match std::env::var("CC") {
            Ok(v) if !v.trim().is_empty() => {
                v.split_whitespace().next().unwrap_or("clang").to_owned()
            }
            _ => "clang".to_owned(),
        }
    }

    /// The `host_call.o` path inside the build output directory.
    pub fn host_object_path(out_dir: &Path) -> PathBuf {
        out_dir.join("host_call.o")
    }

    /// `host_call.s` is x86_64 SysV Mach-O asm (it sets up rdi/rsi/…
    /// arguments and `xmm0-7`); only the pinned x86_64 host target can
    /// link it. Fail at build time with instructions instead of with
    /// assembler errors.
    pub fn ensure_supported_target(target: &str) -> Result<(), String> {
        if target == "x86_64-apple-darwin" {
            Ok(())
        } else {
            Err(format!(
                "amdora tl must be built for x86_64-apple-darwin (got {target}); \
                 use `cargo build --target x86_64-apple-darwin` \
                 (see .cargo/config.toml)"
            ))
        }
    }

    /// Assemble `spec.source` to `spec.out`, mirroring Makefile.am:8:
    /// `$(CC) -O2 -g -Wall -Wextra -Wno-unused-parameter -arch x86_64
    ///  [-isysroot SDK] -c src/host_call.s -o host_call.o`
    /// (`-O2`/`-Wall` are no-ops for `.s` input but kept for parity;
    /// `-arch x86_64` is load-bearing on Apple-Silicon hosts.)
    pub fn assemble_host_call(spec: &AssembleSpec<'_>) -> Result<PathBuf, AssembleError> {
        if !spec.source.is_file() {
            return Err(AssembleError::MissingSource(spec.source.to_path_buf()));
        }
        let mut cmd = Command::new(spec.cc);
        cmd.args([
            "-O2",
            "-g",
            "-Wall",
            "-Wextra",
            "-Wno-unused-parameter",
            "-arch",
            "x86_64",
        ]);
        if let Some(sdk) = spec.sdk {
            cmd.arg("-isysroot").arg(sdk);
        }
        cmd.arg("-c").arg(spec.source).arg("-o").arg(spec.out);
        let output = cmd.output()?;
        if !output.status.success() {
            return Err(AssembleError::ClangFailed {
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        Ok(spec.out.to_path_buf())
    }

    /// Cargo directive linking the assembled object into every final
    /// artifact of the package — the `tl_LDADD = host_call.o` equivalent.
    pub fn link_arg_directive(obj: &Path) -> String {
        format!("cargo:rustc-link-arg={}", obj.display())
    }

    /// Cargo directive confining rebuilds to asm changes (without it,
    /// any package file change rebuilds and relinks the object).
    pub fn rerun_if_changed(path: &Path) -> String {
        format!("cargo:rerun-if-changed={}", path.display())
    }
}

#[cfg(test)]
mod tests {
    use super::host_build::*;
    use super::sdk::*;
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn cargo_toml_names_bin_and_version_from_configure() {
        assert!(CARGO_TOML.contains("name = \"amdora\""));
        assert!(CARGO_TOML.contains("version = \"0.5.0\""));
        assert!(CARGO_TOML.contains("name = \"tl\""));
        assert!(CARGO_TOML.contains("opt-level = 2"));
    }

    #[test]
    fn argv0_beats_subcommand_and_substrings_match() {
        // Makefile copies: argv0 carries the mode, argv[1] is the path.
        assert_eq!(
            resolve_mode("/usr/local/bin/tl-info", Some("x.arm64")),
            Some((Mode::Info, false))
        );
        assert_eq!(
            resolve_mode("tl-list-imports", Some("x.arm64")),
            Some((Mode::Imports, false))
        );
        assert_eq!(
            resolve_mode("./tl-run", Some("x.arm64")),
            Some((Mode::Run, false))
        );
        // precedence info > list > run, as in src/main.c:200-202
        assert_eq!(
            resolve_mode("tl-info-tl-run", None),
            Some((Mode::Info, false))
        );
    }

    #[test]
    fn plain_tl_uses_subcommand_or_implicit_run() {
        assert_eq!(resolve_mode("tl", Some("info")), Some((Mode::Info, true)));
        assert_eq!(
            resolve_mode("tl", Some("imports")),
            Some((Mode::Imports, true))
        );
        assert_eq!(resolve_mode("tl", Some("run")), Some((Mode::Run, true)));
        // bare `tl <path>` means run (src/main.c:204)
        assert_eq!(
            resolve_mode("tl", Some("hello.arm64")),
            Some((Mode::Run, false))
        );
        assert_eq!(resolve_mode("tl", None), None);
    }

    #[test]
    fn xcrun_output_is_trimmed_and_must_be_nonempty_utf8() {
        assert_eq!(
            parse_xcrun_output(b"/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk\n")
                .ok(),
            Some(PathBuf::from(
                "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"
            ))
        );
        assert!(matches!(parse_xcrun_output(b"  \n"), Err(SdkError::EmptyOutput)));
        assert!(matches!(
            parse_xcrun_output(&[0xff]),
            Err(SdkError::InvalidUtf8(_))
        ));
    }

    #[test]
    fn target_guard_and_directives() {
        assert!(ensure_supported_target("x86_64-apple-darwin").is_ok());
        assert!(ensure_supported_target("aarch64-apple-darwin").is_err());
        assert_eq!(
            link_arg_directive(std::path::Path::new("/tmp/out/host_call.o")),
            "cargo:rustc-link-arg=/tmp/out/host_call.o"
        );
        assert_eq!(
            rerun_if_changed(std::path::Path::new("src/host_call.s")),
            "cargo:rerun-if-changed=src/host_call.s"
        );
        assert_eq!(
            host_object_path(std::path::Path::new("/tmp/out")),
            PathBuf::from("/tmp/out/host_call.o")
        );
    }
}
