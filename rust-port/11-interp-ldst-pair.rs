// Slice 11: AArch64 GP load/store pair -- STP/LDP/LDPSW of W/X registers,
// signed-offset / pre-index / post-index addressing.
//
// C sources ported:
//   - src/interp.c:745-765  the GP load/store pair block inside
//                           run_interp():
//                           `(insn & 0x3A000000) == 0x28000000 &&
//                             ((insn >> 26) & 1) == 0`
//   - src/interp.c:5-6      get_reg / set_reg (register 31 is SP only
//                           when use_sp, otherwise XZR: reads as 0,
//                           writes discarded)
//   - src/tl.h:35           sext
//   - src/tl.h:61           Cpu layout (defined locally below)
//   - src/memory.c:153-177  rd_mem / wr_mem, declared below as
//                           extern "C" (their fault handling / exit(139)
//                           path stays in C, as in the original)
//
// No crates: std only, plus the own extern "C" declarations below.
//
// Not ported here: the SIMD load/store pair block immediately above it
// in interp.c:726-744 ((insn >> 26) & 1) == 1 -- that is slice 20. The
// GP predicate below excludes it by requiring bit 26 == 0, so the two
// predicates are disjoint and order-independent.
//
// TODO(integration):
//   - Deduplicate Cpu / get_reg / set_reg / sext with the other slices
//     (each slice defines them locally for now, per instructions).
//   - In the run loop: Executed => pc was already set to next, continue;
//     NotMatching => fall through to the next decoder. Unlike C's SIMD
//     pair block there is no Undef outcome: every encoding the GP mask
//     matches is executed by C, including opc == 3 and mode == 0 (below).
//   - Faults: C performs no checks in this block; rd_mem/wr_mem validate
//     and exit(139) on fault (memory.c:153-177). This port calls them in
//     exactly C's order and adds no checks of its own.
//
// TODO / preserved C quirks (do not "fix" without diverging from C):
//   - opc == 0b01 (LDPSW): C sign-extends each loaded 32-bit word to
//     64 bits and then calls set_reg(rt, /*sf=*/0, ...), which truncates
//     back to 32 bits -- so the sign extension is lost and the
//     destination receives the zero-extended word. The extension below
//     is kept (then truncated by set_reg) purely to mirror the C flow.
//   - opc == 0b11: reserved in the ARM encoding for GP pairs, but C does
//     not trap; it falls through sz=4/sf=0 exactly like opc == 0b00.
//   - Addressing mode bits 24-23 are decoded exactly as C combines them:
//     01 = post-index (access at base, then writeback), 11 = pre-index
//     (access at base+off, writeback), everything else (00 and 10 alike)
//     = signed offset (access at base+off, no writeback). In the ARM
//     encoding 10 is the signed-offset form and 00 is the no-allocate
//     pair (LDNP/STNP) space; C reads 00 as a plain signed offset,
//     preserved here (same collapse as slice 20).
//   - C has two redundant address ifs and two separate writeback ifs
//     (mode == 1, then mode == 3); collapsed here with identical effect.

use std::ffi::c_int;

/// Needed shared type, defined locally. Layout-identical to `Cpu` in
/// src/tl.h:61 (`x[31], sp, pc, N, Z, C, V, v[32][2]`); only `x`/`sp`/`pc`
/// are touched by this slice. C's `V` flag is `v_flag` here.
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
    /// C `get_reg(r, sf, use_sp)` (interp.c:5): r == 31 reads SP if
    /// `use_sp`, else XZR (always 0). With sf == false the result is the
    /// low 32 bits, zero-extended. `r` must be in 0..=31 (decoders mask
    /// & 31).
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let v = self.x[r as usize];
        if sf { v } else { v as u32 as u64 }
    }

    /// C `set_reg(r, sf, use_sp, v)` (interp.c:6): r == 31 writes SP only
    /// if `use_sp`, otherwise the value is discarded (ZR sink). With
    /// sf == false the stored value is truncated to 32 bits.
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

/// C `sext(v, bits)` (tl.h:35): sign-extend the low `bits` of `v`.
pub fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    let m = 1u64 << (bits - 1);
    ((v ^ m).wrapping_sub(m)) as i64
}

extern "C" {
    /// C `rd_mem(addr, size)` (memory.c:153); size is 4 or 8 here.
    fn rd_mem(addr: u64, size: c_int) -> u64;
    /// C `wr_mem(addr, v, size)` (memory.c:167); size is 4 or 8 here.
    fn wr_mem(addr: u64, v: u64, size: c_int);
}

/// Mask/value for the pair class: `(insn & 0x3A000000) == 0x28000000`
/// in C. Bit 26 (V) then selects GP (0, this slice) vs SIMD (1, slice 20).
pub const GP_LDST_PAIR_MASK: u32 = 0x3A00_0000;
pub const GP_LDST_PAIR_VALUE: u32 = 0x2800_0000;

/// Element size / register width from opc bits 31-30.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpPairOpc {
    /// 0b00: 32-bit (W) pair.
    W,
    /// 0b01: LDPSW -- signed 32-bit load pair (see C-quirk note at top).
    Ldpsw,
    /// 0b10: 64-bit (X) pair.
    X,
    /// 0b11: reserved encoding; C executes it exactly like W (sz=4, sf=0).
    ReservedAsW,
}

impl GpPairOpc {
    pub const fn from_opc(opc: u32) -> Self {
        match opc {
            0 => GpPairOpc::W,
            1 => GpPairOpc::Ldpsw,
            2 => GpPairOpc::X,
            _ => GpPairOpc::ReservedAsW,
        }
    }

    /// Element size in bytes: C `sz = (opc == 2) ? 8 : 4`.
    pub const fn bytes(self) -> u64 {
        match self {
            GpPairOpc::X => 8,
            _ => 4,
        }
    }

    /// C passes `opc == 2` as sf to get_reg/set_reg.
    pub const fn is_64bit(self) -> bool {
        matches!(self, GpPairOpc::X)
    }

    /// C sign-extends loaded words iff opc == 1 (then truncates, see header).
    pub const fn sign_extends_on_load(self) -> bool {
        matches!(self, GpPairOpc::Ldpsw)
    }
}

/// Addressing mode from bits 24-23, decoded exactly as C combines them:
/// the access address is `base` only for mode 01 (post-index), and the
/// base is written back only for modes 01 and 11 (post/pre). Modes 00
/// and 10 therefore behave identically (signed offset, no writeback).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpPairMode {
    /// Mode 10 (and 00, as in C): addr = base + off, no writeback.
    SignedOffset,
    /// Mode 01: addr = base; writeback base + off afterwards.
    PostIndex,
    /// Mode 11: addr = base + off; writeback base + off afterwards.
    PreIndex,
}

impl GpPairMode {
    pub const fn from_bits(mode: u32) -> Self {
        match mode {
            1 => GpPairMode::PostIndex,
            3 => GpPairMode::PreIndex,
            _ => GpPairMode::SignedOffset,
        }
    }

    /// C: `if (mode == 1) ...; if (mode == 3) ...` writeback of base + off,
    /// applied *after* the transfer(s) -- see execute_decoded_gp_ldst_pair.
    pub const fn writes_back(self) -> bool {
        matches!(self, GpPairMode::PostIndex | GpPairMode::PreIndex)
    }
}

/// A decoded GP load/store pair instruction (fields as extracted in C).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpLdstPairDecoded {
    pub opc: GpPairOpc,
    pub mode: GpPairMode,
    /// True for LDP/LDPSW (bit 22 set), false for STP.
    pub load: bool,
    /// Sign-extended imm7 (bits 21-15).
    pub imm7: i64,
    /// `imm7 * size`, the C `off`.
    pub offset: i64,
    /// Element size in bytes (4 or 8).
    pub size: u64,
    /// Bits 4-0 (first transfer register).
    pub rt: u32,
    /// Bits 14-10 (second transfer register).
    pub rt2: u32,
    /// Bits 9-5 (base register; 31 = SP via use_sp).
    pub rn: u32,
}

/// Outcome of attempting one GP load/store pair instruction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpLdstPairOutcome {
    /// Executed; `cpu.pc` has advanced by 4.
    Executed,
    /// Not a GP pair encoding (mask mismatch, or bit 26 set: that is the
    /// SIMD pair block, slice 20); CPU untouched.
    NotMatching,
}

/// Detection exactly as in C:
/// `(insn & 0x3A000000) == 0x28000000 && ((insn >> 26) & 1) == 0`.
pub const fn is_gp_ldst_pair(insn: u32) -> bool {
    (insn & GP_LDST_PAIR_MASK) == GP_LDST_PAIR_VALUE && ((insn >> 26) & 1) == 0
}

/// Decode a GP load/store pair instruction, or None if `insn` is not one
/// (including the SIMD pair encoding, slice 20).
pub fn decode_gp_ldst_pair(insn: u32) -> Option<GpLdstPairDecoded> {
    if !is_gp_ldst_pair(insn) {
        return None;
    }
    let opc = GpPairOpc::from_opc((insn >> 30) & 3);
    let imm7 = sext(((insn >> 15) & 0x7F) as u64, 7);
    let size = opc.bytes();
    // imm7 is in -64..=63 and size is 4 or 8, so this cannot overflow.
    let offset = imm7 * size as i64;
    Some(GpLdstPairDecoded {
        opc,
        mode: GpPairMode::from_bits((insn >> 23) & 3),
        load: ((insn >> 22) & 1) != 0,
        imm7,
        offset,
        size,
        rt: insn & 31,
        rt2: (insn >> 10) & 31,
        rn: (insn >> 5) & 31,
    })
}

/// Execute an already-decoded GP load/store pair (interp.c:745-765),
/// preserving C's effect order exactly:
///
/// 1. `base = get_reg(rn, 1, 1)` is captured first; `addr` derives from
///    that capture (post-index: base, else base + off, wrapping) -- so a
///    destination register equal to Rn cannot perturb the address.
/// 2. Load: both words are read (addr, then addr + size) *before* any
///    register write; then `set_reg(rt, sf, 0, v1)`, then
///    `set_reg(rt2, sf, 0, v2)`. Hence Rt == Rt2 keeps Rt2's value, a
///    load to Rt/Rt2 == 31 is discarded (XZR sink, SP untouched), and a
///    load to Rt/Rt2 == Rn lands in Rn -- until step 4.
///    Store: `wr_mem(addr, get_reg(rt, sf, 0))`, then
///    `wr_mem(addr + size, get_reg(rt2, sf, 0))` -- the second source
///    read is evaluated after the first store, exactly as in C's two
///    statements (unlike slice 20, whose C block snapshots both sources
///    first; observable only if wr_mem changed registers, which it does
///    not, or faulted, which exits). Rt/Rt2 == 31 stores 0; Rt == Rn
///    stores the pre-writeback value, since no register write precedes
///    the stores.
/// 3. opc == 1 loads are sign-extended 32 -> 64 before the set_reg calls,
///    which then truncate back to 32 bits (sf == 0): the C quirk noted
///    at the top, preserved.
/// 4. Writeback (post/pre only), last of all:
///    `set_reg(rn, 1, 1, base + off)`. It therefore overwrites any value
///    loaded into Rn in step 2, and updates SP when Rn == 31. Signed-
///    offset / mode-00 have no writeback, so a loaded Rn keeps its value.
/// 5. `pc += 4` (wrapping), as C's `cpu.pc = next`.
pub fn execute_decoded_gp_ldst_pair(cpu: &mut Cpu, d: &GpLdstPairDecoded) -> GpLdstPairOutcome {
    let next = cpu.pc.wrapping_add(4);
    let base = cpu.get_reg(d.rn, true, true);
    let addr = match d.mode {
        GpPairMode::PostIndex => base,
        _ => base.wrapping_add(d.offset as u64),
    };
    let addr2 = addr.wrapping_add(d.size);
    let size = d.size as c_int;
    let sf = d.opc.is_64bit();

    if d.load {
        // SAFETY: rd_mem validates the guest range itself (memory.c:153).
        let mut v1 = unsafe { rd_mem(addr, size) };
        // SAFETY: as above.
        let mut v2 = unsafe { rd_mem(addr2, size) };
        if d.opc.sign_extends_on_load() {
            v1 = sext(v1, 32) as u64;
            v2 = sext(v2, 32) as u64;
        }
        cpu.set_reg(d.rt, sf, false, v1);
        cpu.set_reg(d.rt2, sf, false, v2);
    } else {
        let v1 = cpu.get_reg(d.rt, sf, false);
        // SAFETY: wr_mem validates the guest range itself (memory.c:167).
        unsafe { wr_mem(addr, v1, size) };
        let v2 = cpu.get_reg(d.rt2, sf, false);
        // SAFETY: as above.
        unsafe { wr_mem(addr2, v2, size) };
    }

    if d.mode.writes_back() {
        cpu.set_reg(d.rn, true, true, base.wrapping_add(d.offset as u64));
    }
    cpu.pc = next;
    GpLdstPairOutcome::Executed
}

/// Decode and, if this is a GP load/store pair, execute it. Returns
/// NotMatching (CPU untouched) for anything else, including the SIMD
/// pair encoding. On a guest memory fault rd_mem/wr_mem exit the
/// process with 139, as in C (see header TODO).
pub fn try_exec_gp_ldst_pair(cpu: &mut Cpu, insn: u32) -> GpLdstPairOutcome {
    match decode_gp_ldst_pair(insn) {
        None => GpLdstPairOutcome::NotMatching,
        Some(decoded) => execute_decoded_gp_ldst_pair(cpu, &decoded),
    }
}
