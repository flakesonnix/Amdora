// Slice 10: AArch64 GP load/store, unsigned-immediate / unscaled /
// pre-index / post-index forms (STRB/LDRB ... STR/LDR, LDUR/STUR, sign-
// extending loads LDRSB/LDRSH/LDRSW and their W forms).
//
// C sources ported:
//   - src/interp.c:971-1009 -- the GP load/store class block
//     `if (((insn>>24)&0x3F)==0x39 || ((insn>>24)&0x3F)==0x38)`, minus its
//     register-offset branch (interp.c:981-985), which is slice 12
//     (`exec_gp_ldst_reg_offset` in 12-interp-ldst-reg.rs). Encodings of
//     that branch therefore return `LdStImmOutcome::NotMatched` here.
//   - src/interp.c:5-6 -- get_reg/set_reg (register 31 is SP only when
//     use_sp, otherwise XZR: reads as 0, writes discarded; 32-bit writes
//     zero-extend).
//   - src/tl.h:35 -- sext(); src/tl.h:54-55 -- rd_mem/wr_mem declarations
//     (bodies in src/memory.c:153-177, fault handling/exit(139) stays in
//     C); src/tl.h:61 -- Cpu layout, reproduced locally below.
//
// C semantics preserved, quirks included (see exec_gp_ldst_imm):
//   Q1. Post/pre-index writeback happens AFTER the transfer, from the
//       base captured before it (interp.c:978,988,1004-1007). Post-index
//       accesses the base itself. Hence a load with Rt == Rn is overwritten
//       by the writeback, and a store with Rt == Rn stores the old base.
//   Q2. Unsigned-immediate fallthrough: C takes the imm12 path only when
//       `is_unsigned && !bit21` (interp.c:979), although bit21 is imm12[11].
//       Class-0x39 encodings with imm12 >= 0x800 therefore decode through
//       the imm9 path below -- but writeback stays suppressed because
//       `is_unsigned` is still true (interp.c:1004). Preserved as-is.
//   Q3. imm9 mode 0b10 is conflated with unscaled (addr = base + imm9, no
//       writeback) by C's `(mode == 1) ? base : base + off` plus mode==1|3
//       writeback tests. Preserved; the raw mode is retained.
//   Q4. PRFM-shaped encodings (unsigned class, opc==3, size==3) go to
//       `undef` before any transfer (interp.c:992). The store branch's
//       `if (opc != 0) goto undef` (interp.c:1001) is dead in C (opc != 0
//       already took the load branch); the opc enum makes that structural.
//   Q5. Sign-extension flow is kept literally (interp.c:995-999), including
//       the second, idempotent W write for opc==3: bytes/halfwords are
//       sign-extended to 64 bits and then truncated back to 32 by
//       set_reg(sf=false), so the destination is the zero-extended low 32.
//   Q6. On `Undef`, C jumps to `undef:` (diagnostic + return 126) with no
//       transfer, register write, writeback, or pc advance.
//
// TODO (integration, not this slice):
//   - Replace the local Cpu/sext/get_reg/set_reg/extern decls with the
//     shared definitions once slices are merged into one crate. Note
//     slice 12 also ports these very imm branches inside its whole-block
//     `exec_gp_ldst_38_39`; deduplicate against that when wiring up.
//   - Dispatch order in run_interp must match C: this block sits at
//     interp.c:971, after atomics/AMO (:814-970). Returning NotMatched
//     for the register-offset forms leaves the class-0x38/bit21/mode==00
//     encodings the earlier AMO block claims consistently reachable
//     either way, but preserve the C order on assembly.
//   - Decide upstream whether to fix Q2 (drop the `!bit21` guard, as the
//     SIMD sibling at interp.c:784 does) and Q3 in C first; keep Rust
//     and C in lock-step either way. Do not fix only here.
//   - On Handled this sets pc += 4 (C: `cpu.pc = next`); on Undef the
//     caller must reproduce the `undef:` diagnostic/exit 126.
//   - PRFM proper (literal/register forms) and the SIMD 0x3C/0x3D
//     immediate forms are other slices; Q4 only undefs this shape.
//
// Standalone by design: std only, no crates, own `extern "C"` decls for
// rd_mem/wr_mem. Compiles as a library crate on its own (2021 edition).

use std::ffi::c_int;

// Needed shared type, defined locally. Cpu mirrors the C layout in
// src/tl.h (`x[31], sp, pc, N, Z, C, V, v[32][2]`); only x/sp/pc are
// touched by this slice. Flags are lowercased, with v_flag for C's V to
// avoid clashing with the vector register file `v`.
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

extern "C" {
    // src/memory.c: uint64_t rd_mem(uint64_t addr, int size);  // size 1,2,4,8
    fn rd_mem(addr: u64, size: c_int) -> u64;
    // src/memory.c: void wr_mem(uint64_t addr, uint64_t v, int size);
    fn wr_mem(addr: u64, v: u64, size: c_int);
}

// src/tl.h:35 -- sign-extend the low `bits` of `v` to i64.
fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    if bits == 0 {
        return 0; // never occurs here (bits is 9 or >= 8); C is UB below 1
    }
    ((v << (64 - bits)) as i64) >> (64 - bits)
}

impl Cpu {
    // src/interp.c:5 -- register 31 reads as SP iff use_sp, else as XZR;
    // sf == false reads the zero-extended low 32 bits.
    fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let v = self.x[r as usize];
        if sf { v } else { v as u32 as u64 }
    }

    // src/interp.c:6 -- register 31 writes SP iff use_sp, else discarded;
    // sf == false zero-extends the low 32 bits into the X register.
    fn set_reg(&mut self, r: u32, sf: bool, use_sp: bool, v: u64) {
        if r == 31 {
            if use_sp {
                self.sp = v;
            }
            return;
        }
        self.x[r as usize] = if sf { v } else { v as u32 as u64 };
    }
}

/// opc field (bits 23-22), i.e. the transfer kind (interp.c:990-991).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LdStImmOpc {
    /// 0b00: store (STUR / STR), source read as full Xt (XZR if Rt == 31).
    Store,
    /// 0b01: load, zero-extended to Xt (LDR).
    Load,
    /// 0b10: load, sign-extended from the access size to Xt (LDRSx).
    LoadSignExtend64,
    /// 0b11: load, sign-extended then written to Wt (LDRSB/LDRSH-to-W,
    /// LDRSW-to-W). In the unsigned class size==3 this shape is PRFM and
    /// is Undef instead (quirk Q4).
    LoadSignExtend32,
}

impl LdStImmOpc {
    fn from_raw(raw: u32) -> Self {
        match raw {
            0 => LdStImmOpc::Store,
            1 => LdStImmOpc::Load,
            2 => LdStImmOpc::LoadSignExtend64,
            _ => LdStImmOpc::LoadSignExtend32,
        }
    }

    /// C: `is_load = (opc != 0)` (interp.c:990).
    pub fn is_load(self) -> bool {
        self != LdStImmOpc::Store
    }

    /// C: `sign64 = (opc == 2)` (interp.c:991).
    pub fn is_sign64_load(self) -> bool {
        self == LdStImmOpc::LoadSignExtend64
    }

    /// C: `sign32 = (opc == 3)` (interp.c:991).
    pub fn is_sign32_load(self) -> bool {
        self == LdStImmOpc::LoadSignExtend32
    }
}

/// mode field (bits 11-10) of the imm9 addressing path, raw values kept.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Imm9Mode {
    /// 0b00: unscaled (LDUR/STUR): addr = base + imm9, no writeback.
    Unscaled,
    /// 0b01: post-index: addr = base, writeback base + imm9 after access.
    PostIndex,
    /// 0b10: C conflates this with unscaled (quirk Q3): addr = base + imm9,
    /// no writeback.
    Mode10,
    /// 0b11: pre-index: addr = base + imm9, writeback after access.
    PreIndex,
}

impl Imm9Mode {
    fn from_raw(raw: u32) -> Self {
        match raw {
            0 => Imm9Mode::Unscaled,
            1 => Imm9Mode::PostIndex,
            3 => Imm9Mode::PreIndex,
            _ => Imm9Mode::Mode10,
        }
    }

    /// C: writeback iff mode == 1 (post) or mode == 3 (pre), interp.c:1005-1006.
    pub fn writeback(self) -> bool {
        matches!(self, Imm9Mode::PostIndex | Imm9Mode::PreIndex)
    }

    /// C effective address (interp.c:988): post-index accesses base
    /// itself; every other mode accesses base + off, computed from the
    /// base captured before any register write. Wrapping, as C's u64.
    pub fn effective_address(self, base: u64, off: i64) -> u64 {
        match self {
            Imm9Mode::PostIndex => base,
            _ => base.wrapping_add(off as u64),
        }
    }
}

/// Which addressing branch of the C block an insn takes (interp.c:979-989),
/// restricted to this slice: the register-offset branch is excluded by
/// the class predicate and belongs to slice 12.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LdStImmAddressing {
    /// Class 0x39 with bit21 == 0: addr = base + (imm12 << size), no
    /// writeback ever (interp.c:980).
    UnsignedImmediate,
    /// Everything else in this slice: addr from sign-extended imm9 and
    /// mode (interp.c:987-988). This includes the class-0x39/bit21==1
    /// fallthrough of quirk Q2, where `is_unsigned_class` on the decode
    /// still suppresses writeback (interp.c:1004).
    Imm9,
}

/// Decoded GP load/store immediate instruction. All raw fields are kept
/// (imm12 is only consumed for UnsignedImmediate, imm9/mode only for
/// Imm9), mirroring the values C extracts at interp.c:973-977,987.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpLdStImmDecode {
    /// insn[31:30]; access size is `1 << size` bytes (1, 2, 4 or 8).
    pub size: u32,
    /// insn[23:22].
    pub opc: LdStImmOpc,
    /// insn[9:5]; base register (31 = SP for base/writeback).
    pub rn: u32,
    /// insn[4:0]; transfer register (31 = XZR).
    pub rt: u32,
    /// C's `is_unsigned` (interp.c:974): `((insn>>24)&3) == 1`, i.e. the
    /// 0x39 class. Suppresses writeback even on the Q2 fallthrough path,
    /// and is the PRFM class bit (interp.c:992,1004).
    pub is_unsigned_class: bool,
    /// Effective addressing branch taken, per interp.c:979.
    pub addressing: LdStImmAddressing,
    /// insn[21:10]; meaningful only for UnsignedImmediate.
    pub imm12: u32,
    /// Sign-extended insn[20:12]; meaningful only for Imm9.
    pub imm9: i64,
    /// insn[11:10]; meaningful only for Imm9 (overlaps imm12's low bits).
    pub mode: Imm9Mode,
}

impl GpLdStImmDecode {
    /// Access size in bytes: C `sz = 1 << size` (interp.c:990).
    pub fn size_bytes(self) -> u32 {
        1 << (self.size & 3)
    }
}

/// The register-offset shape of the same C class (interp.c:975,981-985):
/// class 0x38 with bit21 set. Owned by slice 12, excluded here so the
/// caller can fall through to it (and to the earlier AMO block, which in
/// C claims the insn[11:10]==0 subset before this block -- see header).
fn is_register_offset_form(insn: u32) -> bool {
    ((insn >> 24) & 0x3F) == 0x38 && ((insn >> 21) & 1) == 1
}

/// C dispatch match for this slice (interp.c:972), excluding register
/// offset: bits[29:24] == 0x39 or 0x38, and not the register-offset form.
pub fn is_gp_ldst_imm(insn: u32) -> bool {
    matches!((insn >> 24) & 0x3F, 0x38 | 0x39) && !is_register_offset_form(insn)
}

/// Decode the fields exec_gp_ldst_imm consumes; None outside this slice's
/// class (including register-offset encodings, which are slice 12's).
pub fn decode_gp_ldst_imm(insn: u32) -> Option<GpLdStImmDecode> {
    if !is_gp_ldst_imm(insn) {
        return None;
    }
    let is_unsigned_class = ((insn >> 24) & 3) == 1;
    // interp.c:979, guard preserved verbatim (quirk Q2).
    let addressing = if is_unsigned_class && ((insn >> 21) & 1) == 0 {
        LdStImmAddressing::UnsignedImmediate
    } else {
        LdStImmAddressing::Imm9
    };
    Some(GpLdStImmDecode {
        size: (insn >> 30) & 3,
        opc: LdStImmOpc::from_raw((insn >> 22) & 3),
        rn: (insn >> 5) & 31,
        rt: insn & 31,
        is_unsigned_class,
        addressing,
        imm12: (insn >> 10) & 0xFFF,
        imm9: sext(((insn >> 12) & 0x1FF) as u64, 9),
        mode: Imm9Mode::from_raw((insn >> 10) & 3),
    })
}

/// Outcome of attempting one instruction in this slice, mirroring the C
/// block endings: `Handled` = `cpu.pc = next; continue;`, `Undef` =
/// `goto undef;`, `NotMatched` = the block's `if` did not fire (or fired
/// only for slice 12's register-offset branch) and the next decode block
/// should be tried.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LdStImmOutcome {
    Handled,
    NotMatched,
    Undef,
}

/// Execute one GP unsigned-immediate / unscaled / pre-post-index
/// load/store. Mirrors the C statement order exactly (interp.c:978-1008):
///
/// 1. base = get_reg(rn, sf=1, use_sp=1) captured first; addr derives
///    from that capture (unsigned: base + (imm12<<size); imm9: post-index
///    base, else base + imm9 -- wrapping u64 throughout).
/// 2. PRFM shape (unsigned class, opc==3, size==3): Undef, before any
///    transfer, register write, writeback, or pc advance (quirk Q4).
/// 3. Transfer: load reads rd_mem(addr, sz), applies any sign-extension
///    (interp.c:995-997, quirk Q5), then set_reg(rt, sf, use_sp=0),
///    sf=0 iff opc==3, plus C's redundant second W write for opc==3
///    (interp.c:998-999). Store reads the full Xt via
///    get_reg(rt, 1, 0) and wr_mem truncates it to sz bytes
///    (interp.c:1002); Rt == 31 stores 0 (XZR, never SP).
/// 4. Writeback, only on the non-unsigned imm9 path with mode 1/3:
///    set_reg(rn, 1, use_sp=1, base + imm9), last of all (quirk Q1). It
///    overwrites any value just loaded into Rn, updates SP when
///    Rn == 31, and never fires for unsigned-immediate (including the
///    Q2 fallthrough), unscaled, or mode-0b10 forms.
/// 5. pc += 4 (wrapping), as C's `cpu.pc = next`.
pub fn exec_gp_ldst_imm(cpu: &mut Cpu, insn: u32) -> LdStImmOutcome {
    let Some(d) = decode_gp_ldst_imm(insn) else {
        return LdStImmOutcome::NotMatched;
    };

    let base = cpu.get_reg(d.rn, true, true);
    let addr = match d.addressing {
        LdStImmAddressing::UnsignedImmediate => {
            base.wrapping_add((d.imm12 as u64) << d.size)
        }
        LdStImmAddressing::Imm9 => d.mode.effective_address(base, d.imm9),
    };

    // interp.c:992 -- PRFM: C `goto undef` before the transfer (quirk Q4).
    if d.is_unsigned_class && d.opc == LdStImmOpc::LoadSignExtend32 && d.size == 3 {
        return LdStImmOutcome::Undef;
    }

    let bytes = d.size_bytes();
    if d.opc.is_load() {
        let mut v = unsafe { rd_mem(addr, bytes as c_int) };
        if d.opc.is_sign64_load() {
            v = sext(v, bytes * 8) as u64;
        } else if d.opc.is_sign32_load() && bytes < 4 {
            v = sext(v, bytes * 8) as u64;
        } else if d.opc.is_sign32_load() {
            // C: `(uint64_t)(int32_t)v` (interp.c:997).
            v = sext(v as u32 as u64, 32) as u64;
        }
        cpu.set_reg(d.rt, !d.opc.is_sign32_load(), false, v);
        if d.opc.is_sign32_load() {
            // interp.c:999 -- C repeats the W write; idempotent (quirk Q5).
            cpu.set_reg(d.rt, false, false, v);
        }
    } else {
        // opc == Store; C's dead `if (opc != 0) goto undef` (interp.c:1001)
        // has no counterpart once opc is an enum (quirk Q4).
        let v = cpu.get_reg(d.rt, true, false);
        unsafe { wr_mem(addr, v, bytes as c_int) };
    }

    // interp.c:1004-1006 -- after the transfer (quirk Q1).
    if !d.is_unsigned_class && d.mode.writeback() {
        cpu.set_reg(d.rn, true, true, base.wrapping_add(d.imm9 as u64));
    }

    cpu.pc = cpu.pc.wrapping_add(4);
    LdStImmOutcome::Handled
}
