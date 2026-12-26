// Slice 93: command-line entry point -- `main()` dispatch and the
// `run_mode()` env-var prologue.
//
// C sources ported:
//   - src/main.c:194-196 usage(): the exact three-line Usage text plus
//                        the Env line, to stderr; main() returns 2.
//   - src/main.c:197-221 main(): argv[0] basename substring mode
//                        selection ("tl-info"/"tl-list"/"tl-run"),
//                        explicit run/info/imports keyword forms,
//                        default-run form, missing-path usage exit,
//                        .app resolution call, and exit-code
//                        propagation from info_mode / the imports
//                        branch / run_mode.
//   - src/main.c:103-107 run_mode() prologue only: TL_TRACE /
//                        TL_TRACE_IMPORTS presence enables and
//                        TL_MAX_STEPS is strtoull()'d, before the
//                        load_file() call at :107. init_run_env() and
//                        run_mode_entry() port exactly that; the rest
//                        of run_mode (:108-192, guest stack/argv setup,
//                        initializers, run_interp) stays with its own
//                        slices behind the extern "C" run_mode below.
//
// Mode selection, exactly as in C:
//   - The basename of argv[0] (text after the last '/', or all of it)
//     is searched for substrings in the order "tl-info", "tl-list",
//     "tl-run" (case-sensitive strstr). Any hit anywhere in the
//     basename selects that mode: "xtl-infoy" is info, and a name
//     containing both "tl-run" and "tl-info" is info, because the
//     tl-info test runs first regardless of position.
//   - An argv[0]-selected mode keeps start=1, so an argv[1] of
//     "run"/"info"/"imports" is NOT consumed as the keyword -- it
//     becomes the path, exactly as in C.
//   - Otherwise an argv[1] exactly equal to "run", "info" or
//     "imports" selects that mode with start=2.
//   - Otherwise, any argv[1] at all selects run with start=1 (the
//     default form `tl <path> [args...]`). There is no --help/-h:
//     such a word is treated as the guest path.
//   - No arguments, or no argument at/after `start`, prints usage to
//     stderr and returns 2 -- before any path resolution.
//   - info/imports ignore arguments after the path; run passes every
//     argument from `start` on as the guest argv.
//
// .app / exit-code behaviour preserved:
//   - resolve_app_path(path) runs for every mode, before dispatch;
//     NULL returns 126 here and prints nothing more (the bundle
//     diagnostic, if any, is printed inside resolve_app_path itself,
//     src/main.c:97). argv[start] is then overwritten with the
//     resolved string, so the guest's argv[0] is the resolved path --
//     for a bundle, .../Contents/MacOS/<exe> -- despite the misleading
//     "guest argv0 = path as given" comment at src/main.c:218.
//   - Returns propagate verbatim: usage 2, resolve/load failure 126,
//     info/imports 0, and run_mode's return (guest exit status, 124
//     for TL_MAX_STEPS, 126 for load/stack/initializer failures, or a
//     negative interpreter rc) unchanged.
//
// Env initialisation (run mode only, src/main.c:104-106, via
// run_mode_entry -> init_run_env; info/imports never touch these):
//   - Presence only: TL_TRACE / TL_TRACE_IMPORTS set-but-empty (or
//     "0") still enable, matching getenv(...) != NULL. The C code
//     only ever sets the flags true; it never clears them.
//   - TL_MAX_STEPS, when present at all (even empty), is assigned
//     strtoull(value, NULL, 10): leading C-locale whitespace and an
//     optional sign are skipped, decimal digits parsed, trailing
//     junk ignored, no digits yields 0, overflow saturates to
//     ULLONG_MAX (and, on Darwin, is not negated for a leading '-';
//     a non-overflowing negative wraps modulo 2^64). See
//     c_strtoull10() and its tests.
//
// TODOs (integration):
//   - Deduplicate the extern block with the other slices: g_trace /
//     g_trace_imports / g_max_steps are owned by memory.c (declared
//     src/tl.h:38-39; slices 01/56 declare them the same way), and the
//     per-slice LOAD_FAILURE/USAGE constants likewise.
//   - resolve_app_path: declared here as the C `char *(*)(const char*)`
//     (src/main.c:80). Slice 47 ports it as a Rust
//     `fn(&Path) -> Option<PathBuf>`; make one canonical form (an
//     extern "C" adapter over slice 47, or call slice 47 directly)
//     and drop the other. The C allocation returned here is leaked,
//     as C main() never frees `resolved` (src/main.c:208-210).
//   - info_mode (src/main.c:4-28, slice 48) and imports: C has no
//     imports function -- the listing is inlined in main()
//     (src/main.c:212-217) and slice 48 factors it as a Rust
//     imports_mode(&str). Both need an extern "C" adapter (or a
//     direct Rust call) at integration; the extern names below are
//     the seams. Slice 48's quirks carry over (no chained format-3
//     in imports, hardcoded "libSystem " prefix).
//   - run_mode: the extern C body (src/main.c:103-192) still contains
//     its own env prologue and load_file check (:104-107), so calling
//     it from run_mode_entry() initialises the env twice. That is
//     idempotent (set-true / same strtoull). At integration, strip
//     :104-106 from the C body (keep the :107 load check and its
//     "tl-run: failed to load %s as arm64 Mach-O" message + 126), or
//     drop init_run_env() from the wrapper. Guest argv strings are
//     cast *const -> *mut for the C char** parameter; C run_mode only
//     reads them (strlen/memcpy onto the guest stack).
//   - No `fn main` is defined (it would collide in a unified crate):
//     the crate root calls tl_main_c(argc, argv) -- or tl_main(args)
//     in pure Rust -- and exits with its return value.
//   - argv handling diverges only where C would crash or read raw
//     bytes: tl_main takes &[String] and tl_main_c lossy-converts
//     each C string, so non-UTF-8 argument bytes are replaced
//     (U+FFFD), unlike C's byte-exact argv. tl_main_c additionally
//     guards argc <= 0 / NULL argv / NULL argv[i] (C dereferences
//     them: strrchr(argv[0]) at :198) by returning 2 / using "",
//     and a Rust String with an interior NUL fails CString::new
//     and yields 126 -- unreachable for real execve argv, whose
//     strings are NUL-terminated by construction.
//   - TL_MAX_STEPS is read as raw bytes on Unix (OsStrExt), so a
//     non-UTF-8 value is strtoull'd byte-for-byte as in C; the
//     non-Unix fallback is lossy UTF-8 (tl targets macOS).

use std::ffi::{CStr, CString};
use std::io::Write;
use std::os::raw::{c_char, c_int};
use std::ptr::addr_of_mut;

/// Exit code for usage errors: no arguments, or none after the mode
/// word (C: `return 2`, src/main.c:205-206).
pub const USAGE_EXIT_CODE: i32 = 2;

/// Exit code when .app resolution returns NULL, and the value the
/// info/imports/run paths themselves return on load failure
/// (C: 126 throughout).
pub const LOAD_FAILURE_EXIT_CODE: i32 = 126;

/// Env var enabling per-instruction trace: presence only matters
/// (src/main.c:104).
pub const ENV_TRACE: &str = "TL_TRACE";
/// Env var enabling import-call trace: presence only matters
/// (src/main.c:105).
pub const ENV_TRACE_IMPORTS: &str = "TL_TRACE_IMPORTS";
/// Env var capping interpreter steps, strtoull base 10
/// (src/main.c:106).
pub const ENV_MAX_STEPS: &str = "TL_MAX_STEPS";

/// Operating mode selected by main() (src/main.c:199-204).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Run the guest Mach-O (explicit `run`, argv[0] `tl-run`, or the
    /// default form with no mode word).
    Run,
    /// Print file/segment/symbol/library info (src/main.c:4-28).
    Info,
    /// List undefined + chained imports (src/main.c:212-217).
    Imports,
}

impl Mode {
    /// The C mode-word spelling ("run"/"info"/"imports").
    pub const fn name(self) -> &'static str {
        match self {
            Mode::Run => "run",
            Mode::Info => "info",
            Mode::Imports => "imports",
        }
    }
}

/// Globals and entry points owned elsewhere (memory.c / loader.c /
/// main.c bodies and their slices), declared here per-slice; see the
/// top TODOs for the integration dedupe.
extern "C" {
    // memory.c (src/tl.h:38-39); defaults false/false/0.
    static mut g_trace: bool;
    static mut g_trace_imports: bool;
    static mut g_max_steps: u64;

    // src/main.c:80-99 (ported as Rust by slice 47). Returned buffer
    // is strdup/malloc-owned in C; main() leaks it, and so do we.
    fn resolve_app_path(path: *const c_char) -> *mut c_char;
    // src/main.c:4-28 (slice 48). Returns 0, or 126 on load failure.
    fn info_mode(path: *const c_char) -> c_int;
    // No C function of this name: slice 48's name for the imports
    // branch inlined at src/main.c:212-217. Returns 0, or 126.
    fn imports_mode(path: *const c_char) -> c_int;
    // src/main.c:103-192, ported by the loader/interp/objc slices.
    // Its return value is propagated verbatim (src/main.c:220).
    fn run_mode(
        path: *const c_char,
        guest_argc: c_int,
        guest_argv: *mut *mut c_char,
    ) -> c_int;
}

/// Basename of `prog` as C computes it: text after the last '/', or
/// the whole string when there is none (src/main.c:198). A trailing
/// '/' yields "".
fn argv0_basename(prog: &str) -> &str {
    match prog.rfind('/') {
        Some(i) => &prog[i + 1..],
        None => prog,
    }
}

/// Mode selected from argv[0] alone: substring search over the
/// basename in the order tl-info, tl-list, tl-run (src/main.c:200-202).
pub fn mode_from_argv0(prog: &str) -> Option<Mode> {
    let base = argv0_basename(prog);
    if base.contains("tl-info") {
        Some(Mode::Info)
    } else if base.contains("tl-list") {
        Some(Mode::Imports)
    } else if base.contains("tl-run") {
        Some(Mode::Run)
    } else {
        None
    }
}

/// Full mode parsing (src/main.c:199-204): returns the mode and the
/// index into the full argv (argv[0] included) of the path argument,
/// i.e. 1 or 2. `rest` is argv[1..]. None corresponds to C's
/// no-arguments branch (usage, return 2); the caller also treats
/// `start >= argv.len()` (no path present) as usage, as C does at
/// :206 -- both give exit code 2, so the outcome is identical either
/// way. Note an argv[0]-selected mode is returned even with no
/// `rest`, keeping start=1 exactly as C.
pub fn parse_mode(prog: &str, rest: &[String]) -> Option<(Mode, usize)> {
    if let Some(mode) = mode_from_argv0(prog) {
        return Some((mode, 1));
    }
    match rest.first().map(String::as_str) {
        Some("run") => Some((Mode::Run, 2)),
        Some("info") => Some((Mode::Info, 2)),
        Some("imports") => Some((Mode::Imports, 2)),
        Some(_) => Some((Mode::Run, 1)),
        None => None,
    }
}

/// The exact usage text (src/main.c:195), with `prog` being argv[0]
/// as given (not the basename the mode search uses).
pub fn render_usage(prog: &str) -> String {
    format!(
        "Usage:\n  {prog} run <arm64-mach-o> [args...]\n  {prog} info <arm64-mach-o>\n  {prog} imports <arm64-mach-o>\nEnv: TL_TRACE=1 TL_TRACE_IMPORTS=1 TL_MAX_STEPS=N\n"
    )
}

/// Writes the usage text to stderr (src/main.c:194-196). Write errors
/// are ignored, as C ignores fprintf's return; eprint! would panic.
pub fn usage(prog: &str) {
    let _ = std::io::stderr()
        .lock()
        .write_all(render_usage(prog).as_bytes());
}

/// C `strtoull(s, NULL, 10)` over raw bytes: skip C-locale whitespace,
/// accept one optional sign, consume decimal digits, ignore the rest.
/// No digits yields 0; overflow yields ULLONG_MAX saturating (on
/// Darwin without negation even for '-'); a negative result that did
/// not overflow wraps modulo 2^64.
fn c_strtoull10(bytes: &[u8]) -> u64 {
    let mut i = 0;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let negative = match bytes.get(i) {
        Some(b'+') => {
            i += 1;
            false
        }
        Some(b'-') => {
            i += 1;
            true
        }
        _ => false,
    };
    let mut value: u64 = 0;
    let mut any_digit = false;
    let mut overflow = false;
    while let Some(&b) = bytes.get(i) {
        if !b.is_ascii_digit() {
            break;
        }
        any_digit = true;
        if !overflow {
            match value
                .checked_mul(10)
                .and_then(|v| v.checked_add(u64::from(b - b'0')))
            {
                Some(v) => value = v,
                None => overflow = true,
            }
        }
        i += 1;
    }
    if !any_digit {
        return 0;
    }
    if overflow {
        return u64::MAX;
    }
    if negative {
        value.wrapping_neg()
    } else {
        value
    }
}

/// `strtoull(value, NULL, 10)` for a TL_MAX_STEPS value
/// (src/main.c:106).
pub fn parse_max_steps(value: &str) -> u64 {
    c_strtoull10(value.as_bytes())
}

/// Raw bytes of an environment variable, if present (set-but-empty
/// counts, matching getenv(...) != NULL).
fn env_value_bytes(name: &str) -> Option<Vec<u8>> {
    let value = std::env::var_os(name)?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(value.as_os_str().as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        Some(value.to_string_lossy().into_owned().into_bytes())
    }
}

/// The run_mode() env prologue (src/main.c:104-106): TL_TRACE and
/// TL_TRACE_IMPORTS presence sets the trace flags true (never
/// cleared), and a present TL_MAX_STEPS is assigned
/// strtoull(..., 10). Called only on the run path, as in C.
pub fn init_run_env() {
    if std::env::var_os(ENV_TRACE).is_some() {
        // SAFETY: g_trace is the plain bool global owned by memory.c.
        unsafe { addr_of_mut!(g_trace).write(true) };
    }
    if std::env::var_os(ENV_TRACE_IMPORTS).is_some() {
        // SAFETY: as for g_trace.
        unsafe { addr_of_mut!(g_trace_imports).write(true) };
    }
    if let Some(bytes) = env_value_bytes(ENV_MAX_STEPS) {
        // SAFETY: g_max_steps is the plain u64 global owned by memory.c.
        unsafe { addr_of_mut!(g_max_steps).write(c_strtoull10(&bytes)) };
    }
}

/// .app resolution entry (src/main.c:208-210): resolves `path` through
/// the C resolve_app_path and returns the resolved string, or None
/// when it returns NULL (caller maps that to exit 126). The returned
/// C buffer is intentionally leaked, as C main() never frees it.
fn resolve_entry(path: &str) -> Option<String> {
    let c_path = CString::new(path).ok()?;
    let ptr = unsafe { resolve_app_path(c_path.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        Some(
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// Calls a `path -> int` mode function with a C string for `path`.
/// An interior NUL (impossible from real argv) yields 126, never a
/// call -- see the top TODO.
fn call_path_mode(mode_fn: unsafe extern "C" fn(*const c_char) -> c_int, path: &str) -> i32 {
    match CString::new(path) {
        Ok(c_path) => unsafe { mode_fn(c_path.as_ptr()) },
        Err(_) => LOAD_FAILURE_EXIT_CODE,
    }
}

/// Run-mode entry (src/main.c:103-107 prologue + dispatch at :220):
/// initialises the TL_TRACE/TL_TRACE_IMPORTS/TL_MAX_STEPS globals,
/// then delegates the guest load/map/stack/initializer/interpreter
/// body to the extern C run_mode, propagating its return verbatim.
/// `guest_argv[0]` is the already-resolved path, as C arranges by
/// overwriting argv[start] (src/main.c:210).
pub fn run_mode_entry(path: &str, guest_argv: &[String]) -> i32 {
    init_run_env();
    let Ok(c_path) = CString::new(path) else {
        return LOAD_FAILURE_EXIT_CODE;
    };
    let mut c_guest: Vec<CString> = Vec::with_capacity(guest_argv.len());
    for arg in guest_argv {
        match CString::new(arg.as_str()) {
            Ok(c_arg) => c_guest.push(c_arg),
            Err(_) => return LOAD_FAILURE_EXIT_CODE,
        }
    }
    // C run_mode takes char** and only reads the strings it points
    // to (strlen/memcpy onto the guest stack), so the const->mut
    // cast of each CString pointer is sound here.
    let mut ptrs: Vec<*mut c_char> = c_guest.iter().map(|c| c.as_ptr() as *mut c_char).collect();
    unsafe { run_mode(c_path.as_ptr(), ptrs.len() as c_int, ptrs.as_mut_ptr()) }
}

/// Port of C main() (src/main.c:197-221) over owned `args` (args[0] is
/// argv[0]). Returns the process exit code: 2 for usage errors, 126
/// for resolution/load failure, otherwise the selected mode's own
/// return propagated unchanged.
pub fn tl_main(args: &[String]) -> i32 {
    let Some((prog, rest)) = args.split_first() else {
        // argc == 0 cannot occur via execve; C would dereference
        // argv[0] and crash. Usage + 2 is the closest sane answer.
        usage("");
        return USAGE_EXIT_CODE;
    };
    let Some((mode, start)) = parse_mode(prog, rest) else {
        usage(prog);
        return USAGE_EXIT_CODE;
    };
    if args.len() <= start {
        usage(prog);
        return USAGE_EXIT_CODE;
    }
    let Some(resolved) = resolve_entry(&args[start]) else {
        return LOAD_FAILURE_EXIT_CODE;
    };
    match mode {
        Mode::Info => call_path_mode(info_mode, &resolved),
        Mode::Imports => call_path_mode(imports_mode, &resolved),
        Mode::Run => {
            // Guest argv = argv[start..] with argv[start] replaced by
            // the resolved path (src/main.c:210,218-220).
            let mut guest_argv: Vec<String> = args[start..].to_vec();
            guest_argv[0] = resolved.clone();
            run_mode_entry(&resolved, &guest_argv)
        }
    }
}

/// C-signature adapter for tl_main: `int main(int argc, char **argv)`
/// (src/main.c:197). Each argv string is lossy-converted (see the top
/// TODO); argc <= 0, a NULL argv, or a NULL argv[i] -- all UB in C --
/// yield exit 2, or "" for that element, instead of a crash.
pub extern "C" fn tl_main_c(argc: c_int, argv: *mut *mut c_char) -> c_int {
    if argv.is_null() || argc <= 0 {
        return USAGE_EXIT_CODE;
    }
    let mut args: Vec<String> = Vec::with_capacity(argc as usize);
    for i in 0..argc {
        // SAFETY: argv/argc are the caller's process argv, i < argc.
        let ptr = unsafe { *argv.add(i as usize) };
        if ptr.is_null() {
            args.push(String::new());
        } else {
            // SAFETY: ptr is a NUL-terminated argv string.
            args.push(
                unsafe { CStr::from_ptr(ptr) }
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    tl_main(&args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn argv0_substring_modes() {
        assert_eq!(mode_from_argv0("tl-info"), Some(Mode::Info));
        assert_eq!(mode_from_argv0("/usr/local/bin/tl-info"), Some(Mode::Info));
        assert_eq!(mode_from_argv0("xtl-infoy"), Some(Mode::Info));
        assert_eq!(mode_from_argv0("./tl-list"), Some(Mode::Imports));
        assert_eq!(mode_from_argv0("tl-run"), Some(Mode::Run));
        // Substring anywhere in the basename, not a prefix match.
        assert_eq!(mode_from_argv0("mytl-runner"), Some(Mode::Run));
        // Test order beats position: tl-info is checked first.
        assert_eq!(mode_from_argv0("tl-run-tl-info"), Some(Mode::Info));
        assert_eq!(mode_from_argv0("tl-run-tl-list"), Some(Mode::Imports));
        // Case-sensitive, and only the basename is searched.
        assert_eq!(mode_from_argv0("TL-RUN"), None);
        assert_eq!(mode_from_argv0("/opt/tl-info/tl"), None);
        assert_eq!(mode_from_argv0("/bin/tl"), None);
        assert_eq!(mode_from_argv0(""), None);
        assert_eq!(mode_from_argv0("/bin/"), None);
    }

    #[test]
    fn explicit_and_default_forms() {
        assert_eq!(
            parse_mode("tl", &argv(&["run", "app", "-x"])),
            Some((Mode::Run, 2))
        );
        assert_eq!(
            parse_mode("tl", &argv(&["info", "app"])),
            Some((Mode::Info, 2))
        );
        assert_eq!(
            parse_mode("tl", &argv(&["imports", "app"])),
            Some((Mode::Imports, 2))
        );
        // Default form: anything else is the path, mode is run.
        assert_eq!(
            parse_mode("tl", &argv(&["app", "arg"])),
            Some((Mode::Run, 1))
        );
        // No --help: it is a path in run mode, as in C.
        assert_eq!(parse_mode("tl", &argv(&["--help"])), Some((Mode::Run, 1)));
        // Keywords are exact matches only.
        assert_eq!(parse_mode("tl", &argv(&["runx"])), Some((Mode::Run, 1)));
        assert_eq!(parse_mode("tl", &argv(&["Run"])), Some((Mode::Run, 1)));
        // No arguments at all: caller prints usage and returns 2.
        assert_eq!(parse_mode("tl", &argv(&[])), None);
        // An argv[0]-selected mode wins and does not consume argv[1]
        // as a keyword, even when it looks like one.
        assert_eq!(
            parse_mode("/bin/tl-info", &argv(&["run", "app"])),
            Some((Mode::Info, 1))
        );
        assert_eq!(
            parse_mode("/bin/tl-run", &argv(&["info"])),
            Some((Mode::Run, 1))
        );
    }

    #[test]
    fn usage_text_is_exact() {
        assert_eq!(
            render_usage("/bin/tl"),
            "Usage:\n  /bin/tl run <arm64-mach-o> [args...]\n  /bin/tl info <arm64-mach-o>\n  /bin/tl imports <arm64-mach-o>\nEnv: TL_TRACE=1 TL_TRACE_IMPORTS=1 TL_MAX_STEPS=N\n"
        );
    }

    #[test]
    fn max_steps_strtoull_semantics() {
        assert_eq!(parse_max_steps(""), 0);
        assert_eq!(parse_max_steps("abc"), 0);
        assert_eq!(parse_max_steps("42"), 42);
        assert_eq!(parse_max_steps(" 42xyz"), 42);
        assert_eq!(parse_max_steps("\t\n\x0b\x0c\r9"), 9);
        assert_eq!(parse_max_steps("+7"), 7);
        assert_eq!(parse_max_steps("-1"), u64::MAX);
        assert_eq!(parse_max_steps("  -12"), u64::MAX - 11);
        assert_eq!(parse_max_steps("-18446744073709551615"), 1);
        // Base 10: "0x10" parses as 0 and stops at 'x'.
        assert_eq!(parse_max_steps("0x10"), 0);
        // Overflow saturates to ULLONG_MAX, unnegated even for '-'
        // (verified against Darwin strtoull).
        assert_eq!(parse_max_steps("18446744073709551616"), u64::MAX);
        assert_eq!(parse_max_steps("-18446744073709551616"), u64::MAX);
        assert_eq!(parse_max_steps("99999999999999999999999"), u64::MAX);
        // A lone sign has no digits: 0, negation or not.
        assert_eq!(parse_max_steps("-"), 0);
        assert_eq!(parse_max_steps(" + "), 0);
    }

    #[test]
    fn mode_names_match_c_keywords() {
        assert_eq!(Mode::Run.name(), "run");
        assert_eq!(Mode::Info.name(), "info");
        assert_eq!(Mode::Imports.name(), "imports");
        assert_eq!(USAGE_EXIT_CODE, 2);
        assert_eq!(LOAD_FAILURE_EXIT_CODE, 126);
    }
}
