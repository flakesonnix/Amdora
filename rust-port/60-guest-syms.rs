//! Slice 60 — guest symbol table: FNV-1a hash, 1024-probe linear
//! lookup/insert, first-wins dedup, `MAX_GUEST_SYMS` cap, and the
//! `g_dl_capture` hook.
//!
//! C sources ported:
//! - `src/hostcall.c:20-24` — storage declarations: `MAX_GUEST_SYMS
//!   200000`, `GuestSym g_guest_syms[MAX_GUEST_SYMS]` + `g_nguest_syms`,
//!   `GUEST_SYM_HASH_SIZE 262144`, `int32_t g_guest_hash[...]` +
//!   `g_guest_hash_init` (storage stays C-owned; see TODO 1).
//! - `src/hostcall.c:25` — `guest_sym_hash`: 32-bit FNV-1a
//!   (offset 2166136261, prime 16777619, over `unsigned char` bytes up
//!   to the NUL), result masked with `GUEST_SYM_HASH_SIZE - 1`.
//! - `src/hostcall.c:31-40` — `guest_sym_lookup`: lazy `0xFF` fill of
//!   the hash table (`-1` = empty), then up to 1024 linear probes
//!   from the masked hash; first empty slot ends the search with 0,
//!   a `strcmp` hit returns the stored address, exhausting all 1024
//!   probes also returns 0.
//! - `src/hostcall.c:41` — `g_dl_capture` / `_n` / `_cap` / `_on`
//!   declarations (per-image `dlsym` capture buffer).
//! - `src/hostcall.c:42-66` — `guest_sym_add`: `ensureSlot` trace,
//!   zero-address early return, capture append (doubling growth from
//!   256, before cap and dedup), `MAX_GUEST_SYMS` cap return,
//!   first-wins dedup via `guest_sym_lookup`, `strdup` append, then
//!   1024-probe hash insertion.
//! - `src/tl.h:68,73-79,124-125` — `MAX_GUEST_SYMS`, `GuestSym
//!   { char *name; uint64_t addr; }`, and the extern declarations of
//!   the table, hash, counters, and capture globals.
//!
//! Preserved C semantics (including quirks — do not "fix"):
//! - Hash: FNV-1a over the name bytes excluding the NUL; masking is
//!   applied once at the end (`h & 262143`), giving a power-of-two
//!   table index. Multiplication wraps in 32 bits.
//! - Lookup stops at the first empty (`< 0`) hash slot — correct only
//!   because insertion uses the same linear probing — and gives up
//!   after exactly 1024 probes, returning 0 either way. That 0 is
//!   also the not-found result, and stored addresses are never 0
//!   because `guest_sym_add` rejects `addr == 0`, so lookup's 0
//!   cannot be distinguished from a (nonexistent) stored zero.
//! - `guest_sym_add` order is load-bearing and kept verbatim:
//!   (1) `ensureSlot` trace (with its `guest_sym_lookup` side effect
//!   of lazily initialising the hash), (2) `addr == 0` return,
//!   (3) `g_dl_capture` append when armed — duplicates and
//!   over-cap adds are still captured, capture never dedups —
//!   (4) `g_nguest_syms >= MAX_GUEST_SYMS` silent return,
//!   (5) first-wins: an existing lookup hit returns without
//!   overwriting the earlier address, (6) append entry + count,
//!   (7) hash insertion over up to 1024 probes.
//! - SILENT INSERT FAILURE (kept deliberately, per slice spec): if
//!   all 1024 probe positions are occupied, the entry appended in
//!   step (6) stays in `g_guest_syms` and stays counted in
//!   `g_nguest_syms`, but gets no hash slot. The function still
//!   returns normally — the only trace is the `TL_TRACE_DL` line in
//!   step (7)'s failure branch (`name=%.80s`, i.e. truncated to 80
//!   bytes). The orphaned entry is thereafter unreachable through
//!   `guest_sym_lookup` (which scans the same 1024 non-matching
//!   slots and returns 0), so a later `guest_sym_add` of the same
//!   name passes the first-wins test and appends a second orphan,
//!   consuming another cap slot each time. This wastes table space
//!   and loses the symbol; it is observable C behaviour, preserved
//!   here as `GuestSymAddOutcome::HashInsertFailedOrphaned` and
//!   pinned by a unit test, not repaired.
//! - No locking: C `guest_sym_lookup`/`guest_sym_add` take no lock
//!   (some callers hold `g_imports_lock` or a loader lock around
//!   them, others do not). The wrappers below likewise take none;
//!   see TODO 3.
//! - Names are `strdup`ed copies never freed (process-lifetime
//!   table), in both the main table and the capture buffer,
//!   exactly as in C.
//! - Traces: `TL_TRACE_DL` is `getenv(...) != NULL` in C
//!   (set-but-empty still traces), reproduced with
//!   `env::var_os(..).is_some()`; `%#llx` renders `0x…` but plain
//!   `0` for zero (see `c_hex`).
//! - Defensive divergences, only where C would crash (marked
//!   `DEVIATION:` below): a null `name` returns 0 / returns early
//!   instead of dereferencing it in the hash/`strstr`; a null entry
//!   name or a hash index past `g_nguest_syms` counts as a
//!   non-match instead of `strcmp(NULL, …)` / out-of-bounds read;
//!   a failed `realloc` of the capture buffer keeps the old buffer
//!   instead of writing through null. None are reachable under the
//!   C invariants (callers pass valid C strings; `strdup` failure
//!   is the only realistic path to a null stored name).
//!
//! Integration TODOs:
//! 1. Cut over storage + functions atomically. Today storage stays
//!    in `hostcall.c:20-24,41` behind the `extern "C"` block below
//!    and only the logic moves. Either keep the C storage and
//!    delete the C function bodies at `hostcall.c:25,31-66`, or move
//!    the definitions into Rust and delete the extern block — do
//!    not define the same globals twice.
//! 2. Deduplicate `GuestSym` with slice 49
//!    (`49-loader-runtime-load.rs`), which defines the identical
//!    `#[repr(C)]` struct for the `g_dl_capture` buffer type; keep
//!    one definition at integration.
//! 3. Locking audit: C lookup/add are unlocked, so concurrent
//!    add-vs-add/lookup races (lost append, torn hash init) exist
//!    in C and are preserved here. Before adding any lock, audit
//!    callers that already hold one (`resolve_symbol` holds
//!    `g_imports_lock` across its `guest_sym_lookup` at
//!    `hostcall.c:95`; loader phase-1 registration is effectively
//!    single-threaded) to avoid self-deadlock.
//! 4. Out-of-scope direct append, preserved elsewhere: the
//!    underscore-variant loop at `loader.c:343-349` writes
//!    `g_guest_syms[g_nguest_syms++]` directly without hash
//!    insertion (and its `!guest_sym_lookup(alt)` guard therefore
//!    keeps passing for repeats), so those entries consume cap
//!    slots while staying unreachable via lookup — the same orphan
//!    shape as the insert-failure path above. Routing it through
//!    `guest_sym_add` would also change capture behaviour; not
//!    done in this slice.
//! 5. Capture ownership is unchanged: `loader.c` arms
//!    `g_dl_capture_on` around the root `dep_phase1` (slice 49) and
//!    the `dlopen` handler in `hostcall.c` takes the buffer over
//!    (`im->syms = g_dl_capture`, counters reset). This slice only
//!    appends/grows (256, then doubling) at the C point in the
//!    sequence — after the zero-address return, before cap/dedup.
//! 6. Decide separately whether the silent hash-insert failure
//!    should ever be repaired (rollback of the orphaned append, or
//!    a wider probe). Until then `g_nguest_syms` can grow past the
//!    reachable symbol count and the cap can be exhausted by
//!    orphans; both are faithful to C.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::io::Write as _;
use std::ptr;

// ---------------------------------------------------------------------------
// Constants (hostcall.c:20-25, tl.h:68)
// ---------------------------------------------------------------------------

/// `MAX_GUEST_SYMS 200000` — hard cap on `g_guest_syms` appends.
/// In the core below the cap is the borrowed slice length; the
/// production wrappers pass the full `[GuestSym; MAX_GUEST_SYMS]`.
pub const MAX_GUEST_SYMS: usize = 200_000;

/// `GUEST_SYM_HASH_SIZE 262144` (2^18) — hash slots, `int32_t` indices
/// into `g_guest_syms`, `-1` empty.
pub const GUEST_SYM_HASH_SIZE: usize = 262_144;

/// `GUEST_SYM_HASH_SIZE - 1` — the FNV-1a mask (`0x3FFFF`).
pub const GUEST_SYM_HASH_MASK: u32 = 0x0003_FFFF;

/// Probe budget shared by lookup and insertion (`probe < 1024`).
pub const GUEST_SYM_MAX_PROBE: usize = 1024;

/// First `g_dl_capture` capacity: `cap = cap ? cap*2 : 256`.
pub const DL_CAPTURE_INITIAL_CAP: c_int = 256;

/// FNV-1a 32-bit offset basis (`2166136261u`).
const FNV1A_OFFSET_BASIS: u32 = 2_166_136_261;
/// FNV-1a 32-bit prime (`16777619u`).
const FNV1A_PRIME: u32 = 16_777_619;

/// Substring gated on by the `ensureSlot` trace (`strstr` argument).
const TRACE_ENSURE_SLOT_NEEDLE: &[u8] = b"ensureSlot";

// ---------------------------------------------------------------------------
// FNV-1a hash (hostcall.c:25)
// ---------------------------------------------------------------------------

/// Raw 32-bit FNV-1a over `bytes` (C: xor each `unsigned char`, then
/// multiply by the prime, all modulo 2^32). `wrapping_mul` is
/// required: the C `unsigned` overflow is defined wraparound.
pub fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut h = FNV1A_OFFSET_BASIS;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(FNV1A_PRIME);
    }
    h
}

/// Production-masked hash of a C name — port of the `static`
/// `guest_sym_hash` at `hostcall.c:25`. The bytes are the name up
/// to (excluding) its NUL, as `CStr::to_bytes` yields.
pub fn guest_sym_hash(name: &CStr) -> u32 {
    fnv1a_32(name.to_bytes()) & GUEST_SYM_HASH_MASK
}

/// Byte-slice form of [`guest_sym_hash`] for Rust callers that do
/// not hold a `CStr`.
pub fn guest_sym_hash_bytes(bytes: &[u8]) -> u32 {
    fnv1a_32(bytes) & GUEST_SYM_HASH_MASK
}

// ---------------------------------------------------------------------------
// GuestSym (tl.h:73) and C interop declarations (std only)
// ---------------------------------------------------------------------------

/// `tl.h:73` `typedef struct { char *name; uint64_t addr; } GuestSym;`
/// — layout-compatible entry of `g_guest_syms` and `g_dl_capture`.
/// `name` is a `strdup`ed, C-owned string (never freed), identical
/// in shape to slice 49's definition (see TODO 2).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GuestSym {
    pub name: *mut c_char,
    pub addr: u64,
}

extern "C" {
    // Table storage owned by hostcall.c:20-24 (see TODO 1).
    pub static mut g_guest_syms: [GuestSym; MAX_GUEST_SYMS];
    pub static mut g_nguest_syms: c_int;
    pub static mut g_guest_hash: [i32; GUEST_SYM_HASH_SIZE];
    pub static mut g_guest_hash_init: c_int;
    // Capture buffer owned by hostcall.c:41 (see TODO 5).
    pub static mut g_dl_capture: *mut GuestSym;
    pub static mut g_dl_capture_n: c_int;
    pub static mut g_dl_capture_cap: c_int;
    pub static mut g_dl_capture_on: c_int;

    /// Allocates a copy of a C string; result is never freed, as in C.
    fn strdup(s: *const c_char) -> *mut c_char;
    /// Capture-buffer growth (`hostcall.c:46`).
    fn realloc(ptr: *mut c_void, size: usize) -> *mut c_void;
}

// ---------------------------------------------------------------------------
// Core table over borrowed slices (cap = slice length, hash = slice)
// ---------------------------------------------------------------------------

/// What one [`GuestSymTable::add`] did, in C step order. The C
/// function returns `void`; this enum exists so tests and the
/// wrapper's insert-failure trace can observe the outcome without
/// changing any stored state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestSymAddOutcome {
    /// `addr == 0`: returned before capture, cap check, and dedup.
    ZeroAddr,
    /// `g_nguest_syms >= MAX_GUEST_SYMS`: silent return (capture, if
    /// armed, has already happened in the wrapper — as in C).
    TableFull,
    /// `guest_sym_lookup(name) != 0`: first registration wins, the
    /// existing address is kept, nothing is appended.
    DuplicateFirstWins,
    /// Entry appended and its slot claimed in the hash table.
    Inserted,
    /// Entry appended and counted, but all 1024 probe slots were
    /// occupied: no hash slot was claimed and the symbol is
    /// unreachable via lookup. SILENT in C except for the optional
    /// `TL_TRACE_DL` line — preserved deliberately (see file header).
    HashInsertFailedOrphaned,
}

/// The guest-symbol logic of `hostcall.c:31-66` as safe Rust over
/// borrowed storage: `syms` capacity is `syms.len()` (production:
/// `MAX_GUEST_SYMS`) and the hash table is `hash` (production:
/// `GUEST_SYM_HASH_SIZE` slots, length a power of two). The global
/// wrappers below build one of these over the C tables; unit tests
/// build one over tiny arrays.
///
/// Invariants mirroring C:
/// - `n_syms <= syms.len()`; occupied entries are `syms[..n_syms]`.
/// - `hash_init == false` means `hash` contents are untouched BSS
///   (zeros in C, zeroed arrays in tests) and must not be read as
///   indices until [`Self::ensure_hash_init`] fills `-1`.
/// - Every non-negative hash entry is a valid occupied index
///   `< n_syms`; the converse does NOT hold — orphans from a failed
///   hash insertion (and the direct `loader.c` appends, TODO 4)
///   are counted entries with no hash slot.
pub struct GuestSymTable<'a> {
    syms: &'a mut [GuestSym],
    hash: &'a mut [i32],
    n_syms: usize,
    hash_init: bool,
}

impl<'a> GuestSymTable<'a> {
    /// Empty table over `syms`/`hash`, mirroring process start
    /// (`g_nguest_syms = 0`, `g_guest_hash_init = 0`).
    pub fn new(syms: &'a mut [GuestSym], hash: &'a mut [i32]) -> Self {
        Self {
            syms,
            hash,
            n_syms: 0,
            hash_init: false,
        }
    }

    /// Table over existing storage with pre-loaded counters; the
    /// global wrappers use this after syncing in `g_nguest_syms` /
    /// `g_guest_hash_init`. The count is clamped to the slice as a
    /// defensive measure (C trusts its invariants).
    pub fn with_counts(
        syms: &'a mut [GuestSym],
        hash: &'a mut [i32],
        n_syms: usize,
        hash_init: bool,
    ) -> Self {
        let n = n_syms.min(syms.len());
        Self {
            syms,
            hash,
            n_syms: n,
            hash_init,
        }
    }

    /// Table capacity (`MAX_GUEST_SYMS` in production).
    pub fn capacity(&self) -> usize {
        self.syms.len()
    }

    /// Occupied entries, orphans included (`g_nguest_syms`).
    pub fn n_syms(&self) -> usize {
        self.n_syms
    }

    /// Whether the hash table has had its lazy `-1` fill
    /// (`g_guest_hash_init != 0` in C).
    pub fn is_hash_initialized(&self) -> bool {
        self.hash_init
    }

    /// The occupied entries in append order, orphans included.
    pub fn entries(&self) -> &[GuestSym] {
        &self.syms[..self.n_syms]
    }

    /// The raw hash slots as currently stored (`-1` = empty). Only
    /// meaningful after initialisation; exposed for tests/wrappers
    /// that already operate on the C array.
    pub fn hash_slots(&self) -> &[i32] {
        self.hash
    }

    /// Lazy hash initialisation: `memset(g_guest_hash, 0xFF, …)`
    /// (every byte `0xFF` is `-1` in two's complement). Runs on the
    /// first lookup, or the first add that gets past the cap check,
    /// and never again — re-running it would wipe live insertions.
    pub fn ensure_hash_init(&mut self) {
        if !self.hash_init {
            self.hash.fill(-1);
            self.hash_init = true;
        }
    }

    /// `(masked_hash + probe) & mask` for this table's hash length.
    /// Production length 262144 makes this identical to C's
    /// `(h + probe) & (GUEST_SYM_HASH_SIZE - 1)`; tiny test tables
    /// wrap proportionally sooner.
    fn hash_pos(&self, name: &CStr, probe: usize) -> usize {
        debug_assert!(
            self.hash.len().is_power_of_two(),
            "hash length must be a power of two for mask arithmetic"
        );
        let mask = self.hash.len() - 1;
        let h = (fnv1a_32(name.to_bytes()) as usize) & mask;
        (h + probe) & mask
    }

    /// Port of `guest_sym_lookup` (`hostcall.c:31-40`): lazy-init,
    /// then up to [`GUEST_SYM_MAX_PROBE`] linear probes. Returns the
    /// stored address on a name match (`strcmp` equality), and 0 on
    /// the first empty slot, on probe exhaustion, or when the only
    /// match is an orphan the hash never pointed at.
    ///
    /// Takes `&mut self` because the C lazy init mutates the global
    /// hash table even from this nominally read-only operation.
    pub fn lookup(&mut self, name: &CStr) -> u64 {
        self.ensure_hash_init();
        for probe in 0..GUEST_SYM_MAX_PROBE {
            let pos = self.hash_pos(name, probe);
            let idx = self.hash[pos];
            if idx < 0 {
                return 0; // empty slot: no (further) entry can match
            }
            // DEVIATION (defensive): C indexes `g_guest_syms[idx]`
            // unconditionally; an out-of-range index or null name is
            // unreachable under the table invariants and would crash
            // there. Treat as a non-match here.
            let Ok(idx) = usize::try_from(idx) else {
                continue;
            };
            if idx >= self.n_syms {
                continue;
            }
            let entry = &self.syms[idx];
            if entry.name.is_null() {
                continue;
            }
            // SAFETY: occupied entries hold `strdup`ed NUL-terminated
            // names for the life of the table.
            if unsafe { CStr::from_ptr(entry.name) } == name {
                return entry.addr;
            }
        }
        0
    }

    /// Port of the table-mutating body of `guest_sym_add`
    /// (`hostcall.c:42-66` minus the `ensureSlot` trace and the
    /// `g_dl_capture` append, which the C-ABI wrapper performs at
    /// their exact C positions around this call).
    ///
    /// Order preserved: zero-address return, cap return, lazy hash
    /// init, first-wins dedup (any existing non-zero lookup result
    /// keeps the earlier address), append + count, 1024-probe hash
    /// insertion. On probe exhaustion the appended entry is NOT
    /// rolled back (see [`GuestSymAddOutcome::HashInsertFailedOrphaned`]).
    pub fn add(&mut self, name: &CStr, addr: u64) -> GuestSymAddOutcome {
        if addr == 0 {
            return GuestSymAddOutcome::ZeroAddr;
        }
        if self.n_syms >= self.syms.len() {
            return GuestSymAddOutcome::TableFull;
        }
        self.ensure_hash_init();
        if self.lookup(name) != 0 {
            return GuestSymAddOutcome::DuplicateFirstWins;
        }
        debug_assert!(
            self.n_syms <= i32::MAX as usize,
            "production cap 200000 keeps the hash slot in i32 range"
        );
        let slot = self.n_syms;
        // SAFETY: `strdup` copies the C string; the copy is leaked
        // for process life, as in C. A null return (OOM) is stored
        // verbatim — lookup then skips the entry (DEVIATION above).
        self.syms[slot].name = unsafe { strdup(name.as_ptr()) };
        self.syms[slot].addr = addr;
        self.n_syms += 1;

        for probe in 0..GUEST_SYM_MAX_PROBE {
            let pos = self.hash_pos(name, probe);
            if self.hash[pos] < 0 {
                self.hash[pos] = slot as i32;
                return GuestSymAddOutcome::Inserted;
            }
        }
        // Silent insert failure, preserved from C: the orphan above
        // stays counted in the table but is unreachable via lookup,
        // because lookup scans these same 1024 occupied,
        // non-matching slots and exhausts its probes. No rollback,
        // no retry, no error propagation — the C caller learns of
        // it only from the optional `TL_TRACE_DL` line emitted by
        // the wrapper.
        GuestSymAddOutcome::HashInsertFailedOrphaned
    }
}

// ---------------------------------------------------------------------------
// Trace helpers (hostcall.c:43,65)
// ---------------------------------------------------------------------------

/// C `getenv("TL_TRACE_DL") != NULL` — set-but-empty still traces.
fn trace_dl_enabled() -> bool {
    std::env::var_os("TL_TRACE_DL").is_some()
}

/// C `strstr(name, "ensureSlot") != NULL` over the raw name bytes.
fn name_contains_ensure_slot(name: &CStr) -> bool {
    let bytes = name.to_bytes();
    if bytes.len() < TRACE_ENSURE_SLOT_NEEDLE.len() {
        return false;
    }
    bytes
        .windows(TRACE_ENSURE_SLOT_NEEDLE.len())
        .any(|w| w == TRACE_ENSURE_SLOT_NEEDLE)
}

/// C `printf("%#llx", v)` rendering: `0x…` lowercase, but plain `0`
/// for zero (the `#` flag adds the prefix only for non-zero values).
fn c_hex(v: u64) -> String {
    if v == 0 {
        "0".to_string()
    } else {
        format!("0x{v:x}")
    }
}

/// `tl-run: sym_add ensureSlot name=%s addr=%#llx existing=%#llx`.
/// Writes the raw name bytes (C `%s` does no UTF-8 handling).
fn trace_ensure_slot(name: &CStr, addr: u64, existing: u64) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(b"tl-run: sym_add ensureSlot name=");
    let _ = err.write_all(name.to_bytes());
    let _ = writeln!(err, " addr={} existing={}", c_hex(addr), c_hex(existing));
    let _ = err.flush();
}

/// `tl-run: sym_add HASH INSERT FAILED name=%.80s nguest=%d` — the
/// precision `%.80s` truncates the name to its first 80 bytes.
fn trace_hash_insert_failed(name: &CStr, n_guest: usize) {
    let bytes = name.to_bytes();
    let shown = &bytes[..bytes.len().min(80)];
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(b"tl-run: sym_add HASH INSERT FAILED name=");
    let _ = err.write_all(shown);
    let _ = writeln!(err, " nguest={n_guest}");
    let _ = err.flush();
}

// ---------------------------------------------------------------------------
// Global binding over the C tables (no locking, exactly as in C)
// ---------------------------------------------------------------------------

fn table_from_globals() -> GuestSymTable<'static> {
    // SAFETY: distinct C statics; the returned table borrows them
    // for the caller's duration. Callers of the C API may read the
    // same arrays concurrently — preserved from C (no locking).
    unsafe {
        let syms: &'static mut [GuestSym] = &mut *ptr::addr_of_mut!(g_guest_syms);
        let hash: &'static mut [i32] = &mut *ptr::addr_of_mut!(g_guest_hash);
        let n_raw = ptr::addr_of!(g_nguest_syms).read();
        let n_syms = if n_raw > 0 {
            (n_raw as usize).min(MAX_GUEST_SYMS)
        } else {
            0
        };
        let hash_init = ptr::addr_of!(g_guest_hash_init).read() != 0;
        GuestSymTable::with_counts(syms, hash, n_syms, hash_init)
    }
}

fn sync_to_globals(table: &GuestSymTable) {
    // SAFETY: plain C counter writes; `n_syms <= MAX_GUEST_SYMS`
    // fits `c_int` by construction of the clamp above / core cap.
    unsafe {
        ptr::addr_of_mut!(g_nguest_syms).write(table.n_syms() as c_int);
        ptr::addr_of_mut!(g_guest_hash_init).write(if table.is_hash_initialized() {
            1
        } else {
            0
        });
    }
}

/// Look up `table.lookup` on the globals and sync counters back
/// (the lookup may have performed the lazy hash initialisation).
fn global_lookup(name: &CStr) -> u64 {
    let mut table = table_from_globals();
    let addr = table.lookup(name);
    sync_to_globals(&table);
    addr
}

/// Next capture capacity: `cap ? cap * 2 : 256` (`hostcall.c:46`).
/// `wrapping_mul` stands in for C's signed overflow, which is UB
/// there and unreachable at realistic capture sizes; it keeps debug
/// builds from panicking on a corrupted huge cap.
fn next_dl_capture_cap(cap: c_int) -> c_int {
    if cap == 0 {
        DL_CAPTURE_INITIAL_CAP
    } else {
        cap.wrapping_mul(2)
    }
}

/// The `g_dl_capture_on` block of `guest_sym_add` (`hostcall.c:45-50`):
/// grow by doubling from 256 when full, then blind-append a
/// `strdup`ed copy — no dedup, no cap interaction. Only called by
/// the wrapper after the zero-address return, as in C.
fn dl_capture_append_if_on(name: &CStr, addr: u64) {
    // SAFETY: plain C globals, accessed unlocked exactly as in C;
    // loader/dlopen coordination is the callers' business (TODO 5).
    unsafe {
        if ptr::addr_of!(g_dl_capture_on).read() == 0 {
            return;
        }
        let n = ptr::addr_of!(g_dl_capture_n).read();
        let cap = ptr::addr_of!(g_dl_capture_cap).read();
        if n >= cap {
            let new_cap = next_dl_capture_cap(cap);
            if new_cap <= 0 {
                return; // DEVIATION (defensive): only a corrupted/overflowed cap reaches this
            }
            let new_cap_usize = usize::try_from(new_cap).unwrap_or(0);
            let Some(bytes) = new_cap_usize.checked_mul(std::mem::size_of::<GuestSym>())
            else {
                return; // DEVIATION (defensive): C would compute a wrapped size
            };
            let old = ptr::addr_of!(g_dl_capture).read().cast::<c_void>();
            let grown = realloc(old, bytes).cast::<GuestSym>();
            if grown.is_null() {
                // DEVIATION (defensive): C stores the null and writes
                // through it. Keep the old buffer and counters.
                return;
            }
            ptr::addr_of_mut!(g_dl_capture).write(grown);
            ptr::addr_of_mut!(g_dl_capture_cap).write(new_cap);
        }
        let Ok(n_usize) = usize::try_from(n) else {
            return; // DEVIATION (defensive): negative count is C UB at the store below
        };
        let buf = ptr::addr_of!(g_dl_capture).read();
        if buf.is_null() {
            return; // DEVIATION (defensive): only reachable if cap > 0 with a null buffer
        }
        // SAFETY: index `n < cap` holds after the growth above; the
        // buffer is `cap` `GuestSym`s from `realloc`.
        let slot = buf.add(n_usize);
        (*slot).name = strdup(name.as_ptr());
        (*slot).addr = addr;
        ptr::addr_of_mut!(g_dl_capture_n).write(n + 1);
    }
}

/// Port of `guest_sym_lookup` (`hostcall.c:31-40`, `tl.h:78`).
/// Returns the guest address for `name`, or 0 when absent, when the
/// 1024-probe budget is exhausted, or when the matching entry is a
/// hash-insert orphan. A null `name` returns 0 (DEVIATION: C
/// dereferences it in the hash loop).
#[no_mangle]
pub extern "C" fn guest_sym_lookup(name: *const c_char) -> u64 {
    if name.is_null() {
        return 0;
    }
    // SAFETY: caller passes a valid NUL-terminated string, as in C.
    let name = unsafe { CStr::from_ptr(name) };
    global_lookup(name)
}

/// Port of `guest_sym_add` (`hostcall.c:42-66`, `tl.h:79`), keeping
/// the C statement order: `ensureSlot` trace (with lookup side
/// effect), zero-address return, `g_dl_capture` append, then the
/// core's cap / first-wins-dedup / append / hash-insert sequence,
/// then the insert-failure trace. A null `name` returns early
/// (DEVIATION: C dereferences it in `strstr`/the hash loop).
#[no_mangle]
pub extern "C" fn guest_sym_add(name: *const c_char, addr: u64) {
    if name.is_null() {
        return;
    }
    // SAFETY: caller passes a valid NUL-terminated string, as in C.
    let name = unsafe { CStr::from_ptr(name) };

    if trace_dl_enabled() && name_contains_ensure_slot(name) {
        let existing = global_lookup(name);
        trace_ensure_slot(name, addr, existing);
    }
    if addr == 0 {
        return;
    }
    dl_capture_append_if_on(name, addr);

    let mut table = table_from_globals();
    let outcome = table.add(name, addr);
    let n_after = table.n_syms();
    sync_to_globals(&table);
    if outcome == GuestSymAddOutcome::HashInsertFailedOrphaned && trace_dl_enabled() {
        // The entry stays appended and counted; only the trace
        // reports the failure, exactly as in C.
        trace_hash_insert_failed(name, n_after);
    }
}

// ---------------------------------------------------------------------------
// Tests: core logic over tiny slice-backed tables (fixture caps).
// The C-ABI wrappers over the real C globals are not exercised here;
// the 1024-probe exhaustion test below drives the core directly.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    fn cname(s: &str) -> CString {
        CString::new(s).unwrap()
    }

    #[test]
    fn fnv1a_known_vectors_and_mask() {
        // Unmasked FNV-1a references: "" = offset basis, "a" and
        // "foobar" are the standard published test vectors.
        assert_eq!(fnv1a_32(b""), 0x811c_9dc5);
        assert_eq!(fnv1a_32(b"a"), 0xe40c_292c);
        assert_eq!(fnv1a_32(b"foobar"), 0xbf9c_f968);
        // Masked to 18 bits, as hostcall.c:25 returns.
        assert_eq!(guest_sym_hash(&cname("")), 0x9dc5);
        assert_eq!(guest_sym_hash(&cname("a")), 0x292c);
        assert_eq!(guest_sym_hash(&cname("foobar")), 0xf968);
        assert_eq!(guest_sym_hash_bytes(b"foobar"), 0xf968);
        for s in ["x", "ensureSlot", "_someSymbol"] {
            assert!(guest_sym_hash(&cname(s)) < GUEST_SYM_HASH_SIZE as u32);
        }
    }

    #[test]
    fn production_constants() {
        assert_eq!(MAX_GUEST_SYMS, 200_000);
        assert_eq!(GUEST_SYM_HASH_SIZE, 262_144);
        assert!(GUEST_SYM_HASH_SIZE.is_power_of_two());
        assert_eq!(GUEST_SYM_HASH_SIZE as u32 - 1, GUEST_SYM_HASH_MASK);
        assert_eq!(GUEST_SYM_MAX_PROBE, 1024);
        assert_eq!(DL_CAPTURE_INITIAL_CAP, 256);
    }

    #[test]
    fn lookup_lazily_initialises_hash_to_minus_one() {
        let mut syms = [GuestSym::default(); 4];
        let mut hash = [0i32; 16]; // zeroed like C BSS before first use
        let mut table = GuestSymTable::new(&mut syms, &mut hash);
        assert!(!table.is_hash_initialized());
        assert_eq!(table.lookup(&cname("missing")), 0);
        assert!(table.is_hash_initialized());
        assert!(table.hash_slots().iter().all(|&s| s == -1));
    }

    #[test]
    fn add_lookup_roundtrip_and_first_wins_dedup() {
        let mut syms = [GuestSym::default(); 4];
        let mut hash = [0i32; 16];
        let mut table = GuestSymTable::new(&mut syms, &mut hash);

        assert_eq!(
            table.add(&cname("alpha"), 0x1000),
            GuestSymAddOutcome::Inserted
        );
        assert_eq!(table.lookup(&cname("alpha")), 0x1000);
        assert_eq!(table.lookup(&cname("beta")), 0);

        // First-wins: the second address for the same name loses.
        assert_eq!(
            table.add(&cname("alpha"), 0x2000),
            GuestSymAddOutcome::DuplicateFirstWins
        );
        assert_eq!(table.lookup(&cname("alpha")), 0x1000);
        assert_eq!(table.n_syms(), 1);
        assert_eq!(table.entries()[0].addr, 0x1000);
    }

    #[test]
    fn zero_address_adds_nothing() {
        let mut syms = [GuestSym::default(); 4];
        let mut hash = [0i32; 16];
        let mut table = GuestSymTable::new(&mut syms, &mut hash);
        assert_eq!(
            table.add(&cname("alpha"), 0),
            GuestSymAddOutcome::ZeroAddr
        );
        assert_eq!(table.n_syms(), 0);
        // The C zero return precedes lazy init on the non-trace path.
        assert!(!table.is_hash_initialized());
        assert_eq!(table.lookup(&cname("alpha")), 0);
    }

    #[test]
    fn table_cap_is_served_by_slice_length() {
        let mut syms = [GuestSym::default(); 2];
        let mut hash = [0i32; 16];
        let mut table = GuestSymTable::new(&mut syms, &mut hash);
        assert_eq!(table.capacity(), 2);
        assert_eq!(table.add(&cname("a"), 0x10), GuestSymAddOutcome::Inserted);
        assert_eq!(table.add(&cname("b"), 0x20), GuestSymAddOutcome::Inserted);
        assert_eq!(
            table.add(&cname("c"), 0x30),
            GuestSymAddOutcome::TableFull
        );
        assert_eq!(table.n_syms(), 2);
        assert_eq!(table.lookup(&cname("c")), 0);
        assert_eq!(table.lookup(&cname("a")), 0x10);
    }

    #[test]
    fn hash_insert_failure_orphans_entry_silently() {
        // White-box cluster test at production probe width: fill the
        // 1024 probe positions starting at "victim"'s hash with a
        // filler slot, leaving the very next slot empty. Insertion
        // must fail after exactly 1024 probes, the appended entry
        // must stay counted (C never rolls back), and lookup must
        // stay blind to it — including on a repeated add.
        let mut syms = vec![GuestSym::default(); 8];
        let mut hash = vec![0i32; 2048];
        let mask = hash.len() - 1;
        let mut table = GuestSymTable::new(&mut syms, &mut hash);

        assert_eq!(
            table.add(&cname("filler"), 0xF000),
            GuestSymAddOutcome::Inserted
        );

        let victim = cname("victim");
        let h = (fnv1a_32(victim.to_bytes()) as usize) & mask;
        for probe in 0..GUEST_SYM_MAX_PROBE {
            table.hash[(h + probe) & mask] = 0; // slot 0 = "filler"
        }
        let after_cluster = (h + GUEST_SYM_MAX_PROBE) & mask;
        assert!(
            table.hash_slots()[after_cluster] < 0,
            "slot just past the probe budget is empty"
        );
        assert_eq!(table.lookup(&victim), 0, "1024 non-matching probes exhaust");

        assert_eq!(
            table.add(&victim, 0xBEEF),
            GuestSymAddOutcome::HashInsertFailedOrphaned
        );
        // Preserved C behaviour: counted + stored, but unreachable.
        assert_eq!(table.n_syms(), 2);
        assert_eq!(table.entries()[1].addr, 0xBEEF);
        assert_eq!(table.lookup(&victim), 0);

        // Dedup is hash-based, so the orphan is invisible to it too:
        // a retry appends (and orphans) a second entry.
        assert_eq!(
            table.add(&victim, 0xCAFE),
            GuestSymAddOutcome::HashInsertFailedOrphaned
        );
        assert_eq!(table.n_syms(), 3);
        assert_eq!(table.lookup(&cname("filler")), 0xF000);
    }

    #[test]
    fn capture_growth_and_trace_helpers() {
        assert_eq!(next_dl_capture_cap(0), 256);
        assert_eq!(next_dl_capture_cap(256), 512);
        assert_eq!(next_dl_capture_cap(512), 1024);
        assert!(name_contains_ensure_slot(&cname("xxensureSlotyy")));
        assert!(name_contains_ensure_slot(&cname("ensureSlot")));
        assert!(!name_contains_ensure_slot(&cname("ensureSlo")));
        assert!(!name_contains_ensure_slot(&cname("other")));
        assert_eq!(c_hex(0), "0");
        assert_eq!(c_hex(0x1000), "0x1000");
        assert_eq!(c_hex(0xDEAD_BEEF), "0xdeadbeef");
    }
}
