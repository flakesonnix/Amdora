//! Slice 95 — shared types: the `src/tl.h` header as a Rust module.
//!
//! C header ported: `src/tl.h` in full (131 lines), item for item:
//! - `tl.h:28-35` — host-call entry points (`tl_host_call`,
//!   `tl_host_call_fp`), `align_up`, `sext`;
//! - `tl.h:37-58` — memory-owned globals (`g_trace`, `g_max_steps`,
//!   the TLS fault state, `g_store_gen`, `g_regions`/`g_nregions`/
//!   `g_regions_lock`), `Region`, `MAX_REGIONS`, and the memory
//!   functions (`fault_handler`, `add_region`, `remove_region_range`,
//!   `in_regions`, `rd_mem`, `wr_mem`, `strip_pac{,_impl}`);
//! - `tl.h:61-64` — `Cpu` (`x[31]`, `sp`, `pc`, `N`/`Z`/`C`/`V`,
//!   `v[32][2]`), the TLS `cpu`/`tl_tcb_ptr`, `run_interp`;
//! - `tl.h:67-97` — `MAX_IMPORTS`/`MAX_GUEST_SYMS`, `Import`,
//!   `GuestSym`, the import/guest-symbol registries, `g_libs`/
//!   `g_libhandles`, `g_guest_image_actual`, `g_dep_images_count`,
//!   and the hostcall functions (`guest_sym_*`, `resolve_symbol`,
//!   ObjC class/category registration, `host_call_dispatch`,
//!   `run_guest_fn2`, `guest_thread_entry`, `drain_*`);
//! - `tl.h:100-102` — `TlvDesc`, `g_tlv` and its counters;
//! - `tl.h:104-130` — loader globals (`g_file`, `g_hdr`, `g_segs`,
//!   `g_slide`, `g_sections`, `g_dep_inits`, …) and loader functions
//!   (`load_file`, `map_guest`, `apply_image_binds`,
//!   `register_exports_current`, `guest_load_image_at_runtime`,
//!   `scan_tlv_image`, `load_guest_deps`, `prot_of`, `sym_name`),
//!   plus the per-image dlsym capture (`g_dl_capture*`,
//!   `g_guest_exec_path`).
//!
//! Integration notes — `repr(C)` (FFI) vs pure Rust:
//! - `#[repr(C)]`, layout must match C byte-for-byte because C code
//!   (still the storage owner) reads/writes the same memory:
//!   `Cpu`, `Region`, `GuestSym`, `Import`, `TlvDesc`, and the
//!   Mach-O `MachHeader64`/`SegmentCommand64`/`Section64` (from
//!   `<mach-o/loader.h>`, included by `tl.h:18`; layouts as already
//!   established in slice 45). Sizes/offsets are compile-time
//!   asserted below. `SigInfo` is opaque (only `memory.c`'s handler
//!   dereferences it); `SigJmpBuf` is opaque over-allocated storage.
//! - Pure Rust (no ABI constraint, ordinary Rust semantics):
//!   all `MAX_*` constants, `align_up`, `sext`, the `Cpu` convenience
//!   methods, `Region::is_live`/`is_tombstone`, and the `strip_pac`
//!   inline wrapper (which forwards to the C `strip_pac_impl`).
//! - Extern declarations only — this file defines NO storage and NO
//!   function bodies for cross-module items. Every `g_*` below is
//!   declared in the `extern "C"` block; its definition stays in the
//!   C translation unit noted per group (`memory.c`, `hostcall.c`,
//!   `loader.c`, libc for `environ`). Defining a Rust copy of any of
//!   them would create a second, divergent instance of the same
//!   global — do not do it; when a defining TU is ported, move that
//!   one definition to Rust and delete its extern line here.
//! - TLS globals (`cpu`, `tl_tcb_ptr`, `g_fault_jb`, `g_fault_armed`,
//!   `g_fault_addr`, `g_cur_pc`) are deliberately NOT declared as
//!   plain extern statics: stable Rust cannot declare foreign
//!   thread-local statics (`#[thread_local]` on an extern static is
//!   still feature-gated, rust#29594), and a plain extern decl would
//!   bind the wrong (non-TLS) symbol. They are listed with their
//!   intended Rust types in the TLS section below; the integrator
//!   picks ONE mechanism per global — nightly `#[thread_local]`
//!   externs, or `thread_local!` mirrors synced at the FFI boundary
//!   (the approach slices 01/20/54/70 already use) — never both.
//!
//! Integration TODOs:
//! 1. Deduplicate: nearly every interp slice so far defines its own
//!    local `Cpu` (and slices 01/37/45/49/56 their own `Import`,
//!    `align_up`, `sext`, loader globals…). Replace each local copy
//!    with this module's item. Field names follow the majority
//!    convention (`n`, `z`, `c`, `v_flag`, `v`); slices that used
//!    `simd`/`v_overflow`/`v`-for-the-flag (07/08/09/54/75) need
//!    renames at their use sites. `Import.fn` is renamed `func`
//!    (`fn` is a Rust keyword); `GuestSym.name` is `*mut c_char`,
//!    matching tl.h's `char *` (slice 49 agrees; `*const` copies get
//!    a cast at the boundary).
//! 2. `Cpu.v` is `[[u64; 2]; 32]`, NOT `[u128; 32]`: the limb form is
//!    bit-identical to C's `uint64_t v[32][2]` on every target,
//!    whereas `u128`'s alignment varies (16 on some targets, 8 on
//!    others), so a `[u128; 32]` field would match only by alignment
//!    coincidence. The numeric `u128` view C code gets from
//!    `get_v128`/`set_v128` (`interp.c:30-31`, `memcpy` on a
//!    little-endian host) is provided by `Cpu::get_v128`/
//!    `set_v128` (limb 0 = low 64 bits).
//! 3. `bool` flags: C `_Bool` and Rust `bool` are both 1 byte, and
//!    both are only ever written 0/1 by the C side, so the
//!    `#[repr(C)]` flag fields are sound. Never transmute a
//!    non-0/1 byte into a `Cpu`.
//! 4. Unsized-in-header arrays were sized from their definitions:
//!    `g_guest_syms[MAX_GUEST_SYMS]` and
//!    `g_guest_hash[GUEST_SYM_HASH_SIZE]` (= 262144) and
//!    `g_tlv[8192]` are defined in `hostcall.c:21-23,29`, while
//!    `tl.h:74-75,101` declares them `[]`. If the C definitions
//!    change size, update `GUEST_SYM_HASH_SIZE`/`MAX_TLV_DESCS`.
//! 5. `volatile` is not represented: `g_fault_armed` is declared
//!    `c_int` (C `sig_atomic_t`); access it with
//!    `core::ptr::read_volatile`/`write_volatile` through
//!    `ptr::addr_of_mut!(g_fault_armed)`, as C's qualifier requires.
//! 6. `PthreadMutex` is an opaque `c_void` alias: only its address
//!    is ever taken (the mutex storage stays C-owned). Never
//!    allocate storage of this type — a real `pthread_mutex_t` is
//!    far larger; the alias models the pointer, not the object.
//! 7. Assembly: this file's contents are a module body (flat `pub`
//!    items, like every slice). The leading digit in the filename
//!    is not a legal module name, so at integration place the body
//!    in e.g. `src/tl_types.rs` and `mod tl_types;` it. If the
//!    crate is edition 2024, the `extern "C"` blocks need
//!    `unsafe extern "C"`.
//! 8. Standalone linking: the extern declarations pull in symbols
//!    from `memory.c`/`hostcall.c`/`loader.c`/`interp.c`. The unit
//!    tests below touch only pure-Rust items, so they stay valid
//!    without the C objects; anything calling an extern fn needs
//!    the C side linked (or that slice ported).

use std::ffi::{c_char, c_void};
use std::marker::PhantomData;
use std::os::raw::{c_int, c_long};

// ---------------------------------------------------------------------------
// Limits (tl.h:45,67-68; array capacities spelled out in tl.h:47,70,93-94,
// 108,114,117, and in the defining TU for the unsized declarations)
// ---------------------------------------------------------------------------

/// `tl.h:45` `#define MAX_REGIONS 65536` — guest region registry slots.
pub const MAX_REGIONS: usize = 65_536;
/// `tl.h:67` `#define MAX_IMPORTS 200000` — host-import registry slots.
pub const MAX_IMPORTS: usize = 200_000;
/// `tl.h:68` `#define MAX_GUEST_SYMS 200000` — guest symbol table slots
/// (definition: `hostcall.c:21`).
pub const MAX_GUEST_SYMS: usize = 200_000;
/// `hostcall.c:22` `#define GUEST_SYM_HASH_SIZE 262144` — open-addressing
/// hash over `g_guest_syms` (`tl.h:75` declares it unsized).
pub const GUEST_SYM_HASH_SIZE: usize = 262_144;
/// `hostcall.c:29` `TlvDesc g_tlv[8192]` (`tl.h:101` declares it unsized).
pub const MAX_TLV_DESCS: usize = 8_192;
/// `tl.h:93,108` — `g_segs[64]`, `g_libs[32]`, `g_libhandles[32]`.
pub const MAX_SEGS: usize = 64;
pub const MAX_LIBS: usize = 32;
/// `tl.h:114` — `g_sections[1024]`.
pub const MAX_SECTIONS: usize = 1_024;
/// `tl.h:116` — `g_rpaths[16]`.
pub const MAX_RPATHS: usize = 16;
/// `tl.h:117` — `g_dep_inits[512]`.
pub const MAX_DEP_INITS: usize = 512;

// ---------------------------------------------------------------------------
// Core shared types — #[repr(C)], shared with the C storage owners
// ---------------------------------------------------------------------------

/// `tl.h:61` `typedef struct { uint64_t x[31]; uint64_t sp,pc; bool
/// N,Z,C,V; uint64_t v[32][2]; } Cpu;` — the guest CPU state.
/// `x[31]` is `x30`/`lr` (index 30); register 31 is handled by
/// `get_reg`/`set_reg` (SP or the zero register), never stored here.
/// C's `V` (overflow) is `v_flag` because `v` is the vector registers.
/// Layout: `x` @0, `sp` @248, `pc` @256, flags @264..268, padding
/// @268..272, `v` @272, size 784, align 8 (asserted below).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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

impl Cpu {
    /// All-zero state, matching the zero-initialised C thread-local.
    pub const fn new() -> Self {
        Self {
            x: [0; 31],
            sp: 0,
            pc: 0,
            n: false,
            z: false,
            c: false,
            v_flag: false,
            v: [[0; 2]; 32],
        }
    }

    /// Port of `get_reg` (`interp.c:5`): register 31 reads SP when
    /// `use_sp`, else the zero register (always 0). With `sf == false`
    /// only the low 32 bits are returned, zero-extended. `r` must be
    /// in `0..=31` (decoders mask `& 31`); C indexes unchecked.
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let value = self.x[r as usize];
        if sf {
            value
        } else {
            value as u32 as u64
        }
    }

    /// Port of `set_reg` (`interp.c:6`): register 31 writes SP only
    /// when `use_sp`, otherwise the value is discarded (the ZR sink).
    /// With `sf == false` the stored value is truncated to 32 bits.
    /// `r` must be in `0..=31`, as for `get_reg`.
    pub fn set_reg(&mut self, r: u32, sf: bool, use_sp: bool, value: u64) {
        if r == 31 {
            if use_sp {
                self.sp = value;
            }
            return;
        }
        self.x[r as usize] = if sf { value } else { value as u32 as u64 };
    }

    /// Port of `get_v128` (`interp.c:30`): the 128-bit view of vector
    /// register `r` (`0..32`, callers mask `& 31`), with limb 0 as the
    /// low 64 bits — the value C's `memcpy` produces on the
    /// little-endian arm64 host.
    pub const fn get_v128(&self, r: u32) -> u128 {
        let limb = self.v[r as usize];
        ((limb[1] as u128) << 64) | limb[0] as u128
    }

    /// Port of `set_v128` (`interp.c:31`): store `value` into vector
    /// register `r` (`0..32`), low 64 bits into limb 0.
    pub fn set_v128(&mut self, r: u32, value: u128) {
        self.v[r as usize] = [value as u64, (value >> 64) as u64];
    }
}

/// `tl.h:46` `typedef struct { uint64_t lo, hi; } Region;` — a
/// half-open guest interval `[lo, hi)` in the region registry
/// (`memory.c`); an empty interval `lo == hi` is a tombstone slot.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Region {
    pub lo: u64,
    pub hi: u64,
}

impl Region {
    /// Live entries satisfy `lo < hi`.
    pub const fn is_live(&self) -> bool {
        self.lo < self.hi
    }

    /// Tombstones satisfy `lo == hi` (slot retained, never matches).
    pub const fn is_tombstone(&self) -> bool {
        self.lo == self.hi
    }
}

/// `tl.h:73` `typedef struct { char *name; uint64_t addr; } GuestSym;`
/// — one guest symbol (name owned by the registry, `strdup`d in C).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuestSym {
    pub name: *mut c_char,
    pub addr: u64,
}

/// `tl.h:69` `typedef struct { char *name; void *fn; int warned; }
/// Import;` — one resolved host import (field `fn` renamed `func`;
/// C layout/offsets unchanged, 4 bytes tail padding after `warned`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Import {
    pub name: *mut c_char,
    pub func: *mut c_void,
    pub warned: c_int,
}

/// `tl.h:100` `typedef struct { uint64_t desc_addr; int image_id;
/// uint64_t template_addr, template_size; uint64_t *init_funcs;
/// int n_init_funcs; int key; } TlvDesc;` — one guest TLS descriptor
/// (storage: `hostcall.c:29`, `g_tlv`). Note the 4-byte padding
/// after `image_id` (asserted below).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TlvDesc {
    pub desc_addr: u64,
    pub image_id: c_int,
    pub template_addr: u64,
    pub template_size: u64,
    pub init_funcs: *mut u64,
    pub n_init_funcs: c_int,
    pub key: c_int,
}

// ---------------------------------------------------------------------------
// Mach-O types (tl.h:18 includes <mach-o/loader.h>; layouts as in slice 45)
// ---------------------------------------------------------------------------

/// `struct mach_header_64` (32 bytes). Only pointers to it are stored
/// in tl.h globals; the full layout is given for the loader slices.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MachHeader64 {
    pub magic: u32,
    pub cputype: c_int,
    pub cpusubtype: c_int,
    pub filetype: u32,
    pub ncmds: u32,
    pub sizeofcmds: u32,
    pub flags: u32,
    pub reserved: u32,
}

/// `struct segment_command_64` (72 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SegmentCommand64 {
    pub cmd: u32,
    pub cmdsize: u32,
    pub segname: [u8; 16],
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub maxprot: c_int,
    pub initprot: c_int,
    pub nsects: u32,
    pub flags: u32,
}

/// `struct section_64` (80 bytes). `sectname`/`segname` are fixed
/// 16-byte NUL-padded fields, not guaranteed C strings.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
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

// ---------------------------------------------------------------------------
// Opaque C types (only ever handled by pointer / address)
// ---------------------------------------------------------------------------

/// Opaque `pthread_mutex_t`. Storage stays C-owned; this alias models
/// ONLY the taken address (see TODO 6 — never allocate this type).
pub type PthreadMutex = c_void;

/// C `sig_atomic_t` (Darwin: `int`). The `volatile` qualifier of
/// `g_fault_armed` is not expressible here (see TODO 5).
pub type SigAtomic = c_int;

/// Opaque `siginfo_t`: only `memory.c`'s fault handler dereferences
/// it (`si_addr`). Pointers pass through, contents never modelled.
#[repr(C)]
pub struct SigInfo {
    _opaque: PhantomData<[u8; 0]>,
}

/// Opaque `sigjmp_buf` storage, over-allocated for Darwin arm64
/// (`int[_JBLEN + 1]` = 196 bytes for `_JBLEN` 48; 256 used here,
/// as in slice 20). Only ever passed by pointer to
/// `sigsetjmp`/`siglongjmp`; if Rust ever owns the storage, this
/// over-allocation is what makes that safe. Verify size/alignment
/// on any non-Darwin target.
#[repr(C, align(8))]
pub struct SigJmpBuf {
    words: [u64; 32],
}

impl SigJmpBuf {
    /// Zeroed buffer, matching the zero-initialised C TLS storage.
    pub const fn zeroed() -> Self {
        Self { words: [0; 32] }
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust helpers (tl.h:34-35,58)
// ---------------------------------------------------------------------------

/// Port of `align_up` (`tl.h:34`): `(v + a - 1) & ~(a - 1)`, computed
/// with wrapping arithmetic exactly as C `uint64_t` does. The C
/// contract is that `a` is a non-zero power of two; other values
/// apply the same formula literally (including `a == 0`, which
/// yields 0, as in C).
#[inline]
pub const fn align_up(v: u64, a: u64) -> u64 {
    let mask = a.wrapping_sub(1);
    v.wrapping_add(mask) & !mask
}

/// Port of `sext` (`tl.h:35`): sign-extend the low `bits` of `v` to
/// `i64`. `bits >= 64` is the identity (C's first branch). Bits must
/// be in `1..=64` — callers pass instruction field widths (8/16/32/
/// 64); `bits == 0` was undefined behaviour in C (negative shift)
/// and panics here instead of silently inventing a value.
#[inline]
pub const fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    let m: u64 = 1 << (bits - 1);
    ((v ^ m).wrapping_sub(m)) as i64
}

/// Port of the `strip_pac` inline (`tl.h:58`): forwards verbatim to
/// the C `strip_pac_impl` (`memory.c`, declared below). Kept as the
/// call-site name, exactly as in C; the conditional-strip logic
/// itself lives in slice 54 / `memory.c`.
#[inline]
pub fn strip_pac(a: u64) -> u64 {
    // SAFETY: `strip_pac_impl` is the C function of tl.h:57-58;
    // a plain integer argument, per the C contract.
    unsafe { strip_pac_impl(a) }
}

// ---------------------------------------------------------------------------
// Extern globals — declarations only, storage stays in the noted C TU
// ---------------------------------------------------------------------------
//
// Thread-local globals are listed separately after this block (see the
// module docs): `cpu`, `tl_tcb_ptr`, `g_fault_jb`, `g_fault_armed`,
// `g_fault_addr`, `g_cur_pc` must NOT be added here as plain statics.

extern "C" {
    /// `tl.h:27` — libc process environment (`char **`).
    pub static mut environ: *mut *mut c_char;

    // --- memory.c-owned (tl.h:38-49) ---
    pub static mut g_trace: bool;
    pub static mut g_trace_imports: bool;
    pub static mut g_max_steps: u64;
    pub static mut g_store_gen: u64;
    pub static mut g_regions: [Region; MAX_REGIONS];
    pub static mut g_nregions: c_int;
    pub static mut g_regions_lock: PthreadMutex;

    // --- hostcall.c-owned registries (tl.h:70-77,93-97,101-102,124-126) ---
    pub static mut g_imports: [Import; MAX_IMPORTS];
    pub static mut g_nimports: c_int;
    pub static mut g_imports_lock: PthreadMutex;
    pub static mut g_guest_syms: [GuestSym; MAX_GUEST_SYMS];
    pub static mut g_guest_hash: [i32; GUEST_SYM_HASH_SIZE];
    pub static mut g_guest_hash_init: c_int;
    pub static mut g_nguest_syms: c_int;
    pub static mut g_libs: [*mut c_char; MAX_LIBS];
    pub static mut g_nlibs: c_int;
    pub static mut g_libhandles: [*mut c_void; MAX_LIBS];
    pub static mut g_guest_image_actual: u64;
    pub static mut g_dep_images_count: c_int;
    pub static mut g_tlv: [TlvDesc; MAX_TLV_DESCS];
    pub static mut g_ntlv: c_int;
    pub static mut g_tlv_key_counter: c_int;
    pub static mut g_tlv_image_counter: c_int;
    pub static mut g_dl_capture: *mut GuestSym;
    pub static mut g_dl_capture_n: c_int;
    pub static mut g_dl_capture_cap: c_int;
    pub static mut g_dl_capture_on: c_int;
    pub static mut g_guest_exec_path: *mut c_char;

    // --- loader.c-owned (tl.h:105-117) ---
    pub static mut g_file: *mut u8;
    pub static mut g_filesize: usize;
    pub static mut g_slice_off: u64;
    pub static mut g_hdr: *const MachHeader64;
    pub static mut g_segs: [*mut SegmentCommand64; MAX_SEGS];
    pub static mut g_nsegs: c_int;
    pub static mut g_entry_pref: u64;
    pub static mut g_image_pref_base: u64;
    pub static mut g_slide: u64;
    pub static mut g_image_actual: u64;
    pub static mut g_routines_init_pref: u64;
    pub static mut g_chained_off: u32;
    pub static mut g_chained_size: u32;
    pub static mut g_bind_off: u32;
    pub static mut g_bind_size: u32;
    pub static mut g_weak_off: u32;
    pub static mut g_weak_size: u32;
    pub static mut g_lazy_off: u32;
    pub static mut g_lazy_size: u32;
    pub static mut g_rebase_off: u32;
    pub static mut g_rebase_size: u32;
    pub static mut g_symoff: u32;
    pub static mut g_nsyms: u32;
    pub static mut g_stroff: u32;
    pub static mut g_strsize: u32;
    pub static mut g_indirect_off: u32;
    pub static mut g_nindirect: u32;
    pub static mut g_sections: [*mut Section64; MAX_SECTIONS];
    pub static mut g_nsections: c_int;
    pub static mut g_exports_off: u32;
    pub static mut g_exports_size: u32;
    pub static mut g_rpaths: [*mut c_char; MAX_RPATHS];
    pub static mut g_nrpaths: c_int;
    pub static mut g_dep_inits: [u64; MAX_DEP_INITS];
    pub static mut g_ndep_inits: c_int;
}

// Thread-local globals (storage: noted C TU; intended Rust type):
//   cpu            Cpu        _Thread_local (tl.h:62, interp.c)   — see TODOs
//   tl_tcb_ptr     *mut u8    _Thread_local (tl.h:63, hostcall.c:30)
//   g_fault_jb     SigJmpBuf  _Thread_local (tl.h:40, memory.c:11)
//   g_fault_armed  SigAtomic  _Thread_local volatile (tl.h:41, memory.c:11)
//   g_fault_addr   u64        _Thread_local (tl.h:42, memory.c:13)
//   g_cur_pc       u64        _Thread_local (tl.h:43, memory.c)
// Stable Rust has no foreign-TLS static declaration (the
// `#[thread_local]` extern form is nightly-only, rust#29594), so
// these are intentionally absent from the extern block above rather
// than declared as plain statics binding the wrong symbol.

// ---------------------------------------------------------------------------
// Cross-module functions — declarations only, definitions stay in C for now
// ---------------------------------------------------------------------------

extern "C" {
    // --- host calls (tl.h:28-32; hostcall.c) ---
    /// `tl_host_call(void *fn, long a0..a5, uint64_t *stack_args, long n)`.
    pub fn tl_host_call(
        func: *mut c_void,
        a0: c_long,
        a1: c_long,
        a2: c_long,
        a3: c_long,
        a4: c_long,
        a5: c_long,
        stack_args: *mut u64,
        n_stack: c_long,
    ) -> c_long;
    /// `tl_host_call_fp(void *fn, long a0..a5, unsigned __int128 *fp_bits,
    /// long nfp, uint64_t *stack_args, long n_stack, unsigned __int128
    /// *fp_out)`. C `__int128` and Rust `u128` are both 16 bytes here.
    pub fn tl_host_call_fp(
        func: *mut c_void,
        a0: c_long,
        a1: c_long,
        a2: c_long,
        a3: c_long,
        a4: c_long,
        a5: c_long,
        fp_bits: *mut u128,
        nfp: c_long,
        stack_args: *mut u64,
        n_stack: c_long,
        fp_out: *mut u128,
    ) -> c_long;

    // --- memory.c (tl.h:50-58) ---
    pub fn fault_handler(sig: c_int, info: *mut SigInfo, ctx: *mut c_void);
    pub fn add_region(lo: u64, hi: u64);
    pub fn remove_region_range(lo: u64, hi: u64);
    /// C `_Bool` return; Rust `bool` has the same 1-byte repr here.
    pub fn in_regions(addr: u64, size: u64) -> bool;
    pub fn rd_mem(addr: u64, size: c_int) -> u64;
    pub fn wr_mem(addr: u64, value: u64, size: c_int);
    /// The `extern` half of `tl.h:56-58`; call `strip_pac` above.
    pub fn strip_pac_impl(a: u64) -> u64;

    // --- interp.c (tl.h:64) ---
    pub fn run_interp() -> c_int;

    // --- hostcall.c: imports / symbols / ObjC / threads (tl.h:78-92) ---
    pub fn guest_sym_lookup(name: *const c_char) -> u64;
    pub fn guest_sym_add(name: *const c_char, addr: u64);
    pub fn resolve_symbol(sym: *const c_char) -> *mut c_void;
    pub fn guest_class_register(klass: u64);
    pub fn guest_category_register(cat: u64);
    pub fn guest_class_lookup(name: *const c_char) -> u64;
    pub fn tl_mirror_guest_super(gklass: u64) -> u64;
    pub fn tl_host_instance_size(hostcls: u64) -> u32;
    pub fn guest_patch_image_ivars();
    pub fn import_name_for_pc(pc: u64) -> *const c_char;
    pub fn host_call_dispatch(name: *const c_char, func: *mut c_void);
    pub fn run_guest_fn2(func: u64, a0: u64, a1: u64) -> i64;
    pub fn guest_thread_entry(arg: *mut c_void) -> *mut c_void;
    pub fn drain_atexit_filtered(dso_filter: u64);
    pub fn drain_tlv_dtors();

    // --- loader.c (tl.h:118-130) ---
    pub fn load_file(path: *const c_char) -> bool;
    pub fn map_guest() -> bool;
    pub fn apply_image_binds() -> c_int;
    pub fn register_exports_current();
    pub fn guest_load_image_at_runtime(path: *const c_char) -> u64;
    pub fn scan_tlv_image();
    pub fn load_guest_deps(exec_path: *const c_char);
    pub fn prot_of(p: u32) -> c_int;
    pub fn sym_name(idx: u32) -> *const c_char;
}

// ---------------------------------------------------------------------------
// Layout verification (compile-time; offsets per the C definitions above)
// ---------------------------------------------------------------------------

const _: () = assert!(std::mem::size_of::<Cpu>() == 784);
const _: () = assert!(std::mem::align_of::<Cpu>() == 8);
const _: () = assert!(std::mem::offset_of!(Cpu, sp) == 248);
const _: () = assert!(std::mem::offset_of!(Cpu, pc) == 256);
const _: () = assert!(std::mem::offset_of!(Cpu, n) == 264);
const _: () = assert!(std::mem::offset_of!(Cpu, v_flag) == 267);
const _: () = assert!(std::mem::offset_of!(Cpu, v) == 272);

const _: () = assert!(std::mem::size_of::<Region>() == 16);
const _: () = assert!(std::mem::offset_of!(Region, hi) == 8);

const _: () = assert!(std::mem::size_of::<GuestSym>() == 16);
const _: () = assert!(std::mem::offset_of!(GuestSym, addr) == 8);

const _: () = assert!(std::mem::size_of::<Import>() == 24);
const _: () = assert!(std::mem::offset_of!(Import, warned) == 16);

const _: () = assert!(std::mem::size_of::<TlvDesc>() == 48);
const _: () = assert!(std::mem::offset_of!(TlvDesc, image_id) == 8);
const _: () = assert!(std::mem::offset_of!(TlvDesc, template_addr) == 16);
const _: () = assert!(std::mem::offset_of!(TlvDesc, init_funcs) == 32);
const _: () = assert!(std::mem::offset_of!(TlvDesc, key) == 44);

const _: () = assert!(std::mem::size_of::<MachHeader64>() == 32);
const _: () = assert!(std::mem::size_of::<SegmentCommand64>() == 72);
const _: () = assert!(std::mem::size_of::<Section64>() == 80);

// ---------------------------------------------------------------------------
// Tests (pure-Rust items only; externs are not called — see TODO 8)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_match_tl_h() {
        assert_eq!(MAX_REGIONS, 65_536);
        assert_eq!(MAX_IMPORTS, 200_000);
        assert_eq!(MAX_GUEST_SYMS, 200_000);
        assert_eq!(MAX_SEGS, 64);
        assert_eq!(MAX_SECTIONS, 1_024);
        assert_eq!(MAX_LIBS, 32);
        assert_eq!(MAX_RPATHS, 16);
        assert_eq!(MAX_DEP_INITS, 512);
    }

    #[test]
    fn cpu_layout_matches_c() {
        assert_eq!(std::mem::size_of::<Cpu>(), 784);
        assert_eq!(std::mem::offset_of!(Cpu, x), 0);
        assert_eq!(std::mem::offset_of!(Cpu, sp), 248);
        assert_eq!(std::mem::offset_of!(Cpu, pc), 256);
        assert_eq!(std::mem::offset_of!(Cpu, n), 264);
        assert_eq!(std::mem::offset_of!(Cpu, z), 265);
        assert_eq!(std::mem::offset_of!(Cpu, c), 266);
        assert_eq!(std::mem::offset_of!(Cpu, v_flag), 267);
        assert_eq!(std::mem::offset_of!(Cpu, v), 272);
        assert_eq!(std::mem::size_of::<Region>(), 16);
        assert_eq!(std::mem::size_of::<GuestSym>(), 16);
        assert_eq!(std::mem::size_of::<Import>(), 24);
        assert_eq!(std::mem::size_of::<TlvDesc>(), 48);
        assert_eq!(std::mem::offset_of!(TlvDesc, template_addr), 16);
    }

    #[test]
    fn cpu_zero_init_and_register_access() {
        let mut cpu = Cpu::new();
        assert_eq!(cpu, Cpu::default());
        cpu.set_reg(3, true, false, 0xDEAD_BEEF_CAFE_F00D);
        assert_eq!(cpu.get_reg(3, true, false), 0xDEAD_BEEF_CAFE_F00D);
        // sf == false truncates on write and zero-extends on read.
        cpu.set_reg(4, false, false, 0x1_0000_0005);
        assert_eq!(cpu.get_reg(4, true, false), 5);
        assert_eq!(cpu.get_reg(4, false, false), 5);
        // Register 31: SP when use_sp, zero register otherwise.
        cpu.set_reg(31, true, true, 0x1000);
        assert_eq!(cpu.sp, 0x1000);
        assert_eq!(cpu.get_reg(31, true, true), 0x1000);
        assert_eq!(cpu.get_reg(31, true, false), 0);
        cpu.set_reg(31, true, false, 0x9999); // discarded (ZR sink)
        assert_eq!(cpu.sp, 0x1000);
    }

    #[test]
    fn v128_limb_zero_is_low_half() {
        let mut cpu = Cpu::new();
        cpu.set_v128(5, 0xAABB_CCDD_EEFF_0011_2233_4455_6677_8899);
        assert_eq!(cpu.v[5], [0x2233_4455_6677_8899, 0xAABB_CCDD_EEFF_0011]);
        assert_eq!(cpu.get_v128(5), 0xAABB_CCDD_EEFF_0011_2233_4455_6677_8899);
        assert_eq!(cpu.get_v128(6), 0);
    }

    #[test]
    fn region_live_and_tombstone() {
        let live = Region { lo: 0x1000, hi: 0x2000 };
        assert!(live.is_live() && !live.is_tombstone());
        let tombstone = Region { lo: 0x1000, hi: 0x1000 };
        assert!(!tombstone.is_live() && tombstone.is_tombstone());
    }

    #[test]
    fn registry_entries_default_to_zero() {
        let sym = GuestSym::default();
        assert!(sym.name.is_null());
        assert_eq!(sym.addr, 0);
        let import = Import::default();
        assert!(import.name.is_null() && import.func.is_null());
        assert_eq!(import.warned, 0);
        let desc = TlvDesc::default();
        assert_eq!((desc.desc_addr, desc.image_id, desc.key), (0, 0, 0));
        assert!(desc.init_funcs.is_null());
    }

    #[test]
    fn align_up_matches_c_formula() {
        assert_eq!(align_up(0, 0x1000), 0);
        assert_eq!(align_up(0x1000, 0x1000), 0x1000);
        assert_eq!(align_up(0x1001, 0x1000), 0x2000);
        assert_eq!(align_up(0x1234, 1), 0x1234);
        assert_eq!(align_up(7, 8), 8);
        // Overflow wraps exactly as C uint64_t arithmetic does.
        assert_eq!(align_up(u64::MAX, 0x1000), 0);
    }

    #[test]
    fn sext_sign_extends_low_bits() {
        assert_eq!(sext(0x7F, 8), 127);
        assert_eq!(sext(0x80, 8), -128);
        assert_eq!(sext(0xFF, 8), -1);
        assert_eq!(sext(0x8000_0000, 32), -2_147_483_648);
        assert_eq!(sext(0xFFFF_FFFF, 32), -1);
        assert_eq!(sext(1, 1), -1);
        assert_eq!(sext(0, 1), 0);
        // bits >= 64 is the identity branch of the C original.
        assert_eq!(sext(0xFFFF_FFFF_FFFF_FFFF, 64), -1);
        assert_eq!(sext(0x8000_0000_0000_0000, 64), i64::MIN);
    }
}
