//! Slice 31 — ASIMD `TBL`/`TBX` and `AESE`/`AESD`/`AESMC`/`AESIMC`.
//!
//! Specs ported:
//! - `agents-next/11-simd-tbl.md` — ASIMD `TBL`/`TBX`, 1–4 table registers,
//!   guarded by `(insn & 0xBFE08C00) == 0x0E000000` (§1, §4 sketch).
//! - `agents-next/17-simd-aes.md` — `AESE`/`AESD`/`AESMC`/`AESIMC`, `.16B`
//!   only, guarded by `(insn & 0xFFFE0C00) == 0x4E280800` with the
//!   bits 16–12 opcode range check 4..=7 (§2, §4 sketch, Appendix A tables).
//!
//! C sources ported (where present):
//! - `src/interp.c:30-40` — `get_v128` / `set_v128` / `get_elem` /
//!   `set_elem` lane helpers, reproduced locally below (lane 0 = low bits).
//! - `src/tl.h:61` — `Cpu` layout, reproduced locally as [`Cpu`].
//! - Neither instruction family exists in `src/interp.c` yet (both specs
//!   describe them as currently falling through to `undef:`); the decoder
//!   blocks below follow the §4 sketches of the two specs.
//!
//! TODOs (verify before changing behaviour — spec semantics are preserved
//! as written, quirks included):
//! - Integrate into `run_interp` dispatch and deduplicate the local
//!   [`Cpu`] and lane helpers with the shared definitions from the other
//!   slices. In C placement: `TBL`/`TBX` between `EXT` and `ZIP/UZP/TRN`
//!   (spec 11 §4); AES immediately before the `((insn >> 10) & 3) == 2`
//!   ASIMD arm, after the three-different block (spec 17 §4). The masks
//!   are exact and disjoint, so relative order does not affect decoding.
//! - On [`NeonTblAesOutcome::Undef`] the C code jumps to its `undef:`
//!   label (diagnostic + exit 126). This slice leaves CPU state
//!   (including `pc`) untouched and only reports the outcome, as in C
//!   the register write and `pc` advance happen after decoding; the
//!   integrator must reproduce the `undef:` behaviour. Words matching
//!   neither mask report [`NeonTblAesOutcome::NotMatching`] so existing
//!   handlers (three-different, `EXT`) keep claiming them (spec 11 §3,
//!   §5 N3/N4).
//! - `pc` is advanced by `wrapping_add(4)`, mirroring the C loop's
//!   `next = pc + 4` for `uint64_t`. If the integrator already computed
//!   `next`, adapt the `execute_*` functions to take it instead.
//! - Spec 17 §4 also requires flipping the sysctl probe
//!   `hw.optional.arm.FEAT_AES` to `1` in the same change as the decoder
//!   (and *not* `hw.optional.armv8_crypto`). That lives outside this
//!   file and is not done here.
//! - Spec 17 §5 host AES-NI fast path (`AESENCLAST`/`AESDECLAST` with a
//!   zeroed key for `AESE`/`AESD`, `_mm_aesimc_si128` for `AESIMC`;
//!   `AESMC` has no x86 instruction) is optional v2 and is not ported;
//!   the scalar S-box implementation is the normative v1.
//! - SVE/SVE2 `TBL`/`TBX` and SVE AES forms stay `undef` (spec 11 §6,
//!   spec 17 §7); no SVE is advertised.
//! - `TBL`/`TBX` with `Q == 0` zero the high 64 bits of `Rd`, following
//!   tl's existing ASIMD convention for `EXT`/`ZIP`/three-same (spec 11
//!   §2.5), even for `TBX`: "unchanged" applies only within the low
//!   `datasize` bytes.
//! - AES is not constant-time (table lookups); the spec accepts this for
//!   an interpreter that already exposes every guest byte (spec 17 §7).

/// Local mirror of the C `Cpu` struct (`src/tl.h:61`). Layout-compatible
/// via `#[repr(C)]`; replace with the shared definition when integrating.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// C `N` flag.
    pub n: bool,
    /// C `Z` flag.
    pub z: bool,
    /// C `C` flag.
    pub c: bool,
    /// Overflow flag; spelled `V` in C, where `v` is the vector register file.
    pub v_flag: bool,
    /// C `v`: SIMD registers as two little-endian `u64` limbs (lane 0 low).
    pub v: [[u64; 2]; 32],
}

/// Port of `get_v128` (`src/interp.c:30`): register `r` (`r & 31` is the
/// caller's encoding guarantee; bits above 4 are masked as in the
/// decoder fields) as a `u128`, lane 0 = low byte.
pub fn get_v128(cpu: &Cpu, r: u32) -> u128 {
    let regs = cpu.v[(r & 31) as usize];
    (regs[0] as u128) | ((regs[1] as u128) << 64)
}

/// Port of `set_v128` (`src/interp.c:31`): store `value` into register
/// `r`, lane 0 = low byte.
pub fn set_v128(cpu: &mut Cpu, r: u32, value: u128) {
    let r_idx = (r & 31) as usize;
    cpu.v[r_idx][0] = value as u64;
    cpu.v[r_idx][1] = (value >> 64) as u64;
}

/// Port of `get_elem` (`src/interp.c:32-35`): element `idx` of byte size
/// `esz` (1, 2, 4 or 8) from `value`. Out-of-range shifts read as 0, as
/// in C.
pub fn get_elem(value: u128, idx: u32, esz: u32) -> u64 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return 0;
    }
    let mask: u64 = if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    };
    ((value >> sh) as u64) & mask
}

/// Port of `set_elem` (`src/interp.c:36-40`): write `val` (truncated to
/// `esz` bytes) into element `idx`. In C a shift of 128 or more is
/// undefined behaviour; here the value is returned unchanged instead of
/// panicking — this only affects out-of-contract calls.
pub fn set_elem(value: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return value;
    }
    let mask: u64 = if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    };
    let elem_mask = (mask as u128) << sh;
    (value & !elem_mask) | (((val & mask) as u128) << sh)
}

/// Snapshot of register `r` as 16 bytes (byte 0 = lane 0), read through
/// [`get_elem`] with `esz = 1`.
fn snapshot_bytes(cpu: &Cpu, r: u32) -> [u8; 16] {
    let value = get_v128(cpu, r);
    let mut bytes = [0u8; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = get_elem(value, i as u32, 1) as u8;
    }
    bytes
}

/// Store 16 bytes (byte 0 = lane 0) into register `r`, through
/// [`set_elem`] with `esz = 1`.
fn store_bytes(cpu: &mut Cpu, r: u32, bytes: &[u8; 16]) {
    let mut value: u128 = 0;
    for (i, byte) in bytes.iter().enumerate() {
        value = set_elem(value, i as u32, 1, *byte as u64);
    }
    set_v128(cpu, r, value);
}

/// Outcome of attempting one `TBL`/`TBX` or AES instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonTblAesOutcome {
    /// Neither encoding matches; the instruction belongs to another
    /// slice (or to `undef:` in the integrated decoder).
    NotMatching,
    /// Executed; `cpu.pc` has advanced by 4.
    Executed,
    /// Matched the AES mask but the bits 16–12 opcode is outside 4..=7;
    /// C takes `goto undef` with CPU state untouched (spec 17 §2).
    Undef,
}

/// Decoding matched an AES encoding whose opcode bits the spec rejects
/// (`goto undef`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonTblAesError {
    Undef,
}

// ---------------------------------------------------------------------------
// ASIMD TBL/TBX (agents-next/11-simd-tbl.md)
// ---------------------------------------------------------------------------

/// C decode mask for the `TBL`/`TBX` class (spec 11 §1): fixed bits are
/// 31, 29–24, 23–21, 15 and 11–10. The exact mask excludes three-
/// different words (bit 21 = 1) and `EXT` words (bit 29 = 1) that a
/// loose guard would silently steal (spec 11 §3).
pub const TBL_MASK: u32 = 0xBFE0_8C00;
/// C decode class value for the `TBL`/`TBX` class.
pub const TBL_CLASS: u32 = 0x0E00_0000;

/// `TBL` vs `TBX`, from encoding bit 12 (`op`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TblOp {
    /// `op == 0`: out-of-range indices produce `0x00`.
    Tbl,
    /// `op == 1`: out-of-range indices keep the old `Rd` byte.
    Tbx,
}

/// A decoded ASIMD `TBL`/`TBX` instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TblDecoded {
    /// Bit 30 (`Q`): `false` → `.8B` (8 output bytes), `true` → `.16B`.
    pub q: bool,
    /// Bit 12 (`op`).
    pub op: TblOp,
    /// Bits 14–13 (`len`): table register count − 1.
    pub len: u32,
    /// Bits 20–16: index register.
    pub rm: u32,
    /// Bits 9–5: first table register; the rest are `(rn + i) & 31`.
    pub rn: u32,
    /// Bits 4–0: destination (also the merge source for `TBX`).
    pub rd: u32,
}

impl TblDecoded {
    /// Number of table registers, 1–4.
    pub const fn regs(&self) -> usize {
        (self.len + 1) as usize
    }

    /// Table length in bytes: `16 * regs`, from the full 128-bit table
    /// registers regardless of `Q` (spec 11 §2.1 — the one place a
    /// naive implementation goes wrong for `.8B` multi-table forms).
    pub const fn table_len(&self) -> usize {
        16 * self.regs()
    }

    /// Number of output bytes written: 8 for `.8B`, 16 for `.16B`.
    pub const fn total(&self) -> usize {
        if self.q {
            16
        } else {
            8
        }
    }
}

/// Detection exactly as in the spec: `(insn & 0xBFE08C00) == 0x0E000000`.
pub const fn is_tbl(insn: u32) -> bool {
    insn & TBL_MASK == TBL_CLASS
}

/// Decode a `TBL`/`TBX` instruction. `None` if `insn` is not in the
/// class; every word matching the exact mask is defined (including
/// `Q == 0` with `len > 0`, spec 11 §2.1), so there is no `Undef` case.
pub fn decode_tbl(insn: u32) -> Option<TblDecoded> {
    if !is_tbl(insn) {
        return None;
    }
    Some(TblDecoded {
        q: ((insn >> 30) & 1) == 1,
        op: if ((insn >> 12) & 1) == 1 {
            TblOp::Tbx
        } else {
            TblOp::Tbl
        },
        len: (insn >> 13) & 3,
        rm: (insn >> 16) & 31,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    })
}

/// Pure `TBL`/`TBX` semantics on byte buffers (spec 11 §2 pseudocode):
/// `tables` holds 1–4 registers, concatenated lowest-first; indices at
/// or beyond `16 * tables.len()` yield `0x00` for `TBL` or the old
/// destination byte for `TBX`. Bytes above the `.8B`/`.16B` width are
/// zero. `tables.len()` is assumed to be 1..=4.
pub fn tbl_tbx_bytes(
    op: TblOp,
    q: bool,
    tables: &[[u8; 16]],
    indices: &[u8; 16],
    old_dest: &[u8; 16],
) -> [u8; 16] {
    debug_assert!((1..=4).contains(&tables.len()));
    let total = if q { 16 } else { 8 };
    let limit = 16 * tables.len();
    let mut out = [0u8; 16];
    if op == TblOp::Tbx {
        out[..total].copy_from_slice(&old_dest[..total]);
    }
    for i in 0..total {
        let idx = indices[i] as usize;
        if idx < limit {
            out[i] = tables[idx / 16][idx % 16];
        }
    }
    out
}

/// Execute an already-decoded `TBL`/`TBX`: snapshot the table
/// registers (modulo 32), the index register and (for `TBX`) the old
/// destination **before** writing `Rd`, so `Rd` may alias any source
/// (spec 11 §2.3, §4). Table registers contribute all 128 bits
/// regardless of `Q`. No flags are affected.
pub fn execute_decoded_tbl(cpu: &mut Cpu, decoded: &TblDecoded) -> NeonTblAesOutcome {
    let next = cpu.pc.wrapping_add(4);
    let mut tables = [[0u8; 16]; 4];
    for (t, table) in tables.iter_mut().enumerate().take(decoded.regs()) {
        *table = snapshot_bytes(cpu, decoded.rn.wrapping_add(t as u32) & 31);
    }
    let indices = snapshot_bytes(cpu, decoded.rm);
    let old_dest = if decoded.op == TblOp::Tbx {
        snapshot_bytes(cpu, decoded.rd)
    } else {
        [0u8; 16]
    };
    let out = tbl_tbx_bytes(
        decoded.op,
        decoded.q,
        &tables[..decoded.regs()],
        &indices,
        &old_dest,
    );
    store_bytes(cpu, decoded.rd, &out);
    cpu.pc = next;
    NeonTblAesOutcome::Executed
}

/// Decode and, if this is a `TBL`/`TBX` instruction, execute it.
pub fn execute_tbl(cpu: &mut Cpu, insn: u32) -> NeonTblAesOutcome {
    match decode_tbl(insn) {
        None => NeonTblAesOutcome::NotMatching,
        Some(decoded) => execute_decoded_tbl(cpu, &decoded),
    }
}

// ---------------------------------------------------------------------------
// ASIMD AES: AESE/AESD/AESMC/AESIMC (agents-next/17-simd-aes.md)
// ---------------------------------------------------------------------------

/// C decode mask for the AES class (spec 17 §2): excludes the opcode
/// bits 16–12 and `Rn`/`Rd`. Bit 30 (`Q = 1`) and bit 10 = 0 are fixed,
/// separating AES from three-same (bit 10 = 1) and from any 64-bit form
/// (there is none).
pub const AES_MASK: u32 = 0xFFFE_0C00;
/// C decode class value for the AES class.
pub const AES_CLASS: u32 = 0x4E28_0800;

/// The AES operation selected by bits 16–12.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AesOp {
    /// `00100`: `Vd = SubBytes(ShiftRows(Vd XOR Vn))`.
    Aese,
    /// `00101`: `Vd = InvSubBytes(InvShiftRows(Vd XOR Vn))`.
    Aesd,
    /// `00110`: `Vd = MixColumns(Vn)` (old `Vd` is not a source).
    Aesmc,
    /// `00111`: `Vd = InvMixColumns(Vn)` (old `Vd` is not a source).
    Aesimc,
}

/// A decoded AES instruction. Note these are not three-source ops:
/// `AESE`/`AESD` are destructive two-register ops with `Rd` as first
/// source (state) and `Rn` as round key; `AESMC`/`AESIMC` are unary
/// with `Rn` as the sole source (spec 17, correction paragraph).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AesDecoded {
    /// Bits 16–12.
    pub op: AesOp,
    /// Bits 9–5: round key for `AESE`/`AESD`, sole source for `AESMC`/`AESIMC`.
    pub rn: u32,
    /// Bits 4–0: destination; also the state source for `AESE`/`AESD`.
    pub rd: u32,
}

/// Detection exactly as in the spec:
/// `(insn & 0xFFFE0C00) == 0x4E280800`. This is the mask only; words
/// matching it with an opcode outside 4..=7 are `Undef` (see
/// [`decode_aes`]).
pub const fn is_aes(insn: u32) -> bool {
    insn & AES_MASK == AES_CLASS
}

/// Decode an AES instruction.
///
/// `Ok(None)` if `insn` is not in the AES class, `Err(Undef)` if it
/// matches the mask but bits 16–12 are outside 4..=7 — the range check
/// is not optional (spec 17 §2).
pub fn decode_aes(insn: u32) -> Result<Option<AesDecoded>, NeonTblAesError> {
    if !is_aes(insn) {
        return Ok(None);
    }
    let op = match (insn >> 12) & 31 {
        4 => AesOp::Aese,
        5 => AesOp::Aesd,
        6 => AesOp::Aesmc,
        7 => AesOp::Aesimc,
        _ => return Err(NeonTblAesError::Undef),
    };
    Ok(Some(AesDecoded {
        op,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    }))
}

/// GF(2⁸) multiply modulo `x⁸+x⁴+x³+x+1` (spec 17 §4 helper, verbatim).
pub fn aes_gmul(mut a: u8, mut b: u8) -> u8 {
    let mut p: u8 = 0;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1B;
        }
        b >>= 1;
    }
    p
}

/// Forward S-box (FIPS-197, spec 17 Appendix A).
pub const AES_SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

/// Inverse S-box (FIPS-197, spec 17 Appendix A).
pub const AES_ISBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

/// SubBytes/ShiftRows (or their inverses) on the FIPS-197 column-major
/// layout: byte `4c + r` is row `r`, column `c` (spec 17 §3.1). The two
/// commute, so their relative order is unobservable.
fn sub_shift_rows(input: &[u8; 16], inverse: bool) -> [u8; 16] {
    let mut out = [0u8; 16];
    for c in 0..4usize {
        for r in 0..4usize {
            let src = if inverse {
                4 * ((c + 4 - r) & 3) + r
            } else {
                4 * ((c + r) & 3) + r
            };
            out[4 * c + r] = if inverse {
                AES_ISBOX[input[src] as usize]
            } else {
                AES_SBOX[input[src] as usize]
            };
        }
    }
    out
}

fn xor_bytes(a: &[u8; 16], b: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (o, (x, y)) in out.iter_mut().zip(a.iter().zip(b.iter())) {
        *o = *x ^ *y;
    }
    out
}

/// `AESE` semantics on byte buffers: xor first, then SubBytes +
/// ShiftRows. **No MixColumns** (spec 17 §3.2).
pub fn aese(state: &[u8; 16], key: &[u8; 16]) -> [u8; 16] {
    sub_shift_rows(&xor_bytes(state, key), false)
}

/// `AESD` semantics on byte buffers: xor first, then InvSubBytes +
/// InvShiftRows. **No MixColumns** (spec 17 §3.2).
pub fn aesd(state: &[u8; 16], key: &[u8; 16]) -> [u8; 16] {
    sub_shift_rows(&xor_bytes(state, key), true)
}

/// `AESMC` semantics: MixColumns alone, coefficients
/// `2 3 1 1 / 1 2 3 1 / 1 1 2 3 / 3 1 1 2` per column (spec 17 §3.1).
pub fn aesmc(input: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for c in 0..4usize {
        let a0 = input[4 * c];
        let a1 = input[4 * c + 1];
        let a2 = input[4 * c + 2];
        let a3 = input[4 * c + 3];
        out[4 * c] = aes_gmul(a0, 2) ^ aes_gmul(a1, 3) ^ a2 ^ a3;
        out[4 * c + 1] = a0 ^ aes_gmul(a1, 2) ^ aes_gmul(a2, 3) ^ a3;
        out[4 * c + 2] = a0 ^ a1 ^ aes_gmul(a2, 2) ^ aes_gmul(a3, 3);
        out[4 * c + 3] = aes_gmul(a0, 3) ^ a1 ^ a2 ^ aes_gmul(a3, 2);
    }
    out
}

/// `AESIMC` semantics: InvMixColumns alone, coefficients
/// `14 11 13 9 / 9 14 11 13 / 13 9 14 11 / 11 13 9 14` per column
/// (spec 17 §3.1).
pub fn aesimc(input: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for c in 0..4usize {
        let a0 = input[4 * c];
        let a1 = input[4 * c + 1];
        let a2 = input[4 * c + 2];
        let a3 = input[4 * c + 3];
        out[4 * c] = aes_gmul(a0, 14) ^ aes_gmul(a1, 11) ^ aes_gmul(a2, 13) ^ aes_gmul(a3, 9);
        out[4 * c + 1] = aes_gmul(a0, 9) ^ aes_gmul(a1, 14) ^ aes_gmul(a2, 11) ^ aes_gmul(a3, 13);
        out[4 * c + 2] = aes_gmul(a0, 13) ^ aes_gmul(a1, 9) ^ aes_gmul(a2, 14) ^ aes_gmul(a3, 11);
        out[4 * c + 3] = aes_gmul(a0, 11) ^ aes_gmul(a1, 13) ^ aes_gmul(a2, 9) ^ aes_gmul(a3, 14);
    }
    out
}

/// Execute an already-decoded AES instruction: snapshot both `Rd` and
/// `Rn` before the write (`Rd == Rn` is the common compiler output for
/// `AESMC`/`AESIMC` and legal for `AESE`/`AESD`; the key register must
/// survive `AESE`/`AESD` untouched — spec 17 §3.2). Always a full
/// 128-bit write. No flags, no memory.
pub fn execute_decoded_aes(cpu: &mut Cpu, decoded: &AesDecoded) -> NeonTblAesOutcome {
    let next = cpu.pc.wrapping_add(4);
    let d = snapshot_bytes(cpu, decoded.rd);
    let n = snapshot_bytes(cpu, decoded.rn);
    let out = match decoded.op {
        AesOp::Aese => aese(&d, &n),
        AesOp::Aesd => aesd(&d, &n),
        AesOp::Aesmc => aesmc(&n),
        AesOp::Aesimc => aesimc(&n),
    };
    store_bytes(cpu, decoded.rd, &out);
    cpu.pc = next;
    NeonTblAesOutcome::Executed
}

/// Decode and, if this is an AES instruction, execute it. The `Undef`
/// case (mask matches, opcode outside 4..=7) leaves `cpu` completely
/// untouched, as in C.
pub fn execute_aes(cpu: &mut Cpu, insn: u32) -> NeonTblAesOutcome {
    match decode_aes(insn) {
        Ok(None) => NeonTblAesOutcome::NotMatching,
        Err(NeonTblAesError::Undef) => NeonTblAesOutcome::Undef,
        Ok(Some(decoded)) => execute_decoded_aes(cpu, &decoded),
    }
}

/// Decode and, if this is a `TBL`/`TBX` or AES instruction, execute it.
/// The two masks are disjoint (spec 11 §1 vs spec 17 §2), so the order
/// of the attempts does not matter.
pub fn execute_neon_tbl_aes(cpu: &mut Cpu, insn: u32) -> NeonTblAesOutcome {
    let outcome = execute_tbl(cpu, insn);
    if outcome != NeonTblAesOutcome::NotMatching {
        return outcome;
    }
    execute_aes(cpu, insn)
}
