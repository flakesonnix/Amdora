//! Slice 01 — interpreter fetch-loop skeleton (`run_interp` head/tail).
//!
//! C sources ported:
//! - `src/interp.c`: `run_interp()` entry/fetch head (sigaction install,
//!   `pc == 0` exit, region/import dispatch, unconditional `steps++`,
//!   `TL_MAX_STEPS`, `TL_TRACE_SPIN` sampling, `g_cur_pc`, fetch via
//!   `rd_mem`, `g_trace` line, `pc`/`next` snapshot) and tail
//!   (FP-class catcher, `undef:` unsupported-instruction exit, final
//!   `x0 & 0xFF` return).
//! - `src/tl.h`: shared `Cpu` / `Import` layouts and the extern globals
//!   (`g_trace`, `g_trace_imports`, `g_max_steps`, `g_imports`,
//!   `g_nimports`, `g_imports_lock`, `g_cur_pc`) / functions
//!   (`fault_handler`, `in_regions`, `import_name_for_pc`,
//!   `host_call_dispatch`, `rd_mem`) used by the head.
//! - `src/memory.c` / `src/hostcall.c`: defining files for those globals
//!   and functions (still C-owned for now; see TODOs).
//!
//! Integration TODOs:
//! 1. Decode body (later slices): replace the `DecodeOutcome` seam below.
//!    `unsupported_decode_step` is a placeholder returning `Unsupported`.
//!    Preserve C branch order, starting with HINT (interp.c:111),
//!    MRS/MSR (113-120) and SVC/BRK/HLT (122-124) before all other decode.
//!    Contract: `Advanced` must already have set `cpu.pc` (`next` or a
//!    branch target); `Unsupported` must behave like C's `goto undef`
//!    (no `pc` advance by the skeleton itself).
//! 2. Unify the locally-defined shared types (`Cpu`, `Import`) across
//!    slices and verify `#[repr(C)]` layout against C (`struct Cpu` in
//!    tl.h:61, `struct Import` in tl.h:69 — including padding after
//!    `warned`, and the 1-byte C `bool`s for `N`/`Z`/`C`/`V`).
//! 3. CPU storage: C has `_Thread_local Cpu cpu` (interp.c:4) read/written
//!    directly by `hostcall.c`. This slice instead takes `&mut Cpu`.
//!    Integration must thread that `Cpu` into `host_call_dispatch`
//!    (change its signature) or sync it with the C TLS `cpu` around the
//!    dispatch call — flagged at the call site below.
//! 4. `g_cur_pc` is `_Thread_local` in C (memory.c:151) but declared here
//!    as a plain extern static. Wire the real TLS storage at integration
//!    so `rd_mem` fault messages in memory.c see the current guest `pc`.
//! 5. `SigAction` layout is Darwin's (handler ptr, 4-byte `sigset_t`,
//!    `sa_flags`; size 16, flags at offset 12 — verified against the
//!    macOS headers). Re-confirm on arm64 at integration; `SigInfo` is
//!    opaque here (only `memory.c`'s handler touches `si_addr`).
//! 6. Globals above remain C-owned (memory.c / hostcall.c) and are read
//!    through extern decls each iteration, as in C — do not hoist/cache
//!    copies ahead of the loop. Move ownership to Rust in the slice that
//!    ports memory.c/hostcall.c, or keep the hybrid link.
//! 7. `fault_handler` remains C (memory.c:15) for now; the sigaction
//!    install here mirrors interp.c:71-72 exactly (zeroed mask,
//!    `SA_SIGINFO | SA_ONSTACK`, both signals, results ignored).

use std::ffi::{c_char, c_int, c_void, CStr};
use std::io::Write as _;
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (values preserved from the C head/tail)
// ---------------------------------------------------------------------------

/// `interp.c`: every non-guest-import exit / unsupported exit uses 126.
pub const EXIT_BAD_PC_OR_UNSUPPORTED: i32 = 126;
/// `interp.c`: `TL_MAX_STEPS` exceeded.
pub const EXIT_MAX_STEPS: i32 = 124;
/// Fetch size passed to `in_regions` / `rd_mem`: one 4-byte AArch64 insn.
pub const INSN_SIZE: u64 = 4;
/// `TL_TRACE_SPIN` sampling mask: `(steps & 0x7FFFFF) == 0` (interp.c:104).
pub const TRACE_SPIN_MASK: u64 = 0x7FF_FFF;
/// tl.h: `#define MAX_IMPORTS 200000`.
pub const MAX_IMPORTS: usize = 200_000;

/// Darwin signal numbers (also the values used by the C build on macOS).
pub const SIGBUS: c_int = 10;
pub const SIGSEGV: c_int = 11;
/// Darwin `SA_ONSTACK` / `SA_SIGINFO` from `<signal.h>`.
pub const SA_ONSTACK: c_int = 0x1;
pub const SA_SIGINFO: c_int = 0x40;

// ---------------------------------------------------------------------------
// Shared types, defined locally for this slice (integration TODO 2)
// ---------------------------------------------------------------------------

/// tl.h:61 `typedef struct { uint64_t x[31]; uint64_t sp,pc; bool N,Z,C,V;
/// uint64_t v[32][2]; } Cpu;` — `x[31]` is `lr` (x30 is the last slot).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool,
    pub v: [[u64; 2]; 32],
}

/// tl.h:69 `typedef struct { char *name; void *fn; int warned; } Import;`
/// (field renamed `fn` -> `func`; C layout/offsets unchanged).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Import {
    pub name: *const c_char,
    pub func: *mut c_void,
    pub warned: c_int,
}

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

/// Opaque `siginfo_t` (see TODO 5).
#[repr(C)]
#[allow(dead_code)]
pub struct SigInfo {
    _opaque: std::marker::PhantomData<[u8; 0]>,
}

/// Darwin `sigset_t`: 4 bytes.
pub type SigSet = u32;
/// `sa_sigaction` handler type; `fault_handler` in memory.c matches it.
pub type SaSigaction = unsafe extern "C" fn(c_int, *mut SigInfo, *mut c_void);

/// Darwin `struct sigaction`: function-pointer union, mask, flags.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SigAction {
    pub sa_sigaction: SaSigaction,
    pub sa_mask: SigSet,
    pub sa_flags: c_int,
}

#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<SigAction>() == 16);

/// Opaque `pthread_mutex_t` (storage stays C-owned; we only take its address).
pub type PthreadMutex = c_void;

extern "C" {
    // Globals owned by memory.c / interp.c (tl.h:38-43).
    pub static mut g_trace: bool;
    pub static mut g_trace_imports: bool;
    pub static mut g_max_steps: u64;
    pub static mut g_cur_pc: u64; // C: _Thread_local (TODO 4)
    // Globals owned by hostcall.c (tl.h:70-72).
    pub static mut g_imports: [Import; MAX_IMPORTS];
    pub static mut g_nimports: c_int;
    pub static mut g_imports_lock: PthreadMutex;

    // memory.c / hostcall.c / libc functions used by the head.
    pub fn fault_handler(sig: c_int, info: *mut SigInfo, ctx: *mut c_void);
    pub fn in_regions(addr: u64, size: u64) -> bool;
    pub fn import_name_for_pc(pc: u64) -> *const c_char;
    pub fn host_call_dispatch(name: *const c_char, func: *mut c_void);
    pub fn rd_mem(addr: u64, size: c_int) -> u64;

    pub fn pthread_mutex_lock(mutex: *mut c_void) -> c_int;
    pub fn pthread_mutex_unlock(mutex: *mut c_void) -> c_int;
    pub fn sigaction(sig: c_int, act: *const SigAction, oact: *mut SigAction) -> c_int;
    pub fn getenv(name: *const c_char) -> *mut c_char;
    pub fn strcmp(a: *const c_char, b: *const c_char) -> c_int;
}

// ---------------------------------------------------------------------------
// Decode seam (later slices fill this in; see TODO 1)
// ---------------------------------------------------------------------------

/// Outcome of one decoded instruction, as seen by the fetch loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeOutcome {
    /// Instruction executed; the step has set `cpu.pc` (to `next` or a target).
    Advanced,
    /// No decode matched: fall through to the C `undef:` tail.
    Unsupported,
}

/// Placeholder step for this slice only: nothing decodes yet, so every
/// fetched instruction takes the unsupported-instruction exit (126), and
/// the loop remains exercisable on its own. Replaced by real decode in
/// the next slices.
pub fn unsupported_decode_step(
    _cpu: &mut Cpu,
    _insn: u32,
    _pc: u64,
    _next: u64,
) -> DecodeOutcome {
    DecodeOutcome::Unsupported
}

// ---------------------------------------------------------------------------
// Small helpers mirroring individual C head/tail fragments
// ---------------------------------------------------------------------------

/// interp.c:71-72 — install `fault_handler` for SIGSEGV/SIGBUS.
/// C zeroes the struct (mask = 0), sets handler + `SA_SIGINFO|SA_ONSTACK`,
/// and ignores both `sigaction` return values; preserved here.
fn install_fault_handlers() {
    let sa = SigAction {
        sa_sigaction: fault_handler,
        sa_mask: 0,
        sa_flags: SA_SIGINFO | SA_ONSTACK,
    };
    // SAFETY: `sa` outlives both calls; oact NULL as in C.
    unsafe {
        let _ = sigaction(SIGSEGV, &sa, ptr::null_mut());
        let _ = sigaction(SIGBUS, &sa, ptr::null_mut());
    }
}

/// RAII lock on C's `g_imports_lock`. The C code unlocks explicitly before
/// each trace print in the import-dispatch head; scoping the guard to the
/// search block preserves that ordering (and also unlocks on panic paths,
/// where C would unwind without unlocking — behaviour only differs there).
struct ImportsLockGuard;

impl ImportsLockGuard {
    fn lock() -> Self {
        // SAFETY: address of the C-owned mutex; locked/unlocked in pairs.
        unsafe {
            let _ = pthread_mutex_lock(ptr::addr_of_mut!(g_imports_lock).cast::<c_void>());
        }
        Self
    }
}

impl Drop for ImportsLockGuard {
    fn drop(&mut self) {
        // SAFETY: pairs with `lock()` above.
        unsafe {
            let _ = pthread_mutex_unlock(ptr::addr_of_mut!(g_imports_lock).cast::<c_void>());
        }
    }
}

/// Snapshot of `g_imports[0..g_nimports]` while `g_imports_lock` is held.
/// C trusts the invariant `0 <= g_nimports <= MAX_IMPORTS`; the `min`
/// keeps the slice in bounds if that invariant is ever broken.
fn imports_snapshot() -> &'static [Import] {
    // SAFETY: caller holds `g_imports_lock` (via `ImportsLockGuard`), so
    // the table is not mutated concurrently for the duration of the read.
    unsafe {
        let n = ptr::addr_of!(g_nimports).read();
        let count = if n > 0 {
            (n as usize).min(MAX_IMPORTS)
        } else {
            0
        };
        std::slice::from_raw_parts(ptr::addr_of!(g_imports).cast::<Import>(), count)
    }
}

/// interp.c:104 (tail of the condition) — `getenv("TL_TRACE_SPIN")` presence.
/// Only called when the earlier `&&` terms already passed, exactly as the
/// C short-circuit does (so `getenv` runs at most every 2^23 guest steps).
fn trace_spin_env_set() -> bool {
    // SAFETY: string literal is NUL-terminated; result is never dereferenced,
    // only null-checked, as in C.
    unsafe { !getenv(b"TL_TRACE_SPIN\0".as_ptr().cast::<c_char>()).is_null() }
}

/// interp.c:1149-1151 FP-class catcher guarding the `undef:` tail.
/// Conditions and grouping preserved verbatim.
fn fp_catcher_matches(insn: u32) -> bool {
    ((insn >> 25) & 0x7) == 0x7
        && ((insn >> 28) & 0x1) == 0
        && ((insn >> 24) & 0x1) == 0
        && (((insn >> 24) & 0x1F) == 0x07 || ((insn >> 27) & 0x1F) == 0x0E)
}

/// Render a C import-name pointer for the trace/diagnostic messages.
/// The pointer itself (not this rendering) is what gets dispatched/compared,
/// exactly as in C.
fn c_name_for_display(name: *const c_char) -> String {
    if name.is_null() {
        "?".to_string()
    } else {
        // SAFETY: import names come from `import_name_for_pc` / `g_imports`,
        // i.e. NUL-terminated C strings owned by the import table (then
        // only read here, under no lock, matching C's `%s` use).
        unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned()
    }
}

// ---------------------------------------------------------------------------
// The fetch loop skeleton — port of `run_interp()` head/tail (interp.c:69-1159)
// ---------------------------------------------------------------------------

/// Run the guest until `pc == 0` (return `x0 & 0xFF`), a bad/import `pc`
/// (126), `TL_MAX_STEPS` (124), or an unsupported instruction (126).
///
/// `decode_step` executes one fetched instruction and reports whether it
/// advanced (see `DecodeOutcome`); all instruction semantics proper live
/// in later slices behind that seam.
pub fn run_interp(
    cpu: &mut Cpu,
    decode_step: &mut dyn FnMut(&mut Cpu, u32, u64, u64) -> DecodeOutcome,
) -> i32 {
    let mut steps: u64 = 0;

    install_fault_handlers();

    loop {
        // interp.c:74 — `if (cpu.pc == 0) break;`
        if cpu.pc == 0 {
            break;
        }

        // interp.c:75-101 — pc not in guest memory: import dispatch entry.
        // SAFETY: plain C predicate over the region table (memory.c lock is
        // internal to `in_regions`, as in C).
        if !unsafe { in_regions(cpu.pc, INSN_SIZE) } {
            let mut imp = unsafe { import_name_for_pc(cpu.pc) };
            let mut imp_fn: *mut c_void = cpu.pc as *mut c_void;

            // interp.c:78-88 — tagged pointer: odd pc whose pc-1 is a
            // registered import. Call the canonical registered fn, NOT
            // pc & ~1 (shared-cache functions legitimately start at odd VAs).
            if imp.is_null() && (cpu.pc & 1) != 0 {
                imp = unsafe { import_name_for_pc(cpu.pc - 1) };
                if !imp.is_null() {
                    {
                        let _guard = ImportsLockGuard::lock();
                        for import in imports_snapshot() {
                            // SAFETY: both pointers are NUL-terminated C
                            // strings (table names / import_name_for_pc).
                            if unsafe { strcmp(import.name, imp) } == 0 {
                                imp_fn = import.func;
                                break;
                            }
                        }
                    } // C unlocks (line 85) before the trace print (86).
                    // SAFETY: re-read of the plain C global, as in C.
                    if unsafe { ptr::addr_of!(g_trace_imports).read() } {
                        eprintln!(
                            "tl-run: tagged host call pc={:#x} -> import {} ({:p})",
                            cpu.pc,
                            c_name_for_display(imp),
                            imp_fn
                        );
                    }
                }
            }

            // interp.c:89-92 — dispatch and retry fetch. NOTE: this
            // `continue` runs before `steps++`, so host-call iterations
            // are not counted as guest steps (preserved ordering).
            if !imp.is_null() {
                // TODO (integration 3): C's `host_call_dispatch` reads/writes
                // the TLS C `cpu`, not the `cpu` passed here. Thread `cpu`
                // through (or sync with TLS `cpu`) when slices merge —
                // until then this call is faithful only in a hybrid build
                // where both refer to the same storage.
                unsafe { host_call_dispatch(imp, imp_fn) };
                continue;
            }

            // interp.c:93-100 — nearest-import diagnostic, then exit 126.
            let mut near_name: *const c_char = ptr::null();
            let mut near_diff: u64 = u64::MAX; // C: ~0ULL
            let mut near_addr: u64 = 0;
            {
                let _guard = ImportsLockGuard::lock();
                for import in imports_snapshot() {
                    let fa = import.func as u64;
                    if fa != 0 && fa <= cpu.pc && cpu.pc - fa < near_diff {
                        near_diff = cpu.pc - fa;
                        near_name = import.name;
                        near_addr = fa;
                    }
                }
            } // C unlocks (line 97) before the diagnostic print (98).
            eprintln!(
                "tl-run: pc={:#x} is not in guest memory (bad jump / unsupported host callback) \
                 lr={:#x} x16={:#x} x17={:#x} nearest_import={}+{:#x} ({:#x})",
                cpu.pc,
                cpu.x[30],
                cpu.x[16],
                cpu.x[17],
                c_name_for_display(near_name), // C: near_name ? near_name : "?"
                near_diff,
                near_addr
            );
            return EXIT_BAD_PC_OR_UNSUPPORTED;
        }

        // interp.c:102 — the unconditional `steps++` fix: counted once per
        // fetched guest instruction, before the max-steps / spin checks and
        // regardless of decode outcome. It deliberately stays *after* the
        // region/import head above (dispatch and bad-pc paths never reach
        // it) and *before* fetch/decode, exactly as in C. `wrapping_add`
        // preserves C's uint64 wrap semantics.
        steps = steps.wrapping_add(1);

        // interp.c:103 — `if (g_max_steps && steps > g_max_steps)`.
        // Re-read each iteration (not hoisted), as in C.
        // SAFETY: plain C global read, as in C.
        let max_steps = unsafe { ptr::addr_of!(g_max_steps).read() };
        if max_steps != 0 && steps > max_steps {
            eprintln!("tl-run: TL_MAX_STEPS exceeded at pc={:#x}", cpu.pc);
            return EXIT_MAX_STEPS;
        }

        // interp.c:104 — TL_TRACE_SPIN sampling. Condition order and
        // short-circuit preserved: `steps > 0` is redundant after the mask
        // test but kept to mirror C (and the getenv only runs then).
        if (steps & TRACE_SPIN_MASK) == 0 && steps > 0 && trace_spin_env_set() {
            eprintln!(
                "spin steps={} pc={:#x} x0={:#x} x1={:#x} x8={:#x} x9={:#x} \
                 x10={:#x} x19={:#x} x20={:#x} x21={:#x} x24={:#x} x27={:#x} x30={:#x}",
                steps,
                cpu.pc,
                cpu.x[0],
                cpu.x[1],
                cpu.x[8],
                cpu.x[9],
                cpu.x[10],
                cpu.x[19],
                cpu.x[20],
                cpu.x[21],
                cpu.x[24],
                cpu.x[27],
                cpu.x[30]
            );
            let _ = std::io::stderr().flush(); // C: fflush(stderr)
        }

        // interp.c:105 — `g_cur_pc = cpu.pc;` (fault messages read it).
        // SAFETY: plain store to the C global (TLS caveat: TODO 4).
        unsafe {
            ptr::addr_of_mut!(g_cur_pc).write(cpu.pc);
        }

        // interp.c:106 — fetch one instruction.
        // SAFETY: `in_regions(pc, 4)` just passed.
        let insn = unsafe { rd_mem(cpu.pc, INSN_SIZE as c_int) } as u32;

        // interp.c:107 — per-instruction trace (`g_trace` re-read, as in C).
        // SAFETY: plain C global read, as in C.
        if unsafe { ptr::addr_of!(g_trace).read() } {
            eprintln!(
                "pc={:#x} insn={:08x} x0={:#x} x1={:#x} x8={:#x} x9={:#x} \
                 x16={:#x} x30={:#x} sp={:#x} v0lo={:#x} v0hi={:#x} v1lo={:#x} v2lo={:#x}",
                cpu.pc,
                insn,
                cpu.x[0],
                cpu.x[1],
                cpu.x[8],
                cpu.x[9],
                cpu.x[16],
                cpu.x[30],
                cpu.sp,
                cpu.v[0][0],
                cpu.v[0][1],
                cpu.v[1][0],
                cpu.v[2][0]
            );
        }

        // interp.c:108 — snapshot; `next` wraps as C uint64 arithmetic does.
        let pc = cpu.pc;
        let next = pc.wrapping_add(4);

        // Decode body lives in later slices (TODO 1). `Advanced` means the
        // step already set `cpu.pc`; otherwise the C tail below runs.
        match decode_step(cpu, insn, pc, next) {
            DecodeOutcome::Advanced => continue,
            DecodeOutcome::Unsupported => {}
        }

        // interp.c:1148-1152 — FP-class catcher before the generic undef.
        if fp_catcher_matches(insn) {
            eprintln!(
                "tl-run: unsupported FP/SIMD instruction {:08x} at pc={:#x} (v1 is integer-only)",
                insn, pc
            );
            return EXIT_BAD_PC_OR_UNSUPPORTED;
        }

        // interp.c:1154-1156 — `undef:` unsupported-instruction exit.
        eprintln!(
            "tl-run: unsupported instruction {:08x} at pc={:#x} (x0={:#x} x1={:#x} \
             sp={:#x} lr={:#x} x19={:#x} x20={:#x})",
            insn,
            pc,
            cpu.x[0],
            cpu.x[1],
            cpu.sp,
            cpu.x[30],
            cpu.x[19],
            cpu.x[20]
        );
        return EXIT_BAD_PC_OR_UNSUPPORTED;
    }

    // interp.c:74 + 1158 — pc==0 exit: `(int)(cpu.x[0] & 0xFF)`.
    (cpu.x[0] & 0xFF) as i32
}
