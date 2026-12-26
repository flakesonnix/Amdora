// Slice 13 -- interpreter atomics (AArch64 load/store exclusive, acquire/release,
// CAS/CASP and atomic memory operations).
//
// Ported from (C sources):
//   * src/interp.c:814-970 -- the whole atomics block in run_interp():
//       - ((insn>>24)&0x3F)==0x08: CAS single (o2=1,o1=1), CASP pair
//         (o2=0,o1=1), LDXR/LDAXR/STXR/STLXR (o2=0,o1=0), LDAR/STLR (o2=1,o1=0)
//       - ((insn>>24)&0x3F)==0x38 && bit21 && bits11-10==0: AMO group
//         (LDADD/LDCLR/LDEOR/LDSET/LDSMAX/LDSMIN/LDUMAX/LDUMIN/SWP, LDAPR)
//   * src/interp.c:111 -- HINT/barrier no-op mask
//       (insn&0xFFFFF000)==0xD5032000 || ==0xD5033000, which is where CLREX
//       (0xD503305F, in the D5033xxx barrier space) lands in C: a pure no-op.
//   * src/interp.c:5-6 -- get_reg/set_reg register access semantics.
//   * src/tl.h:44,54-55,61-62 and src/memory.c:153-177 -- rd_mem(), wr_mem()
//     and the shared g_store_gen generation counter (defined in memory.c,
//     bumped by wr_mem before the store, and directly by STLR/STXR-ok/AMO).
//
// C semantics preserved faithfully (including the surprising ones):
//   * A static pthread_mutex_t `atomic_lock` (interp.c:822) serialises ONLY
//     CASP and STXR/STLXR. CAS single, LDAR/STLR and every AMO use host
//     __atomic_* SeqCst operations with no lock. Here: ATOMIC_LOCK below.
//   * Exclusive monitor is thread-local {addr, gen} (interp.c:821):
//       LDXR/LDAXR: rd_mem(); tls_res_addr=addr;
//                   tls_res_gen = relaxed load of g_store_gen.
//       STXR/STLXR: ok = (tls_res_addr==addr && tls_res_gen==g_store_gen);
//                   on ok: store, THEN relaxed fetch_add(g_store_gen,1);
//                   tls_res_addr=0 unconditionally; Rs = ok ? 0 : 1 (32-bit).
//     The STXR-success generation bump is present below, inside the lock.
//   * Generation bumps (relaxed fetch_add of 1): STLR (after the store),
//     successful STXR, and every non-LDAPR AMO (after the RMW, before Rt
//     write-back). NO bump for: CAS single, CASP, LDAR, LDXR, LDAPR.
//     (Ordinary stores bump via wr_mem in memory.c -- not this slice.)
//   * Acquire/release qualifier bits are ignored exactly as in C and every
//     host atomic is SeqCst: CAS/CASP L+o0 forms (CAS/CASL/CASA/CASAL and
//     pairs), LDAXR/STLXR o0 forms, and AMO A/R bits 23/22 forms
//     (LDADD/LDADDA/LDADDL/LDADDAL, ... "retain" variants are all accepted).
//     AMO with Rt=31 (STADD/STCLR/STSET/... store-only aliases) falls out of
//     set_reg(31) discarding, as in C.
//   * Undef cases return Err(Undef) instead of C `goto undef` (caller prints
//     the diagnostic and returns 126): CASP with Rs=31, pair exclusives
//     (o2=0,o1=0 with Rt2!=31, i.e. LDXP/STXP), AMO opc outside 0..=8/12.
//     Success sets cpu.pc = next_pc, mirroring C `cpu.pc=next; continue;`.
//
// TODOs:
//   * STXR fault guard: C wraps the successful store in
//     sigsetjmp(g_fault_jb)/g_fault_armed (interp.c:863, guard storage in
//     memory.c:11-21) and exit(139)s after unlocking on a guest fault.
//     sigjmp_buf is C _Thread_local storage with a platform layout, so it
//     cannot be addressed faithfully from stable Rust here; the raw copy
//     below keeps lock+generation semantics but faults take the host
//     SIGSEGV path instead. Wire a guarded-copy extern from the memory
//     slice to close this. (LDXR/LDAPR already go through C rd_mem(), which
//     keeps its own guard; CAS/CASP/LDAR/STLR/AMO are unguarded in C too.)
//   * CLREX divergence from the ARM spec (faithful to C): C's hint block
//     makes CLREX a no-op and never clears tls_res_addr, so a CLREX between
//     LDXR and STXR does NOT fail the STXR here. Spec behaviour would clear
//     the monitor; exec_clrex() documents the one-line change if wanted.
//   * g_store_gen ownership: G_STORE_GEN is Rust-owned in this slice while
//     C memory.c defines g_store_gen and wr_mem() bumps it. At integration
//     pick one owner (move the definition to Rust and expose it, or bind
//     the C symbol) so wr_mem bumps and monitor checks see the same counter.
//   * Pair exclusives LDXP/STXP/LDAXP/STLXP remain Undef, as in C.
//   * Alignment: host atomic pointers are cast from the guest address
//     exactly like C's __atomic_* casts; CASP uses unaligned u128
//     read/write under the lock, mirroring C's memcpy (no stable AtomicU128).
//   * Integration: caller does
//       if let Some(res) = try_exec_atomits(&mut cpu, insn, next) { ... }
//     Some(Ok) => pc already advanced, continue; Some(Err(Undef)) =>
//     C `undef:` diagnostic; None => fall through to the next decode block
//     (important for 0x38-class non-AMO encodings: load/store unsigned/
//     unscaled/register-offset at interp.c:972, which this slice must not
//     claim). cpu is passed in rather than the C _Thread_local global.

use std::cell::Cell;
use std::os::raw::c_int;
use std::sync::atomic::{
    AtomicI16, AtomicI32, AtomicI64, AtomicI8, AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering,
};
use std::sync::{Mutex, MutexGuard};

// ---------------------------------------------------------------------------
// Shared types (defined locally for this slice; see src/tl.h:61-62)
// ---------------------------------------------------------------------------

/// Guest CPU state, layout-compatible with C `Cpu` in tl.h (`x[31]`, `sp`,
/// `pc`, flags `N,Z,C,V`, SIMD regs `v[32][2]`). Rust naming: flags are
/// `n/z/c/overflow` (C `V` would collide with the vector register file,
/// renamed `simd`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub overflow: bool,
    pub simd: [[u64; 2]; 32],
}

impl Cpu {
    /// C `get_reg(r,sf,use_sp)`: r==31 reads SP if `use_sp` else 0;
    /// sf=0 zero-extends the low 32 bits.
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let v = self.x[r as usize];
        if sf {
            v
        } else {
            v as u32 as u64
        }
    }

    /// C `set_reg(r,sf,use_sp,v)`: r==31 writes SP only if `use_sp`
    /// (otherwise discarded, i.e. XZR); sf=0 zero-extends on write.
    pub fn set_reg(&mut self, r: u32, sf: bool, use_sp: bool, v: u64) {
        if r == 31 {
            if use_sp {
                self.sp = v;
            }
            return;
        }
        self.x[r as usize] = if sf { v } else { v as u32 as u64 };
    }
}

/// Replacement for C `goto undef`: the caller prints the unsupported-
/// instruction diagnostic and returns 126, with `cpu.pc` left unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Undef;

// ---------------------------------------------------------------------------
// C externs and shared state (see src/tl.h / src/memory.c)
// ---------------------------------------------------------------------------

unsafe extern "C" {
    /// C `rd_mem(addr,size)` (memory.c:153): fault-guarded guest load of
    /// 1/2/4/8 bytes, returning the zero-extended little-endian value.
    fn rd_mem(addr: u64, size: c_int) -> u64;
}

/// Guest load via C rd_mem(), keeping its fault guard. Used by LDXR/LDAXR
/// and LDAPR, exactly the paths that call rd_mem() in C.
fn guest_rd_mem(addr: u64, sz: usize) -> u64 {
    // SAFETY: mirrors the C call site; rd_mem handles validation/faults.
    unsafe { rd_mem(addr, sz as c_int) }
}

/// Shared store generation counter: C `g_store_gen` (tl.h:44, memory.c:165).
/// TODO(integration): single-owner binding with C wr_mem(); see header.
pub static G_STORE_GEN: AtomicU64 = AtomicU64::new(0);

/// Relaxed snapshot of the generation counter (C __atomic_load_n / plain
/// read in the STXR check).
pub fn store_gen_relaxed() -> u64 {
    G_STORE_GEN.load(Ordering::Relaxed)
}

/// Relaxed generation bump (C __atomic_fetch_add(...,__ATOMIC_RELAXED)):
/// invalidates every outstanding exclusive reservation taken before it.
pub fn bump_store_gen_relaxed() {
    G_STORE_GEN.fetch_add(1, Ordering::Relaxed);
}

/// C `static pthread_mutex_t atomic_lock` (interp.c:822), held only by
/// CASP and STXR/STLXR. Poison is recovered: a C pthread mutex has no
/// poison state, and no panic path exists while the lock is held here.
pub static ATOMIC_LOCK: Mutex<()> = Mutex::new(());

fn lock_atomic_lock() -> MutexGuard<'static, ()> {
    ATOMIC_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// C `static _Thread_local uint64_t tls_res_addr, tls_res_gen`
// (interp.c:821): (reservation address, generation at LDXR time).
thread_local! {
    static TLS_RESERVATION: Cell<(u64, u64)> = Cell::new((0, 0));
}

fn tls_reservation() -> (u64, u64) {
    TLS_RESERVATION.with(|cell| cell.get())
}

fn set_tls_reservation(addr: u64, generation: u64) {
    TLS_RESERVATION.with(|cell| cell.set((addr, generation)));
}

/// Current thread's exclusive-monitor reservation `(addr, gen)`
/// (0 addr = no reservation). Exposed for integration/tests.
pub fn exclusive_reservation() -> (u64, u64) {
    tls_reservation()
}

/// Clear only the reservation address, keeping the generation snapshot --
/// exactly what STXR does after every attempt (interp.c:865). Not called
/// by CLREX in the C-faithful path (see exec_clrex).
pub fn clear_exclusive_reservation() {
    let (_, saved_gen) = tls_reservation();
    set_tls_reservation(0, saved_gen);
}

// ---------------------------------------------------------------------------
// CLREX (C: swallowed by the HINT/barrier no-op at interp.c:111)
// ---------------------------------------------------------------------------

/// `CLREX` encoding, D503305F.
pub const CLREX_INSN: u32 = 0xD503_305F;

/// True iff `insn` is CLREX. Note C's hint mask at interp.c:111 also
/// no-ops the whole D5032xxx/D5033xxx space (NOP/YIELD/WFE/.../DSB/DMB);
/// other slices own that, so this predicate is the exact CLREX encoding.
pub fn is_clrex(insn: u32) -> bool {
    insn == CLREX_INSN
}

/// Execute CLREX. Faithful to C: a pure no-op (the interp.c:111 hint
/// block `continue`s before the atomics block, so the exclusive monitor
/// is NOT cleared). TODO(spec): ARM CLREX should clear the monitor via
/// clear_exclusive_reservation(); that would make a following STXR fail.
pub fn exec_clrex() {}

/// CLREX entry point for the dispatch loop; sets pc on success like C.
pub fn try_exec_clrex(
    cpu: &mut Cpu,
    insn: u32,
    next_pc: u64,
) -> Option<Result<(), Undef>> {
    if !is_clrex(insn) {
        return None;
    }
    exec_clrex();
    cpu.pc = next_pc;
    Some(Ok(()))
}

// ---------------------------------------------------------------------------
// CAS single (C: interp.c:823-833, o2=1 && o1=1)
// ---------------------------------------------------------------------------

/// Compare Rs against memory, store Rt on equality, write the old value
/// back to Rs. `sz` is 1/2/4/8. No lock, no generation bump (as in C);
/// the success flag of __atomic_compare_exchange_n is discarded there.
fn exec_cas_single(cpu: &mut Cpu, addr: u64, sz: usize, rs: u32, rt: u32) -> Result<(), Undef> {
    let expv = cpu.get_reg(rs, true, false);
    let cur: u64 = match sz {
        1 => {
            // SAFETY: guest address dereferenced directly, as in C.
            let a = unsafe { &*(addr as *const AtomicU8) };
            let e = expv as u8;
            match a.compare_exchange(
                e,
                cpu.get_reg(rt, true, false) as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(prev) => prev as u64,
                Err(actual) => actual as u64,
            }
        }
        2 => {
            // SAFETY: guest address dereferenced directly, as in C.
            let a = unsafe { &*(addr as *const AtomicU16) };
            let e = expv as u16;
            match a.compare_exchange(
                e,
                cpu.get_reg(rt, true, false) as u16,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(prev) => prev as u64,
                Err(actual) => actual as u64,
            }
        }
        4 => {
            // SAFETY: guest address dereferenced directly, as in C.
            let a = unsafe { &*(addr as *const AtomicU32) };
            let e = expv as u32;
            match a.compare_exchange(
                e,
                cpu.get_reg(rt, true, false) as u32,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(prev) => prev as u64,
                Err(actual) => actual as u64,
            }
        }
        _ => {
            // SAFETY: guest address dereferenced directly, as in C.
            let a = unsafe { &*(addr as *const AtomicU64) };
            match a.compare_exchange(
                expv,
                cpu.get_reg(rt, true, false),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(prev) => prev,
                Err(actual) => actual,
            }
        }
    };
    cpu.set_reg(rs, true, false, cur);
    Ok(())
}

// ---------------------------------------------------------------------------
// CASP pair (C: interp.c:834-852, o2=0 && o1=1)
// ---------------------------------------------------------------------------

/// CASP: Rs/Rs+1 (wrapping, &31) are the expected pair, Rt/Rt+1 the
/// desired pair; the old pair is written back to Rs/Rs+1. `pair64`
/// (bit 30) selects a 16-byte pair, otherwise an 8-byte pair of u32s.
/// Serialised by ATOMIC_LOCK, like C; no generation bump, as in C.
/// Rs=31 is Undef, as in C.
fn exec_casp(
    cpu: &mut Cpu,
    addr: u64,
    pair64: bool,
    rs: u32,
    rt: u32,
) -> Result<(), Undef> {
    if rs == 31 {
        return Err(Undef);
    }
    let rs1 = (rs + 1) & 31;
    let rt1 = (rt + 1) & 31;
    let _guard = lock_atomic_lock();
    if pair64 {
        let expv: u128 =
            ((cpu.get_reg(rs1, true, false) as u128) << 64) | cpu.get_reg(rs, true, false) as u128;
        // SAFETY: C memcpy()s 16 bytes at the guest address under the lock.
        let curv: u128 = unsafe { (addr as *const u128).read_unaligned() };
        if curv == expv {
            let des: u128 = ((cpu.get_reg(rt1, true, false) as u128) << 64)
                | cpu.get_reg(rt, true, false) as u128;
            // SAFETY: counterpart of the read above.
            unsafe { (addr as *mut u128).write_unaligned(des) };
        }
        cpu.set_reg(rs, true, false, curv as u64);
        cpu.set_reg(rs1, true, false, (curv >> 64) as u64);
    } else {
        let expv: u64 = ((cpu.get_reg(rs1, true, false) as u32 as u64) << 32)
            | (cpu.get_reg(rs, true, false) as u32 as u64);
        // SAFETY: C memcpy()s 8 bytes at the guest address under the lock.
        let curv: u64 = unsafe { (addr as *const u64).read_unaligned() };
        if curv == expv {
            let des: u64 = ((cpu.get_reg(rt1, true, false) as u32 as u64) << 32)
                | (cpu.get_reg(rt, true, false) as u32 as u64);
            // SAFETY: counterpart of the read above.
            unsafe { (addr as *mut u64).write_unaligned(des) };
        }
        cpu.set_reg(rs, true, false, curv as u32 as u64);
        cpu.set_reg(rs1, true, false, (curv >> 32) as u32 as u64);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Exclusives LDXR/LDAXR/STXR/STLXR (C: interp.c:853-870, o2=0 && o1=0)
// ---------------------------------------------------------------------------

/// `l`=1: load-exclusive -- rd_mem, arm the monitor with (addr, current
/// generation), write Rt (sf iff asize==3). `l`=0: store-exclusive --
/// under ATOMIC_LOCK succeed iff the monitor matches (addr, generation);
/// store and bump the generation only on success, clear the monitor
/// address unconditionally, write status 0/1 to Rs as a 32-bit reg.
/// Rt2!=31 (pair exclusives) is Undef, as in C. The o0 qualifier bit
/// (plain vs acquire/release forms) is ignored, as in C.
fn exec_exclusive(
    cpu: &mut Cpu,
    addr: u64,
    sz: usize,
    asize: u32,
    l: bool,
    rs: u32,
    rt: u32,
    rt2: u32,
) -> Result<(), Undef> {
    if rt2 != 31 {
        return Err(Undef);
    }
    if l {
        let v = guest_rd_mem(addr, sz);
        set_tls_reservation(addr, store_gen_relaxed());
        cpu.set_reg(rt, asize == 3, false, v);
    } else {
        let ok = {
            let _guard = lock_atomic_lock();
            let (res_addr, res_gen) = tls_reservation();
            let ok = res_addr == addr && res_gen == store_gen_relaxed();
            if ok {
                let v = cpu.get_reg(rt, true, false);
                // C memcpy()s `sz` bytes of v here, fault-guarded
                // (TODO: see header). Then, still under the lock, bumps
                // the generation so other reservations fail.
                // SAFETY: guest address/sz mirror the C memcpy.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        (&v as *const u64) as *const u8,
                        addr as *mut u8,
                        sz,
                    );
                }
                bump_store_gen_relaxed();
            }
            // C: tls_res_addr=0 (generation snapshot kept), always.
            set_tls_reservation(0, res_gen);
            ok
        };
        cpu.set_reg(rs, false, false, if ok { 0 } else { 1 });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// LDAR/STLR (C: interp.c:871-889, o2=1 && o1=0)
// ---------------------------------------------------------------------------

/// `l`=1: SeqCst atomic load of `sz` bytes into Rt (sf iff asize==3).
/// `l`=0: SeqCst atomic store of Rt truncated to `sz`, then relaxed
/// generation bump. No lock either way, as in C.
fn exec_ldar_stlr(
    cpu: &mut Cpu,
    addr: u64,
    sz: usize,
    asize: u32,
    l: bool,
    rt: u32,
) -> Result<(), Undef> {
    if l {
        let v: u64 = match sz {
            1 => {
                // SAFETY: guest address dereferenced directly, as in C.
                unsafe { &*(addr as *const AtomicU8) }.load(Ordering::SeqCst) as u64
            }
            2 => {
                // SAFETY: guest address dereferenced directly, as in C.
                unsafe { &*(addr as *const AtomicU16) }.load(Ordering::SeqCst) as u64
            }
            4 => {
                // SAFETY: guest address dereferenced directly, as in C.
                unsafe { &*(addr as *const AtomicU32) }.load(Ordering::SeqCst) as u64
            }
            _ => {
                // SAFETY: guest address dereferenced directly, as in C.
                unsafe { &*(addr as *const AtomicU64) }.load(Ordering::SeqCst)
            }
        };
        cpu.set_reg(rt, asize == 3, false, v);
    } else {
        let v = cpu.get_reg(rt, true, false);
        match sz {
            1 => {
                // SAFETY: guest address dereferenced directly, as in C.
                unsafe { &*(addr as *const AtomicU8) }.store(v as u8, Ordering::SeqCst);
            }
            2 => {
                // SAFETY: guest address dereferenced directly, as in C.
                unsafe { &*(addr as *const AtomicU16) }.store(v as u16, Ordering::SeqCst);
            }
            4 => {
                // SAFETY: guest address dereferenced directly, as in C.
                unsafe { &*(addr as *const AtomicU32) }.store(v as u32, Ordering::SeqCst);
            }
            _ => {
                // SAFETY: guest address dereferenced directly, as in C.
                unsafe { &*(addr as *const AtomicU64) }.store(v, Ordering::SeqCst);
            }
        }
        bump_store_gen_relaxed();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// AMO group: LDADD/LDCLR/LDEOR/LDSET/LDSMAX/LDSMIN/LDUMAX/LDUMIN/SWP/LDAPR
// (C: interp.c:892-970)
// ---------------------------------------------------------------------------

/// AMO opcode field (bits 15-12). 0=LDADD, 1=LDCLR, 2=LDEOR, 3=LDSET,
/// 4=LDSMAX, 5=LDSMIN, 6=LDUMAX, 7=LDUMIN, 8=SWP; 12=LDAPR is handled
/// separately (plain rd_mem load, no generation bump), as in C.
pub const AMO_LDAPR_OPC: u32 = 12;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]

enum AmoOp {
    LdAdd,
    LdClr,
    LdEor,
    LdSet,
    LdSMax,
    LdSMin,
    LdUMax,
    LdUMin,
    Swp,
}

fn amo_swap_u8(a: &AtomicU8, v: u8) -> u8 {
    loop {
        let cur = a.load(Ordering::SeqCst);
        match a.compare_exchange_weak(cur, v, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return cur,
            Err(_) => continue,
        }
    }
}
fn amo_swap_u16(a: &AtomicU16, v: u16) -> u16 {
    loop {
        let cur = a.load(Ordering::SeqCst);
        match a.compare_exchange_weak(cur, v, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return cur,
            Err(_) => continue,
        }
    }
}
fn amo_swap_u32(a: &AtomicU32, v: u32) -> u32 {
    loop {
        let cur = a.load(Ordering::SeqCst);
        match a.compare_exchange_weak(cur, v, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return cur,
            Err(_) => continue,
        }
    }
}

fn amo_swap_u64(a: &AtomicU64, v: u64) -> u64 {
    loop {
        let cur = a.load(Ordering::SeqCst);
        match a.compare_exchange_weak(cur, v, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return cur,
            Err(_) => continue,
        }
    }
}

impl AmoOp {
    fn from_opc(opc: u32) -> Option<Self> {
        match opc {
            0 => Some(AmoOp::LdAdd),
            1 => Some(AmoOp::LdClr),
            2 => Some(AmoOp::LdEor),
            3 => Some(AmoOp::LdSet),
            4 => Some(AmoOp::LdSMax),
            5 => Some(AmoOp::LdSMin),
            6 => Some(AmoOp::LdUMax),
            7 => Some(AmoOp::LdUMin),
            8 => Some(AmoOp::Swp),
            _ => None,
        }
    }
}

/// One AMO: Rs is the source operand, Rt receives the old value
/// (sf iff asize==3; Rt=31 discards, giving the STADD/STCLR/... aliases).
/// Every RMW is a single SeqCst __atomic_fetch_* in C; signed max/min go
/// through signed host atomics, matching C's int8/16/32/64 pointers.
/// Afterwards (non-LDAPR only): relaxed generation bump, then Rt write.
fn exec_amo(
    cpu: &mut Cpu,
    addr: u64,
    sz: usize,
    asize: u32,
    opc: u32,
    rs: u32,
    rt: u32,
) -> Result<(), Undef> {
    let srcv = cpu.get_reg(rs, true, false);
    if opc == AMO_LDAPR_OPC {
        // LDAPR: plain acquire load via rd_mem, no generation bump.
        // C does not check Rs=31 here despite the comment; neither do we
        // (srcv above is simply unused on this path, as in C).
        let oldv = guest_rd_mem(addr, sz);
        cpu.set_reg(rt, asize == 3, false, oldv);
        return Ok(());
    }
    let op = match AmoOp::from_opc(opc) {
        Some(op) => op,
        None => return Err(Undef),
    };
    let oldv: u64 = match sz {
        1 => {
            // SAFETY: guest address dereferenced directly, as in C.
            let a = unsafe { &*(addr as *const AtomicU8) };
            let s = srcv as u8;
            let old = match op {
                AmoOp::LdAdd => a.fetch_add(s, Ordering::SeqCst),
                AmoOp::LdClr => a.fetch_and(!s, Ordering::SeqCst),
                AmoOp::LdEor => a.fetch_xor(s, Ordering::SeqCst),
                AmoOp::LdSet => a.fetch_or(s, Ordering::SeqCst),
                AmoOp::LdSMax => unsafe { &*(addr as *const AtomicI8) }
                    .fetch_max(s as i8, Ordering::SeqCst) as u8,
                AmoOp::LdSMin => unsafe { &*(addr as *const AtomicI8) }
                    .fetch_min(s as i8, Ordering::SeqCst) as u8,
                AmoOp::LdUMax => a.fetch_max(s, Ordering::SeqCst),
                AmoOp::LdUMin => a.fetch_min(s, Ordering::SeqCst),
                AmoOp::Swp => amo_swap_u8(a, s),
            };
            old as u64
        }
        2 => {
            // SAFETY: guest address dereferenced directly, as in C.
            let a = unsafe { &*(addr as *const AtomicU16) };
            let s = srcv as u16;
            let old = match op {
                AmoOp::LdAdd => a.fetch_add(s, Ordering::SeqCst),
                AmoOp::LdClr => a.fetch_and(!s, Ordering::SeqCst),
                AmoOp::LdEor => a.fetch_xor(s, Ordering::SeqCst),
                AmoOp::LdSet => a.fetch_or(s, Ordering::SeqCst),
                AmoOp::LdSMax => unsafe { &*(addr as *const AtomicI16) }
                    .fetch_max(s as i16, Ordering::SeqCst) as u16,
                AmoOp::LdSMin => unsafe { &*(addr as *const AtomicI16) }
                    .fetch_min(s as i16, Ordering::SeqCst) as u16,
                AmoOp::LdUMax => a.fetch_max(s, Ordering::SeqCst),
                AmoOp::LdUMin => a.fetch_min(s, Ordering::SeqCst),
                AmoOp::Swp => amo_swap_u16(a, s),
            };
            old as u64
        }
        4 => {
            // SAFETY: guest address dereferenced directly, as in C.
            let a = unsafe { &*(addr as *const AtomicU32) };
            let s = srcv as u32;
            let old = match op {
                AmoOp::LdAdd => a.fetch_add(s, Ordering::SeqCst),
                AmoOp::LdClr => a.fetch_and(!s, Ordering::SeqCst),
                AmoOp::LdEor => a.fetch_xor(s, Ordering::SeqCst),
                AmoOp::LdSet => a.fetch_or(s, Ordering::SeqCst),
                AmoOp::LdSMax => unsafe { &*(addr as *const AtomicI32) }
                    .fetch_max(s as i32, Ordering::SeqCst) as u32,
                AmoOp::LdSMin => unsafe { &*(addr as *const AtomicI32) }
                    .fetch_min(s as i32, Ordering::SeqCst) as u32,
                AmoOp::LdUMax => a.fetch_max(s, Ordering::SeqCst),
                AmoOp::LdUMin => a.fetch_min(s, Ordering::SeqCst),
                AmoOp::Swp => amo_swap_u32(a, s),
            };
            old as u64
        }
        _ => {
            // SAFETY: guest address dereferenced directly, as in C.
            let a = unsafe { &*(addr as *const AtomicU64) };
            let s = srcv;
            let old = match op {
                AmoOp::LdAdd => a.fetch_add(s, Ordering::SeqCst),
                AmoOp::LdClr => a.fetch_and(!s, Ordering::SeqCst),
                AmoOp::LdEor => a.fetch_xor(s, Ordering::SeqCst),
                AmoOp::LdSet => a.fetch_or(s, Ordering::SeqCst),
                AmoOp::LdSMax => unsafe { &*(addr as *const AtomicI64) }
                    .fetch_max(s as i64, Ordering::SeqCst) as u64,
                AmoOp::LdSMin => unsafe { &*(addr as *const AtomicI64) }
                    .fetch_min(s as i64, Ordering::SeqCst) as u64,
                AmoOp::LdUMax => a.fetch_max(s, Ordering::SeqCst),
                AmoOp::LdUMin => a.fetch_min(s, Ordering::SeqCst),
                AmoOp::Swp => amo_swap_u64(a, s),
            };
            old
        }
    };
    bump_store_gen_relaxed();
    cpu.set_reg(rt, asize == 3, false, oldv);
    Ok(())
}

// ---------------------------------------------------------------------------
// Decode dispatch (C: interp.c:815-891 and 892-970)
// ---------------------------------------------------------------------------

/// Class ((insn>>24)&0x3F)==0x08: fields asize/o2/L/o1/Rs/o0/Rt2/Rn/Rt,
/// routed by (o2,o1) exactly as in C.
fn exec_exclusive_class(cpu: &mut Cpu, insn: u32) -> Result<(), Undef> {
    let asize = (insn >> 30) & 3;
    let o2 = (insn >> 23) & 1;
    let l = (insn >> 22) & 1;
    let o1 = (insn >> 21) & 1;
    let rs = (insn >> 16) & 31;
    let _o0 = (insn >> 15) & 1; // acquire/release qualifier: ignored, as in C
    let rt2 = (insn >> 10) & 31;
    let rn = (insn >> 5) & 31;
    let rt = insn & 31;
    let addr = cpu.get_reg(rn, true, true);
    let sz = 1usize << asize;
    match (o2, o1) {
        (1, 1) => exec_cas_single(cpu, addr, sz, rs, rt),
        (0, 1) => exec_casp(cpu, addr, asize & 1 == 1, rs, rt),
        (0, 0) => exec_exclusive(cpu, addr, sz, asize, l == 1, rs, rt, rt2),
        (1, 0) => exec_ldar_stlr(cpu, addr, sz, asize, l == 1, rt),
        _ => Err(Undef), // unreachable in C too (all four combos routed)
    }
}

/// AMO class: ((insn>>24)&0x3F)==0x38 with bit21=1 and bits11-10=0
/// (checked by the caller). Fields asize/opc/Rs/Rn/Rt; A/R bits 23/22
/// are accepted and ignored (SeqCst throughout), as in C.
fn exec_amo_class(cpu: &mut Cpu, insn: u32) -> Result<(), Undef> {
    let asize = (insn >> 30) & 3;
    let opc = (insn >> 12) & 15;
    let rs = (insn >> 16) & 31;
    let rn = (insn >> 5) & 31;
    let rt = insn & 31;
    let addr = cpu.get_reg(rn, true, true);
    let sz = 1usize << asize;
    exec_amo(cpu, addr, sz, asize, opc, rs, rt)
}

/// Top-level entry for this slice, for use in the interpreter loop:
/// handles CLREX, the 0x08 exclusive/CAS class and the AMO class.
/// On `Some(Ok(()))` `cpu.pc` has been set to `next_pc` (C `cpu.pc=next`)
/// and the caller should `continue`. `Some(Err(Undef))` is C `goto undef`.
/// `None` means "not atomics" -- notably 0x38-class encodings with
/// bit21=0 or bits11-10!=0, which belong to the generic load/store block
/// (interp.c:972) and must fall through there.
pub fn try_exec_atomits(
    cpu: &mut Cpu,
    insn: u32,
    next_pc: u64,
) -> Option<Result<(), Undef>> {
    if let Some(result) = try_exec_clrex(cpu, insn, next_pc) {
        return Some(result);
    }
    let class = (insn >> 24) & 0x3F;
    let result = if class == 0x08 {
        exec_exclusive_class(cpu, insn)
    } else if class == 0x38 && ((insn >> 21) & 1) == 1 && ((insn >> 10) & 3) == 0 {
        exec_amo_class(cpu, insn)
    } else {
        return None;
    };
    match result {
        Ok(()) => {
            cpu.pc = next_pc;
            Some(Ok(()))
        }
        Err(undef) => Some(Err(undef)),
    }
}
