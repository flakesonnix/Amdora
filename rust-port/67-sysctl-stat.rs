//! Slice 67: the `sysctlbyname` intercept in `host_call_dispatch` —
//! arm64 identity synthesis for a handful of keys, honest `ENOENT` for
//! x86-only subtrees, and fallthrough to the generic host call for
//! everything else.
//!
//! C sources ported:
//! - `src/hostcall.c:1708-1728` — the `if (!strcmp(name, "sysctlbyname"))`
//!   block inside `host_call_dispatch` (which starts at `hostcall.c:1635`):
//!   the bounded guest-name read, the synthesis table (`kind` 1/2/4),
//!   the size/`errno` protocol, and the fallthrough comment at `:1727`.
//! - `src/tl.h:54` — `rd_mem` declaration (the name is read one byte at a
//!   time through it, never by direct dereference).
//! - `src/tl.h:56-58` — `strip_pac` inline forwarding to
//!   `strip_pac_impl` (`memory.c`, still C-owned; see TODOs).
//! - `src/tl.h:61` — `Cpu` layout, defined locally as in slices 01/54.
//!
//! No sysctl MIB handling exists in C to port: searching `src/` for
//! `sysctl` finds only the line above. There is no `_sysctl(mib, …)` or
//! `_sysctlnametomib` case in `host_call_dispatch`, so MIB-form queries
//! fall through to the generic host trampoline and leak x86_64 host
//! answers. Implementing that intercept is future work
//! (`agents-next/19-sysctl-mib.md`); see TODOs — it is not added here.
//!
//! Semantics preserved from the C (do not "fix" these while integrating):
//! - Arguments are `x0` = name, `x1` = oldp, `x2` = oldlenp. `x3`/`x4`
//!   (`newp`/`newlen`) are never read: a "write" to a synthesized key is
//!   answered exactly like a read, succeeding silently. The C also never
//!   refuses writes to fallthrough keys (the host may perform them).
//! - The name read is capped at 120 `rd_mem(_, 1)` bytes from `x0`
//!   (skipped entirely when `x0` is null, leaving an empty name, which
//!   matches nothing and falls through). C writes `nm[127] = 0` on every
//!   iteration and leaves `nm[120..127]` uninitialised when no NUL
//!   appears within 120 bytes; Rust zero-fills the buffer instead. The
//!   observable difference is nil for C-defined behaviour: every exact
//!   match stops at a NUL inside the copied prefix, the prefix checks
//!   only look at the first 15 bytes, and the `nm[15]`/`nm[16]` probe
//!   below is inside the copied range. Overlong names simply classify
//!   on their first 120 bytes.
//! - Dead branch, preserved verbatim: the `hw.machine` /
//!   `hw.machine_arch` / `hw.cpu64bit_capable` group discriminates on
//!   `nm[15] == '6' && nm[16] == '4'`. For the three names that can
//!   reach it the bytes at 15/16 are `(0, 0)`, `(0, 0)` (both NUL
//!   padding, names are 10/15 bytes) and `(b'a', b'b')`
//!   (`hw.cpu64bit_capable` is 19 bytes, `…capable` puts `a`/`b` at
//!   15/16) — so the `int32 1` branch is unreachable as written and all
//!   three keys answer the string `"arm64"`, including
//!   `hw.cpu64bit_capable`. Flagged again in TODOs; tests lock this in.
//! - `kind == 4` (the `ENOENT` prefixes) is checked *before* the size
//!   protocol: even a size query (`oldp == NULL`) fails with `-1`/
//!   `ENOENT` and leaves `*oldlenp` untouched.
//! - Size protocol for synthesized answers, in C order: `oldp == NULL`
//!   → write needed size to `*oldlenp` (when it is non-null) and
//!   return 0 — so `oldp == NULL` with `oldlenp == NULL` is a silent
//!   success. Otherwise a null or too-small `*oldlenp` → `*oldlenp`
//!   set to the needed size (when non-null), `errno = ENOMEM`,
//!   return -1, buffer untouched. Exact fit → copy the typed value,
//!   `*oldlenp` = needed, return 0. Success never touches `errno`.
//! - The integer answer is an `int64_t` in C narrowed to `uint32_t`
//!   and `memcpy`d as 4 native (little-endian) bytes; the string
//!   answer copies `strlen + 1` bytes, NUL included.
//! - `errno` writes are to the *host* `errno` cell (`errno = ENOENT` /
//!   `ENOMEM` in C), exactly as today; there is one setter seam
//!   (`set_host_errno`) for the future guest-errno-cell change (TODO).
//! - Unlisted keys (`kind == 0`) leave the CPU untouched and fall
//!   through to the generic host call with the original guest
//!   arguments. Here that is `false` from `try_handle_sysctlbyname*`.
//! - The dispatch match is exact: only the import name `"sysctlbyname"`
//!   (no leading-underscore variant, unlike neighbouring cases) enters
//!   the block. Callers of `try_handle_sysctlbyname` must already have
//!   matched it, as the C `if` does.
//!
//! Integration TODOs:
//! - Merge the locally defined `Cpu` and the `extern "C"` block with
//!   the shared definitions of slices 01/54 (`rd_mem`, `strip_pac_impl`
//!   stay C-owned in `memory.c` for now); this file is intentionally
//!   self-contained until then.
//! - Thread the CPU in: C operates on the `_Thread_local Cpu cpu`
//!   global. Like slice 01, this port takes `&mut Cpu`; integration
//!   must thread it through `host_call_dispatch` or sync it with the C
//!   TLS `cpu` around the dispatch call. `true` maps to C's
//!   `cpu.pc = strip_pac(cpu.x[30]); return;` after setting `x0`.
//! - Call site: at the C position (`hostcall.c:1708`, after the
//!   `proc_pidpath` case, before `_tlv_bootstrap`), entered only when
//!   the import name is exactly `"sysctlbyname"`. A `false` return must
//!   continue the dispatch chain to the generic host call untouched.
//! - Guest errno cell: replace the host-`errno` writes with the single
//!   guest setter when it lands (`agents-next/46-errno-sync.md` calls
//!   out exactly these two sites). Until then keep the one seam below.
//! - Future work, not in C today: the MIB-form intercept —
//!   `sysctl(mib, …)` synthesis for `CTL_HW` leaves and
//!   `sysctlnametomib`, with runtime-learned dynamic MIB ids, tl-private
//!   MIBs for arm-only names, write refusal (`EPERM`), typed `ZERO`
//!   answers for `hw.optional.x86_*` instead of fallthrough, and an
//!   exact-match table replacing the `nm[15]` heuristic above. See
//!   `agents-next/19-sysctl-mib.md` (policy in
//!   `agents-node/08-sysctl-features.md`). One canonical
//!   `{name, kind, value}` table should serve both forms so they
//!   cannot diverge; `classify_sysctlbyname` is that table's byname
//!   half, minus the heuristic above.

use std::ffi::c_int;
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (values preserved from the C block)
// ---------------------------------------------------------------------------

/// Darwin `ENOENT` (`errno` for the `kind == 4` suppressed prefixes).
pub const ENOENT: c_int = 2;
/// Darwin `ENOMEM` (short/null `oldlenp` for a synthesized answer).
pub const ENOMEM: c_int = 12;

/// Bytes of the guest name copied by the C loop: `for (i = 0; i < 120; …)`.
pub const SYSCTLBYNAME_NAME_READ_MAX: usize = 120;
/// C buffer size: `char nm[128]`.
pub const SYSCTLBYNAME_NAME_BUF_LEN: usize = 128;

/// `hw.cputype` answer: `CPU_TYPE_ARM64` (`0x0100000C`), as a C `int64_t`.
pub const CPU_TYPE_ARM64: i64 = 0x0100_000C;
/// String answer for the `hw.machine*` group: C `sval = "arm64"`.
pub const SYNTH_ARM64_STR: &str = "arm64";

// ---------------------------------------------------------------------------
// Shared CPU state, defined locally for this slice (see TODOs)
// ---------------------------------------------------------------------------

/// Mirrors `Cpu` in `tl.h:61`: `x[31]` (x30 is the last slot), `sp`, `pc`,
/// flags `N,Z,C,V`, `v[32][2]`. Only `x` and `pc` are touched here.
/// A fresh value is all-zero, matching the zero-initialised C thread-local.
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

// ---------------------------------------------------------------------------
// C interop declarations (std only, no crates)
// ---------------------------------------------------------------------------

extern "C" {
    /// `memory.c` — `uint64_t rd_mem(uint64_t addr, int size)` (`tl.h:54`):
    /// guarded guest-memory read; the name is fetched byte by byte (size 1).
    fn rd_mem(addr: u64, size: c_int) -> u64;
    /// `memory.c:181` — `strip_pac_impl`, reached via the `tl.h:58` inline.
    fn strip_pac_impl(a: u64) -> u64;
    /// Darwin `__error`: `errno` is `*__error()` (the C `errno` macro).
    /// This is the host cell C writes today; see the errno TODO above.
    fn __error() -> *mut c_int;
}

/// Port of the `tl.h:58` inline wrapper: `strip_pac` forwards to
/// `strip_pac_impl`. Every handled exit in the C block sets
/// `cpu.pc = strip_pac(cpu.x[30])` through this.
#[inline]
pub fn strip_pac(a: u64) -> u64 {
    // SAFETY: plain integer argument, as in C.
    unsafe { strip_pac_impl(a) }
}

/// The single `errno = …` seam: writes the host errno cell exactly as the
/// C block does (`errno = ENOENT` / `errno = ENOMEM`).
fn set_host_errno(e: c_int) {
    // SAFETY: `__error` returns the thread's errno cell on Darwin; it is
    // always valid to write, matching C's `errno = e`.
    unsafe {
        *__error() = e;
    }
}

// ---------------------------------------------------------------------------
// Synthesis table (hostcall.c:1711-1716)
// ---------------------------------------------------------------------------

/// The synthesized answer for a name, or the `kind == 4` suppression.
/// C kinds: 1 = string (`sval`), 2 = int32 (`ival`), 4 = `ENOENT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SynthAnswer {
    /// `kind == 1`: C string; needed size is `len + 1` (NUL included).
    Str(&'static str),
    /// `kind == 2`: C `int64_t` narrowed to `uint32_t`, copied as 4 bytes.
    Int32(i64),
    /// `kind == 4`: fail with `ENOENT` before any size handling.
    Unsupported,
}

/// Needed `*oldlenp` size for an answer: `strlen(sval) + 1` for strings,
/// 4 for integers. `Unsupported` never reaches the size protocol in C
/// (it returns first), so its 0 here is a placeholder, never written.
pub const fn synth_need(answer: SynthAnswer) -> u64 {
    match answer {
        SynthAnswer::Str(s) => (s.len() + 1) as u64,
        SynthAnswer::Int32(_) => 4,
        SynthAnswer::Unsupported => 0,
    }
}

/// The guest name as a byte slice: up to the first NUL, or the whole
/// buffer when no NUL was copied within the 120-byte read cap.
fn cstr_view(nm: &[u8; SYSCTLBYNAME_NAME_BUF_LEN]) -> &[u8] {
    match nm.iter().position(|&b| b == 0) {
        Some(i) => &nm[..i],
        None => &nm[..],
    }
}

/// Classify the copied name buffer exactly as the C `if`/`else if` chain
/// at `hostcall.c:1712-1716` (order preserved). Returns `None` for
/// `kind == 0`: no synthesis, no suppression — fall through to the
/// generic host call.
///
/// The `nm[15]`/`nm[16]` probe in the first group is the C heuristic
/// transcribed literally; see the header notes on its dead branch.
pub fn classify_sysctlbyname(nm: &[u8; SYSCTLBYNAME_NAME_BUF_LEN]) -> Option<SynthAnswer> {
    let name = cstr_view(nm);
    let is = |lit: &[u8]| name == lit;
    if is(b"hw.machine") || is(b"hw.machine_arch") || is(b"hw.cpu64bit_capable") {
        if nm[15] == b'6' && nm[16] == b'4' {
            Some(SynthAnswer::Int32(1))
        } else {
            Some(SynthAnswer::Str(SYNTH_ARM64_STR))
        }
    } else if is(b"hw.optional.arm64")
        || is(b"hw.optional.neon")
        || is(b"hw.optional.floatingpoint")
    {
        Some(SynthAnswer::Int32(1))
    } else if is(b"hw.cputype") {
        Some(SynthAnswer::Int32(CPU_TYPE_ARM64))
    } else if is(b"hw.cpusubtype") {
        Some(SynthAnswer::Int32(0))
    } else if name.starts_with(b"hw.optional.sse")
        || name.starts_with(b"hw.optional.avx")
        || name.starts_with(b"machdep.cpu.")
        || name.starts_with(b"kern.crypto.")
    {
        Some(SynthAnswer::Unsupported)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Guest name read (hostcall.c:1709-1710)
// ---------------------------------------------------------------------------

/// Copy the guest name into a zero-filled 128-byte buffer with the C
/// loop, with the reader as a parameter so the copying can be exercised
/// without the C `rd_mem` registry:
///
/// ```c
/// char nm[128]; nm[0] = 0;
/// if (cpu.x[0]) for (int i = 0; i < 120; i++) {
///     char c = (char)rd_mem(cpu.x[0] + i, 1);
///     nm[i] = c; if (!c) break; nm[127] = 0;
/// }
/// ```
///
/// Differences from C, both unobservable for defined behaviour (see
/// header): the buffer is zero-initialised rather than stack garbage
/// beyond the copied prefix, and `nm[127] = 0` per iteration is a no-op.
pub fn read_sysctl_name_with(
    name_ptr: u64,
    read_byte: impl Fn(u64, c_int) -> u64,
) -> [u8; SYSCTLBYNAME_NAME_BUF_LEN] {
    let mut nm = [0u8; SYSCTLBYNAME_NAME_BUF_LEN];
    if name_ptr != 0 {
        for i in 0..SYSCTLBYNAME_NAME_READ_MAX {
            let c = read_byte(name_ptr + i as u64, 1) as u8;
            nm[i] = c;
            if c == 0 {
                break;
            }
            nm[SYSCTLBYNAME_NAME_BUF_LEN - 1] = 0;
        }
    }
    nm
}

/// `read_sysctl_name_with` against the C `rd_mem` (`memory.c`).
pub fn read_sysctl_name(name_ptr: u64) -> [u8; SYSCTLBYNAME_NAME_BUF_LEN] {
    read_sysctl_name_with(name_ptr, |addr, size| {
        // SAFETY: `rd_mem` is the C guarded guest-memory read.
        unsafe { rd_mem(addr, size) }
    })
}

// ---------------------------------------------------------------------------
// Size/errno protocol for a synthesized answer (hostcall.c:1717-1726)
// ---------------------------------------------------------------------------

/// Apply one classified answer with the C protocol, returning the value
/// for `x0` (0 on success, `u64::MAX` representing C's `(uint64_t)-1`).
/// `oldp`/`oldlenp` are the raw guest pointers from `x1`/`x2` (guest
/// buffers are identity-mapped host pointers in this process, as the C
/// `memcpy` relies on); either may be null. `set_errno` is invoked at
/// most once, with `ENOENT` or `ENOMEM`, mirroring the C assignments.
///
/// # Safety
/// `oldp` must be null or writable for the needed size when the call
/// succeeds; `oldlenp` must be null or a valid writable `u64` (the C
/// `uint64_t *`). As in C, no guest-side validation is performed.
pub unsafe fn apply_sysctlbyname_answer(
    answer: SynthAnswer,
    oldp: *mut u8,
    oldlenp: *mut u64,
    set_errno: impl FnOnce(c_int),
) -> u64 {
    // kind == 4 first: -1/ENOENT on every form, *oldlenp untouched.
    if matches!(answer, SynthAnswer::Unsupported) {
        set_errno(ENOENT);
        return u64::MAX;
    }
    let need = synth_need(answer);
    // Size query: report the needed size (if asked) and succeed.
    if oldp.is_null() {
        if !oldlenp.is_null() {
            // SAFETY: checked non-null above; caller guarantees validity.
            unsafe { *oldlenp = need };
        }
        return 0;
    }
    // Null or too-small length: report the needed size, ENOMEM, no copy.
    if oldlenp.is_null() || unsafe { *oldlenp } < need {
        if !oldlenp.is_null() {
            // SAFETY: checked non-null above; caller guarantees validity.
            unsafe { *oldlenp = need };
        }
        set_errno(ENOMEM);
        return u64::MAX;
    }
    match answer {
        SynthAnswer::Str(s) => {
            // SAFETY: oldp is non-null and *oldlenp >= need here, and
            // `need == s.len() + 1` covers the terminating NUL write.
            unsafe {
                ptr::copy_nonoverlapping(s.as_ptr(), oldp, s.len());
                ptr::write(oldp.add(s.len()), 0);
            }
        }
        SynthAnswer::Int32(v) => {
            let v32 = v as u32;
            // SAFETY: as above; copies exactly the 4 C `memcpy` bytes.
            unsafe {
                ptr::copy_nonoverlapping(&v32 as *const u32 as *const u8, oldp, 4);
            }
        }
        SynthAnswer::Unsupported => unreachable!("handled before the size protocol"),
    }
    // SAFETY: oldlenp is non-null and dereferenceable on this path.
    unsafe { *oldlenp = need };
    0
}

// ---------------------------------------------------------------------------
// Dispatch glue (hostcall.c:1708-1728 as a whole)
// ---------------------------------------------------------------------------

/// The `sysctlbyname` block with its C dependencies as parameters:
/// returns `true` when the call was handled (C's `return` after setting
/// `x0` and `pc = strip_pac(x30)`), `false` for `kind == 0` — the CPU is
/// then untouched and the caller falls through to the generic host call
/// with the original `x0..x2`, as C does.
///
/// Precondition (as at the C call site): the dispatching caller has
/// already matched the import name exactly `"sysctlbyname"`.
pub fn try_handle_sysctlbyname_with(
    cpu: &mut Cpu,
    read_byte: impl Fn(u64, c_int) -> u64,
    strip_pac_fn: impl Fn(u64) -> u64,
    set_errno: impl Fn(c_int),
) -> bool {
    let nm = read_sysctl_name_with(cpu.x[0], read_byte);
    let Some(answer) = classify_sysctlbyname(&nm) else {
        return false;
    };
    // SAFETY: x1/x2 are the guest oldp/oldlenp pointer pair, identity
    // mapped exactly as the C block treats them; nulls are handled by
    // the protocol in `apply_sysctlbyname_answer`.
    let ret = unsafe {
        apply_sysctlbyname_answer(
            answer,
            cpu.x[1] as *mut u8,
            cpu.x[2] as *mut u64,
            set_errno,
        )
    };
    cpu.x[0] = ret;
    cpu.pc = strip_pac_fn(cpu.x[30]);
    true
}

/// `try_handle_sysctlbyname_with` against the real C dependencies:
/// `rd_mem` and `strip_pac_impl` from `memory.c`, host `errno` via
/// `__error`. Precondition as on the `_with` form.
pub fn try_handle_sysctlbyname(cpu: &mut Cpu) -> bool {
    try_handle_sysctlbyname_with(
        cpu,
        |addr, size| {
            // SAFETY: `rd_mem` is the C guarded guest-memory read.
            unsafe { rd_mem(addr, size) }
        },
        strip_pac,
        set_host_errno,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Zero-filled 128-byte name buffer holding `s` (test names are short).
    fn nm_of(s: &str) -> [u8; SYSCTLBYNAME_NAME_BUF_LEN] {
        let mut nm = [0u8; SYSCTLBYNAME_NAME_BUF_LEN];
        nm[..s.len()].copy_from_slice(s.as_bytes());
        nm
    }

    #[test]
    fn machine_group_answers_arm64_string_including_cpu64bit_capable() {
        // The nm[15]/nm[16] probe, transcribed from C, never fires for
        // the three reachable names: bytes are (0,0), (0,0), (b'a',b'b').
        assert_eq!(nm_of("hw.machine")[15], 0);
        assert_eq!(nm_of("hw.machine_arch")[15], 0);
        let capable = nm_of("hw.cpu64bit_capable");
        assert_eq!((capable[15], capable[16]), (b'a', b'b'));
        for name in ["hw.machine", "hw.machine_arch", "hw.cpu64bit_capable"] {
            assert_eq!(
                classify_sysctlbyname(&nm_of(name)),
                Some(SynthAnswer::Str("arm64")),
                "{name}"
            );
        }
        assert_eq!(synth_need(SynthAnswer::Str("arm64")), 6);
    }

    #[test]
    fn optional_and_cpu_answers_are_int32() {
        for name in [
            "hw.optional.arm64",
            "hw.optional.neon",
            "hw.optional.floatingpoint",
        ] {
            assert_eq!(
                classify_sysctlbyname(&nm_of(name)),
                Some(SynthAnswer::Int32(1)),
                "{name}"
            );
        }
        assert_eq!(
            classify_sysctlbyname(&nm_of("hw.cputype")),
            Some(SynthAnswer::Int32(0x0100_000C))
        );
        assert_eq!(
            classify_sysctlbyname(&nm_of("hw.cpusubtype")),
            Some(SynthAnswer::Int32(0))
        );
        assert_eq!(synth_need(SynthAnswer::Int32(1)), 4);
    }

    #[test]
    fn x86_only_prefixes_are_suppressed_not_synthesized() {
        for name in [
            "hw.optional.sse",
            "hw.optional.sse4_1",
            "hw.optional.avx",
            "hw.optional.avx2_0",
            "machdep.cpu.brand_string",
            "machdep.cpu.features",
            "kern.crypto.sha256",
        ] {
            assert_eq!(
                classify_sysctlbyname(&nm_of(name)),
                Some(SynthAnswer::Unsupported),
                "{name}"
            );
        }
        // strncmp needs the full prefix: one byte short does not match.
        for name in ["hw.optional.ss", "hw.optional.s", "kern.crypto", "machdep.cpu"] {
            assert_eq!(classify_sysctlbyname(&nm_of(name)), None, "{name}");
        }
    }

    #[test]
    fn unlisted_and_empty_names_fall_through() {
        for name in [
            "",
            "hw.memsize",
            "hw.ncpu",
            "kern.osrelease",
            "hw.optional.armv8_crc32",
            "hw.machine2",
        ] {
            assert_eq!(classify_sysctlbyname(&nm_of(name)), None, "{name}");
        }
    }

    #[test]
    fn overlong_name_classifies_on_first_120_bytes_like_c_strncmp() {
        // No NUL within the 120-byte copy: the sse prefix (first 15
        // bytes) still matches, exactly as C's strncmp would see it.
        let mut nm = [0u8; SYSCTLBYNAME_NAME_BUF_LEN];
        nm[..15].copy_from_slice(b"hw.optional.sse");
        for b in &mut nm[15..SYSCTLBYNAME_NAME_READ_MAX] {
            *b = b'x';
        }
        assert_eq!(
            classify_sysctlbyname(&nm),
            Some(SynthAnswer::Unsupported)
        );
    }

    #[test]
    fn string_answer_copies_value_and_nul() {
        let mut buf = [0xAAu8; 8];
        let mut len: u64 = 8;
        let err = Cell::new(-1);
        let ret = unsafe {
            apply_sysctlbyname_answer(
                SynthAnswer::Str("arm64"),
                buf.as_mut_ptr(),
                &mut len,
                |e| err.set(e),
            )
        };
        assert_eq!(ret, 0);
        assert_eq!(err.get(), -1, "success preserves errno");
        assert_eq!(len, 6);
        assert_eq!(&buf[..6], &b"arm64\0"[..]);
        assert_eq!(&buf[6..], &[0xAA, 0xAA][..], "nothing past need is written");
    }

    #[test]
    fn int32_answer_copies_four_little_endian_bytes() {
        let mut buf = [0xAAu8; 8];
        let mut len: u64 = 4;
        let err = Cell::new(-1);
        let ret = unsafe {
            apply_sysctlbyname_answer(
                SynthAnswer::Int32(CPU_TYPE_ARM64),
                buf.as_mut_ptr(),
                &mut len,
                |e| err.set(e),
            )
        };
        assert_eq!(ret, 0);
        assert_eq!(&buf[..4], &[0x0C, 0x00, 0x00, 0x01][..]); // 0x0100000C LE
        assert_eq!(len, 4);
        assert_eq!(err.get(), -1);
    }

    #[test]
    fn size_query_reports_need_for_both_kinds() {
        for (answer, need) in [
            (SynthAnswer::Str("arm64"), 6u64),
            (SynthAnswer::Int32(1), 4u64),
        ] {
            let mut len: u64 = 999;
            let err = Cell::new(-1);
            let ret = unsafe {
                apply_sysctlbyname_answer(answer, ptr::null_mut(), &mut len, |e| err.set(e))
            };
            assert_eq!(ret, 0);
            assert_eq!(len, need);
            assert_eq!(err.get(), -1);
        }
    }

    #[test]
    fn size_query_with_null_oldlenp_is_silent_success() {
        // C-faithful quirk: oldp NULL is checked before oldlenp, and the
        // size store is guarded, so both-null returns 0 with no errno.
        let err = Cell::new(-1);
        let ret = unsafe {
            apply_sysctlbyname_answer(
                SynthAnswer::Str("arm64"),
                ptr::null_mut(),
                ptr::null_mut(),
                |e| err.set(e),
            )
        };
        assert_eq!(ret, 0);
        assert_eq!(err.get(), -1);
    }

    #[test]
    fn short_buffer_and_null_oldlenp_are_enomem_without_copying() {
        // Too-small *oldlenp: size reported, buffer untouched.
        let mut buf = [0xAAu8; 8];
        let mut len: u64 = 5;
        let err = Cell::new(-1);
        let ret = unsafe {
            apply_sysctlbyname_answer(
                SynthAnswer::Str("arm64"),
                buf.as_mut_ptr(),
                &mut len,
                |e| err.set(e),
            )
        };
        assert_eq!(ret, u64::MAX);
        assert_eq!(len, 6);
        assert_eq!(err.get(), ENOMEM);
        assert_eq!(buf, [0xAAu8; 8]);

        // Non-null oldp with null oldlenp: same ENOMEM path, no deref.
        let err = Cell::new(-1);
        let ret = unsafe {
            apply_sysctlbyname_answer(
                SynthAnswer::Int32(1),
                buf.as_mut_ptr(),
                ptr::null_mut(),
                |e| err.set(e),
            )
        };
        assert_eq!(ret, u64::MAX);
        assert_eq!(err.get(), ENOMEM);
        assert_eq!(buf, [0xAAu8; 8]);
    }

    #[test]
    fn suppressed_answer_is_enoent_even_for_size_query() {
        let mut len: u64 = 999;
        let err = Cell::new(-1);
        let ret = unsafe {
            apply_sysctlbyname_answer(
                SynthAnswer::Unsupported,
                ptr::null_mut(),
                &mut len,
                |e| err.set(e),
            )
        };
        assert_eq!(ret, u64::MAX);
        assert_eq!(err.get(), ENOENT);
        assert_eq!(len, 999, "*oldlenp untouched for kind 4");
    }

    #[test]
    fn name_read_is_bounded_at_120_bytes_and_stops_at_nul() {
        // Guest image at a fake base; reader serves image bytes.
        let base: u64 = 0x1000_0000;
        let mut image = vec![b'x'; 300];
        image[..11].copy_from_slice(b"hw.machine\0");
        let nm = read_sysctl_name_with(base, |addr, size| {
            assert_eq!(size, 1);
            image[(addr - base) as usize] as u64
        });
        assert_eq!(cstr_view(&nm), &b"hw.machine"[..]);

        // No NUL in range: exactly 120 bytes copied, rest stays zero.
        let nm = read_sysctl_name_with(base, |_, _| u64::from(b'y'));
        let copied = nm[..SYSCTLBYNAME_NAME_READ_MAX].iter().all(|&b| b == b'y');
        assert!(copied);
        assert_eq!(nm[SYSCTLBYNAME_NAME_READ_MAX], 0);

        // Null name pointer: reader never consulted, empty name.
        let nm = read_sysctl_name_with(0, |_, _| panic!("must not read"));
        assert_eq!(cstr_view(&nm), &b""[..]);
        assert_eq!(classify_sysctlbyname(&nm), None);
    }

    fn dispatch_with_name(
        guest_name: &[u8],
        buf: &mut [u8; 16],
        len: &mut u64,
        err: &Cell<c_int>,
    ) -> (bool, Cpu) {
        // Guest name lives in a Vec; reader maps fake-base addresses in.
        let base: u64 = 0x1000_0000;
        let mut image = vec![0u8; guest_name.len() + 1];
        image[..guest_name.len()].copy_from_slice(guest_name);
        let mut cpu = Cpu::default();
        cpu.x[0] = base;
        cpu.x[1] = buf.as_mut_ptr() as u64;
        cpu.x[2] = len as *mut u64 as u64;
        cpu.x[3] = 0xDEAD; // newp: must be ignored (C never reads x3)
        cpu.x[4] = 7; // newlen: likewise ignored
        cpu.x[30] = 0xABCD_0000_0000_1004;
        cpu.pc = 0x5555;
        let handled = try_handle_sysctlbyname_with(
            &mut cpu,
            |addr, size| {
                assert_eq!(size, 1);
                u64::from(image[(addr - base) as usize])
            },
            |a| a & 0x0000_FFFF_FFFF_FFFF, // stand-in strip for the test
            |e| err.set(e),
        );
        (handled, cpu)
    }

    #[test]
    fn handled_call_sets_x0_and_stripped_pc_and_ignores_newp() {
        let mut buf = [0xAAu8; 16];
        let mut len: u64 = 16;
        let err = Cell::new(-1);
        let (handled, cpu) = dispatch_with_name(b"hw.machine", &mut buf, &mut len, &err);
        assert!(handled);
        assert_eq!(cpu.x[0], 0);
        assert_eq!(cpu.pc, 0x1004, "pc = strip_pac(x30)");
        assert_eq!(&buf[..6], &b"arm64\0"[..]);
        assert_eq!(len, 6);
        assert_eq!(err.get(), -1);
    }

    #[test]
    fn suppressed_call_sets_minus_one_and_enoent() {
        let mut buf = [0xAAu8; 16];
        let mut len: u64 = 16;
        let err = Cell::new(-1);
        let (handled, cpu) =
            dispatch_with_name(b"hw.optional.sse4_2", &mut buf, &mut len, &err);
        assert!(handled);
        assert_eq!(cpu.x[0], u64::MAX);
        assert_eq!(cpu.pc, 0x1004);
        assert_eq!(err.get(), ENOENT);
        assert_eq!(len, 16, "*oldlenp untouched");
        assert_eq!(buf, [0xAAu8; 16]);
    }

    #[test]
    fn unlisted_name_falls_through_with_cpu_untouched() {
        let mut buf = [0xAAu8; 16];
        let mut len: u64 = 16;
        let err = Cell::new(-1);
        let (handled, cpu) = dispatch_with_name(b"hw.memsize", &mut buf, &mut len, &err);
        assert!(!handled);
        assert_eq!(cpu.x[0], 0x1000_0000, "x0 still holds the name pointer");
        assert_eq!(cpu.pc, 0x5555);
        assert_eq!(len, 16);
        assert_eq!(err.get(), -1);
        assert_eq!(buf, [0xAAu8; 16]);
    }
}
