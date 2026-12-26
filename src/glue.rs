//! Integration glue for the Rust port.
//!
//! The 99 slices in `rust-port/` were written as standalone modules:
//! each defines its own `Cpu`/types and declares everything else
//! `extern "C"`. This module is the single place that makes the
//! assembly coherent, mirroring the C build's symbol table:
//!
//! - one canonical thread-local `Cpu` storage (`cpu_ptr`), shared by
//!   every slice (C: `_Thread_local Cpu cpu`, interp.c:4). Slices
//!   whose `CPU.with(...)` used to touch private thread-locals now
//!   delegate here via `with_cpu_refcell` copy-in/copy-out wrappers,
//!   or call `cpu_ptr()` directly where a borrow is held across a
//!   guest run (s77 `*_current`, s61 dispatch).
//! - the C globals that no slice owns as storage (memory.c /
//!   hostcall.c tables), defined once with `#[no_mangle]` so every
//!   slice's `extern` declaration resolves to the same bytes.
//!   Loader globals are owned by slice 36 (marked `#[no_mangle]`
//!   there); region/import/guest-sym tables live here.
//! - C-ABI shims forwarding to the canonical Rust-slice
//!   implementations (load_file, map_guest, binds, objc helpers…).
//! - the C `run_interp()` entry: slice 01's fetch loop driven by
//!   `decode_dispatch`, which chains every interpreter slice in
//!   `interp.c` order (plus the C blocks no slice ported: integer
//!   CCMP/CSEL, EXTR, NEON one-source integer rows).
//! - the x86_64 SysV gates (`tl_host_call`, `tl_host_call_fp`,
//!   `tl_imp_trampoline`) are `global_asm!` in slices 92 and 87.
//!
//! Known split-brain leftovers (link-correct, runtime approximation):
//! fault-guard state per slice other than s52/s61/s62 (hence
//! `guest_safe_rd64` here uses s52's JB, matching the installed
//! handler), s70 TCB slot vs s09's parameter slot (dispatch passes
//! s70's slot), region C-table (s56/s58) vs s51 registry (C-API
//! entry points all go through s51), guest-sym capture via the C
//! globals below (s60 implements against them directly).
//! `guest_patch_image_ivars` is a no-op pending a port of
//! hostcall.c's ivar-offset patcher (only affects guest-defined
//! ObjC classes under AppKit, not the test suite).

use std::cell::{Cell, RefCell, UnsafeCell};
use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::path::Path;
use std::ptr;

// =====================================================================
// Canonical CPU storage (C: `_Thread_local Cpu cpu`)
// =====================================================================

/// Layout-identical copy of the C `Cpu` (`tl.h:61`), 784 bytes.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct GlueCpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool,
    pub v: [[u64; 2]; 32],
}

pub const CPU_SIZE: usize = std::mem::size_of::<GlueCpu>();
const _: () = assert!(CPU_SIZE == 784);

thread_local! {
    static CANON_CPU: UnsafeCell<GlueCpu> = UnsafeCell::new(GlueCpu::default());
}

/// This thread's canonical CPU, as a raw pointer (valid for the
/// current thread; re-acquire after any host/guest call that might
/// have re-entered the interpreter, exactly as in C).
pub fn cpu_ptr() -> *mut GlueCpu {
    CANON_CPU.with(|c| c.get())
}

/// Volatile cell for fault-guard state (`g_fault_armed` /
/// `g_fault_addr`): in C these are `volatile`/`sig_atomic_t` because
/// the signal handler reads/writes them asynchronously. A plain
/// Rust `Cell` store before a guarded copy is dead-store-eliminated
/// by LLVM (nothing observable reads it between set and clear),
/// leaving the handler disarmed — observed as silent `_exit(139)`
/// on guest faults in `guest_stack_slot`. Volatile accesses cannot
/// be elided or hoisted. API-compatible with the `Cell` uses in the
/// slices (`.with(|c| c.get())` / `.set(..)`).
pub struct VolCell<T> {
    v: UnsafeCell<T>,
}
impl<T: Copy> VolCell<T> {
    pub const fn new(v: T) -> Self {
        VolCell {
            v: UnsafeCell::new(v),
        }
    }
    pub fn get(&self) -> T {
        // SAFETY: volatile read of the cell's own storage.
        unsafe { std::ptr::read_volatile(self.v.get()) }
    }
    pub fn set(&self, x: T) {
        // SAFETY: volatile write of the cell's own storage.
        unsafe { std::ptr::write_volatile(self.v.get(), x) }
    }
}

/// Backs the per-slice `CPU.with(|cell| ...)` wrapper keys: copies
/// the canonical CPU into a temporary `RefCell<T>`, runs `f`, then
/// writes the (possibly mutated) value back. Only used by slice
/// helpers with short-lived borrows (decode steps, register
/// snapshots); call sites holding a borrow across a guest run use
/// `cpu_ptr()` directly. `T` is a slice-local `Cpu` copy with the
/// same layout; the size assert turns a layout drift into a loud
/// failure instead of silent corruption.
pub fn with_cpu_refcell<T: Clone, R>(f: impl FnOnce(&RefCell<T>) -> R) -> R {
    assert_eq!(
        std::mem::size_of::<T>(),
        CPU_SIZE,
        "slice Cpu layout drifted from canonical Cpu"
    );
    let ptr = cpu_ptr().cast::<T>();
    // SAFETY: canonical storage is a live, zero-initialised GlueCpu
    // of identical size/alignment on this thread; `T` is POD.
    let cell = RefCell::new(unsafe { ptr.read() });
    let r = f(&cell);
    // SAFETY: same storage; writes the post-call value back.
    unsafe { ptr.write(cell.borrow().clone()) };
    r
}

// =====================================================================
// C globals owned by memory.c / hostcall.c storage (tl.h)
// =====================================================================

extern "C" {
    fn pthread_mutex_lock(mutex: *mut c_void) -> c_int;
    fn pthread_mutex_unlock(mutex: *mut c_void) -> c_int;
    fn sigsetjmp(env: *mut c_void, savemask: c_int) -> c_int;
    fn in_regions(addr: u64, size: u64) -> bool;
    fn calloc(count: usize, size: usize) -> *mut c_void;
    fn rd_mem(addr: u64, size: c_int) -> u64;
    fn tl_mirror_guest_super(gklass: u64) -> u64;
}

/// `bool g_trace, g_trace_imports` (memory.c:5).
#[no_mangle]
pub static mut g_trace: bool = false;
#[no_mangle]
pub static mut g_trace_imports: bool = false;
/// `uint64_t g_max_steps` (memory.c:7).
#[no_mangle]
pub static mut g_max_steps: u64 = 0;
/// `_Thread_local uint64_t g_cur_pc` (memory.c:151). Plain storage:
/// diagnostic only (`rd_mem` fault lines); per-thread exactness is
/// approximated (see module docs).
#[no_mangle]
pub static mut g_cur_pc: u64 = 0;
/// `_Thread_local sigjmp_buf g_fault_jb` (memory.c:11), opaque.
/// Storage for slices declaring the C extern; the installed
/// handler and `rd_mem` guard use slice 52's unified state.
#[no_mangle]
pub static mut g_fault_jb: [u64; 32] = [0; 32];
/// `_Thread_local volatile sig_atomic_t g_fault_armed`.
#[no_mangle]
pub static mut g_fault_armed: c_int = 0;
/// `_Thread_local uint64_t g_fault_addr`.
#[no_mangle]
pub static mut g_fault_addr: u64 = 0;

/// `Region g_regions[MAX_REGIONS]` (memory.c:27) + count + lock.
/// Slice 51's registry backs the C-API `add_region`/`in_regions`;
/// this C table backs slices declaring the extern (s56/s58).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct GlueRegion {
    pub lo: u64,
    pub hi: u64,
}
#[no_mangle]
pub static mut g_regions: [GlueRegion; 65536] = [GlueRegion { lo: 0, hi: 0 }; 65536];
#[no_mangle]
pub static mut g_nregions: c_int = 0;
/// `pthread_mutex_t g_regions_lock` (zeroed = initialised on Darwin).
#[no_mangle]
pub static mut g_regions_lock: [u64; 8] = [0; 8];

/// `Import g_imports[MAX_IMPORTS]` (hostcall.c:5) + count + lock.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GlueImport {
    pub name: *const c_char,
    pub func: *mut c_void,
    pub warned: c_int,
}
const GLUE_IMPORT_ZERO: GlueImport = GlueImport {
    name: ptr::null(),
    func: ptr::null_mut(),
    warned: 0,
};
#[no_mangle]
pub static mut g_imports: [GlueImport; 200000] = [GLUE_IMPORT_ZERO; 200000];
#[no_mangle]
pub static mut g_nimports: c_int = 0;
#[no_mangle]
pub static mut g_imports_lock: [u64; 8] = [0; 8];

/// `GuestSym g_guest_syms[]` + hash (hostcall.c:21-25), slice 60
/// implements lookup/add against these globals.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GlueGuestSym {
    pub name: *mut c_char,
    pub addr: u64,
}
const GLUE_GUEST_SYM_ZERO: GlueGuestSym = GlueGuestSym {
    name: ptr::null_mut(),
    addr: 0,
};
#[no_mangle]
pub static mut g_guest_syms: [GlueGuestSym; 200000] = [GLUE_GUEST_SYM_ZERO; 200000];
#[no_mangle]
pub static mut g_nguest_syms: c_int = 0;
#[no_mangle]
pub static mut g_guest_hash: [c_int; 262144] = [0; 262144];
#[no_mangle]
pub static mut g_guest_hash_init: c_int = 0;

/// Per-image dlopen capture (hostcall.c:41), armed by the loader.
#[no_mangle]
pub static mut g_dl_capture: *mut GlueGuestSym = ptr::null_mut();
#[no_mangle]
pub static mut g_dl_capture_n: c_int = 0;
#[no_mangle]
pub static mut g_dl_capture_cap: c_int = 0;
#[no_mangle]
pub static mut g_dl_capture_on: c_int = 0;

/// Main guest executable path / image base (hostcall.c:68-69).
#[no_mangle]
pub static mut g_guest_exec_path: *mut c_char = ptr::null_mut();
#[no_mangle]
pub static mut g_guest_image_actual: u64 = 0;
#[no_mangle]
pub static mut g_dep_images_count: c_int = 0;

/// TLS descriptors `g_tlv[8192]` (tl.h:100-102; storage hostcall.c:29).
/// `TlvDesc` is 48 bytes: desc_addr, image_id(+pad), template_addr,
/// template_size, init_funcs, n_init_funcs(+pad), key(+pad).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct GlueTlvDesc {
    pub desc_addr: u64,
    pub image_id: c_int,
    pub _pad0: u32,
    pub template_addr: u64,
    pub template_size: u64,
    pub init_funcs: *mut u64,
    pub n_init_funcs: c_int,
    pub key: c_int,
}
const _: () = assert!(std::mem::size_of::<GlueTlvDesc>() == 48);
#[no_mangle]
pub static mut g_tlv: [GlueTlvDesc; 8192] = [GlueTlvDesc {
    desc_addr: 0,
    image_id: 0,
    _pad0: 0,
    template_addr: 0,
    template_size: 0,
    init_funcs: ptr::null_mut(),
    n_init_funcs: 0,
    key: 0,
}; 8192];
#[no_mangle]
pub static mut g_ntlv: c_int = 0;
#[no_mangle]
pub static mut g_tlv_key_counter: c_int = 0;
#[no_mangle]
pub static mut g_tlv_image_counter: c_int = 0;

/// ObjC runtime fn pointers consumed by slice 86 as C globals
/// (hostcall.c:287-291; populated by `objc_rt_init` glue below).
/// `Option<fn>` and `Option<usize>` share layout; the extern
/// declarations in s86 name their own fn-pointer types.
#[no_mangle]
pub static mut p_sel_getName_fn: Option<usize> = None;
#[no_mangle]
pub static mut p_object_getClass_fn: Option<usize> = None;
#[no_mangle]
pub static mut p_sizealign_fn: Option<usize> = None;

// =====================================================================
// Small C-ABI shims
// =====================================================================

/// `strip_pac` / `strip_pac_impl` (`tl.h:56-58`) -> slice 54.
#[no_mangle]
pub extern "C" fn strip_pac(a: u64) -> u64 {
    crate::s54::strip_pac_impl(a)
}
#[no_mangle]
pub extern "C" fn strip_pac_impl(a: u64) -> u64 {
    crate::s54::strip_pac_impl(a)
}

/// `guest_safe_rd64` (hostcall.c:742-746): guarded 8-byte copy on
/// slice 52's unified fault state (its handler is the installed
/// one). Returns 1 on success, 0 on a caught fault (armed left set,
/// as in C).
#[no_mangle]
pub extern "C" fn guest_safe_rd64(addr: u64, out: *mut u64) -> c_int {
    let jb = crate::s52::FAULT_JB.with(|b| b.get()).cast::<c_void>();
    // SAFETY: jb is this thread's SigJmpBuf storage.
    if unsafe { sigsetjmp(jb, 1) } != 0 {
        return 0;
    }
    crate::s52::FAULT_ARMED.with(|f| f.set(true));
    // SAFETY: guarded by the sigsetjmp above; hostcall.c memcpy.
    unsafe { ptr::copy_nonoverlapping(addr as *const u8, out.cast::<u8>(), 8) };
    crate::s52::FAULT_ARMED.with(|f| f.set(false));
    1
}

/// `import_name_for_pc` (hostcall.c:137-144).
#[no_mangle]
pub extern "C" fn import_name_for_pc(pc: u64) -> *const c_char {
    if unsafe { in_regions(pc, 1) } {
        return ptr::null();
    }
    // SAFETY: plain zero-initialised C mutex storage.
    unsafe { pthread_mutex_lock(ptr::addr_of_mut!(g_imports_lock).cast::<c_void>()) };
    let mut res = ptr::null();
    let n = unsafe { g_nimports }.max(0) as usize;
    for i in 0..n.min(200000) {
        let imp = unsafe { &*ptr::addr_of!(g_imports).cast::<GlueImport>().add(i) };
        if imp.func as u64 == pc {
            res = imp.name;
            break;
        }
    }
    unsafe { pthread_mutex_unlock(ptr::addr_of_mut!(g_imports_lock).cast::<c_void>()) };
    res
}

/// `path_dirname` (loader.c:506-509).
#[no_mangle]
pub extern "C" fn path_dirname(path: *const c_char, out: *mut c_char, outsz: usize) {
    if out.is_null() || outsz == 0 {
        return;
    }
    let s = if path.is_null() {
        ""
    } else {
        // SAFETY: caller passes a NUL-terminated string.
        unsafe { CStr::from_ptr(path) }.to_str().unwrap_or("")
    };
    let dir = match s.rfind('/') {
        Some(i) => &s[..i],
        None => ".",
    };
    let bytes = dir.as_bytes();
    let n = bytes.len().min(outsz - 1);
    // SAFETY: out has outsz writable bytes per the C contract.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast::<u8>(), n);
        *out.add(n) = 0;
    }
}

/// `sym_name` (loader.c) -> slice 36.
#[no_mangle]
pub extern "C" fn sym_name(idx: u32) -> *const c_char {
    crate::s36::sym_name(idx)
}

/// `str_c2a` / `str_a2c` / `str_sanity` (hostcall.c:1565-1606) ->
/// slice 64 pointer forms.
#[no_mangle]
pub extern "C" fn str_c2a(p: *mut u8) {
    // SAFETY: caller passes a 24-byte std::string object (C contract).
    unsafe { crate::s64::str_c2a_ptr(p) }
}
#[no_mangle]
pub extern "C" fn str_a2c(p: *mut u8) {
    // SAFETY: caller passes a 24-byte std::string object (C contract).
    unsafe { crate::s64::str_a2c_ptr(p) }
}
#[no_mangle]
pub extern "C" fn str_sanity(p: *const u8, tag: *const c_char, func: *const c_char) {
    let tag_s = cstr_str(tag);
    let func_s = cstr_str(func);
    // SAFETY: caller passes a 24-byte string object + C strings.
    unsafe { crate::s64::str_sanity_ptr(p, tag_s, func_s) }
}

fn cstr_str(p: *const c_char) -> &'static str {
    if p.is_null() {
        return "";
    }
    // SAFETY: caller passes NUL-terminated strings (C contract).
    unsafe { CStr::from_ptr(p) }.to_str().unwrap_or("")
}

fn cstr_bytes(p: *const c_char) -> Vec<u8> {
    if p.is_null() {
        return Vec::new();
    }
    // SAFETY: caller passes a NUL-terminated string.
    unsafe { CStr::from_ptr(p) }.to_bytes().to_vec()
}

// =====================================================================
// Loader C-ABI shims
// =====================================================================

/// `load_file` -> slice 36 (sets the shared loader globals).
#[no_mangle]
pub extern "C" fn load_file(path: *const c_char) -> bool {
    if path.is_null() {
        return false;
    }
    // SAFETY: caller passes a NUL-terminated path.
    crate::s36::load_file(unsafe { CStr::from_ptr(path) })
}

/// `map_guest` -> slice 37 over slices 36's globals; writes
/// slide/image_actual/image_pref_base back to the shared globals.
#[no_mangle]
pub extern "C" fn map_guest() -> bool {
    // SAFETY: g_file/g_filesize/g_segs are the loader's settled
    // state after load_file, exactly as C's map_guest reads them.
    let (file, slice_off, segs_glob, nsegs) = unsafe {
        (
            ptr::addr_of!(crate::s36::g_file).read(),
            ptr::addr_of!(crate::s36::g_slice_off).read(),
            ptr::addr_of!(crate::s36::g_segs).read(),
            ptr::addr_of!(crate::s36::g_nsegs).read(),
        )
    };
    if file.is_null() || nsegs <= 0 {
        eprintln!("tl-run: no loadable segments");
        return false;
    }
    let file_slice: &[u8] = unsafe {
        std::slice::from_raw_parts(file, ptr::addr_of!(crate::s36::g_filesize).read())
    };
    let mut segs: Vec<crate::s37::Segment> = Vec::new();
    for i in 0..(nsegs as usize).min(64) {
        let sp = segs_glob[i];
        if sp.is_null() {
            continue;
        }
        // SAFETY: g_segs entries point into the g_file buffer.
        let s = unsafe { &*sp };
        segs.push(crate::s37::Segment {
            segname: s.segname,
            vmaddr: s.vmaddr,
            vmsize: s.vmsize,
            fileoff: s.fileoff,
            filesize: s.filesize,
            initprot: s.initprot as u32,
        });
    }
    let mut state = crate::s37::LoaderState {
        file: file_slice,
        slice_off,
        segs: &segs,
        entry_pref: unsafe { ptr::addr_of!(crate::s36::g_entry_pref).read() },
        image_pref_base: unsafe { ptr::addr_of!(crate::s36::g_image_pref_base).read() },
        slide: unsafe { ptr::addr_of!(crate::s36::g_slide).read() },
        image_actual: unsafe { ptr::addr_of!(crate::s36::g_image_actual).read() },
        routines_init_pref: unsafe { ptr::addr_of!(crate::s36::g_routines_init_pref).read() },
    };
    let mut add_region = |lo: u64, hi: u64| {
        crate::s51::add_region(lo, hi);
    };
    let ok = crate::s37::map_guest(&mut state, &mut add_region);
    // SAFETY: globals are plain C storage; sync back as C does
    // (loader.c:275-276 adjusts entry/routines by the slide inside
    // map_guest — slice 37 did that in `state`).
    unsafe {
        ptr::addr_of_mut!(crate::s36::g_slide).write(state.slide);
        ptr::addr_of_mut!(crate::s36::g_image_actual).write(state.image_actual);
        ptr::addr_of_mut!(crate::s36::g_image_pref_base).write(state.image_pref_base);
        ptr::addr_of_mut!(crate::s36::g_entry_pref).write(state.entry_pref);
        ptr::addr_of_mut!(crate::s36::g_routines_init_pref).write(state.routines_init_pref);
    }
    ok
}

/// `apply_bind_stream` -> slice 39.
#[no_mangle]
pub extern "C" fn apply_bind_stream(off: u32, size: u32, is_rebase: c_int) -> c_int {
    crate::s39::apply_bind_stream(off, size, is_rebase != 0)
}

/// `apply_chained` -> slice 38.
#[no_mangle]
pub extern "C" fn apply_chained() -> c_int {
    // SAFETY: operates on the settled loader globals, as in C.
    unsafe { crate::s38::apply_chained() }
}

/// `apply_indirect_fallback` -> slice 40.
#[no_mangle]
pub extern "C" fn apply_indirect_fallback() {
    crate::s40::apply_indirect_fallback()
}

/// `load_guest_deps` -> slice 46.
#[no_mangle]
pub extern "C" fn load_guest_deps(exec_path: *const c_char) {
    let s = String::from_utf8_lossy(&cstr_bytes(exec_path)).into_owned();
    crate::s46::load_guest_deps(&s);
}

/// `dep_phase1` / `dep_phase2` C ABI (loader.c:433-486) -> slice 45.
/// The returned snapshot is leaked (runtime-load path semantics,
/// integration plan §6.3); slice 49 reads back through its own
/// layout-identical LoaderSnap view.
#[no_mangle]
pub extern "C" fn dep_phase1(path: *const c_char) -> *mut c_void {
    if path.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: caller passes a NUL-terminated path.
    let cstr = unsafe { CStr::from_ptr(path) };
    match crate::s45::dep_phase1(cstr) {
        Some(snap) => Box::leak(Box::new(snap)) as *mut _ as *mut c_void,
        None => ptr::null_mut(),
    }
}
#[no_mangle]
pub extern "C" fn dep_phase2(ds: *mut c_void) -> c_int {
    if ds.is_null() {
        return 0;
    }
    // SAFETY: ds comes from dep_phase1 above (or C malloc layout).
    let snap = unsafe { &mut *(ds as *mut crate::s45::LoaderSnap) };
    crate::s45::dep_phase2(snap) as c_int
}

/// `resolve_reexports` -> slice 41.
#[no_mangle]
pub extern "C" fn resolve_reexports() {
    crate::s41::resolve_reexports()
}

/// `drain_tlv_dtors` -> slice 70.
#[no_mangle]
pub extern "C" fn drain_tlv_dtors() {
    crate::s70::drain_tlv_dtors()
}

/// `info_mode` / `imports_mode` -> slice 48.
#[no_mangle]
pub extern "C" fn info_mode(path: *const c_char) -> c_int {
    let s = String::from_utf8_lossy(&cstr_bytes(path)).into_owned();
    crate::s48::info_mode(&s)
}
#[no_mangle]
pub extern "C" fn imports_mode(path: *const c_char) -> c_int {
    let s = String::from_utf8_lossy(&cstr_bytes(path)).into_owned();
    crate::s48::imports_mode(&s)
}

/// `resolve_app_path` (main.c:80-99) -> slice 47; result is a
/// leaked strdup (s93 leaks it too, as C main did).
#[no_mangle]
pub extern "C" fn resolve_app_path(path: *const c_char) -> *mut c_char {
    if path.is_null() {
        return ptr::null_mut();
    }
    let s = String::from_utf8_lossy(&cstr_bytes(path)).into_owned();
    match crate::s47::resolve_app_path(Path::new(&s)) {
        Some(p) => {
            let bytes = p.to_string_lossy().into_owned();
            match CString::new(bytes) {
                Ok(c) => c.into_raw(),
                Err(_) => ptr::null_mut(),
            }
        }
        None => ptr::null_mut(),
    }
}

// =====================================================================
// ObjC / guest-call C-ABI shims
// =====================================================================

/// `objc_rt_init` (hostcall.c:287-313) -> slice 91, then mirror the
/// three fn pointers slice 86 reads as C globals.
#[no_mangle]
pub extern "C" fn objc_rt_init() -> c_int {
    let ok = crate::s91::objc_rt_init();
    if ok {
        let t = crate::s91::objc_rt();
        // SAFETY: Option<fn> and Option<usize> have identical layout
        // (niche-optimised single pointer); sizes asserted by type.
        unsafe {
            ptr::addr_of_mut!(p_sel_getName_fn)
                .write(std::mem::transmute_copy(&t.sel_get_name));
            ptr::addr_of_mut!(p_object_getClass_fn)
                .write(std::mem::transmute_copy(&t.object_get_class));
            ptr::addr_of_mut!(p_sizealign_fn)
                .write(std::mem::transmute_copy(&t.ns_get_size_and_alignment));
        }
    }
    ok as c_int
}

/// `tl_host_instance_size` (hostcall.c:278-280) -> slice 91 table.
#[no_mangle]
pub extern "C" fn tl_host_instance_size(hostcls: u64) -> u32 {
    let t = crate::s91::objc_rt();
    match t.class_get_instance_size {
        Some(f) => {
            // SAFETY: f is the resolved class_getInstanceSize.
            let v = unsafe { f(hostcls as *mut c_void) };
            v as u32
        }
        None => 0,
    }
}

/// `guest_alloc_instance` (hostcall.c:648-663), mirroring C using
/// the mirror machinery + slice 91's class_createInstance.
#[no_mangle]
pub extern "C" fn guest_alloc_instance(gklass: u64) -> u64 {
    let hs = unsafe { tl_mirror_guest_super(gklass) };
    if hs != 0 {
        let mc = crate::s83::tl_mirror_class_for(gklass);
        if !mc.is_null() {
            let t = crate::s91::objc_rt();
            if let Some(f) = t.class_create_instance {
                // SAFETY: f is the resolved class_createInstance.
                let obj = unsafe { f(mc, 0) };
                if !obj.is_null() {
                    return obj as usize as u64;
                }
            }
        }
    }
    // SAFETY: plain C reads through the guest/host memory helpers.
    let ro = unsafe { rd_mem(gklass.wrapping_add(32), 8) };
    let mut isz: u32 = if ro != 0 && unsafe { in_regions(ro, 32) } {
        (unsafe { rd_mem(ro.wrapping_add(8), 4) }) as u32
    } else {
        0
    };
    if isz < 8 {
        isz = 8;
    }
    // SAFETY: calloc(1, isz) as in C.
    let obj = unsafe { calloc(1, isz as usize) } as *mut u64;
    if !obj.is_null() {
        // SAFETY: fresh calloc(1, isz>=8) allocation.
        unsafe { *obj = gklass };
    }
    obj as usize as u64
}

/// `guest_patch_image_ivars` (hostcall.c): NOT YET PORTED — no-op.
/// Only guest-defined ObjC classes under host AppKit are affected
/// (ivar offsets in guest class structs stay unpatched); the CLI
/// test suite does not exercise it. Port from hostcall.c before
/// claiming MiniApp/Neo98 parity.
#[no_mangle]
pub extern "C" fn guest_patch_image_ivars() {}

/// `guest_lookup_method2` (hostcall.c:438-458) -> slice 81 global
/// form. Layouts of GuestMethodInfo agree (imp + types[256]).
#[no_mangle]
pub extern "C" fn guest_lookup_method2(
    start_node: u64,
    kc_class: u64,
    class_method: c_int,
    selname: *const c_char,
    out: *mut c_void,
    host_super_out: *mut u64,
) -> c_int {
    let sel = cstr_bytes(selname);
    // SAFETY: `out` (when non-null) points at an s86 GuestMethodInfo
    // of identical layout; host_super_out is a valid u64 slot.
    let (hit, host_super) = unsafe {
        let mut info = crate::s81::GuestMethodInfo::new();
        let mut super_slot: u64 = 0;
        let hit = crate::s81::guest_lookup_method2_global(
            start_node,
            kc_class,
            class_method != 0,
            &sel,
            &mut info,
            Some(&mut super_slot),
        );
        if !out.is_null() {
            ptr::copy_nonoverlapping(
                (&info as *const crate::s81::GuestMethodInfo).cast::<u8>(),
                out.cast::<u8>(),
                std::mem::size_of::<crate::s81::GuestMethodInfo>(),
            );
        }
        if !host_super_out.is_null() {
            *host_super_out = super_slot;
        }
        (hit, super_slot)
    };
    let _ = host_super;
    hit as c_int
}

/// `guest_call_imp_regs` (hostcall.c:465-501) -> slice 77 current.
#[no_mangle]
pub extern "C" fn guest_call_imp_regs(
    imp: u64,
    recv: u64,
    gp: *const u64,
    fp: *const u128,
    stackbytes: *const u8,
    stacksz: c_int,
    x8: u64,
) -> c_int {
    // SAFETY: caller passes gp[8]/fp[8] arrays (s86/s76 contracts)
    // and stacksz bytes at stackbytes, as in C.
    let gp_ref: Option<&[u64; 8]> = if gp.is_null() {
        None
    } else {
        Some(unsafe { &*(gp as *const [u64; 8]) })
    };
    let fp_ref: Option<&[u128; 8]> = if fp.is_null() {
        None
    } else {
        Some(unsafe { &*(fp as *const [u128; 8]) })
    };
    let stack_ref: Option<&[u8]> = if stackbytes.is_null() || stacksz <= 0 {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(stackbytes, stacksz as usize) })
    };
    crate::s77::guest_call_imp_regs_current(imp, recv, gp_ref, fp_ref, stack_ref, x8)
}

/// `guest_call_imp` (hostcall.c:502-509) -> slice 77 current.
#[no_mangle]
pub extern "C" fn guest_call_imp(imp: u64, recv: u64) -> c_int {
    crate::s77::guest_call_imp_current(imp, recv)
}

/// `tl_guest_klass_of_class` (hostcall.c:553-556) -> slice 89.
/// NOTE: s89 keeps its own mirror table replica; s83's mirror
/// registry is the live one for created mirrors (split-brain
/// accepted at link time; unify when the objc slices dedupe).
#[no_mangle]
pub extern "C" fn tl_guest_klass_of_class(cls: *mut c_void) -> u64 {
    crate::s89::tl_guest_klass_of_class(cls)
}

/// `tl_proxy_guest_obj` (hostcall.c:769-772) -> slice 84.
#[no_mangle]
pub extern "C" fn tl_proxy_guest_obj(this: *mut c_void) -> u64 {
    crate::s84::tl_proxy_guest_obj(this)
}

/// Proxy IMPs (hostcall.c:795-860). Slice 84 registers its own
/// IMPs for its proxy class; these C names exist because slice 86
/// declares them extern. The full forwarding behaviour lives in
/// s84/s85 against their deps; the global-state forms are not yet
/// wired, so these return the C "not handled" defaults.
#[no_mangle]
pub extern "C" fn tl_proxy_methodSignature(
    _self: *mut c_void,
    _cmd: *mut c_void,
    _sel: *mut c_void,
) -> *mut c_void {
    ptr::null_mut()
}
#[no_mangle]
pub extern "C" fn tl_proxy_conforms(
    _self: *mut c_void,
    _cmd: *mut c_void,
    _proto: *mut c_void,
) -> c_int {
    0
}
#[no_mangle]
pub extern "C" fn tl_proxy_isKindOfClass(
    _self: *mut c_void,
    _cmd: *mut c_void,
    _cls: *mut c_void,
) -> c_int {
    0
}
#[no_mangle]
pub extern "C" fn tl_proxy_forwardInvocation(
    _self: *mut c_void,
    _cmd: *mut c_void,
    _inv: *mut c_void,
) -> *mut c_void {
    ptr::null_mut()
}

/// `__tlv_bootstrap` import target -> slice 70 host implementation.
#[no_mangle]
pub extern "C" fn __tlv_bootstrap(desc: *mut c_void) -> *mut c_void {
    crate::s70::tl_tlv_bootstrap_host(desc)
}

extern "C" {
    fn tl_imp_trampoline();
}

/// Keep `_tl_imp_trampoline` (global_asm, slice 87) from being
/// dead-stripped: mirror-class IMP registration (slice 83) takes
/// its address at runtime for guest-defined methods handed to
/// AppKit. The only current Rust reference is in slice 83's
/// registration helper, which the linker may GC until the guest
/// msgsend branch is wired; this root keeps the asm atom alive.
#[used]
static TL_IMP_TRAMPOLINE_ROOT: unsafe extern "C" fn() = tl_imp_trampoline;

// =====================================================================
// Interpreter: C run_interp() + decode dispatch
// =====================================================================

fn cpu_as<T, U>(cpu: &mut T) -> &mut U {
    // SAFETY: every slice Cpu is layout-identical (x[31], sp, pc,
    // N/Z/C/V, v[32][2]; 784 bytes).
    unsafe { &mut *(cpu as *mut T as *mut U) }
}

#[inline]
fn gp_get(cpu: &crate::s01::Cpu, r: u32, sf: bool) -> u64 {
    if r == 31 {
        0
    } else {
        let v = cpu.x[r as usize];
        if sf {
            v
        } else {
            v & 0xFFFF_FFFF
        }
    }
}
#[inline]
fn gp_set(cpu: &mut crate::s01::Cpu, r: u32, sf: bool, v: u64) {
    if r == 31 {
        return;
    }
    cpu.x[r as usize] = if sf { v } else { v & 0xFFFF_FFFF };
}
#[inline]
fn cond_true(cpu: &crate::s01::Cpu, c: u32) -> bool {
    match c & 0xF {
        0 => cpu.z,
        1 => !cpu.z,
        2 => cpu.c,
        3 => !cpu.c,
        4 => cpu.n,
        5 => !cpu.n,
        6 => cpu.v_flag,
        7 => !cpu.v_flag,
        8 => cpu.c && !cpu.z,
        9 => !cpu.c || cpu.z,
        10 => cpu.n == cpu.v_flag,
        11 => cpu.n != cpu.v_flag,
        12 => !cpu.z && (cpu.n == cpu.v_flag),
        13 => cpu.z || (cpu.n != cpu.v_flag),
        _ => true,
    }
}
/// C `do_add` (interp.c:13-22) with flags, for the CCMP glue block.
fn do_add(cpu: &mut crate::s01::Cpu, a: u64, b: u64, sf: bool, issub: bool) -> u64 {
    let m: u64 = if sf { u64::MAX } else { 0xFFFF_FFFF };
    let (a, b) = (a & m, b & m);
    let r = (if issub { a.wrapping_sub(b) } else { a.wrapping_add(b) }) & m;
    cpu.c = if issub { a >= b } else { r < a };
    let sh = if sf { 63 } else { 31 };
    let sa = (a >> sh) & 1 == 1;
    let sb = (b >> sh) & 1 == 1;
    let sr = (r >> sh) & 1 == 1;
    cpu.v_flag = if issub { sa != sb && sr != sa } else { sa == sb && sr != sa };
    cpu.z = r == 0;
    cpu.n = sr;
    r
}

/// Glue block: integer CCMP/CCMN (interp.c:269-280), ported here
/// because no slice covers it. `None` = not this encoding.
fn glue_ccmp(cpu: &mut crate::s01::Cpu, insn: u32, next: u64) -> Option<()> {
    if ((insn >> 21) & 0xFF) != 0xD2 || ((insn >> 29) & 1) != 1 {
        return None;
    }
    let sf = (insn >> 31) & 1 == 1;
    let sub = (insn >> 30) & 1 == 1;
    let rm = (insn >> 16) & 31;
    let cond = (insn >> 12) & 15;
    let rn = (insn >> 5) & 31;
    if cond_true(cpu, cond) {
        let b = if ((insn >> 10) & 3) == 2 {
            rm as u64
        } else {
            gp_get(cpu, rm, sf)
        };
        let a = gp_get(cpu, rn, sf);
        do_add(cpu, a, b, sf, sub);
    } else {
        let nz = insn & 15;
        cpu.n = (nz >> 3) & 1 == 1;
        cpu.z = (nz >> 2) & 1 == 1;
        cpu.c = (nz >> 1) & 1 == 1;
        cpu.v_flag = nz & 1 == 1;
    }
    cpu.pc = next;
    Some(())
}

/// Glue block: integer CSEL/CSINC/CSINV/CSNEG (interp.c:282-292).
fn glue_csel(cpu: &mut crate::s01::Cpu, insn: u32, next: u64) -> Option<()> {
    if (insn & 0x1FE0_0000) != 0x1A80_0000 {
        return None;
    }
    let sf = (insn >> 31) & 1 == 1;
    let op2 = (insn >> 10) & 3;
    let rm = (insn >> 16) & 31;
    let cond = (insn >> 12) & 15;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;
    let a = gp_get(cpu, rn, sf);
    let b = gp_get(cpu, rm, sf);
    let t = cond_true(cpu, cond);
    let r = match op2 {
        0 => {
            if t {
                a
            } else {
                b
            }
        }
        1 => {
            if t {
                a
            } else {
                b.wrapping_add(1)
            }
        }
        2 => {
            if t {
                !a
            } else {
                b
            }
        }
        _ => {
            if t {
                (a as i64).wrapping_neg() as u64
            } else {
                b
            }
        }
    };
    gp_set(cpu, rd, sf, r);
    cpu.pc = next;
    Some(())
}

/// Glue block: EXTR (interp.c:324-334). `None` = not EXTR shape;
/// `Some(Err)` = EXTR shape with sf mismatch = C `goto undef`.
fn glue_extr(cpu: &mut crate::s01::Cpu, insn: u32, next: u64) -> Option<Result<(), ()>> {
    if ((insn >> 23) & 0x3F) != 0x27 || ((insn >> 29) & 3) != 0 {
        return None;
    }
    let sf = (insn >> 31) & 1 == 1;
    if ((insn >> 22) & 1 == 1) != sf {
        return Some(Err(()));
    }
    let rm = (insn >> 16) & 31;
    let mut imms = (insn >> 10) & 63;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;
    let a = gp_get(cpu, rn, sf);
    let b = gp_get(cpu, rm, sf);
    let r = if sf {
        if imms != 0 {
            (a << (64 - imms)) | (b >> imms)
        } else {
            b
        }
    } else {
        imms &= 31;
        let (aa, bb) = (a as u32, b as u32);
        if imms != 0 {
            ((aa << (32 - imms)) | (bb >> imms)) as u64
        } else {
            bb as u64
        }
    };
    gp_set(cpu, rd, sf, r);
    cpu.pc = next;
    Some(Ok(()))
}

fn get_v128(cpu: &crate::s01::Cpu, r: u32) -> u128 {
    ((cpu.v[r as usize][1] as u128) << 64) | cpu.v[r as usize][0] as u128
}
fn set_v128(cpu: &mut crate::s01::Cpu, r: u32, v: u128) {
    cpu.v[r as usize][0] = v as u64;
    cpu.v[r as usize][1] = (v >> 64) as u64;
}
fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return 0;
    }
    let m: u128 = if esz >= 8 {
        u128::MAX
    } else {
        (1u128 << (esz * 8)) - 1
    };
    ((v >> sh) & m) as u64
}
fn set_elem(v: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = idx * esz * 8;
    let m: u128 = if esz >= 8 {
        u128::MAX
    } else {
        (1u128 << (esz * 8)) - 1
    };
    (v & !(m << sh)) | (((val as u128) & m) << sh)
}
fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    let m = 1u64 << (bits - 1);
    ((v ^ m).wrapping_sub(m)) as i64
}

/// Glue block: NEON one-source integer rows (interp.c:533-543)
/// inside the ASIMD one-source gate (interp.c:470). `None` = not
/// the gate; `Some(Err)` = gate matched, row unhandled = C undef.
fn glue_neon_one_source_int(
    cpu: &mut crate::s01::Cpu,
    insn: u32,
    next: u64,
) -> Option<Result<(), ()>> {
    if ((insn >> 24) & 0x1F) != 0x0E || ((insn >> 21) & 1) != 1 || ((insn >> 10) & 3) != 2 {
        return None;
    }
    let q = (insn >> 30) & 1 == 1;
    let u = (insn >> 29) & 1 == 1;
    let size = (insn >> 22) & 3;
    let f1716 = (insn >> 16) & 31;
    if f1716 != 0 {
        return None; // FP one-source / across rows belong elsewhere
    }
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;
    let total: u32 = if q { 16 } else { 8 };
    let esz: u32 = 1 << size;
    let n = total / esz;
    let a = get_v128(cpu, rn);
    let opc4 = (insn >> 12) & 15;
    let mut r: u128 = 0;
    if opc4 == 5 && u {
        r = !a;
        if !q {
            r &= 0xFFFF_FFFF_FFFF_FFFF;
        }
    } else if opc4 == 9 {
        let em: u64 = if esz >= 8 {
            u64::MAX
        } else {
            (1u64 << (esz * 8)) - 1
        };
        for i in 0..n {
            let sv = sext(get_elem(a, i, esz), esz * 8);
            if if u { sv <= 0 } else { get_elem(a, i, esz) == 0 } {
                r = set_elem(r, i, esz, em);
            }
        }
    } else if opc4 == 8 {
        let em: u64 = if esz >= 8 {
            u64::MAX
        } else {
            (1u64 << (esz * 8)) - 1
        };
        for i in 0..n {
            let sv = sext(get_elem(a, i, esz), esz * 8);
            if if u { sv >= 0 } else { get_elem(a, i, esz) > 0 } {
                r = set_elem(r, i, esz, em);
            }
        }
    } else if opc4 == 4 {
        let bits = esz * 8;
        for i in 0..n {
            let av = get_elem(a, i, esz);
            let mut cnt: u64 = 0;
            if u {
                let mut v = av;
                while v != 0 && cnt < bits as u64 {
                    cnt += 1;
                    v <<= 1;
                }
                if av == 0 {
                    cnt = bits as u64;
                }
            } else {
                let sign = (av >> (bits - 1)) & 1;
                for b in (0..bits - 1).rev() {
                    if ((av >> b) & 1) != sign {
                        break;
                    }
                    cnt += 1;
                }
            }
            r = set_elem(r, i, esz, cnt);
        }
    } else if opc4 == 5 && !u {
        for i in 0..n {
            let av = get_elem(a, i, esz);
            let mut c: u64 = 0;
            for b in 0..esz * 8 {
                if (av >> b) & 1 == 1 {
                    c += 1;
                }
            }
            r = set_elem(r, i, esz, c);
        }
    } else if opc4 == 0 || opc4 == 1 {
        let grp: u32 = if opc4 == 1 {
            2
        } else if size == 0 {
            8
        } else {
            4
        };
        let buf = a.to_le_bytes();
        let mut out = [0u8; 16];
        let mut g = 0;
        while (g + 1) * grp <= total {
            for i in 0..grp {
                out[(g * grp + i) as usize] = buf[(g * grp + (grp - 1 - i)) as usize];
            }
            g += 1;
        }
        r = u128::from_le_bytes(out);
        if !q {
            r &= 0xFFFF_FFFF_FFFF_FFFF;
        }
    } else {
        return Some(Err(()));
    }
    set_v128(cpu, rd, r);
    cpu.pc = next;
    Some(Ok(()))
}

/// Slice 17 hooks: bind its scalar-FP orchestrator to the sibling
/// slices (s18 FMOV GPR<->SIMD, s14 conversions/DP1, s15 DP2,
/// s16 DP3), mapping their outcomes onto s17's FpOutcome.
struct ScalarFpGlue;
impl crate::s17::ScalarFpHooks for ScalarFpGlue {
    fn try_fmov_gpr_simd(&self, cpu: &mut crate::s17::Cpu, insn: u32) -> crate::s17::FpOutcome {
        use crate::s17::FpOutcome::*;
        match crate::s18::exec_fmov_scalar_gpr_simd(cpu_as(cpu), insn) {
            crate::s18::Step::Handled => Handled,
            crate::s18::Step::Undef => Undef,
            crate::s18::Step::NotMatched => NotHandled,
        }
    }
    fn try_int_conversion(&self, cpu: &mut crate::s17::Cpu, insn: u32) -> crate::s17::FpOutcome {
        use crate::s17::FpOutcome::*;
        match crate::s14::try_exec_scalar_fp_int_conversion(cpu_as(cpu), insn) {
            crate::s14::FpOutcome::Handled => Handled,
            crate::s14::FpOutcome::Undef => Undef,
            crate::s14::FpOutcome::NotHandled => NotHandled,
        }
    }
    fn try_dp2(&self, cpu: &mut crate::s17::Cpu, insn: u32) -> crate::s17::FpOutcome {
        use crate::s17::FpOutcome::*;
        let next_pc = cpu.pc.wrapping_add(4);
        match crate::s15::exec_fp_dp2(cpu_as(cpu), insn, next_pc) {
            crate::s15::FpDp2Outcome::Handled => Handled,
            crate::s15::FpDp2Outcome::Undef => Undef,
            crate::s15::FpDp2Outcome::NotDp2 => NotHandled,
        }
    }
    fn try_dp1(&self, cpu: &mut crate::s17::Cpu, insn: u32) -> crate::s17::FpOutcome {
        use crate::s17::FpOutcome::*;
        match crate::s14::try_exec_scalar_fp_dp1(cpu_as(cpu), insn) {
            crate::s14::FpOutcome::Handled => Handled,
            crate::s14::FpOutcome::Undef => Undef,
            crate::s14::FpOutcome::NotHandled => NotHandled,
        }
    }
    fn try_dp3(&self, cpu: &mut crate::s17::Cpu, insn: u32) -> crate::s17::FpOutcome {
        use crate::s17::FpOutcome::*;
        match crate::s16::execute_fp_dp3(cpu_as(cpu), insn) {
            crate::s16::Fp3Outcome::Executed => Handled,
            crate::s16::Fp3Outcome::Undef => Undef,
            crate::s16::Fp3Outcome::NotMatching => NotHandled,
        }
    }
}

/// The decode dispatch, in `interp.c` order. Contract with s01:
/// `Advanced` = pc already updated (we advance to `next` when the
/// slice left pc untouched); `Unsupported` = C `goto undef`.
fn decode_dispatch(
    cpu: &mut crate::s01::Cpu,
    insn: u32,
    pc: u64,
    next: u64,
) -> crate::s01::DecodeOutcome {
    use crate::s01::DecodeOutcome::{Advanced, Unsupported};
    // Advance-if-unchanged for slices that don't set pc themselves.
    macro_rules! adv {
        () => {{
            if cpu.pc == pc {
                cpu.pc = next;
            }
            Advanced
        }};
    }
    // 1. HINT/barriers, MRS/MSR/SYS, SVC/BRK/HLT (interp.c:110-124).
    {
        let tcb_slot = crate::s70::TL_TCB_PTR.with(|c| c.as_ptr());
        // SAFETY: s70's per-thread TCB slot; dispatch is single-
        // threaded guest execution on this thread.
        let outcome = crate::s09::try_dispatch_hint_sys(
            cpu_as(cpu),
            unsafe { &mut *tcb_slot },
            insn,
            pc,
            next,
        );
        match outcome {
            crate::s09::HintSysOutcome::Advanced => return Advanced,
            // C returns 126 from the loop; s01's undef tail prints
            // the diagnostic and returns 126 as well.
            crate::s09::HintSysOutcome::Terminate(_) => return Unsupported,
            crate::s09::HintSysOutcome::NotHandled => {}
        }
    }
    // 2. Branches (interp.c:126-178): ADR/ADRP live in s02, tried
    //    right after branches as in C (ADR at 126 precedes B at 133;
    //    disjoint encodings, order between them is immaterial).
    {
        match crate::s08::exec_branch(cpu_as(cpu), insn) {
            crate::s08::BranchStep::Executed => return Advanced,
            crate::s08::BranchStep::Exit(_) => return Unsupported,
            crate::s08::BranchStep::NeedsSvc => return Unsupported,
            crate::s08::BranchStep::NotBranch => {}
        }
    }
    // ADR/ADRP + DP-immediate (interp.c:126,179-267).
    {
        match crate::s02::try_exec_dp_imm(cpu_as(cpu), insn) {
            crate::s02::DpImmStep::Executed => return adv!(),
            crate::s02::DpImmStep::Undef => return Unsupported,
            crate::s02::DpImmStep::NotMatched => {}
        }
    }
    // ADDS/SUBS shifted (s05; C interp.c:221 with S=1).
    {
        match crate::s05::exec_adds_subs_shifted(cpu_as(cpu), insn) {
            crate::s05::Dp2Outcome::Executed => return adv!(),
            crate::s05::Dp2Outcome::Undefined => return Unsupported,
            crate::s05::Dp2Outcome::NotMatched => {}
        }
    }
    // ADD/SUB + logical shifted/extended (interp.c:221-258).
    {
        match crate::s03::exec_dp_shift(cpu_as(cpu), insn) {
            crate::s03::DpShiftOutcome::Executed => return adv!(),
            crate::s03::DpShiftOutcome::Undefined => return Unsupported,
            crate::s03::DpShiftOutcome::NotMatched => {}
        }
    }
    // CCMP/CCMN (interp.c:269-280) — glue block.
    if glue_ccmp(cpu, insn, next).is_some() {
        return Advanced;
    }
    // CSEL family (interp.c:282-292) — glue block.
    if glue_csel(cpu, insn, next).is_some() {
        return Advanced;
    }
    // DP 2-source (interp.c:294-309).
    {
        match crate::s05::exec_dp2(cpu_as(cpu), insn) {
            crate::s05::Dp2Outcome::Executed => return adv!(),
            crate::s05::Dp2Outcome::Undefined => return Unsupported,
            crate::s05::Dp2Outcome::NotMatched => {}
        }
    }
    // DP3 (interp.c:310-323).
    {
        match crate::s06::exec_dp3(cpu_as(cpu), insn, next) {
            crate::s06::Dp3Exec::Handled => return adv!(),
            crate::s06::Dp3Exec::Undef => return Unsupported,
            crate::s06::Dp3Exec::NotDp3 => {}
        }
    }
    // EXTR (interp.c:324-334) — glue block.
    match glue_extr(cpu, insn, next) {
        Some(Ok(())) => return Advanced,
        Some(Err(())) => return Unsupported,
        None => {}
    }
    // Bitfield (interp.c:339-359).
    {
        match crate::s07::exec_bitfield(cpu_as(cpu), insn) {
            Ok(crate::s07::BitfieldOutcome::Executed) => return adv!(),
            Ok(crate::s07::BitfieldOutcome::NotBitfield) => {}
            Err(_) => return Unsupported,
        }
    }
    // ---- ASIMD three-same (interp.c:361-449) ----
    {
        match crate::s28::execute_neon_vec_fp(cpu_as(cpu), insn) {
            crate::s28::NeonVecFpOutcome::Executed => return adv!(),
            crate::s28::NeonVecFpOutcome::Undef => return Unsupported,
            crate::s28::NeonVecFpOutcome::NotMatching => {}
        }
        match crate::s21::execute_asimd_three_same_logic(cpu_as(cpu), insn) {
            crate::s21::AsimdThreeSameLogicOutcome::Executed => return adv!(),
            crate::s21::AsimdThreeSameLogicOutcome::NotMatching => {}
        }
        match crate::s22::try_exec_neon_three_same_arith(cpu_as(cpu), insn) {
            crate::s22::NeonThreeSameArithStep::Executed => return adv!(),
            // s22's `Unsupported` = "another slice's opcode" (shifts,
            // FP, logic): keep dispatching, per its own contract.
            crate::s22::NeonThreeSameArithStep::Unsupported => {}
            crate::s22::NeonThreeSameArithStep::NotMatched => {}
        }
        {
            let vregs: &mut [[u64; 2]; 32] = &mut cpu_as::<_, crate::s23::Cpu>(cpu).v;
            match crate::s23::exec_neon_three_same_shift(vregs, insn) {
                crate::s23::NeonThreeSameShiftOutcome::Executed => return adv!(),
                crate::s23::NeonThreeSameShiftOutcome::Undef => return Unsupported,
                crate::s23::NeonThreeSameShiftOutcome::NotMatching => {}
            }
        }
        match crate::s35::try_exec_neon_more_shifts(cpu_as(cpu), insn, next) {
            crate::s35::NeonMoreShiftsStep::Executed => return adv!(),
            crate::s35::NeonMoreShiftsStep::Undef => return Unsupported,
            crate::s35::NeonMoreShiftsStep::NotMatched => {}
        }
        match crate::s25::execute_asimd_by_elem(cpu_as(cpu), insn) {
            crate::s25::ByElemOutcome::Executed => return adv!(),
            crate::s25::ByElemOutcome::NotMatching => {}
        }
    }
    // ASIMD three-different long (interp.c:450-470).
    {
        match crate::s24::step_three_diff_long(insn, next) {
            crate::s24::StepOutcome::Executed => return Advanced,
            crate::s24::StepOutcome::Undef => return Unsupported,
            crate::s24::StepOutcome::NotMatched => {}
        }
    }
    // FP one-source + vector conversions (interp.c:475-531).
    {
        match crate::s29::execute_neon_vec_fp_conv(cpu_as(cpu), insn) {
            crate::s29::VecFpConvOutcome::Executed => return adv!(),
            crate::s29::VecFpConvOutcome::Undef => return Unsupported,
            crate::s29::VecFpConvOutcome::NotMatching => {}
        }
    }
    // NEON one-source integer rows (interp.c:533-543) — glue.
    match glue_neon_one_source_int(cpu, insn, next) {
        Some(Ok(())) => return Advanced,
        Some(Err(())) => return Unsupported,
        None => {}
    }
    // Across-lanes + pairwise long (interp.c:545-557).
    {
        match crate::s33::execute_neon_reduce(cpu_as(cpu), insn) {
            crate::s33::NeonReduceOutcome::Executed => return adv!(),
            crate::s33::NeonReduceOutcome::Undef => return Unsupported,
            crate::s33::NeonReduceOutcome::NotMatching => {}
        }
    }
    // EXT + permute (interp.c:560-583).
    {
        match crate::s26::exec_neon_extract_permute(cpu_as(cpu), insn) {
            crate::s26::ExecOutcome::Executed => return adv!(),
            crate::s26::ExecOutcome::Undef => return Unsupported,
            crate::s26::ExecOutcome::NotMatched => {}
        }
    }
    // Scalar INS + DUP/INS/SMOV/UMOV copy (interp.c:585-614).
    {
        match crate::s34::try_exec_neon_dup_ins(cpu_as(cpu), insn) {
            crate::s34::NeonDupInsStep::Executed => return adv!(),
            crate::s34::NeonDupInsStep::Undef => return Unsupported,
            crate::s34::NeonDupInsStep::NotMatched => {}
        }
    }
    // ASIMD shift by immediate (interp.c:616-682).
    {
        let vregs: &mut [[u64; 2]; 32] = &mut cpu_as::<_, crate::s23::Cpu>(cpu).v;
        match crate::s23::exec_shift_by_immediate(vregs, insn) {
            crate::s23::NeonThreeSameShiftOutcome::Executed => return adv!(),
            crate::s23::NeonThreeSameShiftOutcome::Undef => return Unsupported,
            crate::s23::NeonThreeSameShiftOutcome::NotMatching => {}
        }
        match crate::s30::execute_neon_narrow_wide(cpu_as(cpu), insn) {
            crate::s30::NeonNarrowWideOutcome::Executed => return adv!(),
            crate::s30::NeonNarrowWideOutcome::Undef => return Unsupported,
            crate::s30::NeonNarrowWideOutcome::NotMatching => {}
        }
    }
    // ASIMD modified immediate MOVI (interp.c:684-715).
    {
        match crate::s27::step_modified_immediate(cpu_as(cpu), insn, next) {
            crate::s27::StepOutcome::Executed => return adv!(),
            crate::s27::StepOutcome::Undef => return Unsupported,
            crate::s27::StepOutcome::NotMatched => {}
        }
    }
    // TBL/TBX + AES (no C block; strict superset, placed late).
    {
        match crate::s31::execute_neon_tbl_aes(cpu_as(cpu), insn) {
            crate::s31::NeonTblAesOutcome::Executed => return adv!(),
            crate::s31::NeonTblAesOutcome::Undef => return Unsupported,
            crate::s31::NeonTblAesOutcome::NotMatching => {}
        }
    }
    // FMOV scalar GPR<->SIMD (interp.c:716-725).
    {
        match crate::s18::exec_fmov_transfers_and_move_wide(cpu_as(cpu), insn) {
            crate::s18::Step::Handled => return adv!(),
            crate::s18::Step::Undef => return Unsupported,
            crate::s18::Step::NotMatched => {}
        }
    }
    // SIMD load/store pair (interp.c:726-744).
    {
        match crate::s20::try_exec_neon_ldst_pair(cpu_as(cpu), insn) {
            crate::s20::NeonLdstPairOutcome::Executed => return adv!(),
            crate::s20::NeonLdstPairOutcome::Undef => return Unsupported,
            crate::s20::NeonLdstPairOutcome::NotMatching => {}
        }
    }
    // GP load/store pair (interp.c:745-764).
    {
        match crate::s11::try_exec_gp_ldst_pair(cpu_as(cpu), insn) {
            crate::s11::GpLdstPairOutcome::Executed => {
                return adv!();
            }
            crate::s11::GpLdstPairOutcome::NotMatching => {}
        }
    }
    // Load literal (interp.c:766-775).
    {
        match crate::s12::exec_load_literal(cpu_as(cpu), insn, pc) {
            crate::s12::LdStOutcome::Handled => return adv!(),
            crate::s12::LdStOutcome::Undef => return Unsupported,
            crate::s12::LdStOutcome::NotMatched => {}
        }
    }
    // SIMD load/store single (interp.c:777-805) + structure (s32).
    {
        match crate::s19::exec_neon_ldst_single(cpu_as(cpu), insn, next) {
            crate::s19::NeonLdStSingleOutcome::Handled => return adv!(),
            crate::s19::NeonLdStSingleOutcome::Undef => return Unsupported,
            crate::s19::NeonLdStSingleOutcome::NotMatching => {}
        }
        match crate::s32::try_exec_neon_ldst_struct(cpu_as(cpu), insn) {
            crate::s32::NeonLdStStructOutcome::Executed => return adv!(),
            crate::s32::NeonLdStStructOutcome::Undef => return Unsupported,
            crate::s32::NeonLdStStructOutcome::Fallthrough => {}
            crate::s32::NeonLdStStructOutcome::NotMatched => {}
        }
    }
    // Scalar three-same FP FABD (interp.c:807-812).
    {
        match crate::s28::execute_scalar_three_same_fabd(cpu_as(cpu), insn) {
            crate::s28::NeonVecFpOutcome::Executed => return adv!(),
            crate::s28::NeonVecFpOutcome::Undef => return Unsupported,
            crate::s28::NeonVecFpOutcome::NotMatching => {}
        }
    }
    // Atomics (interp.c:814-969).
    {
        match crate::s13::try_exec_clrex(cpu_as(cpu), insn, next) {
            Some(Ok(())) => return adv!(),
            Some(Err(_)) => return Unsupported,
            None => {}
        }
        match crate::s13::try_exec_atomits(cpu_as(cpu), insn, next) {
            Some(Ok(())) => return adv!(),
            Some(Err(_)) => return Unsupported,
            None => {}
        }
    }
    // GP load/store imm/reg (interp.c:971-1008).
    {
        match crate::s10::exec_gp_ldst_imm(cpu_as(cpu), insn) {
            crate::s10::LdStImmOutcome::Handled => return adv!(),
            crate::s10::LdStImmOutcome::Undef => return Unsupported,
            crate::s10::LdStImmOutcome::NotMatched => {}
        }
        match crate::s12::exec_gp_ldst_reg_offset(cpu_as(cpu), insn) {
            crate::s12::LdStOutcome::Handled => return adv!(),
            crate::s12::LdStOutcome::Undef => return Unsupported,
            crate::s12::LdStOutcome::NotMatched => {}
        }
        match crate::s12::exec_gp_ldst_38_39(cpu_as(cpu), insn) {
            crate::s12::LdStOutcome::Handled => return adv!(),
            crate::s12::LdStOutcome::Undef => return Unsupported,
            crate::s12::LdStOutcome::NotMatched => {}
        }
    }
    // DP 1-source (interp.c:1010-1027).
    {
        match crate::s04::try_exec_dp1(cpu_as(cpu), insn) {
            crate::s04::Dp1Step::Executed => return adv!(),
            crate::s04::Dp1Step::Undef => return Unsupported,
            crate::s04::Dp1Step::NotMatched => {}
        }
    }
    // Scalar FP (interp.c:1028-1147) via slice 17's orchestrator.
    {
        let hooks = ScalarFpGlue;
        match crate::s17::try_exec_scalar_fp(cpu_as(cpu), insn, next, &hooks) {
            crate::s17::FpOutcome::Handled => return adv!(),
            crate::s17::FpOutcome::Undef => return Unsupported,
            crate::s17::FpOutcome::NotHandled => {}
        }
    }
    Unsupported
}

/// C `run_interp` (tl.h:64): slice 01's loop over the canonical CPU
/// with the full decode dispatch above.
#[no_mangle]
pub extern "C" fn run_interp() -> c_int {
    let cpu = cpu_ptr().cast::<crate::s01::Cpu>();
    // SAFETY: canonical per-thread storage; the loop and dispatch
    // (including re-entrant host calls) all operate on it.
    let cpu_ref = unsafe { &mut *cpu };
    let mut decode = |c: &mut crate::s01::Cpu, insn: u32, pc: u64, next: u64| {
        decode_dispatch(c, insn, pc, next)
    };
    crate::s01::run_interp(cpu_ref, &mut decode)
}
