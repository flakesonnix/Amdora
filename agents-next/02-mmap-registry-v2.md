# 02 — Implementation spec: guest `mmap`/`mprotect`/`munmap` registry v2 (`guest_prot` tracking, host stays RW)

| | |
|---|---|
| Agent | 02/50 — `agents-next`, VM registry spec |
| Owns | The v2 guest-region registry in `src/tl.c` and the guest `mmap`/`mprotect`/`munmap` handlers (plus the `madvise` coverage guard and raw-`svc` sharing) — design and acceptance contract for the implementer; no code beyond the sketches in §4–§6 |
| Inputs | `agents-node/07-v8-jit-mmap.md` (§5 is the design this spec implements; §3/§6 are why forwarding to the host is wrong) · `src/vm.h:19-24,48-54` (`TL_VM_PROT_*`, region kinds — mirrored locally, see §3) · current `src/tl.c` anchors below |
| Out of scope | Mach traps (`mach_vm_remap` builtins remap, 07 §4.4 — separate spec), the guest `errno` TLS cell (07 §5.3 seam noted in §6.4, owned by the import-tiering work), `tl`'s own future block-JIT `MAP_JIT` arena (07 §6.3), dynamic registry growth (follow-up gated on the cap test, §10.3), delivering guest `SIGSEGV`s (agent 09/10 territory) |

**Decision in one paragraph:** the registry gains `guest_prot`/`kind`/`host_prot`
columns; the guest prot is the authority and is enforced by the interpreter,
while **every committed host page is `PROT_READ|PROT_WRITE` and never
`PROT_EXEC`** (`MAP_JIT` stripped, `PROT_EXEC` stripped — both already stripped
today, §1). Guest `mprotect` is registry-only, guest `munmap` deregisters
before the host unmap, `MAP_FIXED` is honoured only inside a registered
MAP/JIT reservation, and the 65536-entry cap fails loudly (exit 126) *before*
any partial mutation. This is 07 §5 applied to the current tree, keeping the
parts of the current handler block that already landed and closing the gaps
listed in §1.

---

## 1. What exists today (verified in source)

Baseline note: several pieces of 07 §5 already landed piecemeal. Line numbers
are the working tree at writing; re-grep the quoted comments before editing.

| Fact | Evidence | Gap v2 closes |
|---|---|---|
| Registry is `{lo,hi}` only, cap 65536, sorted merge in `add_region` | `tl.c:60-90` (`MAX_REGIONS 65536`, loud `exit(126)` at `:82-86` — the cap *is* loud here) | No prot/kind; merge coalesces overlapping ranges regardless of disposition, which is wrong once prots differ (§3) |
| `remove_region_range` tombstones emptied entries in place and silently drops the right half of a split when the table is full | `tl.c:91-110`, esp. `:97-102` | Tombstones leak slots toward the cap forever; split-at-full is silent corruption — strictly worse than the loud cap. v2 deletes + compacts, preflights the cap (§3.2) |
| `in_regions` is a lock-free binary search over a mutex-mutated array | `tl.c:111-121` vs `g_regions_lock` `:63` | Data race on `g_nregions`/entries from concurrent guest threads. v2 puts queries under rdlock (§3.3) |
| Guest `mmap` handler strips `PROT_EXEC` (`&~4`) and `MAP_JIT` (`&~0x800`), validates `MAP_FIXED` single-entry containment, registers `[r, r+len)` | `tl.c:1049-1070` | (a) `PROT_EXEC`-only guest prot → host `PROT_NONE`, interpreter then faults reading its own JIT page. (b) Contained-in-**segment/stack** passes the check and host-`MAP_FIXED`-clobbers loader/stack pages (the 07 §3 hazard). (c) `len` unrounded in the registry. (d) `len==0`/overflow/un-aligned `MAP_FIXED` unchecked. (e) No prot/kind recorded |
| Guest `mprotect` handler: unconditional success, no validation, no state | `tl.c:1071-1074` | RX→patch, partial ranges, unaligned, unregistered ranges all silently "succeed"; nothing to enforce later. This is the handler V8 Strategy B (§2.2 of 07) hammers |
| Guest `munmap` forwards to the host first, deregisters after | `tl.c:1075-1079` | No validation (a guest can unmap loader segments/stacks/host pages); registry-after-unmap leaves a window where `in_regions` says valid over freed host pages; tombstone leak above |
| Loader segments are host-`mprotect`ed to real `initprot` (incl. `PROT_EXEC`), twice: at map and around binds | `tl.c:575` (`map_guest`), `tl.c:2469,2477` (`apply_image_binds`); `prot_of` `:328` | Host-RX `__TEXT` faults the interpreter's own bind writes via `wr_mem` (`:445-466,551`) unless flipped RW first — the flip pair exists precisely because of this. v2 makes the flips registry-only (§7) |
| Guest stacks register guard page + usable stack as **one** region | `tl.c:2293-2296` (thread), `:2669-2672` (main) | Guard page is indistinguishable from stack; a guest `munmap`/`mprotect` over it cannot be rejected by kind. Thread teardown `munmap`s host-side (`:2309`) without deregistering |
| Interpreter checks presence only, never prot: fetch gate, `rd_mem`/`wr_mem` fast paths | `tl.c:1228`, `:127-139` | A store into an RX guest page is governed by whatever the *host* prot happens to be (fault roulette / silent success), not guest semantics |
| Several interpreter store sites bypass `wr_mem` with direct guarded `memcpy` | pairs `:1877`, vector `:1932`, atomics `:1972,1977,1993` (grep `memcpy((void*)(uintptr_t)addr`) | Enforcing only inside `wr_mem` would leave these unchecked. §8 migrates them to checked helpers |
| No `madvise` / `pthread_jit_write_protect_supported_np` intercept | grep: no hits; both fall to the generic host trampoline | `supported_np` returns 0 on the Intel host (07 §3 table); `madvise` on a host-RX segment fails `EPERM` where the guest expects success (§6.2) |
| Raw `svc` implements only `exit`/`read`/`write` | `svc_emulate`, `tl.c:611-620` | `SYS_mmap` 197 / `SYS_munmap` 73 / `SYS_mprotect` 74 / `SYS_madvise` 75 exit 126 (07 §5.4) |

## 2. Semantics contract (invariants)

- **I1 — Sorted, disjoint, page-aligned.** Entries sorted by `lo`, never
  overlap, every `lo`/`hi` host-page aligned (registry ranges are
  host-page-rounded; guest reservations are 16 KiB multiples, a superset).
- **I2 — `guest_prot` is the authority.** Bits are `TL_VM_PROT_*` values
  (`vm.h:20-24`: READ 1, WRITE 2, EXEC 4), masked to `ALL`. Fetch needs
  EXEC, load needs READ, store needs WRITE — checked in the interpreter
  (§8), never delegated to host page tables.
- **I3 — Host prot is a superset in `{PROT_NONE, PROT_READ|PROT_WRITE}`.**
  Never `PROT_EXEC`, never RWX, never a bare `PROT_WRITE`. Host `NONE`
  exists only for never-committed reservation slices; committing one
  (§5 rule 3) materialises host RW. One exception: `MAP_SHARED` mappings keep
  their exact stripped host prot (§4, step 4) so file-sharing semantics
  are not silently widened.
- **I4 — Atomicity.** Every handler validates the *whole* range and
  preflights the cap before mutating the registry or calling the host.
  A failed guest call leaves registry and host mappings byte-identical.
- **I5 — Cap is loud and preflighted.** Any mutation whose worst-case
  entry count would exceed `MAX_REGIONS` prints
  `tl-run: guest region registry full (%d regions) at %#llx…` (keep the
  `:84` wording, append op/range) to stderr and `exit(126)` — *before*
  the host call, so the process never runs with registry ≠ host mappings.
  Guest-visible failure is never substituted for the cap: exhausting the
  registry is a `tl` bug/limit, not a guest `errno`.
- **I6 — Failure returns.** Import path: `x0 = -1`, host `errno` set
  (`EINVAL`/`ENOMEM`/`EEXIST` — the single `guest_fail()` seam of §6.4).
  `svc` path: `x0 = -errno`, `C = 1` (Darwin convention, §6.5).
- **I7 — No tombstones, coalescing only on full equality.** Adjacent
  entries merge iff `guest_prot`, `kind`, **and** `host_prot` all match.
  Removal compacts the array; `g_nregions` shrinks.

## 3. Registry v2

### 3.1 Types (local to `tl.c`; `vm.h` is not included by `tl.c` today and stays untouched)

```c
/* guest_prot bits mirror src/vm.h:20-24 TL_VM_PROT_* (local copy: tl.c does
 * not include vm.h; its window/bias model differs from tl.c's identity map). */
#define REG_PROT_READ 1u
#define REG_PROT_WRITE 2u
#define REG_PROT_EXEC 4u
#define REG_PROT_ALL 7u

enum { REG_SEGMENT=0, REG_STACK, REG_GUARD, REG_MAP, REG_JIT, REG_HEAP };
/* REG_HEAP reserved/unused in v2: forwarded malloc/sbrk pointers stay
 * unregistered and take the permissive path (§8), exactly as today. */

typedef struct {
    uint64_t lo, hi;        /* guest VA == host VA, page-aligned, sorted */
    uint32_t guest_prot;    /* authority (§2 I2) */
    uint32_t kind;          /* REG_* */
    uint32_t host_prot;     /* PROT_NONE or PROT_READ|PROT_WRITE (I3) */
} Region;
static Region g_regions[MAX_REGIONS]; static int g_nregions=0;
```

### 3.2 Helpers (all under `g_regions_lock`; cap preflight `registry_reserve(n)` per I5)

- `region_find(addr) -> idx|-1` — binary search (today's `:111-121` logic).
- `region_split_at(addr) -> idx` — ensure a boundary at `addr` (split the
  containing entry, copying prot/kind/host_prot). Returns index of the entry
  starting at `addr`, or -1 if none. Worst case +1 entry per boundary.
- `region_query(addr,len,need,&first_idx) -> REG_OK|REG_UNREGISTERED|REG_PERM`
  — walks the contiguous chain covering `[addr, addr+len)`: unregistered if
  any byte is uncovered; PERM if any overlapped entry lacks `need`
  (`need==0` = pure coverage test, the `in_regions` replacement, §8).
- `region_coverage_kinds(addr,len,kind_mask) -> bool` — full coverage and
  every entry's kind in mask (the `MAP_FIXED`/`munmap` gate).
- `region_replace(lo,hi,gprot,kind,hprot)` — `mmap` registration: split at
  both ends, delete overlapped entries, insert, coalesce neighbours (I7).
- `region_set_prot(addr,len,new_prot)` — split at both ends, assign
  `guest_prot` (kind/host_prot untouched, except materialisation §5 rule 3
  handled by the caller), coalesce.
- `region_remove_range(lo,hi)` — split at both ends, delete the covered
  entries with `memmove` compaction (no tombstones — replaces `:91-110`).
- `registry_reserve(extra)` — I5 loud fail; callers pass the worst case
  (replace/set_prot: +2; remove: +2 for the splits, before host `munmap`).

### 3.3 Locking

Convert `g_regions_lock` (`pthread_mutex_t`, `:63`) to
`pthread_rwlock_t`: query helpers rdlock and copy out what they need;
mutators wrlock. **Never hold any registry lock across a host
`mmap`/`munmap`/`madvise` or a `memcpy`** — validate/copy under lock,
release, host call, re-acquire to mutate. The residual race (a thread
`memcpy`ing a range another thread `munmap`s) is the pre-existing contract
documented in 07 §5.1: `munmap` deregisters first (§6.1), and the armed
fault handler turns a lost race into the loud exit-139 path, not corruption.

`in_regions(a,sz)` keeps its name and call-site semantics (coverage, need 0)
so `strip_pac` (`:288`), `import_name_for_pc` (`:253`), and the stack-arg
checks survive untouched except for locking.

## 4. Guest `mmap` (replaces `tl.c:1049-1070`)

Host mapping table (guest prot → host prot, private/anon):

| guest | host |
|---|---|
| `NONE` | `PROT_NONE` (reservation) |
| anything else | `PROT_READ\|PROT_WRITE` (EXEC stripped; RW is the superset I3) |

Procedure:

1. **Parse/validate.** `addr=x0, len=x1, prot=x2 & REG_PROT_ALL, flags=x3,
   fd=x4, off=x5`. `len==0` → `EINVAL`. Overflow-check
   `addr + round_up(len,0x1000)` (existing `align_up` idiom; host page is
   4 KiB on the x86_64 host, guest lengths are 16 KiB multiples).
2. **Strip for host.** `hflags = flags & ~MAP_JIT(0x800)`;
   `jit_hint = flags & MAP_JIT`. `fd`/`off` pass through untouched —
   including V8's `VM_MAKE_TAG(255)` pseudo-fd on anonymous mappings
   (07 §1), which the host kernel ignores for `MAP_ANON`.
3. **`MAP_FIXED` gate** (`flags & 0x10`). Require: `addr` host-page-aligned,
   and `region_coverage_kinds(addr, rounded_len, {REG_MAP, REG_JIT})`.
   Anything else — segment, stack, **guard**, heap, unregistered host
   space, partial overlap, spanning into a segment — fails `-1/EINVAL`
   with **no host call**. This is the fix for today's contained-in-segment
   hole (§1): containment in a MAP/JIT chain (the V8 commit-over-reservation
   pattern, incl. re-commit over an already-committed JIT page) is the only
   honoured shape. (Known, accepted incompatibility: a guest `MAP_FIXED`
   over *its own loader segment* is POSIX-legal but rejected here —
   segments are loader-owned; no supported guest does this, and admitting
   it re-opens the host-clobber hazard.)
4. **Host prot.** Per the table above, except `MAP_SHARED`: exact stripped
   prot (`READ→R`, `RW→RW`, `NONE→NONE`, `…|EXEC→` EXEC removed) so a
   shared file mapping is never widened host-side.
5. **Cap preflight** `registry_reserve(2)`, then the host call via the
   existing `tl_host_call(fn, addr, len, hprot, hflags, fd, off, …)`
   (`MAP_FIXED` bit stays in `hflags` only on the validated path of step 3;
   a hint `addr` without it is advisory, as today).
6. **Register.** On success (`r != -1`): for `MAP_FIXED`, `r` must equal
   `addr` — a mismatch is an internal invariant break, loud exit 126.
   `region_replace(r, r+rounded_len, prot, kind, hprot)` with
   `kind = REG_JIT` iff `prot & EXEC || jit_hint`, else `REG_MAP`.
   The host `MAP_FIXED` has already replaced/zeroed the pages, matching
   the registry replace. On failure: no registry change, return `-1`
   with the host `errno` preserved.

## 5. Guest `mprotect`: registry-only (replaces `tl.c:1071-1074`)

```c
if(!strcmp(name,"mprotect")){
    uint64_t addr=cpu.x[0], len=cpu.x[1]; uint32_t prot=cpu.x[2]&REG_PROT_ALL;
    /* -> guest_mprotect_reg(addr,len,prot) == 0 / -errno (§6.5) */
}
```

Rules (`guest_mprotect_reg`):

1. `len==0` → success, no-op (07 §5.3). Unaligned `addr` or
   `addr+len` overflow (len page-rounded for the registry) → `EINVAL`.
2. **Full-coverage preflight, atomic:** every byte must be registered and
   no overlapped entry may be `REG_GUARD` (the stack guard is `tl`-private;
   flipping it would licence interpreter access to a host `PROT_NONE` page
   that materialisation would then `MAP_FIXED` over the stack bottom).
   Partial coverage → `ENOMEM`, **no partial application** (V8 `CHECK`s
   the return; a half-applied range is worse than failure). Segments are
   mprotectable (dyld-style flips are guest semantics; kind is preserved).
3. **Materialisation (the one host-op case).** Entries in range with
   `host_prot==PROT_NONE` and `prot!=NONE` are never-committed reservation
   slices: host-`mmap(MAP_FIXED, PROT_READ|PROT_WRITE, MAP_ANON|MAP_PRIVATE)`
   each contiguous such subrange *before* the registry update, giving the
   fresh-anon zero-fill a `PROT_NONE` commit promises. Entries already
   host-RW (committed, then guest-`NONE`) are **not** remapped — contents
   survive an `NONE→RW` round trip unless the guest `madvise`-discarded
   them (§6.2), matching Darwin. On host failure return `-1/ENOMEM`;
   already-materialised subranges stay host-RW under a still-`NONE` guest
   registry (harmless I3 superset; a retry re-maps them).
4. **Apply:** cap preflight (+2), then `region_set_prot` (split/coalesce),
   updating `host_prot` of materialised entries to RW in the same pass.
   **Never call host `mprotect`** — not for upgrades (guest RX is read by
   the interpreter via `memcpy`, needing host READ only), not for
   downgrades (host RW must survive for the next flip back and for a
   following `MADV_FREE_REUSABLE`, which requires a writable host mapping
   — the 07 §1.2 ordering trap disappears precisely because host prot
   never follows guest prot down).
5. Return 0.

## 6. Guest `munmap`, `madvise`, `svc`, errno seam

### 6.1 `munmap` (replaces `tl.c:1075-1079`): deregister-then-unmap

1. Validate: page-aligned, `len>0`, no overflow, full coverage with kinds
   ⊆ `{REG_MAP, REG_JIT}`. Segment/stack/guard/heap/unregistered/partial
   → `-1/EINVAL`, no host call, no registry change. (Subrange unmaps
   *inside* a reservation are allowed — the registry splits, the host
   unmaps exactly that subrange of host `PROT_NONE`/RW pages.)
2. Snapshot the overlapped entries (bounded by the range's entry count;
   cap-preflight covers the re-insert).
3. `region_remove_range` first (wrlock, compacted), *then* host `munmap`
   over the validated rounded range (keep today's `tl_host_call(fn,…)`
   shape). On host failure, re-insert the snapshot via `region_replace`
   and return `-1` with host `errno` — registry and host stay in sync.
4. Return the host result (0).

### 6.2 `madvise`: coverage guard, forward verbatim

Intercept (today it falls through to the generic trampoline): require
page-aligned `addr`, full coverage, no `REG_GUARD` overlapped; otherwise
`-1/ENOMEM` (or `EINVAL` unaligned). Forward `advice` unchanged
(`MADV_DONTNEED` 4, `MADV_FREE_REUSABLE` 7, `MADV_FREE_REUSE` 8, …) to the
host `madvise`; `guest_prot` is unchanged — discards are visible to the
guest because reads go to the same host pages. Ranges inside a guest
`PROT_NONE` reservation are legal input (07 §5.2); with registry-only
`mprotect` the host pages under a guest-`NONE` committed range are still
RW, so `FREE_REUSABLE` succeeds in either guest order (before/after its
`mprotect(PROT_NONE)`).

### 6.3 Adjacent no-ops (same diff, 07 §5.2)

- `pthread_jit_write_protect_supported_np` → return **1** (missing today;
  the guest binary was compiled assuming APRR exists on its target).
- `pthread_jit_write_protect_np` → leave the existing intercept
  (`tl.c:1080-1082`) untouched. JIT-kind regions keep `guest_prot` RWX in
  both toggle states; the toggle carries no address and cannot be modelled
  per-region.
- `sys_icache_invalidate` / `__builtin___clear_cache` → return 0 no-op
  (the interpreter re-reads guest memory on every fetch), only if trivially
  adjacent in the same edit; otherwise leave for a follow-up.

### 6.4 errno seam (one helper)

All new failure paths in §4–§6.2 go through one helper that sets host
`errno`, writes `x0=-1`, and `pc=strip_pac(LR)` — the shape the current
`MAP_FIXED` reject (`tl.c:1065`) already uses. Syncing the *guest* TLS
`__error` cell (07 §5.3) is explicitly deferred to the import-tiering work;
this helper is the single place that later sync lands, so the deferral
does not spread. Until then `errno` fidelity is exactly today's for every
other import (host `errno`), and V8 only needs the `-1` + `CHECK` path.

### 6.5 Raw `svc` sharing (`svc_emulate`, `tl.c:611-620`)

Add cases sharing core helpers with the import handlers (host-op parameter
`NULL` = direct host `mmap()`/`munmap()` call; the import path passes its
resolved `fn` through `tl_host_call` as today):

| nr | call | core |
|---|---|---|
| 197 | `SYS_mmap` | `guest_mmap_reg(x0..x5, fn)` |
| 74 | `SYS_mprotect` | `guest_mprotect_reg(x0,x1,x2)` (pure registry + materialise) |
| 73 | `SYS_munmap` | `guest_munmap_reg(x0,x1, fn)` |
| 75 | `SYS_madvise` | §6.2 body |

Return convention (already the house style at `:616-617`): success
`x0=result, C=0`; failure `x0=-errno, C=1`, return 0 from `svc_emulate`
(not -1 → no exit 126). Core signature sketch:

```c
static long guest_mmap_reg(uint64_t a,uint64_t len,uint32_t prot,uint64_t flags,
                           int fd,uint64_t off, void *fn, uint64_t *out);
/* returns 0 (out set) or -errno; same shape for mprotect/munmap */
```

## 7. Registration-site migration (the non-handler changes)

| Site | Change |
|---|---|
| `map_guest` segment loop (`tl.c:572-576`) | Keep the host RW anon `MAP_FIXED` map + file `memcpy`. **Delete** the host `mprotect(…, prot_of(initprot))` at `:575`. Register `REG_SEGMENT`, `host_prot=RW`, `guest_prot=` guest translation of `initprot` (new `guest_prot_of_vm()`: `VM_PROT_READ/WRITE/EXECUTE` → REG bits; `prot_of` `:328` stays for any remaining host-side use or is deleted if grep shows none) |
| `apply_image_binds` (`tl.c:2469,2477`) | **Delete both host-mprotect loops.** Replace with the registry mirror of today's flip pair: before binds, `region_set_prot(seg, REG_PROT_ALL)` per segment; after binds, restore each segment's `initprot` guest prot. Required because binds write through `wr_mem` (`:445-466,551`) into e.g. `__TEXT` rebase slots and `__DATA_CONST` GOT, which are read-only in their *final* guest prot — enforcement (§8) would otherwise fault the loader itself. Loader writes are trusted `tl` code; no guest runs during binds. On bind failure the process exits 126 anyway, so a skipped restore is unobservable |
| Guest stacks (`tl.c:2293-2296`, `:2669-2672`) | Split registration: `[stk, stk+0x1000)` = `REG_GUARD`, guest `NONE`, host `NONE` (the existing host guard `mprotect` stays — it is `tl`'s own page); `[stk+0x1000, …+stacksz)` = `REG_STACK`, guest `RW`, host `RW` |
| Thread teardown (`tl.c:2309`) | `region_remove_range` over both stack entries **before** the existing host `munmap` (today: host unmap only, registry leaks). Main stack is never torn down — split registration only |

## 8. Interpreter enforcement

One query decides everything; three outcomes:

```c
enum { REGQ_OK, REGQ_UNREGISTERED, REGQ_PERM };
```

- **Fetch** (`tl.c:1228` gate): `REGQ_OK` (EXEC) → proceed as today.
  `REGQ_PERM` (registered, not executable — jumped into data/a flipped-to-RW
  page) → loud exit **139** naming pc, range, kind, guest prot. It must
  *not* fall into import dispatch: a registered address is guest code or a
  guest bug, never a host import (`import_name_for_pc` already rejects
  in-regions PCs, `:253`). `REGQ_UNREGISTERED` → existing import-identical
  path, then exit 126, byte-identical diagnostics.
- **`rd_mem`/`wr_mem`** (`tl.c:127-139`): registered → require READ/WRITE;
  PERM → `fprintf(stderr,"tl-run: guest %s denied addr=%#llx size=%d pc=%#llx region=[%#llx,%#llx) kind=%u guest_prot=%u\n", …)` + `exit(139)`
  (same code as the host-fault path, minus the SIGSEGV roulette — a
  `RX→RWX`-less patch attempt is a guest bug and should read like one,
  07 §5.1). Unregistered → today's try-and-recover `sigsetjmp` path
  unchanged (host `malloc` pointers handed back to the guest keep working).
- **Direct-`memcpy` store sites** (pairs/vector/atomics, §1 last rows):
  migrate to checked block helpers `rd_mem_n(addr,buf,len)` /
  `wr_mem_n(addr,buf,len)` implementing the same query (len may exceed 8;
  the chain walk in `region_query` handles spanning entries). Grep at
  implementation time for every `(void*)(uintptr_t)addr` store in
  `run_interp` and convert or justify. Atomic CAS sites keep their
  existing fault-jump shape but gain the WRITE pre-check.
- **Accepted leak (non-goal):** host libc reached through the generic
  trampoline (`memcpy`/`memset`/`read`/`write` with guest buffers) writes
  host pages directly, bypassing `wr_mem` — already true under today's
  `CHECK_MEM` (07 §5.1). Interpreter-internal stores (JIT patching) are the
  enforced path; tightening buffer imports is separate tiering work.
- **Perf guard:** this adds an rdlock + binary search per fetch/load/store
  on the hot loop. If `loop.c` MIPS (agents-node/20 M0 calibration guest)
  regresses >15% vs pre-change, the follow-up is lock-free snapshot
  publication of the sorted array (copy-on-write swap under wrlock) —
  *not* dropping a check. Record before/after numbers in the change.

## 9. Alternatives considered

| Design | Verdict |
|---|---|
| Forward guest `mprotect` to host (unset EXEC only) | Rejected (07 §3/§6): host RX then faults the next patch store (exit 139 roulette); under Hardened Runtime the first guest RX execution is `SIGKILL Code Signature Invalid`; on Apple Silicon hosts `MAP_JIT` pages refuse `mprotect` outright |
| Keep host prot == guest prot minus EXEC, enforce nowhere | Rejected: `PROT_NONE` reservations then fault every commit; `FREE_REUSABLE`-after-`NONE` fails host-side (07 §1.2) |
| Dynamic/growing registry (drop the cap, 07 §5.1 sketch) | Deferred, not rejected: cap loud-fail (I5) is strictly better than today's silent split-drop and tombstone leak, and 65536 coalesced entries is far beyond V8's subrange count. Grow only if the §10.3 cap fixture or a real Node run proves the count binding; growth then reuses `registry_reserve` as the realloc site |
| Model APRR toggle state in the registry | Rejected: the toggle is per-thread and address-less (07 §1.1); JIT regions stay RWX |
| Allow `MAP_FIXED` over any *registered* range (today's containment) | Rejected: admits segment/stack clobber (§4 step 3). MAP/JIT-only is the V8 shape and the safe shape |

## 10. Acceptance tests

Existing pattern: arm64 guests in `tests-src/`, cross-built by the Makefile;
`make test` outputs byte-identical throughout. New fixture(s) (one C file,
subcommand-selected cases is fine):

1. **Strategy-B publish/patch loop** (07 §8.1): `mmap(RWX)` → write
   `add x0,x0,#1; ret` → `mprotect(RX)` → call returns 2 → `mprotect(RWX)`
   → patch immediate → `mprotect(RX)` → call returns 3. Plus: store into
   the RX region *without* flipping → exit 139 with the §8 diagnostic
   (pc, region, prot) and no host backtrace.
2. **Reservation commits** (07 §8.2 + cap): `mmap(PROT_NONE|MAP_NORESERVE)`
   64 MiB (with `MAP_JIT` in one variant — must be stripped, same result) →
   `MAP_FIXED` commits at +16 KiB/+32 KiB → execute both → 300 further
   commits execute (registry-cap regression for the old 256-entry loss).
3. **Cap loud-fails atomically (I5):** make the cap reachable in a test —
   read it from `TL_REGISTRY_MAX` env once at startup (default 65536,
   floor 64; test-only knob, one `getenv` at first use) — set it small,
   fragment the reservation with alternating-prot `mprotect`s until the
   next split would exceed it. Expect exit 126, stderr `registry full …`,
   and the process to die *before* any host mapping changed (assert by
   running under the debugger/`TL_TRACE_IMPORTS=1` log showing no host
   `mmap` after the fatal split attempt; at minimum: no silent success).
4. **`MAP_FIXED` validation:** guest `MAP_FIXED` onto its own `__TEXT`
   segment address and onto its stack → `-1/EINVAL` both, loader bytes
   and stack intact (`tl` survives); onto unregistered host space →
   `-1/EINVAL`, host process alive.
5. **`mprotect` atomicity/validation:** unaligned → `EINVAL`; range half
   in a registration → `ENOMEM` *and* the registered half's prot provably
   unchanged (a following store behaviour matches the old prot);
   `mprotect(addr,0,…)` → 0. Range spanning reservation + committed pages
   applies to all (execute after flip to RX).
6. **`munmap` deregister:** unmap a committed subrange → the VA is now
   unregistered, so a branch to it takes the import-miss path and exits
   126 (the §8 fetch contract), while a data load takes try-and-recover
   and exits 139 on the host fault; then re-`mmap` the VA → fresh zeros,
   executes new bytes. `munmap` of a segment/stack/guard range →
   `-1/EINVAL`, mappings intact.
7. **Materialisation:** `mprotect(PROT_NONE-reservation slice → RWX)` →
   write/execute, bytes read back zero-filled outside the written range;
   `RWX→NONE→RWX` round trip **preserves** contents (no remap).
8. **`madvise` orders** (07 §8.4): `MADV_FREE_REUSABLE` before *and* after
   guest `mprotect(PROT_NONE)` both return 0; `MADV_DONTNEED` zeroes.
9. **`svc` guest:** nostdlib fixture issuing `SYS_mmap/mprotect/munmap`
   (197/74/73) — publish/patch loop of case 1 through `svc` only.
10. **Signed-build smoke (manual gate, 07 §8.10):** `codesign --options
    runtime` `tl` *without* entitlements → re-run cases 1–2 + Node
    hello/JIT workload (`--trace-code-range-allocation`, `TL_TRACE_IMPORTS=1`
    syscall diet per 07 §4.1). Must pass unchanged — this is the test that
    proves guest JIT needs no host entitlement. Re-signing *with*
    `allow-jit` must also pass.

## 11. Risks and sequencing

| # | Risk | Mitigation |
|---|---|---|
| R1 | Loader binds fault under enforcement (writes into final-readonly segments) | §7 two-phase registry flip in `apply_image_binds`; fixture: existing suite (chained-fixup + bind guests) must stay green before any Node work proceeds |
| R2 | Direct-`memcpy` store site missed by the §8 grep → unchecked store slips through | Grep is part of the acceptance checklist (§10.1 RX-store case must also be exercised through a pair/atomic store variant if the fixture can generate one); any site not converted gets a comment justifying why |
| R3 | Working-tree churn: registry/handler lines (`tl.c:59-139,1049-1082`) are an active conflict zone for parallel agents | Keep the diff confined to those blocks + the §7 sites + `svc_emulate`; re-grep anchors at implementation time |
| R4 | rdlock-per-access perf regression on the interpreter hot loop | §8 perf guard with a named follow-up (COW snapshot), never silent check-dropping |
| R5 | `SIGKILL Code Signature Invalid` confusion if a future host-JIT arena lands sharing this registry | Guest regions never carry host EXEC (I3); `tl`'s own arena (07 §6.3) must be a separate, unregistered-by-guests allocation. §10.10 is the tripwire |
| R6 | Guest legitimately `MAP_FIXED`s over its segment (accepted incompatibility, §4.3) | Documented; revisit only with a concrete guest fixture in hand |

Sequencing: registry + enforcement (§3, §8) and handlers (§4–§6) land as one
change (they are mutually dependent — a prot column nothing enforces, or
enforcement over a prot-less table, are both half-states); §7 site migration
is part of the same change (R1). `svc` cases (§6.5) may trail by one commit.
This spec is the registry half of 07 §5; `mach_vm_remap` emulation (07 §4.4)
and the signed-build Node gate (§10.10) are follow-ups owned by their specs.
