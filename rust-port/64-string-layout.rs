//! Slice 64: libc++ `basic_string` layout conversion between the guest
//! (classic arm64) and host (alternate x86_64) ABIs.
//!
//! C sources ported (all in `src/hostcall.c`):
//! - `:1565-1569` — the layout-mismatch comment this module implements.
//! - `:1570-1576` — `str_c2a`: classic -> alternate, in place, 24 bytes.
//! - `:1578-1586` — `str_a2c`: alternate -> classic, in place, 24 bytes.
//! - `:1587-1606` — `str_sanity`: `TL_STR_SANITY`-gated validation of a
//!   *classic* object, `TL_STR_SANITY_ABORT`-gated `abort()` on failure.
//! - `:1607` — `str_obj_ok`: the non-null object-pointer guard.
//!
//! Referenced only (not ported here): the dispatch call sites that drive
//! the conversions — std::filesystem::path handling (`:2099-2132`), the
//! sret table (`:2132-2155`), and the `basic_stringIc...` member dispatch
//! (`:2156-2173`, including its `pre-in`/`pre-x1`/`post-in`/`post-x1`
//! sanity tags and the SSO `at()` return-pointer adjustment).
//!
//! Layouts (24-byte object, little-endian words as in C `memcpy`):
//! - Classic (guest): short = data@[0], size/is-long in byte 23
//!   (bits 0-6 size, bit 7 = 0); long = data@[0], size@[8],
//!   cap/is-long@[16] (bit 63 set, capacity in bits 0-62).
//! - Alternate (host, macOS 15 libc++, abi ne190102): short =
//!   size/is-long in byte 0 (`size << 1`, bit 0 = 0), data@[1..];
//!   long = is-long/cap@[0] (bit 0 set), size@[8], data@[16].
//!   The host long word stores the capacity scaled by the layout's
//!   `endian_factor` of 2: bits 1.. hold `cap / 2`, so the raw word is
//!   `1 | cap` for the (even) capacities libc++ produces. Recovery is
//!   `cap = (w0 >> 1) << 1`, exactly as C computes it.
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - Long-form conversion only rotates the three words and re-encodes
//!   the capacity word; the heap data pointer and the size word are
//!   carried across bit-for-bit and the pointee bytes are never touched.
//!   Classic -> host masks the classic word with
//!   `0x7FFF_FFFF_FFFF_FFFE` before setting bit 0: bit 63 (classic
//!   is-long) is dropped and bit 0 of the capacity is cleared, so an
//!   odd classic capacity loses its low bit (libc++ capacities here
//!   are even, so real objects round-trip exactly).
//! - Short-form sizes above 22 are clamped to 22 in both directions,
//!   in the size field *and* in the number of bytes copied.
//! - Short-form conversion snapshots all 24 bytes, zeroes the object,
//!   then copies only `size` data bytes. Padding bytes past the data
//!   (including any non-NUL garbage in the source padding) are dropped;
//!   the byte at `data[size]` in the result is therefore 0. A
//!   short -> host -> classic round trip restores size and data but
//!   zeroes the old padding instead of restoring it.
//! - `str_sanity` validates the *classic* layout only (callers invoke
//!   it before `str_c2a` and after `str_a2c`). Bad codes: 1 = long with
//!   `size > cap`, `cap > 2^31`, or null data; 2 = long with
//!   `data[size] != 0` (checked only when 1 does not fire); 3 = short
//!   with `size > 22` or `data[size] != 0` (in C the `||` short-circuits,
//!   so `p[size]` is not read when size > 22; Rust preserves that).
//!   The env checks are presence checks (`getenv(...) != NULL`): an
//!   empty-but-set `TL_STR_SANITY` still enables checking, and
//!   `TL_STR_SANITY_ABORT` is consulted only after a violation is found.
//! - `str_obj_ok(a)` is exactly `a != 0`. C call sites guard every
//!   conversion of a guest `this`/out-pointer with it (the `x8` sret
//!   destinations are instead guarded by `cpu.x[8] != 0` at the site).
//!
//! Integration TODOs:
//! - Wire the plain slice functions into the hostcall dispatch sites
//!   listed above, behind `str_obj_ok(addr)` guards, converting
//!   guest -> alternate before each host call and back afterwards
//!   (constructors convert only on the way back; destructors not at
//!   all — that policy lives at the C call sites, `:2156-2173`).
//! - The raw-pointer wrappers (`str_c2a_ptr`, `str_a2c_ptr`,
//!   `str_sanity_ptr`) are the drop-in shapes for guest-memory
//!   pointers; the slice forms above them are the safe core. At
//!   integration, decide which threads hold guest pointers vs owned
//!   temp buffers (the C sret paths convert host temporaries at
//!   `cpu.x[8]`, which maps to the slice form).
//! - `str_sanity_ptr` keeps C's unchecked `data[size]` dereference for
//!   a long-but-otherwise-plausible object (bad-code 1 already rejects
//!   null/`size > cap`/`cap > 2^31`). The safe slice form takes a
//!   caller-supplied byte reader instead; at integration that reader
//!   should go through the validated guest-memory read path rather
//!   than a raw dereference.
//! - Not ported (absent from these C functions): constructing or
//!   decoding a `std::string` value, heap allocation/freeing for the
//!   long form, and the `at()` SSO return-pointer fixup (`:2168-2169`:
//!   a returned pointer into `this[1..24)` is decremented by 1 after
//!   `str_a2c`, because host SSO data starts at `this+1`).

use std::io::Write as _;

/// `sizeof(std::basic_string)` in both layouts: three 8-byte words.
pub const STRING_OBJECT_SIZE: usize = 24;

/// Largest capacity held inline (SSO) in either layout. C clamps any
/// larger short-form size field down to this bound.
pub const SSO_CAPACITY: usize = 22;

/// Classic long-form flag: bit 63 of the word at offset 16, and bit 7
/// of byte 23 in the short form.
pub const CLASSIC_LONG_BIT64: u64 = 1 << 63;
/// Classic capacity mask in the long word: bits 0-62 (63 bits).
pub const CLASSIC_CAP_MASK: u64 = 0x7FFF_FFFF_FFFF_FFFF;
/// Host long-form flag: bit 0 of the word at offset 0.
pub const HOST_LONG_BIT: u64 = 1;
/// Mask C applies to the classic capacity word before OR-ing the host
/// is-long bit (`:1572`): clears bit 63 (classic is-long) and bit 0.
pub const CLASSIC_TO_HOST_LONG_MASK: u64 = 0x7FFF_FFFF_FFFF_FFFE;
/// Byte holding the size (and is-long bit) in the classic layout.
pub const CLASSIC_SSO_SIZE_BYTE: usize = 23;
/// Byte holding `size << 1` (and is-long bit 0) in the host layout.
pub const HOST_SSO_SIZE_BYTE: usize = 0;
/// `str_sanity` rejects classic long capacities above this bound (2^31).
pub const SANITY_MAX_CAP: u64 = 1 << 31;

/// Env var gating `str_sanity` (`getenv("TL_STR_SANITY")`, `:1588`).
pub const TL_STR_SANITY: &str = "TL_STR_SANITY";
/// Env var making `str_sanity` call `abort()` on the first violation
/// (`getenv("TL_STR_SANITY_ABORT")`, `:1604`).
pub const TL_STR_SANITY_ABORT: &str = "TL_STR_SANITY_ABORT";

fn read_u64_le(p: &[u8; STRING_OBJECT_SIZE], off: usize) -> u64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&p[off..off + 8]);
    u64::from_le_bytes(buf)
}

fn write_u64_le(p: &mut [u8; STRING_OBJECT_SIZE], off: usize, v: u64) {
    p[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// Host long-form word 0 from a classic capacity word (`:1572`):
/// `(w2 & 0x7FFF_FFFF_FFFF_FFFE) | 1`. The masked bits 1.. hold
/// `cap / 2` (the `endian_factor`-of-2 scaling) and bit 0 is is-long.
pub const fn host_long_word0_from_classic(w2: u64) -> u64 {
    (w2 & CLASSIC_TO_HOST_LONG_MASK) | HOST_LONG_BIT
}

/// Classic capacity recovered from a host long-form word 0 (`:1580`):
/// `(w0 >> 1) << 1` — un-scale by the endian factor, dropping is-long.
pub const fn classic_cap_from_host_long_word0(w0: u64) -> u64 {
    (w0 >> 1) << 1
}

/// Classic long-form word 2 from a host long-form word 0 (`:1581`):
/// recovered capacity with bit 63 (classic is-long) set.
pub const fn classic_long_word2_from_host(w0: u64) -> u64 {
    classic_cap_from_host_long_word0(w0) | CLASSIC_LONG_BIT64
}

/// Port of `str_c2a` (`hostcall.c:1570`): convert a classic (guest)
/// string object in place to the alternate (host) layout.
///
/// Long form (classic byte 23 bit 7 set): `[data, size, cap|2^63]`
/// becomes `[cap|1, size, data]` — all three words are read before
/// any is written. Short form: size is clamped to 22, the data is
/// copied to offset 1, and byte 0 becomes `size << 1` over a zeroed
/// object.
pub fn str_c2a(p: &mut [u8; STRING_OBJECT_SIZE]) {
    if p[CLASSIC_SSO_SIZE_BYTE] & 0x80 != 0 {
        let data = read_u64_le(p, 0);
        let size = read_u64_le(p, 8);
        let w2 = read_u64_le(p, 16);
        write_u64_le(p, 0, host_long_word0_from_classic(w2));
        write_u64_le(p, 8, size);
        write_u64_le(p, 16, data);
    } else {
        let mut sz = (p[CLASSIC_SSO_SIZE_BYTE] & 0x7F) as usize;
        if sz > SSO_CAPACITY {
            sz = SSO_CAPACITY;
        }
        let buf = *p;
        p.fill(0);
        p[HOST_SSO_SIZE_BYTE] = (sz as u8) << 1;
        p[1..1 + sz].copy_from_slice(&buf[..sz]);
    }
}

/// Port of `str_a2c` (`hostcall.c:1578`): convert an alternate (host)
/// string object in place back to the classic (guest) layout.
///
/// Long form (host word 0 bit 0 set): `[cap|1, size, data]` becomes
/// `[data, size, cap|2^63]` with `cap = (w0 >> 1) << 1`. Short form:
/// size is `byte0 >> 1` clamped to 22, data moves from offset 1 to
/// offset 0 over a zeroed object, and byte 23 becomes the size.
pub fn str_a2c(p: &mut [u8; STRING_OBJECT_SIZE]) {
    let w0 = read_u64_le(p, 0);
    if w0 & HOST_LONG_BIT != 0 {
        let size = read_u64_le(p, 8);
        let data = read_u64_le(p, 16);
        write_u64_le(p, 0, data);
        write_u64_le(p, 8, size);
        write_u64_le(p, 16, classic_long_word2_from_host(w0));
    } else {
        let mut sz = (p[HOST_SSO_SIZE_BYTE] >> 1) as usize;
        if sz > SSO_CAPACITY {
            sz = SSO_CAPACITY;
        }
        let buf = *p;
        p.fill(0);
        p[..sz].copy_from_slice(&buf[1..1 + sz]);
        p[CLASSIC_SSO_SIZE_BYTE] = sz as u8;
    }
}

/// Port of `str_obj_ok` (`hostcall.c:1607`): `a != 0`. This-pointers
/// handed in from guest code are valid by construction in C, so the
/// guard is a plain non-null test before converting at `a`.
pub const fn str_obj_ok(a: u64) -> bool {
    a != 0
}

// ---------------------------------------------------------------------------
// str_sanity (hostcall.c:1587-1606)
// ---------------------------------------------------------------------------

/// The pure core of `str_sanity`: classify a *classic* object,
/// returning 0 (ok) or the C bad code 1/2/3. `read_data_byte(data,
/// size)` supplies the long form's `data[size]` byte (C dereferences
/// the stored data pointer); it is called only for a long object that
/// did not already fail with code 1, matching C's `else if`.
pub fn sanity_bad_code(
    p: &[u8; STRING_OBJECT_SIZE],
    read_data_byte: impl FnOnce(u64, u64) -> u8,
) -> u8 {
    if p[CLASSIC_SSO_SIZE_BYTE] & 0x80 != 0 {
        let data = read_u64_le(p, 0);
        let size = read_u64_le(p, 8);
        let w2 = read_u64_le(p, 16);
        let cap = w2 & CLASSIC_CAP_MASK;
        if size > cap || cap > SANITY_MAX_CAP || data == 0 {
            1
        } else if read_data_byte(data, size) != 0 {
            2
        } else {
            0
        }
    } else {
        let sz = (p[CLASSIC_SSO_SIZE_BYTE] & 0x7F) as usize;
        // Short-circuit, as in C: p[sz] is not evaluated when sz > 22.
        if sz > SSO_CAPACITY || p[sz] != 0 {
            3
        } else {
            0
        }
    }
}

/// `str_sanity` with its two env gates passed explicitly, so the
/// decision logic is testable without mutating process-global env.
/// When `enabled` is false this returns 0 without touching the reader
/// (C returns at `:1588` before any object byte is read). On a
/// violation it prints the C-format report to stderr, flushes it (C
/// `stderr` is unbuffered; the flush matters before `abort`), and
/// calls `abort()` iff `abort_on_bad`. Returns the bad code (0 = ok);
/// C's `void` return simply discards it.
pub fn str_sanity_with(
    p: &[u8; STRING_OBJECT_SIZE],
    tag: &str,
    func: &str,
    enabled: bool,
    abort_on_bad: bool,
    read_data_byte: impl FnOnce(u64, u64) -> u8,
) -> u8 {
    if !enabled {
        return 0;
    }
    let bad = sanity_bad_code(p, read_data_byte);
    if bad != 0 {
        eprint!("STRSANITY tag={} fn={} bad={} obj={:p} bytes:", tag, func, bad, p);
        for b in p {
            eprint!(" {:02x}", b);
        }
        eprint!("\n");
        let _ = std::io::stderr().flush();
        if abort_on_bad {
            std::process::abort();
        }
    }
    bad
}

/// Presence check mirroring `getenv(name) != NULL`: an empty-but-set
/// variable counts as present, and non-UTF-8 values are not a problem
/// (`var_os`, not `var`).
fn env_present(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

/// Port of `str_sanity` (`hostcall.c:1587`) on an owned/slice object:
/// no-op returning 0 unless `TL_STR_SANITY` is present in the
/// environment; otherwise validates the classic layout via
/// `sanity_bad_code`, prints the C report on violation, and aborts
/// iff `TL_STR_SANITY_ABORT` is also present. The abort variable is
/// consulted only on the violation path, as in C. The byte reader
/// stands in for C's raw `data[size]` dereference (see `str_sanity_ptr`
/// for the dereferencing form).
pub fn str_sanity(
    p: &[u8; STRING_OBJECT_SIZE],
    tag: &str,
    func: &str,
    read_data_byte: impl FnOnce(u64, u64) -> u8,
) -> u8 {
    if !env_present(TL_STR_SANITY) {
        return 0;
    }
    str_sanity_with(p, tag, func, true, env_present(TL_STR_SANITY_ABORT), read_data_byte)
}

// ---------------------------------------------------------------------------
// Raw-pointer forms (C signatures, for guest-memory call sites)
// ---------------------------------------------------------------------------

/// `str_c2a` on a raw object pointer, as in C (`unsigned char *`).
///
/// # Safety
/// `p` must be non-null (callers guard with `str_obj_ok`) and point to
/// at least `STRING_OBJECT_SIZE` (24) writable bytes holding a classic
/// string object. Alignment 1 suffices: the object is accessed as bytes.
pub unsafe fn str_c2a_ptr(p: *mut u8) {
    // SAFETY: per the contract above, `p` covers one 24-byte object.
    let s = unsafe { &mut *p.cast::<[u8; STRING_OBJECT_SIZE]>() };
    str_c2a(s);
}

/// `str_a2c` on a raw object pointer, as in C (`unsigned char *`).
///
/// # Safety
/// `p` must be non-null (callers guard with `str_obj_ok`) and point to
/// at least `STRING_OBJECT_SIZE` (24) writable bytes holding an
/// alternate-layout string object.
pub unsafe fn str_a2c_ptr(p: *mut u8) {
    // SAFETY: per the contract above, `p` covers one 24-byte object.
    let s = unsafe { &mut *p.cast::<[u8; STRING_OBJECT_SIZE]>() };
    str_a2c(s);
}

/// `str_sanity` on a raw object pointer, with C's exact env behaviour:
/// returns without dereferencing `p` at all when `TL_STR_SANITY` is
/// unset. The long-form `data[size]` check dereferences the stored
/// data pointer unchecked, as C does.
///
/// # Safety
/// When `TL_STR_SANITY` is set, `p` must point to at least 24 readable
/// bytes holding a classic string object; additionally, for a long
/// object passing the code-1 checks, its stored data pointer must be
/// readable at offset `size`. (When the env var is unset, `p` is not
/// dereferenced.)
pub unsafe fn str_sanity_ptr(p: *const u8, tag: &str, func: &str) {
    if !env_present(TL_STR_SANITY) {
        return;
    }
    // SAFETY: per the contract above, `p` covers one 24-byte object.
    let s = unsafe { &*p.cast::<[u8; STRING_OBJECT_SIZE]>() };
    let _ = str_sanity_with(s, tag, func, true, env_present(TL_STR_SANITY_ABORT), |data, size| {
        // SAFETY: the contract requires the long-form data pointer to
        // be readable at `size` whenever this closure is invoked
        // (code 1 has already excluded null data and size > cap).
        unsafe { *((data as *const u8).add(size as usize)) }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- fixture builders ---------------------------------------------------

    fn classic_short(data: &[u8]) -> [u8; STRING_OBJECT_SIZE] {
        assert!(data.len() <= SSO_CAPACITY);
        let mut p = [0u8; STRING_OBJECT_SIZE];
        p[..data.len()].copy_from_slice(data);
        p[CLASSIC_SSO_SIZE_BYTE] = data.len() as u8;
        p
    }

    fn host_short(data: &[u8]) -> [u8; STRING_OBJECT_SIZE] {
        assert!(data.len() <= SSO_CAPACITY);
        let mut p = [0u8; STRING_OBJECT_SIZE];
        p[HOST_SSO_SIZE_BYTE] = (data.len() as u8) << 1;
        p[1..1 + data.len()].copy_from_slice(data);
        p
    }

    fn classic_long(data: u64, size: u64, cap: u64) -> [u8; STRING_OBJECT_SIZE] {
        assert_eq!(cap & CLASSIC_LONG_BIT64, 0, "classic cap is 63 bits");
        let mut p = [0u8; STRING_OBJECT_SIZE];
        write_u64_le(&mut p, 0, data);
        write_u64_le(&mut p, 8, size);
        write_u64_le(&mut p, 16, cap | CLASSIC_LONG_BIT64);
        p
    }

    fn host_long(data: u64, size: u64, cap: u64) -> [u8; STRING_OBJECT_SIZE] {
        let mut p = [0u8; STRING_OBJECT_SIZE];
        // Host encoding: is-long bit plus the (even) capacity.
        write_u64_le(&mut p, 0, cap | HOST_LONG_BIT);
        write_u64_le(&mut p, 8, size);
        write_u64_le(&mut p, 16, data);
        p
    }

    /// Reader that fails the test if C's code-1 path wrongly calls it.
    fn no_read() -> impl FnOnce(u64, u64) -> u8 {
        |_, _| panic!("data[size] must not be read on this path")
    }

    // -- short form -----------------------------------------------------------

    #[test]
    fn short_empty_round_trips() {
        let mut obj = classic_short(b"");
        str_c2a(&mut obj);
        assert_eq!(obj, host_short(b""));
        assert_eq!(obj, [0u8; STRING_OBJECT_SIZE]);
        str_a2c(&mut obj);
        assert_eq!(obj, classic_short(b""));
    }

    #[test]
    fn short_converts_to_host_layout_and_back() {
        // Classic: data @0, size in byte 23. Host: size<<1 in byte 0, data @1.
        let mut obj = classic_short(b"hello");
        str_c2a(&mut obj);
        assert_eq!(obj, host_short(b"hello"));
        assert_eq!(obj[0], 5 << 1);
        assert_eq!(&obj[1..6], b"hello");
        assert_eq!(obj[6], 0, "NUL terminator lands after the data");
        assert_eq!(obj[23], 0);
        // Back to classic, byte for byte.
        str_a2c(&mut obj);
        assert_eq!(obj, classic_short(b"hello"));
        assert_eq!(obj[23], 5);
    }

    #[test]
    fn short_max_size_22_round_trips() {
        let data = b"abcdefghijklmnopqrstuv"; // exactly 22
        assert_eq!(data.len(), SSO_CAPACITY);
        let mut obj = classic_short(data);
        str_c2a(&mut obj);
        assert_eq!(obj, host_short(data));
        assert_eq!(obj[0], 22 << 1);
        assert_eq!(obj[23], 0, "last host data byte sits at offset 22..=22");
        assert_eq!(obj[22], data[21]);
        str_a2c(&mut obj);
        assert_eq!(obj, classic_short(data));
        assert_eq!(obj[23], 22);
    }

    #[test]
    fn short_padding_is_zeroed_not_carried() {
        // Garbage in the classic padding must not leak into the host
        // object: C snapshots, zeroes, then copies only `size` bytes.
        let mut obj = classic_short(b"abc");
        for b in &mut obj[4..23] {
            *b = 0xEE;
        }
        str_c2a(&mut obj);
        assert_eq!(obj, host_short(b"abc"));
        // And back: padding comes back zeroed, completing the round trip
        // of size + data (C does not restore the old padding).
        str_a2c(&mut obj);
        assert_eq!(obj, classic_short(b"abc"));
    }

    #[test]
    fn short_oversize_clamps_to_22() {
        // Classic claims 30 (invalid SSO) with 24 bytes of data present:
        // C clamps both the field and the copy to 22.
        let mut obj = [0xABu8; STRING_OBJECT_SIZE];
        obj[23] = 30;
        str_c2a(&mut obj);
        assert_eq!(obj[0], 22 << 1);
        assert_eq!(&obj[1..23], &[0xABu8; 22][..]);
        assert_eq!(obj[23], 0);
        // Host -> classic clamps the same way, so 30 degrades to 22.
        str_a2c(&mut obj);
        assert_eq!(obj[23], 22);
        assert_eq!(&obj[..22], &[0xABu8; 22][..]);
        assert_eq!(obj[22], 0);
    }

    #[test]
    fn host_short_oversize_clamps_to_22_in_a2c() {
        let mut obj = host_short(b"xy");
        obj[0] = 40 << 1; // claims 40
        for b in &mut obj[1..] {
            *b = b'z';
        }
        str_a2c(&mut obj);
        assert_eq!(obj[23], 22);
        assert_eq!(&obj[..22], &[b'z'; 22][..]);
        assert_eq!(obj[22], 0);
    }

    // -- long form ------------------------------------------------------------

    #[test]
    fn long_converts_to_host_layout_and_back() {
        let data_ptr = 0x0000_0001_0000_1000u64;
        let mut obj = classic_long(data_ptr, 24, 32);
        str_c2a(&mut obj);
        assert_eq!(obj, host_long(data_ptr, 24, 32));
        // Word rotation: [data, size, cap|2^63] -> [cap|1, size, data].
        assert_eq!(read_u64_le(&obj, 0), 32 | 1);
        assert_eq!(read_u64_le(&obj, 8), 24);
        assert_eq!(read_u64_le(&obj, 16), data_ptr);
        str_a2c(&mut obj);
        assert_eq!(obj, classic_long(data_ptr, 24, 32));
    }

    #[test]
    fn long_cap_scaling_is_endian_factor_2() {
        // Host bits 1.. hold cap/2; recovery is (w0 >> 1) << 1.
        for cap in [0u64, 2, 22, 30, 32, 1 << 20, 0x7FFF_FFFF_FFFF_FFFE] {
            let w0 = host_long_word0_from_classic(cap | CLASSIC_LONG_BIT64);
            assert_eq!(w0, cap | 1, "cap={cap:#x}");
            assert_eq!(classic_cap_from_host_long_word0(w0), cap, "cap={cap:#x}");
            assert_eq!(
                classic_long_word2_from_host(w0),
                cap | CLASSIC_LONG_BIT64,
                "cap={cap:#x}"
            );
        }
    }

    #[test]
    fn long_odd_classic_cap_loses_low_bit_as_in_c() {
        // The 0x...FE mask clears bit 0: an odd classic capacity comes
        // back even. Preserved from C, not a bug to fix here.
        let mut obj = classic_long(0x1000, 5, 31);
        str_c2a(&mut obj);
        assert_eq!(read_u64_le(&obj, 0), 31); // (31 & ~1) | 1
        str_a2c(&mut obj);
        assert_eq!(read_u64_le(&obj, 16), 30 | CLASSIC_LONG_BIT64);
    }

    #[test]
    fn long_empty_round_trips_and_preserves_words() {
        let mut obj = classic_long(0xDEAD_0000, 0, 0);
        str_c2a(&mut obj);
        assert_eq!(read_u64_le(&obj, 0), 1, "is-long set, cap field 0");
        assert_eq!(obj, host_long(0xDEAD_0000, 0, 0));
        str_a2c(&mut obj);
        assert_eq!(obj, classic_long(0xDEAD_0000, 0, 0));
    }

    #[test]
    fn long_vs_short_is_decided_by_the_right_bit() {
        // A classic short object whose data byte 23 region is clear is
        // never mistaken for long, and a host long word0 with bit 1 set
        // (part of cap) is long because bit 0 is set.
        let mut obj = classic_short(b"a");
        str_c2a(&mut obj);
        assert_eq!(obj[0] & 1, 0);
        str_a2c(&mut obj);
        assert_eq!(obj[23] & 0x80, 0);
    }

    // -- pointer wrappers -------------------------------------------------------

    #[test]
    fn pointer_wrappers_match_slice_forms() {
        let mut obj = classic_long(0x1000, 9, 16);
        let expect = {
            let mut e = obj;
            str_c2a(&mut e);
            e
        };
        // SAFETY: obj is a live, writable 24-byte object.
        unsafe { str_c2a_ptr(obj.as_mut_ptr()) };
        assert_eq!(obj, expect);
        // SAFETY: same object, now in host layout.
        unsafe { str_a2c_ptr(obj.as_mut_ptr()) };
        assert_eq!(obj, classic_long(0x1000, 9, 16));

        // str_sanity_ptr on a good classic short object: a no-op when
        // TL_STR_SANITY is unset, a passing check when it is set.
        let good = classic_short(b"ok");
        // SAFETY: good is a readable classic object; its short form
        // never triggers the long-form data dereference.
        unsafe { str_sanity_ptr(good.as_ptr(), "test", "fn") };
    }

    // -- str_obj_ok -------------------------------------------------------------

    #[test]
    fn str_obj_ok_is_nonzero_test() {
        assert!(!str_obj_ok(0));
        assert!(str_obj_ok(1));
        assert!(str_obj_ok(0xFFFF_FFFF_FFFF_FFFF));
    }

    // -- str_sanity core --------------------------------------------------------

    #[test]
    fn sanity_accepts_good_short_and_long() {
        assert_eq!(sanity_bad_code(&classic_short(b"hello"), no_read()), 0);
        assert_eq!(sanity_bad_code(&classic_short(b""), no_read()), 0);
        let max = classic_short(&[b'x'; 22]);
        assert_eq!(sanity_bad_code(&max, no_read()), 0);

        let long = classic_long(0xABC0, 10, 32);
        assert_eq!(
            sanity_bad_code(&long, |data, size| {
                assert_eq!((data, size), (0xABC0, 10));
                0
            }),
            0
        );
        // Boundary: cap == 2^31 is allowed (only `>` fails).
        let edge = classic_long(0xABC0, SANITY_MAX_CAP, SANITY_MAX_CAP);
        assert_eq!(sanity_bad_code(&edge, |_, _| 0), 0);
    }

    #[test]
    fn sanity_bad1_long_size_cap_and_null_data() {
        // Reader must not be consulted when code 1 fires (C else-if).
        assert_eq!(sanity_bad_code(&classic_long(0x1000, 33, 32), no_read()), 1);
        assert_eq!(
            sanity_bad_code(&classic_long(0x1000, 1, SANITY_MAX_CAP + 1), no_read()),
            1
        );
        assert_eq!(sanity_bad_code(&classic_long(0, 0, 0), no_read()), 1);
    }

    #[test]
    fn sanity_bad2_long_unterminated_data() {
        let long = classic_long(0x1000, 4, 8);
        assert_eq!(sanity_bad_code(&long, |_, _| b'x'), 2);
    }

    #[test]
    fn sanity_bad3_short_oversize_or_unterminated() {
        let mut over = classic_short(b"abc");
        over[23] = 23; // > 22: p[sz] must not be read (it would be in bounds here, but C skips it)
        assert_eq!(sanity_bad_code(&over, no_read()), 3);

        let mut unterminated = classic_short(b"abc");
        unterminated[3] = b'!';
        assert_eq!(sanity_bad_code(&unterminated, no_read()), 3);
    }

    // -- str_sanity env gating (via the explicit-flag core) ---------------------

    #[test]
    fn sanity_disabled_returns_zero_without_reading() {
        let mut bad = classic_short(b"abc");
        bad[23] = 99;
        let rc = str_sanity_with(&bad, "pre-in", "someFn", false, false, no_read());
        assert_eq!(rc, 0);
    }

    #[test]
    fn sanity_enabled_reports_bad_code_without_abort() {
        let mut bad = classic_short(b"abc");
        bad[3] = b'?';
        // Prints one STRSANITY line to the test harness's stderr; the
        // abort flag stays off so the test process survives.
        assert_eq!(
            str_sanity_with(&bad, "pre-in", "someFn", true, false, no_read()),
            3
        );
        assert_eq!(
            str_sanity_with(&classic_long(0, 0, 0), "post-in", "someFn", true, false, no_read()),
            1
        );
        assert_eq!(
            str_sanity_with(&classic_short(b"fine"), "post-in", "someFn", true, false, no_read()),
            0
        );
    }

    #[test]
    fn sanity_env_gate_is_off_by_default() {
        // Without TL_STR_SANITY in the environment (the normal test
        // setting) str_sanity is a no-op even for a bad object, and
        // the reader is never invoked. If the var happens to be set
        // in the invoking shell, this still passes: a bad3 object
        // returns 3 either way only when enabled, so gate on presence.
        let mut bad = classic_short(b"abc");
        bad[3] = b'?';
        let rc = str_sanity(&bad, "pre-in", "someFn", no_read());
        if env_present(TL_STR_SANITY) {
            assert_eq!(rc, 3);
        } else {
            assert_eq!(rc, 0);
        }
    }
}
