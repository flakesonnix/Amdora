// Slice 08 — interpreter branches: B/BL, B.cond, CBZ/CBNZ, TBZ/TBNZ,
// BR/BLR/RET (incl. arm64e authenticated branches), and the
// SVC/BRK/HLT + ERET/undef exits that sit with them in the decode chain.
//
// C sources ported:
//   - src/interp.c:5            get_reg() (CBZ operand read: r31 = XZR)
//   - src/interp.c:19-28        cond_true() (B.cond predicate)
//   - src/interp.c:121-124      SVC/BRK/HLT exception exits (SVC delegated)
//   - src/interp.c:133-138      B / BL
//   - src/interp.c:139-143      B.cond
//   - src/interp.c:144-150      CBZ / CBNZ
//   - src/interp.c:151-157      TBZ / TBNZ
//   - src/interp.c:158-171      arm64e branch-authenticated branches
//                               (BRAA/BLRAA-style D7, D6 auth form, RETAA/RETAB)
//   - src/interp.c:172-178      BR / BLR / RET (plain, strip_pac target)
//   - src/interp.c:1154-1156    `undef:` loud exit, return 126
//                               (ERET family lands here: C has no ERET arm)
//   - src/tl.h:35               sext()
//   - src/tl.h:56-58,61         strip_pac() decl, Cpu layout
//   - src/memory.c:181          strip_pac_impl() (extern "C" below)
//
// TODOs / things deliberately preserved from C, not "fixed":
//   - Integrate with the run loop: Executed -> continue; NotBranch -> fall
//     through to the next decode slice; NeedsSvc -> svc_emulate() slice
//     (pc := pc+4 on success, Exit(126) if it returns < 0, interp.c:122);
//     Exit(code) -> return code from run_interp().
//   - ERET/ERETAA/ERETAB/DRPS: no handler exists in C, so they fall through
//     every branch mask to `undef` (126). Ported as ExceptionReturnUndef.
//     Real exception-return semantics (ELR/SPSR_ELx restore, EL change)
//     must first be added to C; do not invent them here.
//   - Cpu.x[31] alias: TBZ/TBNZ, BR/BLR and the auth branches read
//     `cpu.x[rn]` directly. In the C struct x[31] is exactly where `sp`
//     sits (tl.h:61), so rn/rt == 31 observably reads SP there, unlike
//     CBZ which goes through get_reg() and correctly reads XZR = 0.
//     direct_x() reproduces the compiled C layout; fix C upstream first
//     (get_reg-style XZR read) before changing this.
//   - Auth-branch link/target order: the D7/D6 auth arms write LR *before*
//     reading cpu.x[rn] (interp.c:161-162, 166-167), so BLRAA with Rn=x30
//     jumps to pc+4. Plain BLR reads the target first (interp.c:174-175).
//     Both orders are preserved exactly below.
//   - The D6 auth arm's link test (interp.c:166) is dead: its decode mask
//     already forces bit21 == 0. Kept literal, flagged at the site.
//   - cond_true() default arm: cond 14 (AL) and 15 (NV) both return true.
//   - PAC diversity/authentication is ignored, exactly as C ("strip PAC,
//     ignore diversity", interp.c:158); the in_regions() gate lives in
//     memory.c's strip_pac_impl, reached via the extern decl below.
//   - HINT/barrier/BTI (interp.c:111) and MRS/MSR/SYS (113-120) are not
//     branches; they belong to neighbouring slices.

use std::fmt::Write as _;

/// Guest CPU state, layout-identical to `Cpu` in src/tl.h:61.
///
/// Field order matters for one reason only: `x` is followed immediately by
/// `sp`, mirroring the C struct so that the C's out-of-bounds `cpu.x[31]`
/// reads (which alias `sp`) can be reproduced faithfully — see `direct_x`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
    pub v_regs: [[u64; 2]; 32],
}

impl Cpu {
    pub fn new() -> Self {
        Self::default()
    }

    /// interp.c:5 `get_reg(r, sf, use_sp)`:
    /// r31 yields SP when `use_sp`, else XZR (0); 32-bit reads zero-extend.
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let v = self.x[r as usize];
        if sf {
            v
        } else {
            u64::from(v as u32)
        }
    }

    /// interp.c:19-28 `cond_true(c)`, evaluated against this CPU's NZCV.
    /// The `c & 0xF` fold and the default-true arm (cond 14/15) are C's.
    pub fn cond_true(&self, cond: u32) -> bool {
        match cond & 0xF {
            0 => self.z,
            1 => !self.z,
            2 => self.c,
            3 => !self.c,
            4 => self.n,
            5 => !self.n,
            6 => self.v,
            7 => !self.v,
            8 => self.c && !self.z,
            9 => !self.c || self.z,
            10 => self.n == self.v,
            11 => self.n != self.v,
            12 => !self.z && (self.n == self.v),
            13 => self.z || (self.n != self.v),
            _ => true, // 14 (AL) and 15 (NV): C's default arm returns true
        }
    }

    /// Direct `cpu.x[r]` read as the C code performs it in the TBZ and
    /// register-branch arms. r == 31 reads the word just past `x`, which
    /// in Cpu's layout is `sp` (src/tl.h:61; interp.c:155, 162, 167, 174).
    /// Deliberately *not* get_reg(): no XZR special case, no truncation.
    fn direct_x(&self, r: u32) -> u64 {
        debug_assert!(r < 32);
        if r == 31 {
            self.sp
        } else {
            self.x[r as usize]
        }
    }
}

/// src/tl.h:35 `sext(v, bits)`: sign-extend the low `bits` of `v`.
pub fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        v as i64
    } else if bits == 0 {
        0 // C would shift by -1 (UB); no call site passes 0
    } else {
        let m = 1u64 << (bits - 1);
        (v ^ m).wrapping_sub(m) as i64
    }
}

#[cfg(not(test))]
extern "C" {
    /// src/memory.c:181 `strip_pac_impl`, via the inline wrapper declared
    /// at src/tl.h:56-58: strip bits 63..48, keep the original value when
    /// the stripped address is not inside a guest region.
    fn strip_pac_impl(a: u64) -> u64;
}

#[cfg(test)]
fn strip_pac_impl(a: u64) -> u64 {
    // Test stand-in for memory.c:181. The real impl keep-or-strip decision
    // needs in_regions() guest state; the mask is its first half.
    a & 0x0000_FFFF_FFFF_FFFF
}

/// src/tl.h:58 `strip_pac(a)`.
#[allow(unused_unsafe)] // test stand-in below is a safe fn; the extern decl is not
pub fn strip_pac(a: u64) -> u64 {
    unsafe { strip_pac_impl(a) }
}

/// Decoded form of every instruction this slice owns. Immediate fields are
/// byte offsets (already shifted left by 2), matching the C `imm` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchInsn {
    /// interp.c:134-138, bit31 = 0.
    B { imm: i64 },
    /// interp.c:134-138, bit31 = 1 (writes LR := pc+4).
    BL { imm: i64 },
    /// interp.c:140-143.
    BCond { imm: i64, cond: u32 },
    /// interp.c:145-150. `nz` is bit24: false = CBZ, true = CBNZ.
    CBZ { sf: bool, nz: bool, rt: u32, imm: i64 },
    /// interp.c:152-157. `nz` is bit24: false = TBZ, true = TBNZ.
    /// `bit` is the tested bit number, 0..63.
    TBZ { nz: bool, bit: u32, rt: u32, imm: i64 },
    /// interp.c:159-163: top byte 0xD7, bit22 = 0. `link` is bit21
    /// (BLRAA-family forms write LR := pc+4 before reading Rn).
    AuthD7 { rn: u32, link: bool },
    /// interp.c:164-168: top byte 0xD6 with the auth sub-mask. Rz form:
    /// bits 4..0 == 31 and bits 15..10 == 0b000010 (diversity ignored).
    AuthD6 { rn: u32, link: bool },
    /// interp.c:169-171: RETAA / RETAB (target is x30, authenticated).
    RetAuth,
    /// interp.c:173-178, encoding 0xD61F0000.
    BR { rn: u32 },
    /// interp.c:173-178, encoding 0xD63F0000 (writes LR := pc+4).
    BLR { rn: u32 },
    /// interp.c:173-178, encoding 0xD65F0000. Rn decodes too; the
    /// canonical RET has Rn = 30 (x30), Rn = 31 takes C's x30 override.
    RET { rn: u32 },
    /// interp.c:122. Not executed here: the svc slice owns emulation.
    Svc { imm16: u32 },
    /// interp.c:123. Loud exit, code 126.
    Brk { imm16: u32 },
    /// interp.c:124. Loud exit, code 126.
    Hlt { imm16: u32 },
    /// ERET (0xD69F03E0), ERETAA (0xD69F0BE0), ERETAB (0xD69F0FE0) and
    /// DRPS (0xD69F03C0). C never handles these; they fall through to
    /// `undef:` (interp.c:1154-1156) and exit 126. See header TODO.
    ExceptionReturnUndef,
}

/// Decode `insn` if it belongs to this slice, in the C's exact check
/// order (exception exits at interp.c:122-124 precede the branches at
/// 133-178; within the branch group, auth forms precede plain BR/BLR/RET).
/// Returns None for anything else — the full loop then tries later slices
/// and finally the shared `undef:` exit.
pub fn decode_branch(insn: u32) -> Option<BranchInsn> {
    // SVC / BRK / HLT (interp.c:122-124). imm16 (bits 20..5) is ignored
    // by all three, as in C: only opcode + low bits participate.
    if insn & 0xFFE0_001F == 0xD400_0001 {
        return Some(BranchInsn::Svc {
            imm16: (insn >> 5) & 0xFFFF,
        });
    }
    if insn & 0xFFE0_001F == 0xD420_0000 {
        return Some(BranchInsn::Brk {
            imm16: (insn >> 5) & 0xFFFF,
        });
    }
    if insn & 0xFFE0_001F == 0xD440_0000 {
        return Some(BranchInsn::Hlt {
            imm16: (insn >> 5) & 0xFFFF,
        });
    }

    // B / BL (interp.c:134): op bit31, imm26 << 2.
    if insn & 0x7C00_0000 == 0x1400_0000 {
        let imm = sext(u64::from(insn & 0x03FF_FFFF), 26) << 2;
        return Some(if insn >> 31 & 1 == 1 {
            BranchInsn::BL { imm }
        } else {
            BranchInsn::B { imm }
        });
    }

    // B.cond (interp.c:140): bit4 must be 0, imm19 << 2, cond in bits 3..0.
    if insn & 0xFF00_0010 == 0x5400_0000 {
        let imm = sext(u64::from((insn >> 5) & 0x7_FFFF), 19) << 2;
        return Some(BranchInsn::BCond {
            imm,
            cond: insn & 0xF,
        });
    }

    // CBZ / CBNZ (interp.c:145): sf bit31, nz bit24, imm19 << 2, Rt bits 4..0.
    if insn & 0x7F00_0000 == 0x3400_0000 || insn & 0x7F00_0000 == 0x3500_0000 {
        let imm = sext(u64::from((insn >> 5) & 0x7_FFFF), 19) << 2;
        return Some(BranchInsn::CBZ {
            sf: insn >> 31 & 1 == 1,
            nz: insn >> 24 & 1 == 1,
            rt: insn & 31,
            imm,
        });
    }

    // TBZ / TBNZ (interp.c:152): bit number is b31:b40..23, imm14 << 2.
    if insn & 0x7F00_0000 == 0x3600_0000 || insn & 0x7F00_0000 == 0x3700_0000 {
        let bit = ((insn >> 31 & 1) << 5) | ((insn >> 19) & 31);
        let imm = sext(u64::from((insn >> 5) & 0x3FFF), 14) << 2;
        return Some(BranchInsn::TBZ {
            nz: insn >> 24 & 1 == 1,
            bit,
            rt: insn & 31,
            imm,
        });
    }

    // Authenticated register branches (interp.c:159-163): top byte 0xD7,
    // bit22 = 0. Rn is read even when Rn = 0 or 31; bit21 is the link bit.
    if (insn >> 24) & 0xFF == 0xD7 && (insn >> 22) & 1 == 0 {
        return Some(BranchInsn::AuthD7 {
            rn: (insn >> 5) & 31,
            link: insn >> 21 & 1 == 1,
        });
    }

    // Authenticated register branches, second C arm (interp.c:164-168).
    // Note `rn != 0` in C excludes X0 here (unlike the D7 arm above).
    if (insn >> 24) & 0xFF == 0xD6
        && (insn >> 21) & 7 == 0
        && (insn >> 5) & 31 != 0
        && insn & 31 == 31
        && (insn >> 10) & 63 == 2
    {
        return Some(BranchInsn::AuthD6 {
            rn: (insn >> 5) & 31,
            // interp.c:166 tests bit21 for the link write, but the mask
            // above already forces bits 23..21 == 0, so this is always
            // false. Kept literal from C; see header TODO.
            link: insn >> 21 & 1 == 1,
        });
    }

    // RETAA / RETAB (interp.c:169-171).
    if insn >> 16 == 0xD65F && (insn >> 5) & 31 == 31 && insn & 31 == 31 && (insn >> 12) & 0xF == 0
    {
        return Some(BranchInsn::RetAuth);
    }

    // BR / BLR / RET (interp.c:173).
    let plain = insn & 0xFFFF_FC1F;
    if plain == 0xD61F_0000 || plain == 0xD63F_0000 || plain == 0xD65F_0000 {
        let rn = (insn >> 5) & 31;
        return Some(match plain {
            0xD61F_0000 => BranchInsn::BR { rn },
            0xD63F_0000 => BranchInsn::BLR { rn },
            _ => BranchInsn::RET { rn },
        });
    }

    // Exception returns. No C arm matches any of these (verified against
    // every mask above); in the full C loop they reach `undef:`. Decode
    // them explicitly so this slice owns their faithful exit-126 route.
    if matches!(
        insn,
        0xD69F_03E0 // ERET
            | 0xD69F_0BE0 // ERETAA
            | 0xD69F_0FE0 // ERETAB
            | 0xD69F_03C0 // DRPS
    ) {
        return Some(BranchInsn::ExceptionReturnUndef);
    }

    None
}

/// Result of attempting one instruction against this slice. Mirrors the
/// C loop's `cpu.pc = ...; continue;` (Executed), fall-through to later
/// decode arms (NotBranch), delegation (NeedsSvc: caller runs
/// svc_emulate() and continues at pc+4 unless it fails), and the C
/// `return 126` exits (Exit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchStep {
    Executed,
    NotBranch,
    NeedsSvc,
    Exit(i32),
}

/// interp.c:1154-1156 `undef:` — shared loud exit. Prints C's exact
/// diagnostic shape and yields Exit(126) without touching pc.
pub fn undef_exit(cpu: &Cpu, insn: u32, pc: u64) -> BranchStep {
    let mut msg = String::new();
    let _ = write!(
        msg,
        "tl-run: unsupported instruction {:08x} at pc={:#x} \
         (x0={:#x} x1={:#x} sp={:#x} lr={:#x} x19={:#x} x20={:#x})",
        insn,
        pc,
        cpu.x[0],
        cpu.x[1],
        cpu.sp,
        cpu.x[30],
        cpu.x[19],
        cpu.x[20],
    );
    eprintln!("{}", msg);
    BranchStep::Exit(126)
}

/// Execute `insn` if it is a branch/exception instruction of this slice,
/// mutating `cpu.pc` (and LR where the C writes it) exactly as
/// interp.c:133-178 does. `pc`/`next` are the C loop's locals
/// (interp.c:108): pc = cpu.pc at fetch, next = pc + 4.
pub fn exec_branch(cpu: &mut Cpu, insn: u32) -> BranchStep {
    let pc = cpu.pc;
    let next = pc.wrapping_add(4);
    match decode_branch(insn) {
        None => BranchStep::NotBranch,

        // interp.c:122: svc_emulate() is another slice; on success the C
        // loop continues at next, on failure it returns 126. Leave pc
        // untouched here so the caller can decide.
        Some(BranchInsn::Svc { .. }) => BranchStep::NeedsSvc,

        // interp.c:123-124.
        Some(BranchInsn::Brk { .. }) => {
            eprintln!("tl-run: BRK at pc={:#x}", pc);
            BranchStep::Exit(126)
        }
        Some(BranchInsn::Hlt { .. }) => {
            eprintln!("tl-run: HLT at pc={:#x}", pc);
            BranchStep::Exit(126)
        }

        Some(BranchInsn::ExceptionReturnUndef) => undef_exit(cpu, insn, pc),

        // interp.c:136-137. Link write (BL only) precedes the pc write;
        // B/BL targets are never PAC-stripped in C.
        Some(BranchInsn::B { imm }) => {
            cpu.pc = pc.wrapping_add(imm as u64);
            BranchStep::Executed
        }
        Some(BranchInsn::BL { imm }) => {
            cpu.x[30] = next;
            cpu.pc = pc.wrapping_add(imm as u64);
            BranchStep::Executed
        }

        // interp.c:142.
        Some(BranchInsn::BCond { imm, cond }) => {
            cpu.pc = if cpu.cond_true(cond) {
                pc.wrapping_add(imm as u64)
            } else {
                next
            };
            BranchStep::Executed
        }

        // interp.c:148-149. Operand via get_reg(rt, sf, 0): Rt=31 reads
        // XZR, sf=0 tests only the low half.
        Some(BranchInsn::CBZ { sf, nz, rt, imm }) => {
            let z = cpu.get_reg(rt, sf, false) == 0;
            let taken = if nz { !z } else { z };
            cpu.pc = if taken {
                pc.wrapping_add(imm as u64)
            } else {
                next
            };
            BranchStep::Executed
        }

        // interp.c:155-156. Direct cpu.x[rt] read (rt=31 aliases sp in
        // the C layout — see direct_x); bit is 0..63 by construction.
        Some(BranchInsn::TBZ { nz, bit, rt, imm }) => {
            let b = (cpu.direct_x(rt) >> bit) & 1 == 1;
            let taken = if nz { b } else { !b };
            cpu.pc = if taken {
                pc.wrapping_add(imm as u64)
            } else {
                next
            };
            BranchStep::Executed
        }

        // interp.c:161-162 and 166-167. Link first, *then* read Rn:
        // for a linking auth branch with Rn = x30 the target read sees
        // the just-written LR (pc+4). Diversity is ignored, as in C.
        Some(BranchInsn::AuthD7 { rn, link }) | Some(BranchInsn::AuthD6 { rn, link }) => {
            if link {
                cpu.x[30] = next;
            }
            cpu.pc = strip_pac(cpu.direct_x(rn));
            BranchStep::Executed
        }

        // interp.c:170.
        Some(BranchInsn::RetAuth) => {
            cpu.pc = strip_pac(cpu.x[30]);
            BranchStep::Executed
        }

        // interp.c:174-177. BR: target read, PAC-stripped, no link write.
        Some(BranchInsn::BR { rn }) => {
            cpu.pc = strip_pac(cpu.direct_x(rn));
            BranchStep::Executed
        }
        // interp.c:174-177. BLR: target is read *before* the link write,
        // so BLR x30 jumps to the old LR.
        Some(BranchInsn::BLR { rn }) => {
            let tgt = cpu.direct_x(rn);
            cpu.x[30] = next;
            cpu.pc = strip_pac(tgt);
            BranchStep::Executed
        }
        // interp.c:174-177. RET: C reads cpu.x[rn] first (the sp alias
        // when rn == 31), then overrides with x30 in exactly that case.
        // Canonical RET encodes Rn=30 and needs no override.
        Some(BranchInsn::RET { rn }) => {
            let mut tgt = cpu.direct_x(rn);
            if rn == 31 {
                tgt = cpu.x[30];
            }
            cpu.pc = strip_pac(tgt);
            BranchStep::Executed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu_at(pc: u64) -> Cpu {
        let mut c = Cpu::new();
        c.pc = pc;
        c
    }

    #[test]
    fn b_and_bl() {
        // B +8 (0x14000002), BL -4 (0x97FFFFFF).
        let mut c = cpu_at(0x1_0000);
        assert_eq!(exec_branch(&mut c, 0x1400_0002), BranchStep::Executed);
        assert_eq!(c.pc, 0x1_0008);
        assert_eq!(c.x[30], 0); // B does not link
        assert_eq!(exec_branch(&mut c, 0x97FF_FFFF), BranchStep::Executed);
        assert_eq!(c.x[30], 0x1_000C);
        assert_eq!(c.pc, 0x1_0004); // 0x10008 - 4
    }

    #[test]
    fn bcond_cond_code_and_al_default() {
        // B.EQ +8 with Z=0 falls through; with Z=1 taken. Cond 0xE is
        // always taken in C regardless of flags.
        let mut c = cpu_at(0x2000);
        assert_eq!(exec_branch(&mut c, 0x5400_0040), BranchStep::Executed);
        assert_eq!(c.pc, 0x2004);
        c.z = true;
        c.pc = 0x2000;
        assert_eq!(exec_branch(&mut c, 0x5400_0040), BranchStep::Executed);
        assert_eq!(c.pc, 0x2008);
        c.z = false;
        c.pc = 0x2000;
        assert_eq!(exec_branch(&mut c, 0x5400_004E), BranchStep::Executed);
        assert_eq!(c.pc, 0x2008);
        // bit4 set is not B.cond in C (mask 0xFF000010).
        assert_eq!(decode_branch(0x5400_0050), None);
    }

    #[test]
    fn cbz_cbnz_sf_and_xzr() {
        // CBZ w1, +8 (sf=0): low half zero despite high bits set.
        let mut c = cpu_at(0x3000);
        c.x[1] = 0x1_0000_0000;
        assert_eq!(exec_branch(&mut c, 0x3400_0041), BranchStep::Executed);
        assert_eq!(c.pc, 0x3008);
        // CBNZ x31 (get_reg: XZR = 0) is never taken.
        c.pc = 0x3000;
        assert_eq!(exec_branch(&mut c, 0xB500_005F), BranchStep::Executed);
        assert_eq!(c.pc, 0x3004);
    }

    #[test]
    fn tbz_tbnz_bit_field() {
        // TBZ x3, #40, +8 (0xB6400043): b31 carries bit5 of the bit number.
        // TBZ branches when the bit is *clear*, TBNZ when it is set.
        let mut c = cpu_at(0x4000);
        c.x[3] = 1u64 << 40;
        assert_eq!(exec_branch(&mut c, 0xB640_0043), BranchStep::Executed);
        assert_eq!(c.pc, 0x4004); // bit set: TBZ not taken
        c.x[3] = 0;
        c.pc = 0x4000;
        assert_eq!(exec_branch(&mut c, 0xB640_0043), BranchStep::Executed);
        assert_eq!(c.pc, 0x4008); // bit clear: TBZ taken
        c.pc = 0x4000;
        assert_eq!(exec_branch(&mut c, 0xB740_0043), BranchStep::Executed);
        assert_eq!(c.pc, 0x4004); // TBNZ x3, #40: bit clear, not taken
        c.x[3] = 1u64 << 40;
        c.pc = 0x4000;
        assert_eq!(exec_branch(&mut c, 0xB740_0043), BranchStep::Executed);
        assert_eq!(c.pc, 0x4008); // bit set: TBNZ taken
    }

    #[test]
    fn tbz_rt31_reads_sp_alias_like_c() {
        // C quirk lock-in: cpu.x[31] is sp in the Cpu layout (tl.h:61).
        // TBZ x31, #0, +8 (0x3600005F): sp bit0 set -> not taken.
        let mut c = cpu_at(0x4000);
        c.sp = 1;
        assert_eq!(exec_branch(&mut c, 0x3600_005F), BranchStep::Executed);
        assert_eq!(c.pc, 0x4004);
    }

    #[test]
    fn br_blr_ret_and_link_order() {
        let mut c = cpu_at(0x5000);
        c.x[5] = 0x6000_0000_0001_0000; // PAC bits above 48
        c.x[30] = 0x7000;
        // BLR x5: target snapshotted before LR write, PAC stripped.
        assert_eq!(exec_branch(&mut c, 0xD63F_00A0), BranchStep::Executed);
        assert_eq!(c.pc, 0x1_0000);
        assert_eq!(c.x[30], 0x5004);
        // BLR x30 jumps to the *old* LR.
        c.pc = 0x5000;
        c.x[30] = 0x9000;
        assert_eq!(exec_branch(&mut c, 0xD63F_03C0), BranchStep::Executed);
        assert_eq!(c.pc, 0x9000);
        // Canonical RET (0xD65F03C0, Rn=30) reads x30.
        c.x[30] = 0xA000;
        assert_eq!(exec_branch(&mut c, 0xD65F_03C0), BranchStep::Executed);
        assert_eq!(c.pc, 0xA000);
        // RET x31 (0xD65F03E0, Rn=31): C's override reads x30, not the
        // sp alias that the first direct read picked up.
        c.sp = 0xDEAD;
        c.x[30] = 0xA000;
        assert_eq!(exec_branch(&mut c, 0xD65F_03E0), BranchStep::Executed);
        assert_eq!(c.pc, 0xA000);
        // BR x31 (non-RET) reads the sp alias, as C does.
        c.sp = 0xB000;
        assert_eq!(exec_branch(&mut c, 0xD61F_03E0), BranchStep::Executed);
        assert_eq!(c.pc, 0xB000);
    }

    #[test]
    fn auth_link_writes_lr_before_reading_rn() {
        // BLRAA x30,... (0xD7.., bit21 set, Rn=30): C writes LR := pc+4
        // first, then reads x30 as the target. pc lands at pc+4.
        let mut c = cpu_at(0x5000);
        c.x[30] = 0x9000;
        assert_eq!(exec_branch(&mut c, 0xD73F_83C0), BranchStep::Executed);
        assert_eq!(c.x[30], 0x5004);
        assert_eq!(c.pc, 0x5004);
        // D6 auth arm (C mask): Rn=5, and link is always false there —
        // bit21 is forced 0 by the mask (interp.c:164-166 dead test).
        assert_eq!(
            decode_branch(0xD600_08BF),
            Some(BranchInsn::AuthD6 { rn: 5, link: false })
        );
        // RETAA: target is x30, PAC-stripped (test stub masks 48 bits).
        c.x[30] = 0xABCD_0000_0000_C000;
        assert_eq!(exec_branch(&mut c, 0xD65F_0BFF), BranchStep::Executed);
        assert_eq!(c.pc, 0xC000);
    }

    #[test]
    fn exceptions_and_eret_undef() {
        let mut c = cpu_at(0x6000);
        assert_eq!(decode_branch(0xD400_0001), Some(BranchInsn::Svc { imm16: 0 }));
        assert_eq!(exec_branch(&mut c, 0xD400_0001), BranchStep::NeedsSvc);
        assert_eq!(c.pc, 0x6000); // untouched: svc slice decides
        assert_eq!(exec_branch(&mut c, 0xD420_0000), BranchStep::Exit(126)); // BRK
        assert_eq!(exec_branch(&mut c, 0xD440_0000), BranchStep::Exit(126)); // HLT
        for eret in [0xD69F_03E0u32, 0xD69F_0BE0, 0xD69F_0FE0, 0xD69F_03C0]
            .iter()
            .copied()
        {
            assert_eq!(
                exec_branch(&mut c, eret),
                BranchStep::Exit(126),
                "ERET-family {:#x} must undef like C",
                eret
            );
            assert_eq!(c.pc, 0x6000);
        }
        assert_eq!(exec_branch(&mut c, 0x9100_0000), BranchStep::NotBranch); // ADD
    }
}
