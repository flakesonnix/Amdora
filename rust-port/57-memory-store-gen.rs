//! Slice 57: the global guest-store generation counter (`g_store_gen`)
//! and the LL/SC monitor reads of it.
//!
//! C sources ported (line numbers at the time of porting; symbols are the
//! stable anchors):
//! - `src/memory.c:165` — definition: `uint64_t g_store_gen = 0;`
//! - `src/memory.c:167-177` — `wr_mem`: line 169,
//!   `__atomic_fetch_add(&g_store_gen, 1, __ATOMIC_RELAXED)`, runs
//!   *before* the `in_regions` check, the `memcpy`, and the fault path.
//! - `src/tl.h:44` — `extern uint64_t g_store_gen;`
//! - `src/interp.c:821` — the atomics block's function-local monitor
//!   state: `static _Thread_local uint64_t tls_res_addr = 0,
//!   tls_res_gen = 0;` (plus `atomic_lock`, used by the STXR/CASP paths;
//!   the lock itself is not ported here, see TODOs).
//! - `src/interp.c:856-859` — `LDXR/LDAXR`: `v = rd_mem(addr, sz)` first,
//!   *then* `tls_res_addr = addr; tls_res_gen = __atomic_load_n(
//!   &g_store_gen, __ATOMIC_RELAXED);`
//! - `src/interp.c:860-868` — `STXR/STLXR`: under `atomic_lock`, check
//!   `tls_res_addr == addr && tls_res_gen == g_store_gen` (plain read of
//!   `g_store_gen`, line 862); on success store via fault-guarded
//!   `memcpy`, then bump (line 864, inside the lock, *after* the store);
//!   `tls_res_addr = 0` unconditionally (line 865); status written after
//!   unlock (line 867, not this slice). The line-864 bump is the landed
//!   fix for `10-atomics-p2.md` §2.3.1 as far as STXR-vs-STXR goes: the
//!   first successful STXR invalidates every other thread's recorded
//!   generation, so two threads can no longer both pass the check.
//! - `src/interp.c:880-886` — `STLR`: bump after the SEQ_CST store.
//! - `src/interp.c:892-969` — AMO RMW block: bump at line 967, after the
//!   RMW switch and before `set_reg(rt, ...)`; the `LDAPR` plain-load
//!   early path (lines 900-904) does not bump.
//! - Store sites that do *not* bump in current C (negative context for
//!   the TODOs): single `CAS` success (`(void)ok`, line 830), `CASP`
//!   success stores (lines 842/847, under `atomic_lock`), and the direct
//!   `memcpy` SIMD pair/single stores (lines 740, 802). GP pair stores
//!   go through `wr_mem` (line 760), so they bump twice, once per
//!   element store.
//!
//! Semantics preserved from the C (do not "fix" while integrating):
//! - One process-global counter, initial value 0, wrapping `u64`
//!   arithmetic (C unsigned overflow; Rust `fetch_add` wraps likewise).
//! - Every generation op in C is `RELAXED`, except the STXR check-time
//!   read, which is a plain (non-atomic) read racing other threads'
//!   fetch-adds. Its Rust counterpart here is a `Relaxed` atomic load:
//!   same ordering, but race-free — the one deliberate soundness
//!   deviation, since a plain read of `AtomicU64` cannot be expressed
//!   safely in Rust (see TODO 7).
//! - `wr_mem` bumps unconditionally and *first*: even for a faulting
//!   store (the bump precedes the `exit(139)` fault path), and
//!   regardless of address or size. STLR/AMO/STXR bump *after* their
//!   stores; that ordering inconsistency is C's, kept here.
//! - The reservation is a single thread-local `(addr, gen)` pair with
//!   no size field and no separate valid flag: consumption is just
//!   `tls_res_addr = 0` (leaving `tls_res_gen` stale), and address 0
//!   is therefore indistinguishable from "no reservation". Each `LDXR`
//!   replaces the pair wholesale.
//! - All C bump sites discard the `fetch_add` return value; the Rust
//!   wrappers return the previous value for observability and callers
//!   may discard it exactly as C does.
//!
//! Known monitor weaknesses (TODOs; from `agents-next/10-atomics-p2.md`
//! §2.3/§6 — the per-granule redesign there is *not* implemented in this
//! slice, which transcribes current C):
//! - TODO 1 (§2.3.1 residual): single-`CAS` and `CASP` success stores
//!   bump nothing, and neither do the direct-`memcpy` SIMD stores, so a
//!   reservation can still survive an intervening CAS/CASP/SIMD store
//!   to the same word and double-grant. Fix per §6.2/§4.3.4: bump on
//!   success, after the store.
//! - TODO 2 (§2.3.2): the `LDXR` load-then-read-generation order is a
//!   stale-load window — a racing store between `rd_mem` and the gen
//!   read is folded into the recorded generation. Fix per §6.3: the
//!   gen1/load/gen2 sandwich, recording only if `gen1 == gen2`.
//! - TODO 3 (§2.3.3): `wr_mem` bumps *before* its `memcpy`, so a racing
//!   loader can record the new generation over old data. Fix per §6.2:
//!   bump after the store data is visible (as STXR/STLR/AMO already do).
//! - TODO 4 (§2.3.4): the generation is global, so any store anywhere
//!   invalidates every reservation; a store-heavy LL/SC retry body can
//!   livelock (false failure forever, not just slowness). Fix per
//!   §6.1/§6.2: per-granule generations, `(addr >> 4) & ((1 << 18) - 1)`,
//!   bumped after every successful store touching the granule, retiring
//!   `g_store_gen` entirely (its §6.2 grep gate must return nothing).
//! - TODO 5 (§2.3.5): the reservation is size-blind (address only), so
//!   e.g. `LDXR.B` then `STXR.X` at the same address succeeds if the gen
//!   matches; nor is there a valid flag (address 0 collides with the
//!   consumed sentinel). Fix per §6.1/§6.4: record total size and match
//!   on `(addr,total_bytes)` plus a `valid` flag.
//! - TODO 6 (§2.3.6): `tls_res_*` are function-local statics inside
//!   `run_interp`'s atomics block, unreachable from `CLREX` handling,
//!   host calls, and SVC — `CLREX` currently falls into the HINT NOP,
//!   so `LDXR; clrex; STXR` wrongly succeeds. Fix per §6.1/§4.4/§6.6:
//!   hoist to file scope, carve out `CLREX`, and clear + bump a host-call
//!   epoch on entry to `host_call_dispatch`/`svc_emulate`.
//! - TODO 7 (§2.3.7): C reads `g_store_gen` non-atomically at STXR check
//!   time (a host data race); the §6 redesign makes all generation ops
//!   SEQ_CST under `g_atomic_lock`. This port's `Relaxed` load is the
//!   faithful-ordering but race-free transcription; tighten with TODO 4.
//! - TODO 8 (§6.5 residual, accepted by the spec even after the
//!   redesign): a plain store from another thread whose data lands after
//!   a locked STXR check but whose bump lands after the pair/single
//!   store, and host-import stores made on behalf of a different guest
//!   thread mid-sequence, can still slip past the monitor. Documented
//!   guest data race; not engineered away.
//!
//! Integration TODOs:
//! - This slice owns the storage (`G_STORE_GEN`, `TLS_RES_*`). At cutover
//!   delete the C definition (`memory.c:165`) and extern (`tl.h:44`);
//!   never run the C and Rust counters against the same guest — they
//!   would desync, since C bumps do not update the Rust counter.
//! - Call sites: `bump_before_wr_mem` at the top of the ported `wr_mem`
//!   (before the store, exactly as C; see TODO 3), the check/bump/
//!   consume sequence via `stxr_attempt` under the equivalent of C's
//!   `atomic_lock` (the C fault path unlocks before `exit(139)`; a Rust
//!   lock guard dropped during unwind is the closest analogue), and the
//!   STLR/AMO bumps at their post-store positions. `LDXR` recording
//!   stays after the load (`ldxr_load_then_record`) until TODO 2 lands.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

/// `g_store_gen` (`memory.c:165`, `tl.h:44`): process-global store
/// generation, starting at 0. Bumped (RELAXED fetch-add) by `wr_mem`
/// before its store, by a successful `STXR` after its store, and after
/// `STLR`/AMO stores; read by the `LDXR` recording and the `STXR`
/// check. See the header TODOs for why this global counter is slated
/// for retirement in favour of per-granule generations.
pub static G_STORE_GEN: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// `tls_res_addr` (`interp.c:821`): reserved address of the calling
    /// guest thread's one-slot monitor, or 0 when consumed/never set.
    /// No valid flag exists in C, so 0 doubles as the empty sentinel.
    static TLS_RES_ADDR: Cell<u64> = Cell::new(0);
    /// `tls_res_gen` (`interp.c:821`): generation recorded by this
    /// thread's last `LDXR`. Left stale (untouched) when the
    /// reservation is consumed, exactly as in C.
    static TLS_RES_GEN: Cell<u64> = Cell::new(0);
}

/// Snapshot of this thread's monitor slot (`tls_res_addr`,
/// `tls_res_gen`). `addr == 0` means "no reservation" to the extent C
/// can express it (see header); a genuine reservation at address 0 is
/// indistinguishable, as in C.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExclusiveReservation {
    pub addr: u64,
    pub gen: u64,
}

/// Current value of `g_store_gen`. C reads it with
/// `__atomic_load_n(..., __ATOMIC_RELAXED)` at `LDXR` record time and
/// with a plain read at `STXR` check time; both map to this `Relaxed`
/// load (header TODO 7 on the check-time read).
pub fn store_gen() -> u64 {
    G_STORE_GEN.load(Ordering::Relaxed)
}

/// `__atomic_fetch_add(&g_store_gen, 1, __ATOMIC_RELAXED)` — the single
/// bump primitive behind every C bump site. Returns the previous
/// value, which all C sites discard. Wraps modulo 2^64 like C's
/// unsigned overflow.
pub fn bump_store_gen() -> u64 {
    G_STORE_GEN.fetch_add(1, Ordering::Relaxed)
}

/// Bump site `memory.c:169` (`wr_mem`): runs before the store — before
/// the `in_regions` check, the `memcpy`, and the fault/`exit(139)`
/// path — unconditionally, whatever the address or size. Header TODO 3
/// records why the §6.2 redesign moves this after the store.
pub fn bump_before_wr_mem() -> u64 {
    bump_store_gen()
}

/// Bump site `interp.c:886` (`STLR`): after the SEQ_CST store.
/// Unconditional (the store always happens on this path).
pub fn bump_after_stlr_store() -> u64 {
    bump_store_gen()
}

/// Bump site `interp.c:967` (AMO block): after the RMW switch, before
/// `set_reg(rt, ...)`. Unconditional on the RMW paths (every RMW op
/// stores; the `LDAPR` plain-load path continues earlier and never
/// reaches it).
pub fn bump_after_amo_rmw() -> u64 {
    bump_store_gen()
}

/// Bump site `interp.c:864` (`STXR` success fix): only when the
/// check passed, after the fault-guarded `memcpy`, inside
/// `atomic_lock`, before the reservation is consumed. This is what
/// stops a second thread's STXR from also succeeding on the same
/// reservation generation. (Its CAS/CASP/SIMD counterparts are still
/// missing — header TODO 1.)
pub fn bump_after_stxr_success() -> u64 {
    bump_store_gen()
}

/// This thread's current reservation snapshot.
pub fn reservation() -> ExclusiveReservation {
    ExclusiveReservation {
        addr: TLS_RES_ADDR.with(|v| v.get()),
        gen: TLS_RES_GEN.with(|v| v.get()),
    }
}

/// `LDXR` record (`interp.c:858`): `tls_res_addr = addr`, then
/// `tls_res_gen = atomic_load(&g_store_gen, RELAXED)`. Callers must
/// invoke this *after* the load completes, as C does — the resulting
/// stale-load window is header TODO 2, preserved deliberately.
pub fn record_ldxr_reservation(addr: u64) {
    TLS_RES_ADDR.with(|v| v.set(addr));
    TLS_RES_GEN.with(|v| v.set(store_gen()));
}

/// `STXR` success condition (`interp.c:862`):
/// `tls_res_addr == addr && tls_res_gen == g_store_gen`, evaluated
/// against the reservation recorded by this thread's last `LDXR`.
/// No size comparison exists in C (header TODO 5), and an untouched
/// slot matches `addr == 0` with `gen == 0` until the first bump moves
/// the global counter past it — the C sentinel collision, preserved.
pub fn reservation_matches(addr: u64) -> bool {
    let res = reservation();
    res.addr == addr && res.gen == store_gen()
}

/// Consume the reservation (`interp.c:865`): `tls_res_addr = 0` only.
/// `tls_res_gen` is deliberately left stale, mirroring C; the next
/// `LDXR` overwrites both fields wholesale.
pub fn consume_reservation() {
    TLS_RES_ADDR.with(|v| v.set(0));
}

/// `wr_mem` bump ordering (`memory.c:169`): bump first, then perform
/// the store. The store itself (region check, fault-guarded `memcpy`)
/// belongs to the `wr_mem` slice; this wrapper exists so the
/// before-store position cannot drift at the call site. If `store`
/// faults out in C (`exit(139)`), the bump has already happened.
pub fn wr_mem_bump_then<F: FnOnce()>(store: F) {
    bump_before_wr_mem();
    store();
}

/// `LDXR` ordering (`interp.c:857-858`): load the value first, record
/// the reservation (address, then current generation) afterwards, and
/// hand the value back for the register write. The load is the
/// caller's `rd_mem`; header TODO 2 is the sandwich this lacks.
pub fn ldxr_load_then_record<F: FnOnce() -> u64>(addr: u64, load: F) -> u64 {
    let v = load();
    record_ldxr_reservation(addr);
    v
}

/// `STXR` attempt (`interp.c:861-866`), minus the lock and the store's
/// fault handling, which stay with the caller (see Integration TODOs):
/// check the reservation; on success run `store` (the fault-guarded
/// `memcpy`) and then bump; consume the reservation (`tls_res_addr =
/// 0`) whether it succeeded or not. Returns the success flag the
/// caller writes to the status register (`ok ? 0 : 1`).
/// On the C fault path the process exits before bump/consume; a
/// panicking `store` here unwinds past both, likewise never reaching
/// them.
pub fn stxr_attempt<F: FnOnce()>(addr: u64, store: F) -> bool {
    let ok = reservation_matches(addr);
    if ok {
        store();
        bump_after_stxr_success();
    }
    consume_reservation();
    ok
}
