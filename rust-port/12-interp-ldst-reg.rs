// Slice 12 -- GP load/store register-offset forms + load-literal forms.
//
// C sources ported (line numbers as read in TranslationLayer/src/interp.c):
//   * interp.c:5-8    get_reg / set_reg / mask_sz helpers.
//   * interp.c:766-776  load-literal block:
//         if ((insn & 0x3B000000) == 0x18000000) { opc, rt, imm19<<2 ... }
//   * interp.c:971-1009 GP load/store class block:
//         if (((insn >> 24) & 0x3F) == 0x39 || ((insn >> 24) & 0x3F) == 0x38)
//       Only its register-offset branch (interp.c:981-985) is the focus of
//       this slice; the unsigned-immediate and unscaled/pre/post branches of
//       the same block are ported too (exec_gp_ldst_38_39) so the class can
//       be wired in as one unit.  The SIMD sibling block (interp.c:778-806,
//       classes 0x3C/0x3D) is a different slice and is NOT ported here.
//   * tl.h:35 sext; tl.h:54-55 rd_mem/wr_mem; tl.h:61-62 Cpu cpu.
//     rd_mem/wr_mem bodies live in memory.c:153-177 (fault recovery inside
//     the helpers); this slice only declares/calls them, as the GP block does.
//     (The SIMD block wraps its own sigsetjmp around memcpy; the GP block
//     does not -- preserved as-is.)
//
// Behaviour is ported AS-IS, including C quirks.  The load-bearing ones:
//   Q1. Register-offset extend (`opt`, insn[15:13]) in the GP block
//       (interp.c:984) is NOT the architectural map and differs from the
//       SIMD block (interp.c:789):
//         opt 0 UXTB -> goto undef          opt 4 SXTB -> goto undef
//         opt 1 UXTH -> default: no-op      opt 5 SXTH -> default: no-op
//         opt 2 UXTW -> zero-extend 32      opt 6 SXTW -> no-op       (BUG)
//         opt 3 UXTX -> no-op               opt 7 SXTX -> SXT-from-32 (BUG)
//       i.e. 6/7 are effectively swapped vs the ARM manual (and vs SIMD),
//       UXTH/SXTH silently act as UXTX.  extend_offset_register() below
//       reproduces this exactly; do not "fix" it here.  See TODO.
//   Q2. The GP register-offset predicate does not check insn[11:10] == 0b10
//       (interp.c:975-985): `mode` is ignored for addressing.  In the
//       full C loop the 0b00 cases never reach this block anyway: the AMO
//       block (interp.c:892, class 0x38 && bit21 && insn[11:10]==0) runs
//       earlier and claims them.  Wire this slice after AMO, as in C.
//   Q3. Offset register Rm==31 reads as 0 (XZR), not SP (interp.c:983),
//       while base Rn==31 reads as SP via get_reg(rn,1,1).  Rt==31 follows
//       get_reg/set_reg use_sp=0 rules: loads discard, stores store 0.
//   Q4. Shift: addr = base + (extended_rm << (S ? size : 0)) (interp.c:985),
//       plain wrapping u64 arithmetic.  `size` is insn[31:30] (log2 bytes).
//   Q5. Load-literal opc==3 (SIMD literal / PRFM literal) -> undef
//       (interp.c:774).  Only opc 0 (LDR Wt,4B), 1 (LDR Xt,8B) and
//       2 (LDRSW, sext32->Xt) are implemented.
//   Q6. In the full 0x38/0x39 block, PRFM-shaped unsigned encodings
//       (class 0x39, opc==3, size==3) -> undef before any transfer
//       (interp.c:992).  The store branch's `if (opc != 0) goto undef`
//       (interp.c:1001) is dead (opc!=0 already means load) but kept.
//       Sign-extended W loads (opc==3) write Rt twice in C (interp.c:998
//       then 999); the second write is idempotent and kept for fidelity.
//   Q7. Full-block fallthrough: class 0x39 with bit21==1 is neither the
//       unsigned form (checked `&& !bit21`, interp.c:979) nor register
//       form (requires class 0x38), so C decodes it as unscaled/pre/post
//       -- yet writeback is suppressed (`!is_unsigned`, interp.c:1004).
//       Preserved in exec_gp_ldst_38_39; register form unaffected.
//   Q8. Pre/post writeback (full block only, never register form) happens
//       after the transfer, so Rn==Rt overwrites the loaded value
//       (interp.c:1004-1007), matching C statement order.
//
// TODO (integrator, not this slice):
//   * Replace the local Cpu/sext/get_reg/set_reg/extern decls below with the
//     single shared definitions once slices are merged into one crate.
//   * Dispatch order in run_interp must match C: load-literal at its
//     interp.c:766 position (before SIMD ld/st 0x3C/0x3D at :778); the
//     GP 0x38/0x39 block at :971, i.e. AFTER atomics/AMO (:814-970) --
//     see Q2.  Map LdStOutcome::Undef to the C `undef:` label (diagnostic
//     + return 126), Handled to `cpu.pc = next; continue;` (executors here
//     deliberately do not advance pc), NotMatched to fall through.
//   * Decide upstream whether to fix Q1 (opt 1/5 default no-op, 6/7 swap)
//     in C first; keep Rust and C in lock-step either way.
//   * PRFM (unsigned opc==3/size==3, Q6; literal opc==3, Q5) and the SIMD
//     0x3C/0x3D register-offset form (interp.c:785-791, whose opt map is
//     the correct 2=UXTW 3=UXTX 6=SXTW 7=SXTX, default undef) need their
//     own slices if ever implemented.
//
// Standalone by design: std only, no crates, own `extern "C"` decls for
// rd_mem/wr_mem.  Compiles as a library crate on its own (2021 edition).

/// Guest CPU state.  Mirrors `Cpu` in tl.h:61-62 (`x[31], sp, pc, N,Z,C,V,
/// v[32][2]`); field names follow Rust convention (`v_regs` for C `v`,
/// since `v` here is the overflow flag).
#[repr(C)]
#[derive(Debug, Clone, Default)]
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
    /// interp.c:5 `get_reg`: r==31 is SP if `use_sp`, else XZR (0);
    /// otherwise X[r], truncated to 32 bits when `sf` is false.
    /// `r` is a 5-bit field in C; out-of-range reads return 0 instead of
    /// indexing past x[30] (unreachable from decoded instructions).
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        match r {
            31 => {
                if use_sp {
                    self.sp
                } else {
                    0
                }
            }
            0..=30 => {
                let v = self.x[r as usize];
                if sf {
                    v
                } else {
                    v & 0xFFFF_FFFF
                }
            }
            _ => 0,
        }
    }

    /// interp.c:6 `set_reg`: r==31 writes SP only if `use_sp`, otherwise
    /// discards; otherwise X[r] = sf ? v : (u32)v.
    pub fn set_reg(&mut self, r: u32, sf: bool, use_sp: bool, val: u64) {
        match r {
            31 => {
                if use_sp {
                    self.sp = val;
                }
            }
            0..=30 => {
                self.x[r as usize] = if sf { val } else { val & 0xFFFF_FFFF };
            }
            _ => {}
        }
    }
}

/// Free-function spellings of the C helpers, for callers ported literally.
pub fn get_reg(cpu: &Cpu, r: u32, sf: bool, use_sp: bool) -> u64 {
    cpu.get_reg(r, sf, use_sp)
}

/// See [`Cpu::set_reg`].
pub fn set_reg(cpu: &mut Cpu, r: u32, sf: bool, use_sp: bool, val: u64) {
    cpu.set_reg(r, sf, use_sp, val);
}

/// interp.c:7 `mask_sz`.
pub fn mask_sz(sf: bool) -> u64 {
    if sf {
        u64::MAX
    } else {
        0xFFFF_FFFF
    }
}

/// tl.h:35 `sext`: sign-extend the low `bits` of `v` to i64.
/// bits==0 never occurs in the ported blocks (sizes are >= 8).
pub fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        v as i64
    } else if bits == 0 {
        0
    } else {
        ((v << (64 - bits)) as i64) >> (64 - bits)
    }
}

extern "C" {
    // tl.h:54-55; bodies in memory.c:153-177. `size` is a C int (1,2,4,8).
    fn rd_mem(addr: u64, size: i32) -> u64;
    fn wr_mem(addr: u64, v: u64, size: i32);
}

/// Guest-memory read via the C helper (fault handling stays in memory.c).
fn guest_rd(addr: u64, bytes: u32) -> u64 {
    // SAFETY: same contract as the C call sites: `bytes` is 1, 2, 4 or 8.
    unsafe { rd_mem(addr, bytes as i32) }
}

/// Guest-memory write via the C helper (truncates `v` to `bytes` there).
fn guest_wr(addr: u64, v: u64, bytes: u32) {
    // SAFETY: same contract as the C call sites: `bytes` is 1, 2, 4 or 8.
    unsafe { wr_mem(addr, v, bytes as i32) }
}

/// Result of attempting one instruction in this slice.  Mirrors the C
/// block endings: `Handled` = `cpu.pc = next; continue;`, `Undef` =
/// `goto undef;`, `NotMatched` = the block's `if` did not fire and the
/// next decode block should be tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LdStOutcome {
    Handled,
    NotMatched,
    Undef,
}

// ---------------------------------------------------------------------------
// Register-offset extension (interp.c:984) -- quirks Q1/Q4.
// ---------------------------------------------------------------------------

/// Extend the offset register Rm exactly as the GP 0x38 block does
/// (interp.c:984):
///
/// ```text
/// opt 0 (UXTB) -> None        // C: goto undef
/// opt 1 (UXTH) -> raw         // C: default: break     (quirk Q1)
/// opt 2 (UXTW) -> raw as u32  // C: case 2: (uint32_t)rv
/// opt 3 (UXTX) -> raw         // C: case 3: break
/// opt 4 (SXTB) -> None        // C: goto undef
/// opt 5 (SXTH) -> raw         // C: default: break     (quirk Q1)
/// opt 6 (SXTW) -> raw         // C: case 6: break      (quirk Q1, bug)
/// opt 7 (SXTX) -> sext32(raw) // C: case 7: (int32_t)rv (quirk Q1, bug)
/// ```
///
/// `None` corresponds to the C `goto undef`.  Compare the SIMD sibling
/// (interp.c:789), which maps 6/7 architecturally and undefs the default.
pub fn extend_offset_register(raw: u64, opt: u32) -> Option<u64> {
    match opt & 7 {
        2 => Some(raw as u32 as u64), // UXTW
        7 => Some(sext(raw as u32 as u64, 32) as u64), // C quirk: SXTX acts as SXTW from 32
        0 | 4 => None,                // UXTB / SXTB: C goto undef
        _ => Some(raw),               // 1,3,5,6 and C's default: plain 64-bit value
    }
}

/// Shift applied to the extended offset register: `S ? size : 0`
/// (interp.c:985, `size` = insn[31:30]).
pub fn register_offset_shift(size: u32, s: bool) -> u32 {
    if s {
        size & 3
    } else {
        0
    }
}

/// Decoded GP load/store register-offset form (interp.c:981-985).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpLdStRegOffset {
    /// insn[31:30]; access size is `1 << size` bytes.
    pub size: u32,
    /// insn[23:22]; 0=store, 1=load, 2=load-sext64, 3=load-sext32-to-W.
    pub opc: u32,
    /// insn[20:16]; offset register (31 reads as 0, quirk Q3).
    pub rm: u32,
    /// insn[15:13]; extend type, see [`extend_offset_register`].
    pub opt: u32,
    /// insn[12]; shift-by-size flag.
    pub s: bool,
    /// insn[11:10]; carried for inspection only -- C ignores it here (Q2).
    pub mode_bits: u32,
    /// insn[9:5]; base register (31 = SP).
    pub rn: u32,
    /// insn[4:0]; transfer register (31 = XZR).
    pub rt: u32,
}

/// The C predicate (interp.c:975): bit21 set and class 0x38 (bit24 clear;
/// bit25 is already 0 given the enclosing 0x38/0x39 match).  Deliberately
/// does NOT require insn[11:10]==0b10 (quirk Q2) and does not exclude the
/// encodings the earlier AMO block claims in the full C loop -- dispatch
/// order handles that.
pub fn is_gp_ldst_reg_offset(insn: u32) -> bool {
    ((insn >> 24) & 0x3F) == 0x38 && ((insn >> 21) & 1) == 1
}

/// Insns an integrator placed at the C interp.c:892 position would claim
/// before this block: class 0x38, bit21, insn[11:10]==0.  Provided so the
/// merged loop can reproduce C precedence explicitly if it prefers guards
/// over ordering.
pub fn preempted_by_earlier_amo(insn: u32) -> bool {
    ((insn >> 24) & 0x3F) == 0x38 && ((insn >> 21) & 1) == 1 && ((insn >> 10) & 3) == 0
}

/// Decode the register-offset fields (interp.c:981-983).  None when the
/// C predicate does not fire.
pub fn decode_gp_ldst_reg_offset(insn: u32) -> Option<GpLdStRegOffset> {
    if !is_gp_ldst_reg_offset(insn) {
        return None;
    }
    Some(GpLdStRegOffset {
        size: (insn >> 30) & 3,
        opc: (insn >> 22) & 3,
        rm: (insn >> 16) & 31,
        opt: (insn >> 13) & 7,
        s: ((insn >> 12) & 1) == 1,
        mode_bits: (insn >> 10) & 3,
        rn: (insn >> 5) & 31,
        rt: insn & 31,
    })
}

/// Effective address for a register-offset decode: base (Rn31 = SP) plus
/// the extended Rm (Rm31 = 0) shifted by `size` if S (interp.c:983-985).
/// None iff the extend type is one of the C `goto undef` cases (Q1).
pub fn gp_ldst_reg_offset_address(cpu: &Cpu, d: &GpLdStRegOffset) -> Option<u64> {
    let raw = if d.rm == 31 {
        0 // quirk Q3: XZR, never SP, and cpu.x[31] does not exist
    } else {
        cpu.x[d.rm as usize]
    };
    let extended = extend_offset_register(raw, d.opt)?;
    let base = cpu.get_reg(d.rn, true, true);
    let shift = register_offset_shift(d.size, d.s);
    Some(base.wrapping_add(extended.wrapping_shl(shift)))
}

// ---------------------------------------------------------------------------
// Load literal (interp.c:766-776) -- quirk Q5.
// ---------------------------------------------------------------------------

/// Decoded load-literal (interp.c:768-770).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadLiteral {
    /// insn[31:30]; 0=LDR Wt (4B), 1=LDR Xt (8B), 2=LDRSW (sext32->Xt),
    /// 3=undef in C (quirk Q5).
    pub opc: u32,
    /// insn[4:0].
    pub rt: u32,
    /// sign-extended insn[23:5] << 2 (bytes from `pc`).
    pub imm: i64,
    /// pc + imm (wrapping).
    pub addr: u64,
}

/// The C match (interp.c:767): `(insn & 0x3B000000) == 0x18000000`.
pub fn is_load_literal(insn: u32) -> bool {
    insn & 0x3B00_0000 == 0x1800_0000
}

/// Decode fields exactly as interp.c:768-770; `pc` is the address of the
/// instruction itself (C's local `pc`).
pub fn decode_load_literal(insn: u32, pc: u64) -> Option<LoadLiteral> {
    if !is_load_literal(insn) {
        return None;
    }
    let imm = sext(((insn >> 5) & 0x7FF_FFFF) as u64, 19) << 2;
    Some(LoadLiteral {
        opc: (insn >> 30) & 3,
        rt: insn & 31,
        imm,
        addr: pc.wrapping_add(imm as u64),
    })
}

/// Execute a load-literal insn (interp.c:771-775).  `pc` is the insn's own
/// address.  Does not advance cpu.pc.  opc==3 is Undef (quirk Q5); Rt==31
/// discards via set_reg(use_sp=false).
pub fn exec_load_literal(cpu: &mut Cpu, insn: u32, pc: u64) -> LdStOutcome {
    let Some(d) = decode_load_literal(insn, pc) else {
        return LdStOutcome::NotMatched;
    };
    match d.opc {
        0 => cpu.set_reg(d.rt, false, false, guest_rd(d.addr, 4)),
        1 => cpu.set_reg(d.rt, true, false, guest_rd(d.addr, 8)),
        2 => cpu.set_reg(d.rt, true, false, sext(guest_rd(d.addr, 4) as u32 as u64, 32) as u64),
        _ => return LdStOutcome::Undef, // opc==3: C goto undef (Q5)
    }
    LdStOutcome::Handled
}

// ---------------------------------------------------------------------------
// Shared GP load/store tail (interp.c:990-1003) and the 0x38/0x39 block.
// ---------------------------------------------------------------------------

/// The transfer tail of the GP block (interp.c:990-1003), shared by the
/// register-offset form and the rest of the class.
///
/// `prfm_guard` is the C condition at interp.c:992
/// (`((insn>>24)&3)==1 && opc==3 && size==3`); callers compute it from the
/// raw insn.  It is always false for the register-offset form (class
/// 0x38), so PRFM can never fire there -- as in C.
///
/// Load/store split (interp.c:990): opc!=0 loads (1=plain, 2=sext-to-64,
/// 3=sext-to-W); opc==0 stores X[r] truncated by wr_mem to `1<<size`
/// bytes.  Sign handling (interp.c:995-999) is reproduced literally,
/// including the redundant second set_reg for opc==3 (quirk Q6).
fn finish_gp_load_store(
    cpu: &mut Cpu,
    addr: u64,
    size: u32,
    opc: u32,
    rt: u32,
    prfm_guard: bool,
) -> LdStOutcome {
    let bytes: u32 = 1 << (size & 3); // interp.c:990 `sz=1<<size`
    let is_load = opc != 0;
    let sign64 = opc == 2;
    let sign32 = opc == 3;

    if prfm_guard {
        return LdStOutcome::Undef; // interp.c:992 PRFM: C goto undef (Q6)
    }

    if is_load {
        let mut v = guest_rd(addr, bytes);
        if sign64 {
            v = sext(v, bytes * 8) as u64;
        } else if sign32 && bytes < 4 {
            v = sext(v, bytes * 8) as u64;
        } else if sign32 {
            v = sext(v as u32 as u64, 32) as u64;
        }
        if opc == 3 {
            cpu.set_reg(rt, false, false, v);
        } else {
            cpu.set_reg(rt, true, false, v);
        }
        if sign32 {
            // interp.c:999: C repeats the W write; idempotent, kept (Q6).
            cpu.set_reg(rt, false, false, v);
        }
    } else {
        if opc != 0 {
            // interp.c:1001 -- dead in C (opc!=0 took the load branch);
            // kept so the structure mirrors the source (quirk Q6).
            return LdStOutcome::Undef;
        }
        let v = cpu.get_reg(rt, true, false); // full Xt; wr_mem truncates
        guest_wr(addr, v, bytes);
    }
    LdStOutcome::Handled
}

/// Execute a GP load/store register-offset instruction
/// (interp.c:981-985 address, :990-1003 transfer; no writeback ever).
///
/// Returns NotMatched if the C predicate (bit21, class 0x38) does not fire,
/// Undef for extend types 0/4 (quirk Q1), else Handled.  Does not advance
/// cpu.pc.  NOTE: in the full C loop the AMO block claims class-0x38
/// insns with insn[11:10]==0 before this block (quirk Q2); dispatchers
/// must preserve that order or consult [`preempted_by_earlier_amo`].
pub fn exec_gp_ldst_reg_offset(cpu: &mut Cpu, insn: u32) -> LdStOutcome {
    let Some(d) = decode_gp_ldst_reg_offset(insn) else {
        return LdStOutcome::NotMatched;
    };
    let Some(addr) = gp_ldst_reg_offset_address(cpu, &d) else {
        return LdStOutcome::Undef;
    };
    // PRFM guard (interp.c:992) needs class bit24==1; register form is
    // class 0x38, so it can never fire -- pass false, as C ordering does.
    finish_gp_load_store(cpu, addr, d.size, d.opc, d.rt, false)
}

/// Decoded common fields of the whole 0x38/0x39 GP block (interp.c:973-977).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpLdSt38_39 {
    /// insn[31:30].
    pub size: u32,
    /// insn[23:22].
    pub opc: u32,
    /// C's `is_unsigned` (interp.c:974): class bit24 set (0x39).  The true
    /// unsigned-immediate form additionally requires bit21==0 (interp.c:979).
    pub is_unsigned_class: bool,
    /// Register-offset form (interp.c:975); see quirk Q2.
    pub is_reg_offset: bool,
    /// insn[11:10]; addressing mode for the unscaled/pre/post path only.
    pub mode: u32,
    /// insn[9:5].
    pub rn: u32,
    /// insn[4:0].
    pub rt: u32,
}

/// The enclosing C match (interp.c:972): bits[29:24] == 0x38 or 0x39.
pub fn is_gp_ldst_38_39(insn: u32) -> bool {
    matches!((insn >> 24) & 0x3F, 0x38 | 0x39)
}

/// Decode the common fields; None outside the class.
pub fn decode_gp_ldst_38_39(insn: u32) -> Option<GpLdSt38_39> {
    if !is_gp_ldst_38_39(insn) {
        return None;
    }
    Some(GpLdSt38_39 {
        size: (insn >> 30) & 3,
        opc: (insn >> 22) & 3,
        is_unsigned_class: ((insn >> 24) & 3) == 1,
        is_reg_offset: ((insn >> 21) & 1) == 1 && ((insn >> 24) & 3) == 0,
        mode: (insn >> 10) & 3,
        rn: (insn >> 5) & 31,
        rt: insn & 31,
    })
}

/// Execute the entire GP 0x38/0x39 block (interp.c:971-1009): unsigned
/// immediate, register-offset (delegated to [`exec_gp_ldst_reg_offset`]),
/// and unscaled/pre/post-index -- including the class-0x39/bit21
/// fallthrough and writeback quirks Q6/Q7/Q8.  Does not advance cpu.pc.
///
/// Same dispatch-order caveat as [`exec_gp_ldst_reg_offset`] re AMO (Q2).
pub fn exec_gp_ldst_38_39(cpu: &mut Cpu, insn: u32) -> LdStOutcome {
    let Some(d) = decode_gp_ldst_38_39(insn) else {
        return LdStOutcome::NotMatched;
    };
    if d.is_reg_offset {
        return exec_gp_ldst_reg_offset(cpu, insn);
    }

    let base = cpu.get_reg(d.rn, true, true);
    let mut off: i64 = 0;
    let addr = if d.is_unsigned_class && ((insn >> 21) & 1) == 0 {
        // interp.c:980: imm12 scaled by size.
        let imm12 = (insn >> 10) & 0xFFF;
        base.wrapping_add((imm12 as u64).wrapping_shl(d.size))
    } else {
        // interp.c:987-988: unscaled/post/pre -- also the fallthrough for
        // class 0x39 with bit21 set (quirk Q7).  Post-index (mode 1)
        // accesses the base; modes 0/2/3 access base+off.
        off = sext(((insn >> 12) & 0x1FF) as u64, 9);
        if d.mode == 1 {
            base
        } else {
            base.wrapping_add(off as u64)
        }
    };

    let prfm_guard = ((insn >> 24) & 3) == 1 && d.opc == 3 && d.size == 3;
    match finish_gp_load_store(cpu, addr, d.size, d.opc, d.rt, prfm_guard) {
        LdStOutcome::Handled => {}
        other => return other, // C goto undef jumps past writeback too
    }

    // interp.c:1004-1007: writeback only on the non-unsigned, non-register
    // path (register form returned above).  Runs after the transfer, so
    // Rn==Rt overwrites a just-loaded value (Q8).  Class-0x39 fallthrough
    // (Q7) suppresses this via is_unsigned_class, exactly as C.
    if !d.is_unsigned_class && (d.mode == 1 || d.mode == 3) {
        cpu.set_reg(d.rn, true, true, base.wrapping_add(off as u64));
    }
    LdStOutcome::Handled
}
