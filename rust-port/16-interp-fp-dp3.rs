// Ported from C sources:
//   TranslationLayer/src/interp.c:55-58   (gv_s/gv_d/sv_s/sv_d helpers)
//   TranslationLayer/src/interp.c:1029-1046 (scalar FP DP3: FMADD/FMSUB/FNMADD/FNMSUB)
//   TranslationLayer/src/tl.h:61-62       (Cpu layout, mirrored locally below)
// TODO: integrate into run_interp dispatch (fetch/trace/pc-next, undef trap,
//       translation of the shared `_Thread_local Cpu cpu`, and deduplication
//       of the locally defined Cpu/helpers with the earlier slices' shared
//       definitions). FP exception flags are ignored, as in C; `type > 1`
//       (e.g. half-precision encodings) stays Undef, as in C.

/// Local mirror of the C `Cpu` struct (`tl.h:61`). Layout-compatible via
/// `#[repr(C)]`; replace with the shared definition when integrating.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    /// Overflow flag; spelled `V` in C, where `v` is the vector register file.
    pub v_flag: bool,
    pub v: [[u64; 2]; 32],
}

impl Cpu {
    /// `gv_s`: low 32 bits of the low word of vector register `r`, as `f32`.
    pub fn gv_s(&self, r: u32) -> f32 {
        f32::from_bits(self.v[(r & 31) as usize][0] as u32)
    }

    /// `gv_d`: low word of vector register `r`, as `f64`.
    pub fn gv_d(&self, r: u32) -> f64 {
        f64::from_bits(self.v[(r & 31) as usize][0])
    }

    /// `sv_s`: store `f` in the low word of vector register `r`; zero the rest.
    pub fn sv_s(&mut self, r: u32, f: f32) {
        let r = (r & 31) as usize;
        self.v[r][0] = f.to_bits() as u64;
        self.v[r][1] = 0;
    }

    /// `sv_d`: store `d` in the low word of vector register `r`; zero the high word.
    pub fn sv_d(&mut self, r: u32, d: f64) {
        let r = (r & 31) as usize;
        self.v[r][0] = d.to_bits();
        self.v[r][1] = 0;
    }
}

// `fmaf`/`fma` from libm/System, exactly as called by the C code.
extern "C" {
    fn fmaf(a: f32, b: f32, c: f32) -> f32;
    fn fma(a: f64, b: f64, c: f64) -> f64;
}

/// The fused operation selected by `o1` (bit 21) and `o2` (bit 15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fp3Op {
    /// `o1 = 0, o2 = 0`: `a * b + c`
    Fmadd,
    /// `o1 = 0, o2 = 1`: `a * b - c`
    Fmsub,
    /// `o1 = 1, o2 = 0`: `-(a * b) + c`
    Fnmadd,
    /// `o1 = 1, o2 = 1`: `-(a * b) - c`
    Fnmsub,
}

impl Fp3Op {
    pub const fn from_o1_o2(o1: bool, o2: bool) -> Self {
        match (o1, o2) {
            (false, false) => Fp3Op::Fmadd,
            (false, true) => Fp3Op::Fmsub,
            (true, false) => Fp3Op::Fnmadd,
            (true, true) => Fp3Op::Fnmsub,
        }
    }
}

/// Element type from the `type` bits (23-22): `0` single, `1` double.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fp3Type {
    Single,
    Double,
}

/// A decoded FP three-source (DP3) instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fp3Decoded {
    pub op: Fp3Op,
    pub ty: Fp3Type,
    /// Bit 21, as in C.
    pub o1: bool,
    /// Bit 15, as in C.
    pub o2: bool,
    /// Bits 20-16.
    pub rm: u32,
    /// Bits 14-10 (the addend register).
    pub ra: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Decoding matched an FP DP3 encoding whose `type` bits the C code rejects
/// (`goto undef`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fp3Error {
    Undef,
}

/// Outcome of attempting one FP DP3 instruction against the interpreter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fp3Outcome {
    /// Top byte is not `0x1F`; the instruction belongs to another slice.
    NotMatching,
    /// Executed; `cpu.pc` has advanced by 4.
    Executed,
    /// Matched the encoding but `type > 1`; C takes `goto undef` untouched.
    Undef,
}

/// Detection exactly as in C: `((insn >> 24) & 0xFF) == 0x1F`.
pub const fn is_fp_dp3(insn: u32) -> bool {
    ((insn >> 24) & 0xFF) == 0x1F
}

/// Decode an FP DP3 instruction.
///
/// `Ok(None)` if `insn` is not an FP DP3 encoding, `Err(Undef)` if it is one
/// but its `type` bits exceed 1 (the C `goto undef` case).
pub fn decode_fp_dp3(insn: u32) -> Result<Option<Fp3Decoded>, Fp3Error> {
    if !is_fp_dp3(insn) {
        return Ok(None);
    }
    let ty = match (insn >> 22) & 3 {
        0 => Fp3Type::Single,
        1 => Fp3Type::Double,
        _ => return Err(Fp3Error::Undef),
    };
    let o1 = ((insn >> 21) & 1) != 0;
    let o2 = ((insn >> 15) & 1) != 0;
    Ok(Some(Fp3Decoded {
        op: Fp3Op::from_o1_o2(o1, o2),
        ty,
        o1,
        o2,
        rm: (insn >> 16) & 31,
        ra: (insn >> 10) & 31,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    }))
}

/// Single-precision evaluation, mirroring the C branch shapes exactly
/// (negation of the addend before the call, or of the whole result).
pub fn eval_fp_dp3_f32(op: Fp3Op, a: f32, b: f32, c: f32) -> f32 {
    match op {
        Fp3Op::Fmadd => unsafe { fmaf(a, b, c) },
        Fp3Op::Fmsub => unsafe { fmaf(a, b, -c) },
        Fp3Op::Fnmadd => -unsafe { fmaf(a, b, -c) },
        Fp3Op::Fnmsub => -unsafe { fmaf(a, b, c) },
    }
}

/// Double-precision evaluation, mirroring the C branch shapes exactly.
pub fn eval_fp_dp3_f64(op: Fp3Op, a: f64, b: f64, c: f64) -> f64 {
    match op {
        Fp3Op::Fmadd => unsafe { fma(a, b, c) },
        Fp3Op::Fmsub => unsafe { fma(a, b, -c) },
        Fp3Op::Fnmadd => -unsafe { fma(a, b, -c) },
        Fp3Op::Fnmsub => -unsafe { fma(a, b, c) },
    }
}

/// Execute an already-decoded FP DP3 instruction: read `rn`/`rm`/`ra` into
/// locals first (so `rd` may alias a source, as in C), write `rd`, then set
/// `pc = pc + 4` (wrapping, as C's `uint64_t` arithmetic).
pub fn execute_decoded_fp_dp3(cpu: &mut Cpu, decoded: &Fp3Decoded) -> Fp3Outcome {
    let next = cpu.pc.wrapping_add(4);
    match decoded.ty {
        Fp3Type::Single => {
            let a = cpu.gv_s(decoded.rn);
            let b = cpu.gv_s(decoded.rm);
            let c = cpu.gv_s(decoded.ra);
            let r = eval_fp_dp3_f32(decoded.op, a, b, c);
            cpu.sv_s(decoded.rd, r);
        }
        Fp3Type::Double => {
            let a = cpu.gv_d(decoded.rn);
            let b = cpu.gv_d(decoded.rm);
            let c = cpu.gv_d(decoded.ra);
            let r = eval_fp_dp3_f64(decoded.op, a, b, c);
            cpu.sv_d(decoded.rd, r);
        }
    }
    cpu.pc = next;
    Fp3Outcome::Executed
}

/// Decode and, if this is an FP DP3 instruction, execute it. The `Undef`
/// case leaves `cpu` completely untouched, as in C.
pub fn execute_fp_dp3(cpu: &mut Cpu, insn: u32) -> Fp3Outcome {
    match decode_fp_dp3(insn) {
        Ok(None) => Fp3Outcome::NotMatching,
        Err(Fp3Error::Undef) => Fp3Outcome::Undef,
        Ok(Some(decoded)) => execute_decoded_fp_dp3(cpu, &decoded),
    }
}
