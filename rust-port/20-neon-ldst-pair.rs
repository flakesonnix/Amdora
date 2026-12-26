// Slice 20: AArch64 SIMD & FP load/store pair -- STP/LDP of S/D/Q
// registers, signed-offset / pre-index / post-index addressing.
//
// C sources ported:
//   - src/interp.c:726-744  the SIMD load/store pair block inside
//                           run_interp():
//                           `(insn & 0x3A000000) == 0x28000000 &&
//                             ((insn >> 26) & 1)`
//   - src/interp.c:5-6      get_reg / set_reg (only the sf=1, use_sp=1
//                           forms this block exercises, plus the general
//                           helpers for completeness)
//   - src/interp.c:29-31    get_v128 / set_v128 (as byte buffers here)
//   - src/interp.c:1154-1156 the `undef:` landing pad, represented here
//                           by NeonLdstPairOutcome::Undef (see TODO)
//   - src/tl.h:35           sext
//   - src/tl.h:61           Cpu layout (x[31], sp, pc, N/Z/C/V, v[32][2])
//   - src/tl.h:40-43,53     g_fault_* / g_cur_pc declarations and
//                           in_regions (declared locally below)
//   - src/memory.c:11-21    TLS fault jump buffer / armed flag / fault
//                           address and fault_handler (mirrored locally)
//   - src/memory.c:153-177  rd_mem / wr_mem guarded-copy pattern
//                           (in_regions fast path, else sigsetjmp guard)
//   - src/interp.c:796-802  the neighbouring SIMD single load/store
//                           guarded memcpy this block's fault handling
//                           is modelled on (see TODO below)
//
// No crates: std only, plus the own extern "C" declarations below.
//
// TODO(integration):
//   - Deduplicate Cpu / get_reg / set_reg / sext / get_v128 / set_v128
//     with the other slices (each slice defines them locally for now,
//     per instructions).
//   - In the run loop: Executed => pc was already set to next, continue;
//     Undef => print the C `undef:` diagnostic (insn, pc, x0/x1/sp/lr/
//     x19/x20) and return 126; NotMatching => fall through to the next
//     decoder (the GP pair block at interp.c:746 shares the decode mask
//     prefix and is distinguished only by bit 26, V).
//   - Fault handling is a deliberate deviation, flagged here as in C:
//     the pair block itself (interp.c:726-744) has NO fault guard and no
//     in_regions check -- it does plain memcpy to/from the guest
//     address, so a fault reaches memory.c's fault_handler disarmed and
//     _exit(128 + sig) (139 for SIGSEGV, 135 for SIGBUS), with no
//     diagnostic. This port instead applies the guarded pattern of the
//     neighbouring SIMD single handler and of rd_mem/wr_mem: in_regions
//     fast path, otherwise a sigsetjmp-guarded copy that prints the
//     C diagnostic and exit(139)s for either signal. Observable
//     difference is confined to the fault path (message, and the SIGBUS
//     exit code). Confirm the integrator wants this; dropping the guard
//     is a one-place change in guest_read_bytes/guest_write_bytes.
//   - The local TLS fault state (FAULT_JB/FAULT_ARMED/FAULT_ADDR) and
//     neon_ldst_pair_fault_handler mirror memory.c:11-21. At integration
//     either install this handler where run_interp installs the C one
//     (interp.c:71-72, SIGSEGV/SIGBUS, SA_SIGINFO|SA_ONSTACK) or replace
//     the locals with C's g_fault_jb/g_fault_armed/g_fault_addr and drop
//     this handler -- do not install both for the same signals. The
//     diagnostic's `pc` is cpu.pc, which C keeps equal to g_cur_pc
//     (interp.c:105) before fetch; the copy helpers take it as cur_pc.
//   - Addressing mode bits 24-23 are decoded exactly as C does:
//     01 = post-index (access at base, then writeback), 11 = pre-index
//     (access at base+off, writeback), and everything else (00 and 10
//     alike) = signed offset (access at base+off, no writeback). In the
//     ARM encoding 10 is the signed-offset form and 00 is the
//     non-temporal pair (LDNP/STNP) space; C reads 00 as a plain signed
//     offset, preserved here. Confirm whether mode 00 should be Undef.
//   - opc == 3 (bits 31-30) is Undef in C (`bytes == 0` -> goto undef),
//     as here; cpu (including pc) is left untouched on Undef.
//   - Order of effects is preserved: loads stage both halves in
//     zero-filled buffers before writing either destination register
//     (so Rt == Rt2 keeps the Rt2 value, and a fault on the second half
//     writes neither register); stores snapshot both source registers
//     before writing either half, low half first. Base writeback for
//     pre/post happens after the transfer, as in C. On a fault the
//     process exit(139)s (guarded path), so no writeback/pc advance.
//   - Byte order: C memcpy between guest memory and the v[] limbs
//     assumes a little-endian host (true for the arm64 macOS host);
//     this port goes through u64::to_le_bytes/from_le_bytes, which
//     matches on LE and differs from C memcpy on a BE host.
//   - SigJmpBuf is over-allocated (32 x u64 = 256 bytes) for the Darwin
//     arm64 sigjmp_buf (int[_JBLEN + 1], _JBLEN = (14 + 8 + 2) * 2 = 48
//     -> 196 bytes); SigInfo.si_addr at offset 24 follows Darwin's
//     __siginfo in sys/signal.h. Verify both on any other platform.
//   - Locals that survive sigsetjmp in the guarded copies are never
//     modified between sigsetjmp and the copy (only the TLS armed flag
//     is), mirroring C's reliance on its volatile TLS globals there.

use std::cell::{Cell, UnsafeCell};
use std::os::raw::{c_int, c_void};
use std::ptr;

/// Exit code the C `undef:` pad returns from run_interp().
pub const UNDEF_EXIT_CODE: i32 = 126;
/// Exit code used by the C guarded memory helpers on a guest fault.
pub const FAULT_EXIT_CODE: i32 = 139;

/// Mask/value for the pair class checked before bit 26 (V):
/// `(insn & 0x3A000000) == 0x28000000` in C.
pub const NEON_LDST_PAIR_MASK: u32 = 0x3A00_0000;
pub const NEON_LDST_PAIR_VALUE: u32 = 0x2800_0000;

/// CPU state, mirroring `Cpu` in src/tl.h. Only `x`/`sp`/`pc` and `v`
/// are touched by this slice; the flags are defined so this type can
/// become the shared one unchanged.
#[repr(C)]
#[derive(Clone, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool, // C's `V` (overflow)
    pub v: [[u64; 2]; 32],
}

impl Cpu {
    /// C `get_reg(r, sf, use_sp)`: r == 31 reads SP if `use_sp`, else the
    /// zero register (always 0). With sf == false the result is the low
    /// 32 bits, zero-extended. `r` must be in 0..=31 (decoders mask & 31).
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let v = self.x[r as usize];
        if sf { v } else { v as u32 as u64 }
    }

    /// C `set_reg(r, sf, use_sp, v)`: r == 31 writes SP only if `use_sp`,
    /// otherwise the value is discarded (ZR sink). With sf == false the
    /// stored value is truncated to 32 bits. This slice always passes
    /// sf == true, use_sp == true (base register of the pair).
    pub fn set_reg(&mut self, r: u32, sf: bool, use_sp: bool, val: u64) {
        if r == 31 {
            if use_sp {
                self.sp = val;
            }
            return;
        }
        self.x[r as usize] = if sf { val } else { val as u32 as u64 };
    }

    /// C `get_v128(r)` (interp.c:30) as little-endian bytes: limb 0 (the
    /// low 64 bits, lane 0) first, matching the C memcpy on an LE host.
    pub fn get_v128_bytes(&self, r: u32) -> [u8; 16] {
        let limbs = self.v[(r & 31) as usize];
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&limbs[0].to_le_bytes());
        out[8..].copy_from_slice(&limbs[1].to_le_bytes());
        out
    }

    /// C `set_v128(r, v)` (interp.c:31) from little-endian bytes.
    pub fn set_v128_bytes(&mut self, r: u32, bytes: &[u8; 16]) {
        let lo = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let hi = u64::from_le_bytes(bytes[8..].try_into().unwrap());
        self.v[(r & 31) as usize] = [lo, hi];
    }
}

/// C `sext(v, bits)` (tl.h:35): sign-extend the low `bits` of `v`.
pub fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    let m: u64 = 1 << (bits - 1);
    ((v ^ m).wrapping_sub(m)) as i64
}

// ---------------------------------------------------------------------
// Fault handling (memory.c:11-21, rd_mem/wr_mem at memory.c:153-177).
// ---------------------------------------------------------------------

/// Opaque sigjmp_buf storage. Over-allocated for Darwin arm64
/// (int[49] = 196 bytes); see the TODO at the top of the file.
#[repr(C, align(8))]
pub struct SigJmpBuf {
    words: [u64; 32],
}

impl SigJmpBuf {
    const fn zeroed() -> Self {
        SigJmpBuf { words: [0; 32] }
    }
}

/// Darwin `struct __siginfo` prefix (sys/signal.h): si_addr sits at
/// byte offset 24, after signo/errno/code/pid/uid/status.
#[repr(C)]
pub struct SigInfo {
    pub si_signo: c_int,
    pub si_errno: c_int,
    pub si_code: c_int,
    pub si_pid: c_int,
    pub si_uid: u32,
    pub si_status: c_int,
    pub si_addr: *mut c_void,
}

extern "C" {
    fn sigsetjmp(env: *mut SigJmpBuf, savemask: c_int) -> c_int;
    fn siglongjmp(env: *mut SigJmpBuf, val: c_int) -> !;
    fn _exit(status: c_int) -> !;
    /// C `in_regions(a, sz)` (tl.h:53, memory.c).
    fn in_regions(addr: u64, sz: u64) -> bool;
}

thread_local! {
    /// Mirrors C `g_fault_jb` (memory.c:11).
    static FAULT_JB: UnsafeCell<SigJmpBuf> = UnsafeCell::new(SigJmpBuf::zeroed());
    /// Mirrors C `g_fault_armed` (memory.c:11).
    static FAULT_ARMED: crate::glue::VolCell<bool> = crate::glue::VolCell::new(false);
    /// Mirrors C `g_fault_addr` (memory.c:13).
    static FAULT_ADDR: crate::glue::VolCell<u64> = crate::glue::VolCell::new(0);
}

fn fault_jb() -> *mut SigJmpBuf {
    FAULT_JB.with(|b| b.get())
}

/// Signal handler mirroring memory.c:15-21 `fault_handler`: if a guarded
/// copy is armed, record si_addr and siglongjmp back to it; otherwise
/// _exit(128 + sig). The integrator installs this in place of the C
/// handler (or deletes it in favour of the C globals) -- see TODO.
pub extern "C" fn neon_ldst_pair_fault_handler(sig: c_int, info: *const SigInfo, _ctx: *mut c_void) {
    if FAULT_ARMED.with(|f| f.get()) {
        let addr = if info.is_null() {
            0
        } else {
            // SAFETY: info is the siginfo_t argument supplied by the
            // kernel/sigaction machinery for this signal.
            unsafe { (*info).si_addr as u64 }
        };
        FAULT_ADDR.with(|a| a.set(addr));
        let jb = fault_jb();
        // SAFETY: jb was established by sigsetjmp in the guarded copy
        // on this thread, and the armed flag says we are inside it.
        unsafe { siglongjmp(jb, sig) }
    }
    // SAFETY: _exit never returns.
    unsafe { _exit(128 + sig) }
}

/// Guarded guest-memory read, mirroring the pattern of rd_mem
/// (memory.c:153-163) and the SIMD single load (interp.c:796-798):
/// fast path when the range is inside registered guest regions,
/// otherwise arm the fault jump and copy, printing the C diagnostic
/// and exit(139)ing on a fault. `cur_pc` is C's g_cur_pc for the
/// diagnostic. Diverges (process exit) on fault, as in C.
///
/// # Safety (at the call site)
/// `dst` must be valid for `dst.len()` bytes; `addr` is a raw guest
/// address handed to memcpy exactly as in C.
pub fn guest_read_bytes(addr: u64, dst: &mut [u8], cur_pc: u64) {
    if unsafe { in_regions(addr, dst.len() as u64) } {
        // SAFETY: the range is inside registered guest regions, per
        // in_regions, and dst is a live Rust slice.
        unsafe { ptr::copy_nonoverlapping(addr as *const u8, dst.as_mut_ptr(), dst.len()) };
        return;
    }
    let jb = fault_jb();
    // SAFETY: jb is the thread-local SigJmpBuf; sigsetjmp either
    // returns 0 here or via siglongjmp from the fault handler.
    // addr/dst/cur_pc are not modified after this call, so their
    // values are preserved across a longjmp back, as POSIX requires.
    let jumped = unsafe { sigsetjmp(jb, 1) };
    if jumped != 0 {
        let fault_addr = FAULT_ADDR.with(|a| a.get());
        eprintln!(
            "tl-run: guest memory fault reading {:#x} at pc={:#x}",
            fault_addr, cur_pc
        );
        std::process::exit(FAULT_EXIT_CODE);
    }
    FAULT_ARMED.with(|f| f.set(true));
    // SAFETY: dst is a live Rust slice; addr is the raw guest address.
    unsafe { ptr::copy_nonoverlapping(addr as *const u8, dst.as_mut_ptr(), dst.len()) };
    FAULT_ARMED.with(|f| f.set(false));
}

/// Guarded guest-memory write, mirroring wr_mem (memory.c:167-177)
/// and the SIMD single store (interp.c:800-802). See guest_read_bytes.
pub fn guest_write_bytes(addr: u64, src: &[u8], cur_pc: u64) {
    if unsafe { in_regions(addr, src.len() as u64) } {
        // SAFETY: the range is inside registered guest regions, per
        // in_regions, and src is a live Rust slice.
        unsafe { ptr::copy_nonoverlapping(src.as_ptr(), addr as *mut u8, src.len()) };
        return;
    }
    let jb = fault_jb();
    // SAFETY: as in guest_read_bytes.
    let jumped = unsafe { sigsetjmp(jb, 1) };
    if jumped != 0 {
        let fault_addr = FAULT_ADDR.with(|a| a.get());
        eprintln!(
            "tl-run: guest memory fault writing {:#x} at pc={:#x}",
            fault_addr, cur_pc
        );
        std::process::exit(FAULT_EXIT_CODE);
    }
    FAULT_ARMED.with(|f| f.set(true));
    // SAFETY: src is a live Rust slice; addr is the raw guest address.
    unsafe { ptr::copy_nonoverlapping(src.as_ptr(), addr as *mut u8, src.len()) };
    FAULT_ARMED.with(|f| f.set(false));
}

// ---------------------------------------------------------------------
// Decode (interp.c:726-733).
// ---------------------------------------------------------------------

/// Transfer size from opc bits 31-30: 0 = S (4 bytes), 1 = D (8),
/// 2 = Q (16); 3 is Undef in C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonPairSize {
    /// opc 0: single-precision / 32-bit element.
    S,
    /// opc 1: double-precision / 64-bit element.
    D,
    /// opc 2: quad / 128-bit element.
    Q,
}

impl NeonPairSize {
    pub const fn from_opc(opc: u32) -> Option<Self> {
        match opc {
            0 => Some(NeonPairSize::S),
            1 => Some(NeonPairSize::D),
            2 => Some(NeonPairSize::Q),
            _ => None, // C: bytes == 0 -> goto undef
        }
    }

    pub const fn bytes(self) -> usize {
        match self {
            NeonPairSize::S => 4,
            NeonPairSize::D => 8,
            NeonPairSize::Q => 16,
        }
    }
}

/// Addressing mode from bits 24-23, decoded exactly as C combines them:
/// the access address is `base` only for mode 01 (post-index), and the
/// base is written back only for modes 01 and 11 (post/pre). Modes 00
/// and 10 therefore behave identically (signed offset, no writeback).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonPairMode {
    /// Mode 10 (and 00, as in C): addr = base + off, no writeback.
    SignedOffset,
    /// Mode 01: addr = base; writeback base + off afterwards.
    PostIndex,
    /// Mode 11: addr = base + off; writeback base + off afterwards.
    PreIndex,
}

impl NeonPairMode {
    pub const fn from_bits(mode: u32) -> Self {
        match mode {
            1 => NeonPairMode::PostIndex,
            3 => NeonPairMode::PreIndex,
            _ => NeonPairMode::SignedOffset,
        }
    }

    /// C: `if (mode == 1 || mode == 3) set_reg(rn, 1, 1, base + off)`.
    pub const fn writes_back(self) -> bool {
        match self {
            NeonPairMode::PostIndex | NeonPairMode::PreIndex => true,
            NeonPairMode::SignedOffset => false,
        }
    }
}

/// A decoded SIMD load/store pair instruction (fields as extracted in C).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NeonLdstPairDecoded {
    pub size: NeonPairSize,
    pub mode: NeonPairMode,
    /// True for LDP (bit 22 set), false for STP.
    pub load: bool,
    /// Sign-extended imm7 (bits 21-15).
    pub imm7: i64,
    /// `imm7 * bytes`, the C `off`.
    pub offset: i64,
    /// Bits 14-10 (second transfer register).
    pub rt2: u32,
    /// Bits 9-5 (base register; 31 = SP via use_sp).
    pub rn: u32,
    /// Bits 4-0 (first transfer register).
    pub rt: u32,
}

/// Decoding matched the SIMD pair encoding but opc == 3, which C
/// rejects with `goto undef`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonLdstPairError {
    Undef,
}

/// Outcome of attempting one SIMD load/store pair instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonLdstPairOutcome {
    /// Executed; `cpu.pc` has advanced by 4.
    Executed,
    /// Not a SIMD pair encoding (mask mismatch, or bit 26 clear: that
    /// is the GP pair block); CPU untouched.
    NotMatching,
    /// SIMD pair encoding with opc == 3; C takes `goto undef` with the
    /// CPU (including pc) untouched.
    Undef,
}

/// Detection exactly as in C:
/// `(insn & 0x3A000000) == 0x28000000 && ((insn >> 26) & 1)`.
pub const fn is_neon_ldst_pair(insn: u32) -> bool {
    (insn & NEON_LDST_PAIR_MASK) == NEON_LDST_PAIR_VALUE && ((insn >> 26) & 1) == 1
}

/// Decode a SIMD load/store pair instruction.
///
/// `Ok(None)` if `insn` is not a SIMD pair encoding, `Err(Undef)` if it
/// is one but opc == 3 (the C `goto undef` case).
pub fn decode_neon_ldst_pair(insn: u32) -> Result<Option<NeonLdstPairDecoded>, NeonLdstPairError> {
    if !is_neon_ldst_pair(insn) {
        return Ok(None);
    }
    let size = NeonPairSize::from_opc((insn >> 30) & 3).ok_or(NeonLdstPairError::Undef)?;
    let imm7 = sext(((insn >> 15) & 0x7F) as u64, 7);
    // imm7 is in -64..=63 and bytes <= 16, so this cannot overflow;
    // wrapping_mul keeps the C int64 arithmetic total regardless.
    let offset = imm7.wrapping_mul(size.bytes() as i64);
    Ok(Some(NeonLdstPairDecoded {
        size,
        mode: NeonPairMode::from_bits((insn >> 23) & 3),
        load: ((insn >> 22) & 1) != 0,
        imm7,
        offset,
        rt2: (insn >> 10) & 31,
        rn: (insn >> 5) & 31,
        rt: insn & 31,
    }))
}

// ---------------------------------------------------------------------
// Execute (interp.c:732-743).
// ---------------------------------------------------------------------

/// Execute an already-decoded SIMD load/store pair: compute base via
/// `get_reg(rn, 1, 1)` (31 = SP), access Rt at addr and Rt2 at
/// addr+bytes (all address arithmetic wrapping, as C's uint64_t),
/// write halves to/from the low `bytes` of the V registers (upper
/// bytes zero on load, since the C staging buffers are zero-filled),
/// apply pre/post writeback of Rn afterwards, then set pc = pc + 4
/// (wrapping, as C's `next = pc + 4`).
pub fn execute_decoded_neon_ldst_pair(cpu: &mut Cpu, d: &NeonLdstPairDecoded) -> NeonLdstPairOutcome {
    let next = cpu.pc.wrapping_add(4);
    let bytes = d.size.bytes();
    let base = cpu.get_reg(d.rn, true, true);
    let off_u = d.offset as u64;
    // C: addr = (mode == 1) ? base : base + off -- only post-index
    // accesses the unmodified base; pre-index and signed offset alike
    // access base + off.
    let addr = if d.mode == NeonPairMode::PostIndex {
        base
    } else {
        base.wrapping_add(off_u)
    };
    let addr2 = addr.wrapping_add(bytes as u64);
    if d.load {
        // Both halves are staged before either register is written,
        // exactly as C copies into b1/b2 first: Rt2 wins if Rt == Rt2.
        let mut b1 = [0u8; 16];
        let mut b2 = [0u8; 16];
        guest_read_bytes(addr, &mut b1[..bytes], cpu.pc);
        guest_read_bytes(addr2, &mut b2[..bytes], cpu.pc);
        cpu.set_v128_bytes(d.rt, &b1);
        cpu.set_v128_bytes(d.rt2, &b2);
    } else {
        // Both source registers are snapshotted before any store,
        // exactly as C fills b1/b2 from v1/v2 first.
        let b1 = cpu.get_v128_bytes(d.rt);
        let b2 = cpu.get_v128_bytes(d.rt2);
        guest_write_bytes(addr, &b1[..bytes], cpu.pc);
        guest_write_bytes(addr2, &b2[..bytes], cpu.pc);
    }
    if d.mode.writes_back() {
        cpu.set_reg(d.rn, true, true, base.wrapping_add(off_u));
    }
    cpu.pc = next;
    NeonLdstPairOutcome::Executed
}

/// Decode and, if this is a SIMD load/store pair, execute it. The
/// `Undef` case leaves `cpu` completely untouched, as in C. On a guest
/// memory fault the guarded helpers exit the process with 139, as in
/// the C guarded neighbours (see the TODO at the top of the file).
pub fn try_exec_neon_ldst_pair(cpu: &mut Cpu, insn: u32) -> NeonLdstPairOutcome {
    match decode_neon_ldst_pair(insn) {
        Ok(None) => NeonLdstPairOutcome::NotMatching,
        Err(NeonLdstPairError::Undef) => NeonLdstPairOutcome::Undef,
        Ok(Some(decoded)) => execute_decoded_neon_ldst_pair(cpu, &decoded),
    }
}
