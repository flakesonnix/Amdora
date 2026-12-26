//! Slice 94 — `main.c`: `run_mode()`, the `tl-run` execute path for one
//! guest arm64 Mach-O.
//!
//! C sources ported:
//! - `src/main.c:103-193` — `run_mode(path, guest_argc, guest_argv)`
//!   in full: environment knobs, image load/map, exec-path capture,
//!   dependency loading and binds, TLV/ObjC scans, guest-stack setup,
//!   initializer execution, entry-register setup, and the final
//!   `run_interp()` with the atexit/TLV drain gate.
//! - `src/tl.h:38-39,61-64,81-92,96-97,105-128` — the globals and
//!   declarations `run_mode` reads or calls: trace/max-steps knobs,
//!   the thread-local `Cpu cpu` and `run_interp`, the registration
//!   and drain functions, and the loader globals/functions.
//! - `src/macho.h:199-212` for the local `Section64` layout, and the
//!   SDK `<mach-o/loader.h>` values `SECTION_TYPE` (0xff),
//!   `S_MOD_INIT_FUNC_POINTERS` (0x9) and `S_INIT_FUNC_OFFSETS`
//!   (0x16) used by the initializer-collection loop.
//!
//! Exit-status mapping (all preserved from C, quirks included):
//! - `126` — `load_file` or `map_guest` failure, `apply_image_binds()
//!   < 0`, guest-stack `mmap` failure, and any initializer whose
//!   `run_interp()` returned `>= 0` but left `pc != 0`.
//! - `124` — only reachable as the *final* return value, when the
//!   main `run_interp()` reports `TL_MAX_STEPS` exceeded. An
//!   initializer that times out (124) is masked to 126 by the C
//!   ternary `irc >= 0 ? 126 : irc`; preserved deliberately.
//! - `139` — never returned by `run_interp()` or `run_mode()`: a
//!   guest memory fault makes the fault path in `rd_mem`/`wr_mem`
//!   (`src/memory.c`, `src/interp.c`) call `exit(139)` directly, so
//!   neither the initializer restore nor the final drains run.
//! - A negative initializer `irc` is returned verbatim (the C
//!   `irc < 0` branch), even though no current `run_interp()` path
//!   produces one (`svc_emulate`'s -1 is mapped to 126 there).
//!
//! Guest-stack layout built at `sp0` (top-down: strings first, then
//! the array block, 16-byte aligned after each stage, exactly as C):
//! `[argc][argv[0..argc]][NULL][envp[0..nenv]][NULL][apple[0..0]][NULL]`
//! i.e. a single terminating NULL for the empty apple vector. Entry
//! registers are `x0 = argc`, `x1 = sp0 + 8` (argv), `x2 = x1 +
//! (argc + 1) * 8` (envp), `x3 = x2 + (nenv + 1) * 8` (apple),
//! `x29 = x30 = 0` (LR sentinel: `ret` to pc 0 ends the run), with
//! `sp = sp0` and `pc = g_entry_pref`.
//!
//! TODOs / preserved C quirks (verify before "fixing"):
//! - Deduplicate the local `Cpu`/`Section64`, the `extern "C"` block
//!   and every global with the other slices at integration. In
//!   particular `cpu` is `_Thread_local` in C (`src/interp.c:4`);
//!   the plain `static mut cpu` declaration below must become
//!   `#[thread_local]` (or otherwise per-thread) when slices link
//!   into one binary, as slice 24 notes.
//! - Order is load-bearing and kept literally: `guest_patch_image_ivars`
//!   runs after the classlist/catlist scan loop and before the guest
//!   stack is allocated (cf. the same placement inside `dep_phase2`,
//!   `src/loader.c:466`); initializers are collected with the main
//!   image's globals still active, after registers are set, in the
//!   order: dependency inits (cap 512 total), `LC_ROUTINES` init,
//!   then section inits in section order. `cpu` is saved whole
//!   before each initializer and restored only on success; on
//!   failure it is not restored (the return discards `saved`).
//! - `g_guest_exec_path` is overwritten with a fresh `strdup` (the
//!   `realpath` result when available, else the path verbatim) and
//!   the previous allocation is leaked, as in C; it is never freed
//!   anywhere. The 4096-byte `realpath` stack buffer is kept as-is
//!   (see slice 49's matching note) rather than switching to
//!   `PATH_MAX`/`canonicalize`.
//! - Environment capture is capped at 200 entries by the C counting
//!   loop (`nenv < 200`) even though the string/array scratch arrays
//!   are 256 slots; entries past 200 are silently dropped from the
//!   guest envp. The dead `strptrs_env[256]` counting array in C is
//!   dropped here — only the count is observable. The apple vector
//!   is likewise dead in C (`applev[2] = {NULL, NULL}`, `napple = 0`);
//!   only its terminating NULL slot is emitted, preserving layout.
//! - `apply_image_binds()` is rejected only when `< 0`; a positive
//!   return proceeds exactly as in C.
//! - Final drains run only when the main `run_interp()` returns
//!   `>= 0` *and* `pc == 0`; a 124/126 final result skips both
//!   `drain_atexit_filtered(0)` and `drain_tlv_dtors()`.
//! - Diagnostics use `eprintln!`/`eprint!` except stack `mmap`
//!   failure, which still calls libc `perror` for byte-identical
//!   output. `%#llx` is reproduced by `c_hex` (0 prints as `0`, no
//!   `0x` prefix). `TL_MAX_STEPS` still parses via libc `strtoull`
//!   (prefix parse, negatives wrap, overflow saturates) instead of
//!   Rust integer parsing. Env-presence tests are `getenv != NULL`,
//!   so set-but-empty still enables tracing, as in C.
//! - Defensive divergences, only where C would crash or overflow:
//!   a null `path` returns 126 after the env knobs are applied; null
//!   argv/environ entries are treated as empty strings and a null
//!   `environ` as zero entries (the original `argc` value is still
//!   written to `x0` and array slot 0 verbatim); `g_nsections` is clamped to
//!   the 1024-slot array and null section pointers are skipped;
//!   `argc` is held in a `Vec` instead of C's `arg_str[256]`, so
//!   more than 255 guest arguments copy correctly where C would
//!   smash its stack (layout-copy counts use `max(argc, 0)`, where
//!   C's negative-argc arithmetic is nonsense); a guest stack whose
//!   strings/arrays would underflow the 8 MiB mapping returns 126
//!   instead of writing below the guard page. Section arrays are
//!   still read through raw `addr + g_slide` pointers with unaligned
//!   reads, exactly as C dereferences them — no `rd_mem` checks.
//! - The stack mapping (and a previously `strdup`d exec path) is
//!   intentionally never released, as in C: early returns after the
//!   `mmap` leak it for process life.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::{addr_of_mut, copy_nonoverlapping, read, write, write_bytes};

/// Process exit code for load/map/binds/stack failures and for
/// initializer failures with a non-negative `run_interp` result
/// (C: 126).
pub const RUN_FAILURE_EXIT_CODE: c_int = 126;
/// Cap on the assembled initializer list (`uint64_t inits[512]`).
pub const MAX_INITS: usize = 512;
/// Guest-stack size (`8 * 1024 * 1024`), plus a one-page guard below.
pub const GUEST_STACK_SIZE: usize = 8 * 1024 * 1024;
/// Guard page mapped `PROT_NONE` at the bottom of the guest stack.
pub const STACK_GUARD_SIZE: usize = 0x1000;
/// Environment entries copied to the guest stack (C: `nenv < 200`).
pub const MAX_GUEST_ENV: usize = 200;
/// Capacity of `g_sections` (`src/tl.h:114`).
pub const MAX_SECTIONS: usize = 1024;
/// Capacity of `g_dep_inits` (`src/tl.h:117`).
pub const MAX_DEP_INITS: usize = 512;
/// Size of the C `realpath` stack buffer (`char rp[4096]`).
pub const PATH_BUFFER_SIZE: usize = 4096;

/// `SECTION_TYPE` mask: the low byte of `section_64.flags`.
pub const SECTION_TYPE_MASK: u32 = 0xFF;
/// `S_MOD_INIT_FUNC_POINTERS`: u64 initializer pointers (possibly 0).
pub const S_MOD_INIT_FUNC_POINTERS: u32 = 0x9;
/// `S_INIT_FUNC_OFFSETS`: u32 offsets from `g_image_actual`.
pub const S_INIT_FUNC_OFFSETS: u32 = 0x16;

// `PROT_*` / `MAP_*` constants from `<sys/mman.h>` on the macOS host
// (linux `MAP_ANON` differs; everything else used here agrees).
pub const PROT_NONE: c_int = 0;
pub const PROT_READ: c_int = 0x1;
pub const PROT_WRITE: c_int = 0x2;
pub const MAP_PRIVATE: c_int = 0x0002;
#[cfg(target_os = "macos")]
pub const MAP_ANON: c_int = 0x1000;
#[cfg(not(target_os = "macos"))]
pub const MAP_ANON: c_int = 0x20;

/// `MAP_FAILED`: `(void *)-1`.
const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

/// CPU state, layout-identical to `Cpu` in `src/tl.h:61`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
#[allow(non_snake_case)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub N: bool,
    pub Z: bool,
    pub C: bool,
    pub V: bool,
    pub v: [[u64; 2]; 32],
}

const _: () = assert!(std::mem::size_of::<Cpu>() == 784);

/// `struct section_64` (80 bytes), layout from `src/macho.h:199-212`.
/// `sectname`/`segname` are fixed 16-byte NUL-padded fields, not
/// guaranteed NUL-terminated C strings.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Section64 {
    pub sectname: [u8; 16],
    pub segname: [u8; 16],
    pub addr: u64,
    pub size: u64,
    pub offset: u32,
    pub align: u32,
    pub reloff: u32,
    pub nreloc: u32,
    pub flags: u32,
    pub reserved1: u32,
    pub reserved2: u32,
    pub reserved3: u32,
}

const _: () = assert!(std::mem::size_of::<Section64>() == 80);

extern "C" {
    // Trace / budget knobs (tl.h:38-39).
    static mut g_trace: bool;
    static mut g_trace_imports: bool;
    static mut g_max_steps: u64;
    /// Host environment vector (`extern char **environ`, tl.h:27).
    static mut environ: *mut *mut c_char;

    /// Main executable path (tl.h:126, storage in hostcall.c).
    static mut g_guest_exec_path: *mut c_char;
    /// Actual base of the main image (tl.h:96).
    static mut g_guest_image_actual: u64;

    // Loader globals for the main image (tl.h:109-117).
    static mut g_entry_pref: u64;
    static mut g_image_pref_base: u64;
    static mut g_slide: u64;
    static mut g_image_actual: u64;
    static mut g_routines_init_pref: u64;
    static mut g_sections: [*mut Section64; MAX_SECTIONS];
    static mut g_nsections: c_int;
    static mut g_dep_inits: [u64; MAX_DEP_INITS];
    static mut g_ndep_inits: c_int;

    /// `_Thread_local Cpu cpu;` (`src/interp.c:4`). TODO(merge):
    /// mark `#[thread_local]` when slices link (see module TODO).
    static mut cpu: Cpu;

    // Loader entry points (tl.h:118-128).
    fn load_file(path: *const c_char) -> bool;
    fn map_guest() -> bool;
    fn register_exports_current();
    fn load_guest_deps(exec_path: *const c_char);
    fn apply_image_binds() -> c_int;
    fn scan_tlv_image();

    // ObjC registration (tl.h:81-86).
    fn guest_category_register(cat: u64);
    fn guest_class_register(klass: u64);
    fn guest_patch_image_ivars();

    // Interpreter and exit drains (tl.h:64,91-92).
    fn run_interp() -> c_int;
    fn drain_atexit_filtered(dso_filter: u64);
    fn drain_tlv_dtors();

    // Guest-stack region registry (tl.h:51).
    fn add_region(lo: u64, hi: u64);

    // libc surface used exactly as C uses it.
    fn getenv(name: *const c_char) -> *mut c_char;
    fn strtoull(
        s: *const c_char,
        endptr: *mut *mut c_char,
        base: c_int,
    ) -> std::ffi::c_ulong;
    fn realpath(path: *const c_char, resolved: *mut c_char) -> *mut c_char;
    fn strdup(s: *const c_char) -> *mut c_char;
    fn perror(s: *const c_char);
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
}

/// C `%#llx`: 0 prints as `0` with no prefix; anything else is the
/// lowercase `0x`-prefixed hex form.
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_owned()
    } else {
        format!("{v:#x}")
    }
}

/// `getenv(name) != NULL` for a string-literal `name` (with NUL).
fn env_present(name: &CStr) -> bool {
    // SAFETY: `name` is a NUL-terminated literal supplied by callers.
    unsafe { !getenv(name.as_ptr()).is_null() }
}

/// Number of live sections, clamped to the `g_sections` array.
/// C loops `si < g_nsections` with no clamp (and would read past
/// the array for nonsense counts); see the module TODO.
fn current_nsections() -> usize {
    let n = unsafe { g_nsections };
    if n <= 0 {
        0
    } else {
        (n as usize).min(MAX_SECTIONS)
    }
}

/// Snapshot section `si` by value (null slots yield `None`), so no
/// reference into `g_sections` is held across registration calls.
fn section_at(si: usize) -> Option<Section64> {
    let sec = unsafe { g_sections[si] };
    if sec.is_null() {
        None
    } else {
        // SAFETY: `sec` is a live `section_64` in the loaded image,
        // exactly as C dereferences `g_sections[si]` each iteration.
        Some(unsafe { *sec })
    }
}

/// C `strcmp(field, "__objc_catlist") == 0` on a 16-byte Mach-O name
/// field: bytes match up to the literal's terminating NUL
/// (`"__objc_catlist"` is 14 bytes, so field byte 14 must be NUL,
/// decided before any non-terminated-field fallthrough).
fn sectname_is_catlist(field: &[u8; 16]) -> bool {
    const NAME: &[u8] = b"__objc_catlist";
    field[..NAME.len()] == *NAME && field[NAME.len()] == 0
}

/// C `strncmp(field, "__objc_classlist", 16) == 0`: the literal is
/// exactly 16 bytes, so this is a plain 16-byte equality with no
/// terminator involved.
fn sectname_is_classlist(field: &[u8; 16]) -> bool {
    field == b"__objc_classlist"
}

/// Unaligned guest read at `addr + index * size_of::<T>()`, as C's
/// typed-pointer indexing into the mapped image does. Relies on the
/// image being mapped host-readable at `addr + g_slide`, exactly as
/// the C scans/initializer collection assume.
unsafe fn guest_read<T: Copy>(addr: u64, index: u64) -> T {
    let ptr = (addr as *const T).wrapping_add(index as usize);
    // SAFETY: callers pass addresses/sizes derived from sections of
    // the mapped guest image, as in C's unchecked dereferences.
    unsafe { ptr.read_unaligned() }
}

/// Copy one NUL-terminated string (null treated as empty) down from
/// `cur`, returning its guest address. Returns `None` if the copy
/// would cross `bottom` (the C original writes unchecked; see the
/// module TODO) — the caller then fails the run with 126.
unsafe fn copy_string_down(
    cur: &mut usize,
    bottom: usize,
    src: *const c_char,
) -> Option<u64> {
    let bytes = if src.is_null() {
        &[][..]
    } else {
        // SAFETY: `src` is a live NUL-terminated host/guest string,
        // as in C's `strlen(src)`.
        unsafe { CStr::from_ptr(src) }.to_bytes()
    };
    *cur = (*cur).checked_sub(bytes.len() + 1)?;
    if *cur < bottom {
        return None;
    }
    // SAFETY: `bytes` is `len` readable bytes at `src` (none when
    // null); the destination range lies inside the guest stack
    // mapping by the `bottom` check above and the caller's sizing.
    unsafe {
        let dst = *cur as *mut u8;
        copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        *dst.add(bytes.len()) = 0;
    }
    Some(*cur as u64)
}

/// Guest-string pointer at `index` of a `char **` vector, or null
/// when the vector or the slot is null (defensive; see module TODO).
unsafe fn cstr_entry(vec: *const *const c_char, index: usize) -> *const c_char {
    if vec.is_null() {
        std::ptr::null()
    } else {
        // SAFETY: callers pass vectors/indexes bounded by the C
        // counts (`guest_argc`, capped `nenv`), as C indexes them.
        let p = unsafe { *vec.add(index) };
        if p.is_null() {
            std::ptr::null()
        } else {
            p
        }
    }
}

/// Build the guest stack strings and `argc/argv/envp/apple` array
/// block below `sp_top` (the top of the usable mapping; `bottom`
/// is the first usable byte above the guard page). Returns the
/// array-block address (`sp0`) and the copied environment count
/// (for the `x3` apple register). See the module docs for layout.
unsafe fn build_guest_stack(
    sp_top: usize,
    bottom: usize,
    guest_argc: c_int,
    guest_argv: *const *const c_char,
) -> Option<(u64, usize)> {
    // Environment count first, C-style: walk `environ` to its NULL
    // terminator, stopping at the 200 cap (module TODO).
    let envp = unsafe { environ } as *const *const c_char;
    let mut nenv = 0usize;
    while nenv < MAX_GUEST_ENV {
        // SAFETY: `environ` is a NULL-terminated `char **`; the cap
        // bounds the walk exactly as the C loop bounds it.
        let entry = unsafe { cstr_entry(envp, nenv) };
        // A null slot inside the vector terminates the walk, as the
        // C `*e` test does; `cstr_entry` also yields null for a
        // null vector, giving zero entries.
        if entry.is_null() {
            break;
        }
        nenv += 1;
    }

    // Copy counts use a clamped argc (module TODO); slot 0 and `x0`
    // still receive the original `guest_argc` cast to u64.
    let n_args = guest_argc.max(0) as usize;
    let argv_vec = guest_argv;

    let mut cur = sp_top;
    // Env strings first, forward (so env_str[0] lands highest).
    let mut env_str = vec![0u64; nenv];
    for (i, slot) in env_str.iter_mut().enumerate() {
        // SAFETY: `i < nenv <= MAX_GUEST_ENV` and the counting walk
        // above validated these slots non-null.
        let src = unsafe { cstr_entry(envp, i) };
        *slot = copy_string_down(&mut cur, bottom, src)?;
    }
    // Argv strings in reverse, so argv[0] ends up lowest among them
    // while each string itself is copied forwards.
    let mut arg_str = vec![0u64; n_args];
    for i in (0..n_args).rev() {
        // SAFETY: `i < n_args <= guest_argc`; null slots copy as "".
        let src = unsafe { cstr_entry(argv_vec, i) };
        arg_str[i] = copy_string_down(&mut cur, bottom, src)?;
    }
    cur &= !15usize;

    // Array block: [argc][argv...][NULL][envp...][NULL][apple][NULL]
    // with the apple vector empty (napple = 0), so just the final
    // terminating NULL. total = 1 + (argc+1) + (nenv+1) + (0+1).
    let total_slots = 1 + (n_args + 1) + (nenv + 1) + 1;
    cur = cur.checked_sub(total_slots.checked_mul(8)?)?;
    cur &= !15usize;
    if cur < bottom {
        return None;
    }
    let sp0 = cur as u64;
    // SAFETY: `total_slots * 8` bytes at `cur` lie inside the guest
    // stack mapping (checked against `bottom` above); the block is
    // 16-byte aligned by construction, and every slot is written
    // before use below.
    unsafe {
        let arr = cur as *mut u64;
        let mut k = 0usize;
        arr.add(k).write(guest_argc as u64);
        k += 1;
        for &s in &arg_str {
            arr.add(k).write(s);
            k += 1;
        }
        arr.add(k).write(0);
        k += 1;
        for &s in &env_str {
            arr.add(k).write(s);
            k += 1;
        }
        arr.add(k).write(0);
        k += 1;
        // apple: no entries, then the terminating NULL.
        arr.add(k).write(0);
    }
    Some((sp0, nenv))
}

/// Port of `run_mode` (`src/main.c:103-193`). Returns the process
/// exit code C would return from `main` for the run path: 0 on a
/// clean return to pc 0, 126 on setup/initializer failure, the
/// `run_interp` code (e.g. 124 on `TL_MAX_STEPS`) on main-run
/// failure, or a negative initializer code verbatim. A guest fault
/// never returns here — it `exit(139)`s inside the interpreter.
#[no_mangle]
pub extern "C" fn run_mode(
    path: *const c_char,
    guest_argc: c_int,
    guest_argv: *mut *mut c_char,
) -> c_int {
    // Environment knobs, in C order. Presence is `getenv != NULL`
    // (set-but-empty counts); only ever sets flags true / assigns.
    if env_present(c"TL_TRACE") {
        unsafe { g_trace = true };
    }
    if env_present(c"TL_TRACE_IMPORTS") {
        unsafe { g_trace_imports = true };
    }
    let ms = unsafe { getenv(c"TL_MAX_STEPS".as_ptr()) };
    if !ms.is_null() {
        // SAFETY: `ms` is the NUL-terminated getenv value.
        unsafe { g_max_steps = strtoull(ms, std::ptr::null_mut(), 10) as u64 };
    }

    if path.is_null() {
        // Defensive (module TODO): C would crash inside load_file.
        return RUN_FAILURE_EXIT_CODE;
    }
    // SAFETY: `path` is non-null and NUL-terminated by the caller
    // contract (`main` passes `argv[start]`).
    let path_cstr = unsafe { CStr::from_ptr(path) };

    if !unsafe { load_file(path) } {
        eprintln!(
            "tl-run: failed to load {} as arm64 Mach-O",
            path_cstr.to_string_lossy()
        );
        return RUN_FAILURE_EXIT_CODE;
    }
    if !unsafe { map_guest() } {
        return RUN_FAILURE_EXIT_CODE;
    }

    {
        // g_guest_exec_path = realpath(path) ? strdup(rp) : strdup(path)
        let mut rp = [0 as c_char; PATH_BUFFER_SIZE];
        let resolved = unsafe { realpath(path, rp.as_mut_ptr()) };
        let src = if resolved.is_null() { path } else { rp.as_ptr() };
        // SAFETY: `src` is NUL-terminated (realpath output or the
        // caller's path); strdup copies it into fresh C storage.
        unsafe {
            g_guest_exec_path = strdup(src);
            g_guest_image_actual = g_image_actual;
        }
    }

    unsafe { register_exports_current() };
    unsafe { load_guest_deps(path) };
    if unsafe { apply_image_binds() } < 0 {
        return RUN_FAILURE_EXIT_CODE;
    }
    unsafe { scan_tlv_image() };

    // ObjC class/category registration for the main image: two
    // independent C `if`s per section (catlist via strcmp,
    // classlist via 16-byte strncmp), nonzero entries only.
    for si in 0..current_nsections() {
        let Some(sec) = section_at(si) else { continue };
        let slide = unsafe { g_slide };
        if sectname_is_catlist(&sec.sectname) {
            let base = sec.addr.wrapping_add(slide);
            for i in 0..sec.size / 8 {
                // SAFETY: the catlist array lives at `addr + slide`
                // in the mapped image, `size / 8` entries, as in C.
                let v: u64 = unsafe { guest_read(base, i) };
                if v != 0 {
                    unsafe { guest_category_register(v) };
                }
            }
        }
        if sectname_is_classlist(&sec.sectname) {
            let base = sec.addr.wrapping_add(slide);
            for i in 0..sec.size / 8 {
                // SAFETY: as for the catlist above.
                let v: u64 = unsafe { guest_read(base, i) };
                if v != 0 {
                    unsafe { guest_class_register(v) };
                }
            }
        }
    }
    // Placement preserved: after the scans, before stack setup.
    unsafe { guest_patch_image_ivars() };

    // Guest stack: 8 MiB RW anonymous mapping with a PROT_NONE
    // guard page at its bottom, registered as one region.
    let stack_len = GUEST_STACK_SIZE + STACK_GUARD_SIZE;
    let stk = unsafe {
        mmap(
            std::ptr::null_mut(),
            stack_len,
            PROT_READ | PROT_WRITE,
            MAP_ANON | MAP_PRIVATE,
            -1,
            0,
        )
    };
    if stk == MAP_FAILED {
        // libc perror, matching C's diagnostic byte-for-byte.
        unsafe { perror(c"tl-run: stack mmap".as_ptr()) };
        return RUN_FAILURE_EXIT_CODE;
    }
    let _ = unsafe { mprotect(stk, STACK_GUARD_SIZE, PROT_NONE) };
    let stk_addr = stk as usize;
    unsafe {
        add_region(
            stk_addr as u64,
            (stk_addr + stack_len) as u64,
        )
    };
    let bottom = stk_addr + STACK_GUARD_SIZE;
    let sp_top = bottom + GUEST_STACK_SIZE;
    let argv_vec = guest_argv as *const *const c_char;
    // SAFETY: the mapping above is `stack_len` RW bytes; build_* only
    // writes inside [bottom, sp_top] and checks against `bottom`.
    let Some((sp0, nenv)) = (unsafe {
        build_guest_stack(sp_top, bottom, guest_argc, argv_vec)
    }) else {
        return RUN_FAILURE_EXIT_CODE;
    };

    // Entry state: memset(cpu, 0) then sp/pc/registers. The layout
    // offsets use the clamped copy count (module TODO); `x0` and
    // array slot 0 carry the original argc cast, as in C.
    let cpu_ptr = addr_of_mut!(cpu);
    let n_args = guest_argc.max(0) as u64;
    unsafe {
        write_bytes(cpu_ptr, 0, 1);
        (*cpu_ptr).sp = sp0;
        (*cpu_ptr).pc = g_entry_pref;
        (*cpu_ptr).x[0] = guest_argc as u64;
        (*cpu_ptr).x[1] = sp0.wrapping_add(8);
        (*cpu_ptr).x[2] = sp0.wrapping_add(8 + (n_args + 1) * 8);
        (*cpu_ptr).x[3] = (*cpu_ptr).x[2].wrapping_add((nenv as u64 + 1) * 8);
        (*cpu_ptr).x[29] = 0;
        (*cpu_ptr).x[30] = 0;
    }

    {
        // Initializers: dependency inits, then LC_ROUTINES, then
        // __init_offsets / __mod_init_func sections — all capped at
        // 512 entries in assembly order, collected with the main
        // image's globals active. Collected after register setup,
        // exactly where C collects them.
        let mut inits = [0u64; MAX_INITS];
        let mut ninits = 0usize;
        let ndep = unsafe { g_ndep_inits };
        let mut i = 0;
        while i < ndep && ninits < MAX_INITS {
            // SAFETY: `ninits`-bounded walk of g_dep_inits[512];
            // the `ninits < 512` test stops before slot 512, as C.
            inits[ninits] = unsafe { g_dep_inits[i as usize] };
            ninits += 1;
            i += 1;
        }
        if unsafe { g_routines_init_pref } != 0 && ninits < MAX_INITS {
            inits[ninits] = unsafe { g_routines_init_pref };
            ninits += 1;
        }
        for si in 0..current_nsections() {
            let Some(sec) = section_at(si) else { continue };
            let slide = unsafe { g_slide };
            let image_actual = unsafe { g_image_actual };
            let base = sec.addr.wrapping_add(slide);
            let stype = sec.flags & SECTION_TYPE_MASK;
            if stype == S_INIT_FUNC_OFFSETS {
                // SAFETY: u32 offset array at `addr + slide` in the
                // mapped image, `size / 4` entries, as in C.
                for j in 0..sec.size / 4 {
                    if ninits >= MAX_INITS {
                        break;
                    }
                    let off: u32 = unsafe { guest_read(base, j) };
                    inits[ninits] = image_actual.wrapping_add(off as u64);
                    ninits += 1;
                }
            } else if stype == S_MOD_INIT_FUNC_POINTERS {
                // SAFETY: u64 pointer array at `addr + slide` in the
                // mapped image, `size / 8` entries, as in C.
                for j in 0..sec.size / 8 {
                    if ninits >= MAX_INITS {
                        break;
                    }
                    let v: u64 = unsafe { guest_read(base, j) };
                    if v != 0 {
                        inits[ninits] = v;
                        ninits += 1;
                    }
                }
            }
        }

        if env_present(c"TL_DEBUG_INITS") {
            eprint!(
                "DEBUG slide={} actual={} prefbase={} ninits={}\n",
                c_hex(unsafe { g_slide }),
                c_hex(unsafe { g_image_actual }),
                c_hex(unsafe { g_image_pref_base }),
                ninits
            );
            for (ii, init) in inits[..ninits].iter().enumerate() {
                eprint!("DEBUG init[{}]={}\n", ii, c_hex(*init));
            }
        }

        for &init in &inits[..ninits] {
            // Whole-cpu save/restore per initializer; pc is forced
            // to the initializer with LR = 0 (its `ret` sentinel).
            // SAFETY: `cpu` is the interpreter's thread-local state;
            // reading/writing it whole is C's memcpy in/out.
            let saved: Cpu = unsafe { read(cpu_ptr) };
            unsafe {
                (*cpu_ptr).pc = init;
                (*cpu_ptr).x[30] = 0;
            }
            let irc = unsafe { run_interp() };
            let cur_pc = unsafe { (*cpu_ptr).pc };
            if irc < 0 || cur_pc != 0 {
                eprint!(
                    "tl-run: initializer {} failed (rc={})\n",
                    c_hex(init),
                    irc
                );
                // C: `return irc >= 0 ? 126 : irc;` — a 124/126
                // initializer result is masked to 126; a negative
                // result passes through verbatim. `saved` is not
                // restored on this path, as in C.
                return if irc >= 0 { RUN_FAILURE_EXIT_CODE } else { irc };
            }
            unsafe { write(cpu_ptr, saved) };
        }

        let rc = unsafe { run_interp() };
        let cur_pc = unsafe { (*cpu_ptr).pc };
        if rc >= 0 && cur_pc == 0 {
            unsafe {
                drain_atexit_filtered(0);
                drain_tlv_dtors();
            }
        }
        rc
    }
}
