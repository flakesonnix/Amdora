# 08 — tl JIT-memory audit: current `mmap`/`mprotect`/`munmap`/fetch behaviour for a JIT guest (Neo98+FEX / Neo98+Unicorn)

| | |
|---|---|
| Agent | 08/… — `agents-neo98/` series (memory audit) |
| Scope | `TranslationLayer/src/{memory.c,hostcall.c,loader.c,interp.c,main.c,host_call.s,tl.h}` as of this writing (split-file tree; the specs' `src/tl.c` line numbers predate the split). Host: Intel x86_64 macOS (page 4096, probed). Guest shapes audited: (1) large `PROT_NONE` reservation → commit → `mprotect` RW→RX publish → RX→RW patch, (2) `MAP_JIT` + `pthread_jit_write_protect_np`, (3) execute from heap/JIT buffers, (4) rapid `munmap`/re-`mmap`. |
| Inputs | `agents-next/02-mmap-registry-v2.md`, `43-wx-mprotect.md`, `03-v8-sandbox-reservation.md`, `44-sandbox-faults.md`, `48-region-cap.md`; parent analyses `agents-node/07-v8-jit-mmap.md`, `19-v8-sandbox.md`; Neo98 evidence `agents-neo98/01-release-dmg.md` (a01), `03-fex-backend.md` (a03), `04-unicorn-backend.md` (a04). |
| Method | Code trace of every path below **plus** empirical runs: a synthetic arm64 guest (`/tmp/neo98-a08/jitprobe.c`, case-selected by exit code) run under the in-tree `./tl-run`, and host-kernel probes (`/tmp/neo98-a08/probe*.c`). Appendix A/B give the case tables. No tl source was modified (one instrumented scratch build in `/tmp/neo98-a08/srcdbg` for an mmap-arg check, §4.1). |

**One-paragraph verdict:** guest JIT *execution* works today only for the narrow
shape “code bytes already sitting in host-RW pages tl registered” (direct
`mmap(RWX|MAP_JIT)` buffers, `MAP_FIXED` commits inside a reservation, APRR
toggles over them). Everything that depends on guest *protection semantics*
is either a stub that silently succeeds (every `mprotect`, fetch-from-RW,
store-to-RX, decommit) or fatal (commit-by-`mprotect` over a `PROT_NONE`
reservation — bare exit 138; code in forwarded-`malloc` heap or
`mach_vm_allocate` memory — exit 126 at the fetch gate; FEX's
`mach_vm_remap` aliasing — mangled forwarded call fails). The registry has
**no prot column at all**, so none of 02/43's enforcement can even be
switched on yet. §7 lists the minimal ordered patches (P1–P9) that get a
JIT guest to *start*; the 03 4 GiB-sandbox loop and 44 trap delivery are
explicitly **not** on that critical path for Neo98.

---

## 1. What has actually landed vs. the specs' plans

Verified by grep over `src/*.c` (not by the specs' “today” tables, which
cite the pre-split `tl.c`):

| Piece | Spec wants | In tree today | Evidence |
|---|---|---|---|
| Region cap 65536, sorted merge, loud fatal on add-overflow | 02 §2-I5, 48 §3.1/3.4 | ✅ landed (merge path returns before cap check, exit 126 text at `memory.c:71-73`) | `tl.h:45`, `memory.c:31-83` |
| `Region{guest_prot,kind,host_prot}` + split/coalesce/replace primitives | 02 §3, 43 §3 | ❌ `Region{lo,hi}` only | `tl.h:46` |
| Locked registry queries | 02 §3.3, 48 §3.7 | ❌ `in_regions` is lock-free over a mutex-mutated array | `memory.c:29` (lock exists), `:125-145` (never taken) |
| Tombstone reclaim / compaction / live counters | 48 §3.2-3.6 | ❌ tombstones never reclaimed except incidental merge; interior-split at cap silently drops right half | `memory.c:107,117`; no `g_nlive` anywhere |
| `mmap`: strip `PROT_EXEC`/`MAP_JIT` for host, `MAP_FIXED` partial-overlap reject | 02 §4, 43 §4 | ◐ landed in stripped form; everything else in 02 §4 missing (no rounding, no kind gate, contained-in-any-kind passes) | `hostcall.c:576-597` |
| `mprotect` registry-only + validation + materialisation | 02 §5, 43 §5 | ❌ unconditional `return 0` stub, no state to record in | `hostcall.c:598-601` |
| `munmap` validate + deregister-first | 02 §6.1, 43 §6 | ❌ host-first, no validation, kind-blind | `hostcall.c:602-606` |
| `madvise` coverage guard | 02 §6.2, 43 §6 | ❌ not intercepted (generic forward) | grep `madvise` in `src/*.c`: 0 intercepts |
| APRR: `supported→1`, toggle no-op, `with_callback` interpreted | 43 §7, 02 §6.3 | ◐ toggle only (returns meaningless `x0=1`); `supported` **not intercepted**; `with_callback` **not intercepted** | `hostcall.c:607-609`; grep: no other `pthread_jit_*` |
| `sys_icache_invalidate`/`__builtin___clear_cache` no-op | 43 §6 | ❌ not intercepted | grep: 0 hits |
| Interpreter prot enforcement (fetch/load/store) | 02 §8, 43 §11 | ❌ presence-only (`in_regions`), several stores bypass even that | `interp.c:75`, `memory.c:153-177`, bypass sites §5.3 |
| Loader segments host-RW + registry prot; bind flips registry-only; guard split | 02 §7, 43 §12 | ❌ host `mprotect(initprot)` twice; guard merged into stack region | `loader.c:25,272,362,370`; `main.c:120-123`; `hostcall.c:738-741` |
| `svc` SYS_mmap/mprotect/munmap/madvise sharing | 02 §6.5, 43 §5.4 | ❌ `svc_emulate` has exit/read/write only | `interp.c:45-54` |
| `mach_vm_allocate`/`mach_vm_map`/`vm_remap` doors | 03 §5.3, 07 §4.4 | ❌ none intercepted; generic trampoline (6 GP args + stack slots) | grep: 0 hits; `hostcall.c:714-733`, `host_call.s:32-37` |
| 4 GiB-aligned reservation service (`tl_vm_reserve_aligned`) | 03 §5-6 | ❌ no `vm_reserve.h`, no candidate loop; plain hinted `mmap` only | `hostcall.c:594` |
| Fault classification (44) | 44 §5 (SF1–SF8) | ❌ bare `_exit(128+sig)` or one-line exit 139; guest `sigaction` forwarded verbatim | `memory.c:15-21,159,173`; `interp.c:71-72` |
| `src/vm.h` window guest-to-host translation | `vm.h:127-143` | ❌ header exists, **no `vm.c`, never `#include`d**; identity VA is the live model | `ls src/vm.c` → absent; grep `tl_vm_` in `src/*.c` → 0 |
| Guest-TLS `__error` sync seam | 02 §6.4, 43 §5.2-step8 | ❌ handlers set host `errno` only (only 3 sites) | grep `errno` in `hostcall.c`: `:503,506,592` |

Neo98-side relevance (a01/a03/a04): the main binary statically links FEX
(a01 §5) and imports `_mmap/_mprotect/_munmap`,
`_pthread_jit_write_protect_np`, `_sys_icache_invalidate`, `_mach_vm_remap`
(a01:187-189). FEX's actual shapes, per a03: RWX+`MAP_JIT` code buffers
(`0001-darwin-host.patch:152-176`, a03 §2.1) written under
`pthread_jit_write_protect_np(0/1)` scopes; a ~20.5 GiB `PROT_NONE`
reservation with `MAP_FIXED` side tables and tail guards (a03 §2.2); a
callret stack that is `PROT_NONE` with only the middle `mprotect`ed RW
(a03 §2.2, `host_fex_cpu.cpp:560-568`); window rights applied per-page via
`mprotect(ApplyHost)` (a03 §2.2); aliasing via
`mach_vm_remap(VM_FLAGS_FIXED|VM_FLAGS_OVERWRITE)` (a03 §2.2). Unicorn/TCG:
`MAP_JIT` TCG buffer + APRR flips after every hook (a04 §3.1). Everything
below is traced against those shapes first, V8 strategies second.

---

## 2. Current machinery (the three facts everything follows from)

**F1 — Registry is presence-only.** `Region{lo,hi}` (`tl.h:46`), sorted,
merged on add (`memory.c:41-64`), tombstoned on remove (`memory.c:117`).
`in_regions(a,sz)` (`memory.c:125-145`) answers “is `[a,a+sz)` inside one
entry” — no prot, no kind, no host-state. It runs **lock-free** while
`add_region`/`remove_region_range` mutate under `g_regions_lock`
(`memory.c:29,35,87`) with `memmove` shifts (`:55,77,99`): a concurrent
fetch/load on another guest thread can read a half-shifted array.

**F2 — Host prot is whatever the last host call left, per path.**
Loader segments end host-RX/RO (`loader.c:272,370`); guest `mmap` pages end
host-RW (EXEC stripped, `hostcall.c:578`) or host-NONE (prot stripped to
0); guest `mprotect` never touches host pages (`hostcall.c:598-601`);
guest `munmap` removes host pages (`hostcall.c:603`). The interpreter
reads/writes guest bytes with host `memcpy` (`memory.c:157,171`), so
“guest prot” today is an emergent property of host page tables on some
paths and of nothing at all on others.

**F3 — Faults are bare.** `fault_handler` (`memory.c:15-21`) `siglongjmp`s
only when `g_fault_armed`, else `_exit(128+sig)`. The `in_regions`
fast-path `memcpy`s in `rd_mem`/`wr_mem` (`memory.c:157,171`) are
**unarmed**: a fault there is `_exit(139)` for SIGSEGV or `_exit(138)` for
SIGBUS (macOS reports `PROT_NONE` accesses as SIGBUS — observed, Appendix A
cases 2/16/20) with no pc, no address, no classification. The slow path
(unregistered addresses) arms the handler and exits 139 with a one-liner
(`memory.c:159,173`). Fetch-miss on an unregistered pc exits 126
(`interp.c:98-100`). Three different deaths for what should be one
“guest prot denied” diagnostic (44 §2).

---

## 3. Operation (1): reservation → commit → publish RX → patch RW

### 3.1 `mmap` large `PROT_NONE` reservation — **works** (state), **silently wrong** (alignment)

Path: import `mmap` → `host_call_dispatch` (`hostcall.c:576-597`):
`prot &= ~4` (`:578`), `flags &= ~0x800` (`:579`), host call via
`tl_host_call` (`:594`), `add_region(r, r+len)` **unrounded** (`:595`).

- Reservation itself: host-`PROT_NONE` mapping + one registry entry.
  Works at any size the host VA space allows (host probe: 1 GiB fine;
  a03's 20.5 GiB FEX reservation is the same shape). Exit/guest return is
  the host pointer — identity VA (`guest==host`) is assumed everywhere
  (`loader.c:260-262` slides segments into a host reservation and treats
  guest VAs as host VAs; `rd_mem` casts guest ints to pointers,
  `memory.c:157-161`).
- Alignment: **silently wrong for cage-class guests.** A non-`FIXED` hint
  is advisory to the host kernel and routinely ignored (host probe B:
  hint `0x100000000` → returned `0x152d69000`; 1 GiB `NULL` → `%4GiB ≠ 0`).
  There is no 03 §6 candidate loop and no `mach_vm_map` mask door (§6).
  For Neo98 this does not bite: neither FEX's 20 GiB reservation (a03
  §2.2) nor Unicorn's TCG buffer requires 4 GiB alignment — that contract
  is V8-sandbox-specific (03 §2). It bites only a sandboxed-V8 guest.
- `len` registered unrounded (`:595`): with a non-page-multiple `len`
  the host maps `round_up(len)` but the registry claims `[r,r+len)`. The
  tail bytes of the last page then fail `in_regions` → data goes slow-path
  (still works), fetch there exits 126. Guest lengths are normally
  16 KiB multiples, so this is latent, not Neo98-facing. 02 §4 step 1/6
  rounds before registering.
- `len==0`/overflow: no pre-checks; host returns −1/`EINVAL` (correct
  result by accident), `a+len` wrap unchecked in the `MAP_FIXED` scan
  (`:585`) and `add_region`. 02 §4 step 1 adds both checks.
- File-backed/`MAP_SHARED`: passed through with EXEC stripped — a shared
  RX file map becomes host-R regardless. 02 §4 step 4 wants exact stripped
  prot for `MAP_SHARED`; current code widens nothing (host-R is what
  `&~4` leaves minus W… actually `RW→RW`, `R→R`: close enough today).

### 3.2 Commit pages — split verdict by commit mechanism

**(a) Commit by `mmap(MAP_FIXED)` inside the reservation — works**
(functionally), silently wrong (prot subranges lost).
`MAP_FIXED` gate (`hostcall.c:580-593`): single-entry containment test
over the lock-free-scan region list (under locks for this scan, `:583-591`);
partial overlap wholly outside one entry → −1/`EINVAL`; contained →
fall through to host `mmap(MAP_FIXED)` which replaces the `PROT_NONE`
slice with fresh host-RW zeros (EXEC stripped). Registry: `add_region`
merges the commit into the reservation entry (`memory.c:43-64`) — no cap
consumed (the old 256-cap silent-drop bug of 07 §3 is genuinely fixed by
the 65536 merge-then-check order), and execution works (Appendix A case 1:
reservation + `MAP_FIXED` RWX commit at +16 KiB → write → call → 42).
This is FEX's side-table/tail-guard and V8 Strategy-B commit shape — the
one commit mechanism that works end-to-end today.

But the merge destroys subrange knowledge: an uncommitted `PROT_NONE`
hole *inside* the reservation is now registry-identical to a committed
page. Fetching/loading the hole passes `in_regions` (`interp.c:75`,
`memory.c:157`) and faults unarmed on host-NONE → bare `_exit(138)`
(case 16). And the gate accepts containment in **any** kind of region —
segments and stacks included (no kind column, F1): `MAP_FIXED` over the
guest's own `__TEXT` page is honoured and host-clobbers the loader
segment (case 17: exit 77, “clobbered-and-alive”). Disjoint `MAP_FIXED`
onto unregistered host memory (tl's own heap, identity VA) likewise
passes unchecked. 02 §4 step 3 restricts `FIXED` to contained-in-
`{MAP,JIT}`; that restriction is the whole ballgame and is missing.

**(b) Commit by `mprotect` over a never-committed slice — FATAL.**
This is V8 Strategy-A pre-commit (`mprotect(RWX)` whole range, 07 §2.1),
Strategy-B `SetPermissions` commits (07 §2.2), **and Neo98-FEX's callret
stack** (`PROT_NONE` map, middle `mprotect`ed RW, a03 §2.2) and
`VirtualAllocWithTailGuard` tails. Path: `mprotect` handler
(`hostcall.c:598-601`) returns 0 without touching host pages or registry.
Guest believes pages committed; host pages are still `PROT_NONE`. First
interpreted store: `wr_mem` → `in_regions` true → unarmed `memcpy`
(`memory.c:171`) → SIGBUS → `_exit(138)` (`memory.c:19`). Empirical:
case 2 (reservation + `mprotect(RWX)` + write) → 138, no output; case 20
(FEX callret shape verbatim) → 138. The guest's own `CHECK(mprotect==0)`
passes, so death is at first touch, far from the cause — exactly the
failure 43 §1/§8 predicts. **This is the single hardest blocker for
Neo98+FEX startup** (callret stack is created in `Open()`, a03 §2.2).

Host-side note: materialisation is cheap on this host — probe B shows
host `mprotect(RWX)` on a `PROT_NONE` reservation succeeds. The 02 §5
rule-3 (fresh-anon `MAP_FIXED`) vs 43 §5.5 (host `mprotect`-up preserving
contents across `NONE→RW` round-trips) divergence matters here: FEX's
`ApplyHost` flips window pages NONE↔R↔RW repeatedly and expects contents
preserved across `mprotect`-only flips (a03 §2.2); host-`mprotect`-up
(43) matches that, fresh-anon (02) would zero them. Pick 43 §5.5.

**(c) Commit by direct `mmap(RWX)` (no reservation) — works.**
EXEC stripped → host-RW, registered, fetch/store pass (case 0 → 42).
This is FEX's `VirtualAlloc(Execute=true)` code-buffer shape (a03 §2.1)
and Unicorn's TCG buffer shape (a04 §3.1).

### 3.3 Publish `RW→RX`, patch `RX→RW` — **works by accident, silently wrong**

`mprotect` stub (`hostcall.c:598-601`) + host pages never left RW +
presence-only checks ⇒ the whole Strategy-B loop executes (case 3:
RW write → RX → call 42 → RWX patch → RX → call 43). But nothing is
enforced:

- Store into the RX page **without flipping back succeeds** and patches
  live code (case 4 → executes patched value 46). Correct behaviour per
  02 §8/43 §11 is a labelled exit 139. Under tl the guest's W^X invariant
  is unenforced — bugs in the guest (or FEX's write-watch design, a03
  §2.2: pages deliberately made NONE/R so the *next write faults* into
  its handler) silently proceed instead of faulting.
- Fetch from a never-X RW page succeeds (case 5 → 42; §5).
- `mprotect(PROT_NONE)` decommit changes nothing: host stays RW,
  registry stays present, stale bytes remain fetchable (case 10 → 42).

For FEX specifically this is worse than “unenforced”: FEX's window
rights mechanism **is** fault generation (a03 §2.2 “made `PROT_NONE`/
`PROT_READ` on purpose so the next access faults”). A no-op `mprotect`
doesn't just loosen checks, it removes the signal FEX's checked-access
and SMC machinery consumes (a03 §4 row 4). That machinery additionally
needs 44-style delivery to interpreted guest code (§7, deferred).

### 3.4 `mprotect` validation — **silently wrong** (everything returns 0)

Unaligned, zero-length (`host` probe B: native len-0 = success — the stub
accidentally matches), partial coverage, fully unregistered, overflow,
invalid prot bits, guard page, segment: all return 0 with no state
change. Empirical: case 11 (`mprotect(0xdead0000,…)`) → 33 (r==0).
Consequences: guest `CHECK`s pass and failures surface later as
confusing bare 138/126s; half-applied-range atomicity (02 §5 rule 2,
V8 `CHECK`s the return) is unimplementable without a prot column.
Segment special case: guest `mprotect` RW over a loader `__TEXT`
segment returns 0 but host pages stay RX (`loader.c:272`) — the
following interpreted store faults bare-138 in the unarmed fast path.
Guest flips of its own segments are thus broken in the opposite
direction from JIT pages (stub too weak vs stub too strong).

---

## 4. Operation (2): `MAP_JIT` + `pthread_jit_write_protect_np`

### 4.1 `MAP_JIT` stripping — **works**, and is the one fully-correct piece

`flags & ~0x800` (`hostcall.c:579`) + `prot & ~4` (`:578`): host never
sees `MAP_JIT`/EXEC, so guest JIT needs no entitlement under any tl
signing (02 §2-I3, 43 §4/§14). Empirical case 7 (RWX+`MAP_JIT` buffer →
toggle-write → execute → 42) and case 0 confirm. Two nuances:

- A `MAP_JIT && PROT_NONE` reservation is host-`PROT_NONE` (`prot` 0) —
  registered, but the Strategy-A pre-commit `mprotect(RWX)` then hits
  the §3.2(b) fatal. Stripping is right; materialisation is missing.
- An **EXEC-only** guest prot (`PROT_EXEC`, no R/W) strips to host
  `PROT_NONE` (`hostcall.c:578`): the mapping is dead on arrival
  (case 13 → read faults bare 138). 02 §4's table maps “anything else →
  host RW”. Rare in practice (V8/FEX use RWX/RX), one-line fix in P2.
- `fd` passthrough: V8's `VM_MAKE_TAG(255)` pseudo-fd and guest `-1`
  pass untouched (`:594`); the kernel ignores it for `MAP_ANON`. (Scratch
  check during this audit: an apparent `EBADF` here traced to the
  fixture using Linux `MAP_ANON 0x20` instead of Darwin `0x1000` — a
  fixture bug, not tl. Darwin constants verified in SDK `<sys/mman.h>`.)

### 4.2 APRR toggle — **works** (as a no-op), with one meaningless write

`pthread_jit_write_protect_np` intercepted (`hostcall.c:607-609`):
`x0=1`, return. The API is `void` (43 §7) so `x0=1` is inert trash, but
harmless. Since `MAP_JIT` regions' host pages are always RW and registry
prot (when it exists) must stay RWX across toggles (43 §7/§8), the no-op
is the *correct* emulation — provided the pages were committed RWX by
`mmap`/`MAP_FIXED` (§3.2a/c) rather than by stubbed `mprotect` (§3.2b).
FEX's `NEO98JitWriteScope` (a03 §2.1) and Unicorn's per-hook
`JIT_CALLBACK_GUARD` (a04 §3.1) both land here and harmlessly no-op.

### 4.3 Family members that are **not** intercepted

| Call | Today | Verdict |
|---|---|---|
| `pthread_jit_write_protect_supported_np()` | Generic forward (`hostcall.c:714-733`) → host x86_64 libpthread → **0** (probe B, case 6 → 61) | **Silently wrong.** Contradicts the guest's compile-time APRR assumption (43 §7). Unicorn tolerates it (a04 §3.1: checks support, skips flips — “favourable”); FEX calls the toggle unconditionally (a03 §2.1) so is unaffected; a V8 guest would take fallback paths. Fix is one intercept returning 1 (P5). |
| `pthread_jit_write_with_callback_np(cb,ctx)` | Generic forward: host libpthread receives the guest arm64 callback VA as a host fn pointer (`hostcall.c:731` via `tl_host_call`) | **Silently wrong on Intel** (case 18 → 80: returns 0, callback *never runs* — marker untouched; host stub ignores the pointer). On an Apple-Silicon host running tl it would jump host-side into guest bytes. Correct emulation exists in-tree: `run_guest_fn2(cb,ctx,0)` (`hostcall.c:390-400`, the `pthread_once`/`qsort` pattern). V8 doesn't use this API (07 §1.1); FEX/Unicorn neither (a03/a04). P5. |
| `sys_icache_invalidate` (Neo98 main imports it, a01:187) | Generic forward to host x86_64 cache maintenance with a guest range | **Silently wrong/no-op-ish.** Harmless under interpretation (fetches re-read memory, `interp.c:104`), but meaningless and unvalidated. Intercept as return-0 no-op (43 §6). P5. Unicorn's emitted `dc cvau/ic ivau` are SYS ops → already no-ops (`interp.c:110-118`, a04 §3.1). |

---

## 5. Operation (3): executing code from heap/JIT buffers (fetch prot check)

### 5.1 Fetch gate — presence only, three different deaths

`run_interp` head (`interp.c:75-101`): `!in_regions(pc,4)` → import
lookup (`import_name_for_pc`, `hostcall.c:110-117`, which itself rejects
in-region PCs at `:111`) → dispatch or exit 126 with the “not in guest
memory” diagnostic (`interp.c:98`). If in-regions, fetch is
`rd_mem(pc,4)` (`interp.c:104`) — **no EXEC check anywhere**.

| Code location | Today | Verdict |
|---|---|---|
| Registered JIT buffer (mmap RW/RWX/`MAP_JIT`, `MAP_FIXED` commit) | Fetch passes regardless of guest prot; bytes read from host-RW | **Works** (cases 0,1,3,7). Silently wrong: fetch from RW data (case 5), from `PROT_NONE`-decommitted-but-host-RW (case 10), from the stack, all pass. |
| Heap buffer from forwarded host `malloc` | Unregistered → import-miss → **exit 126** (case 8, diagnostic at `interp.c:98`). Data loads/stores to the same buffer *work* via the slow path (`memory.c:159-175` try-and-recover) — code/data asymmetry | **Fatal for heap-code guests.** Neither Neo98 backend hits it for its main code caches (FEX `VirtualAlloc` = mmap, a03 §2.1; Unicorn TCG = mmap, a04 §3.1), and guest-libc `malloc` (over guest `mmap`, registered) works. But any JIT that executes from a forwarded-`malloc` buffer dies 126 with a diagnostic blaming the guest pc. Registry-v2 does **not** fix this by itself (02 §3.1 keeps heap unregistered; `REG_HEAP` reserved-unused) — see §7-P9 note. |
| `mach_vm_allocate` buffer | Host allocates RW, writes `*addr` (identity VA accident), but **never registered** → fetch 126 (case 14) | **Fatal.** Same for `mach_vm_map` (§6.2). |
| Uncommitted hole inside a reservation | Registered (merged, §3.2a) → fast-path fetch faults on host-NONE → bare `_exit(138)` | **Fatal, mislabelled.** Should be the labelled guest-prot 139 of 02 §8 (registered, !EXEC). |
| Host import fn (incl. odd/tagged VAs) | `interp.c:76-92` import path, incl. `pc&1` canonicalisation (`:78-88`) | **Works** — this path must be preserved verbatim by P9's fetch check (unregistered ⇒ import ⇒ 126, unchanged). |

### 5.2 Data load/store checks — none

`rd_mem`/`wr_mem` (`memory.c:153-177`): registered ⇒ direct `memcpy`
(:157/:171), no READ/WRITE test; unregistered ⇒ armed try-and-recover,
exit 139 on host fault. So: load from guest-NONE-committed (host-RW)
succeeds reading stale bytes; store to guest-RX succeeds (case 4);
load from host-NONE reservation faults bare 138 (fast path) — the exit
code even depends on which side of the registry the address fell
(138 bare vs 139 labelled, cases 2 vs 15).

### 5.3 Bypass sites — even presence is not checked

Grep-audited direct guest-address accesses in `interp.c` that skip
`rd_mem`/`wr_mem` (02 §1 last rows, 43 §11):

- SIMD load/store pair: raw `memcpy` both ways (`interp.c:720,724`),
  unarmed — fault = bare `_exit(128+sig)`.
- SIMD single load/store: armed raw `memcpy` (`:775,779`) — labelled
  139 on fault, but no prot check on success.
- CAS: `__atomic_compare_exchange_n` on raw address (`:803-806`),
  unarmed. CASP: raw `memcpy` under `atomic_lock` (`:818-824`).
  LDAR/STLR: raw `__atomic_load/store_n` (`:852-862`). AMO: raw
  `__atomic_fetch_*` (`:886+`). LDXR uses `rd_mem` (`:834`), STXR armed
  raw store (`:840`).
- GP pair/single/load-literal go through `rd_mem`/`wr_mem`
  (`:740,744,755-757,971,979`) — checked-path candidates for P9.

Any enforcement added only inside `rd_mem`/`wr_mem` misses all of the
above (43 §11 audit requirement, 02 §8 `rd_mem_n`/`wr_mem_n` helpers).
Accepted leak in both specs and today: buffer-taking host imports
(`memcpy`/`read`/`write` forwarded) write host pages unchecked
(`hostcall.c:729-731` generic path) — interpreter-internal accesses are
the enforced surface; keep that scoping in P9.

### 5.4 Self-modifying code / icache

Works: no stale-code problem exists under interpretation — patch stores
are visible to the very next fetch (`interp.c:104` re-reads per
instruction). `g_store_gen` bumps per `wr_mem` (`memory.c:169`) exist
for the exclusive-monitor (`interp.c:835-841`) and future block-cache
invalidation; note a `mprotect` flip bumps nothing today (43 §3
`g_region_gen` does not exist) — P9 must add it when prot starts gating
fetch.

---

## 6. Operation (4): `munmap` / re-`mmap` rapidly

### 6.1 `munmap` handler — backwards, unvalidated

`hostcall.c:602-606`: host `munmap` **first** (`tl_host_call(addr,len)`),
`remove_region_range` only on host success. No coverage/kind/alignment/
overflow validation; `len` unrounded both sides.

- Guest can `munmap` loader segments, guest stacks (guard page merged
  in, `main.c:122-123`/`hostcall.c:740-741`), the tl handler stack
  (registered at `hostcall.c:387` — a guest `munmap` there host-unmaps
  `run_guest_fn2`'s stack), or unregistered tl heap. First three destroy
  tl state silently; the registry then either tombstones the segment
  (fake-absent) or never learns (unregistered case).
- Race window: between host unmap and deregistration, another thread's
  fetch passes `in_regions` over freed host pages → bare fault or, worse,
  reads a fresh host allocation reusing the VA as “guest memory”.
  02 §6.1/43 §6 invert (deregister-first with snapshot rollback).
- Unrounded `len`: host unmaps whole pages; registry removes
  `[a,a+len)` leaving a registered-but-unmapped tail sliver →
  fast-path fault 138 on next touch. Latent (page-multiple lens usual).

### 6.2 Subrange `munmap` in a reservation + recommit — fatal by `mprotect`, works by remap

Registry split itself handles edges/interior correctly *when a slot is
free* (`memory.c:93-115`). The trap is recommit mechanism: after a
subrange `munmap` the host hole is gone; `mprotect`-up recommit is the
stub (§3.2b) → first store takes the slow path (now unregistered) →
armed fault → labelled exit 139 (case 15). Recommit by
`mmap(MAP_FIXED)` works (case 1 shape). V8 Strategy-B free/recommit
uses `mprotect(NONE)`+`madvise`, *not* subrange `munmap` (07 §2.2), and
FEX `Release` re-maps views `PROT_NONE` via `mach_vm_remap` (a03 §2.2,
§6 below) — so the fatal combination is guest-libc-shaped
(`munmap`+`mprotect` regions, malloc trim) rather than V8/FEX-shaped.
Still must-fix in P3+P6 (materialisation must also resurrect host holes
left by `munmap` — careful: with registry-first `munmap` the hole is
unregistered, so `mprotect` coverage correctly *fails* `ENOMEM` there;
recommit is then `MAP_FIXED`-only, matching 02 §5 rule 2/3 semantics).

### 6.3 Churn: tombstones, cap, thread-stack leak

- Rapid same-VA `munmap`/`mmap` loops **work** (case 9: 2000×
  mmap→write→call→munmap → 42): the host allocator reuses the VA and
  `add_region`'s merge incidentally reuses the tombstone slot
  (`memory.c:41-49`: tombstone `hi==lo` terminates the scan at the right
  slot and merges).
- Churn at *varying* VAs leaks one tombstone slot per freed region
  forever (`memory.c:117`, `g_nregions` never shrinks except merge
  collapse `:51-59`; no compaction, no `g_nlive`). Isolate/worker/thread
  churn therefore walks toward the 65536 cap with few live regions —
  48 §2-G1 verbatim, still open. At cap, interior-split `munmap`
  silently drops the right fragment (`memory.c:107`
  `else { g_regions[i].hi=lo; }`) — 48 §2-G2, the original silent-drop
  bug resurrected on the remove path: valid memory, later fetch-126,
  no diagnostic.
- Thread teardown leak: `guest_thread_entry` registers its stack
  (`hostcall.c:741`) then host-`munmap`s it (`:754`) **without**
  `remove_region_range` — one stale *live* slot per guest thread ever
  created (48 §2-G3), fake-validating the reused VA. 200 sequential
  workers ⇒ 200 dead slots (and a new stack's `add_region` merge hides
  it). One-line pairing fix in P6; `remove_region_range` call missing
  today is grep-verifiable (`hostcall.c:604` is the only caller).
- Lock-free `in_regions` (§2-F1) is at its worst exactly here: churn
  memmoves (`memory.c:55,77,99`) under a concurrent binary search.

### 6.4 Adjacent doors the four operations depend on

**`madvise` — not intercepted, forwarded verbatim** (`hostcall.c:714-733`,
a0/a1/a2 = addr/len/advice). Accidentally right while host pages are RW
(`MADV_DONTNEED` zeroing visible to later reads — same host pages).
Wrong exactly where JIT guests use it: `MADV_FREE_REUSABLE` requires a
writable host mapping — on a never-committed reservation slice the
forwarded call fails `EPERM` (host probe B), and after a *host*
`mprotect(NONE)` likewise. Empirical chain: case 12 (reservation →
stub-`mprotect(RWX)` → `madvise(FREE_REUSABLE)`) → −1/`EPERM` (exit 70),
whereas a registry-only `mprotect` keeping host-RW (P3) + guarded
forward (P4) makes both guest orderings succeed (43 §5.3, 02 §6.2).
Unregistered ranges are forwarded unvalidated today (guest can
`madvise` tl's own host memory).

**Mach doors — none intercepted, arguments truncated.** The generic
trampoline forwards x0–x5 in registers and 8 stack slots read from the
guest stack (`hostcall.c:726`, `host_call.s:32-37` loads only
a0–a5/`r9`+stack). Darwin arm64 passes 8 GP args in registers, so guest
args 7–8 are *replaced by stack garbage*:

- `mach_vm_allocate(task,&addr,size,flags)` (4 args): works by accident
  except no registration → fetch-126 (case 14). No prot control
  (host-RW), no `NONE`-normalisation at sandbox scale (03 §5.3).
- `mach_vm_map` (11 args: offset/copy in x6/x7, prots on stack): x6/x7
  lost, stack prots shifted → forwarded call is garbage-in. Unregistered
  even when it succeeds. (§3 of 03; confirmed by signature vs
  `host_call.s:32-37`.)
- `mach_vm_remap` (8 args): FEX `Alias` shape (a03 §2.2) →
  **kr ≠ 0, fatal** (case 19 → 81). a03 §4-row7 guesses host-VA identity
  makes it “likely work”; the empirical result is that it does not —
  args 7/8 (src address, copy op) never arrive. Neo98 main imports
  `_mach_vm_remap` directly (a01:187). Never forward (07 §4.4, 43 §9):
  emulate as memcpy + registry prot set (P7).
- `vm_allocate/vm_protect/vm_deallocate`-class calls: forwarded with the
  guest's (host) task port — a guest could deallocate tl's own loader
  segments host-side. Same “never forward” bucket (P7 must at least
  fail-closed on non-self/unknown shapes until emulated).

**Raw `svc`:** `svc_emulate` (`interp.c:45-54`) implements exit/read/
write; SYS_mmap(197)/mprotect(74)/munmap(73)/madvise(75) → “unimplemented
svc” → exit 126. Neo98's backends reach these via libSystem imports
(a03 §4-row12: raw SVC “mostly patched out”), so this is completeness,
not a Neo98-start blocker (P10, deferrable per 02 §11 sequencing).

---

## 7. Minimal tl patches for a JIT guest to at least start (ordered, sized)

Ordering constraint from 02 §11/43 §16: registry first; loader host-RW
migration **before** enforcement is switched on; handlers and
enforcement land together (a prot column nothing enforces, or checks
over a prot-less table, are both half-states). Sizes are rough
diff lines in the split tree. Spec references are to the section that
normatively defines each item; where 02 and 43 disagree I call it out.

| # | Patch | Size | Fixes (cases) |
|---|---|---|---|
| **P1** | **Registry v2.** `Region{lo,hi,guest_prot,kind,host_state}` (`tl.h:46`); primitives `region_split_at/replace/set_prot/remove_range/coverage+kind-mask` under a rwlock (`memory.c:31-145` rewritten); coalesce only on full `(prot,kind,host)` equality; delete+compact on remove — **no tombstones** (02 §3.2; supersedes 48's tombstone-reuse design because splits are being written anyway — keep 48's `g_nlive` counters + loud `op=add/op=split` fatal text, cap preflight before any host call, 02 §2-I5). `in_regions` becomes a locked coverage query (keep name/semantics for `strip_pac`/import disambiguation). Add `g_region_gen` bump on every mutation (43 §3). | ~300 lines `memory.c`+`tl.h` | Foundation for all below; churn leak (§6.3), split-drop (`memory.c:107`), lock-free race (F1). |
| **P2** | **`mmap` rewrite** (02 §4): validate len/overflow/prot-bits; host prot two-state (`NONE→NONE`, else RW; `MAP_SHARED` exact-stripped); strip `MAP_JIT` host-side only, record `guest_prot` verbatim, `kind=JIT` iff EXEC\|`MAP_JIT`; **page-round `len` before registering**; `MAP_FIXED` honoured **only** contained-in-`{MAP,JIT}` (else −1/`EINVAL`, no host call); cap preflight; `r==addr` assert for `FIXED`. Single `guest_fail()` seam (host `errno` today; guest-TLS `__error` sync explicitly deferred per 02 §6.4 — JIT guests `CHECK` the −1 return). | ~80 lines `hostcall.c:576-597` | Case 13 (X-only→host-NONE), case 17 (segment clobber), unrounded tail, §3.1. |
| **P3** | **`mprotect` registry-only + materialisation** (43 §5; §5.5 over 02 §5-rule3 — see §3.2b note): len-0 → 0; unaligned/overflow/invalid-bits → `EINVAL`; full-coverage preflight incl. `SEGMENT`, excl. `GUARD` → atomic `ENOMEM`; split+`set_prot`+coalesce; **never host-`mprotect` committed pages**; materialise `HOST_NONE` slices by host `mprotect(RW)`-up under lock before apply. | ~90 lines new helper + `hostcall.c:598-601` replacement | **Case 2/20 fatal (FEX callret stack, Strategy-A pre-commit)**, case 10/11 semantics, §3.3/3.4. |
| **P4** | **`madvise` intercept** (02 §6.2/43 §6): aligned + full-coverage (no `GUARD`) else `ENOMEM/EINVAL`; forward `FREE_REUSABLE/FREE_REUSE/DONTNEED/FREE` only on `HOST_RW` slices; `HOST_NONE` slices → success, no host call; `guest_prot` unchanged. | ~40 lines `hostcall.c` | Case 12 (`EPERM` chain), §6.4 ordering trap both ways. |
| **P5** | **APRR + icache intercepts** (43 §7/§6): `supported_np→1`; `pthread_jit_write_protect_np` no-op **without writing `x0`** (drop `hostcall.c:608`'s `=1`); `pthread_jit_write_with_callback_np→x0=run_guest_fn2(cb,ctx,0)` (`hostcall.c:390-400` exists); `sys_icache_invalidate`/`__builtin___clear_cache` → 0 no-op. All before generic fallthrough. | ~35 lines `hostcall.c` | Case 6 (V8-class; Unicorn/FEX tolerant but wrong), case 18, Neo98's `_sys_icache_invalidate` import. |
| **P6** | **`munmap` invert + validate; thread-teardown pairing** (02 §6.1, 48 RC5): aligned/len/overflow/coverage-kinds ⊆`{MAP,JIT}` else `EINVAL` no host call; snapshot → deregister-first → host `munmap` → rollback re-insert on host failure. Add missing `remove_region_range` in `guest_thread_entry` before `hostcall.c:754` munmap. | ~60 lines `hostcall.c:602-606,754` | §6.1 (segment/stack/handler-stack clobber, race window), §6.3 thread leak. |
| **P7** | **Mach doors, minimal** (03 §5.3 plain form; 07 §4.4): `mach_vm_allocate` → anon RW reservation via P2 core + register + write `*addr`, `KERN_SUCCESS/NO_SPACE`; `mach_vm_map` → validate self-task + `object==NULL`, plain mmap-backed register (armed with P2's `MAP_FIXED` rules), write base via x1 — **no 4 GiB candidate loop yet** (03 service deferred, below); `mach_vm_remap` → validate both ranges registered, `memcpy` page-rounded + set dest `guest_prot`, `KERN_SUCCESS` — never forward (incl. `VM_FLAGS_OVERWRITE` handling = replace dest entries per P1 `replace`). Unknown Mach VM shapes fail closed with trace, never forwarded. | ~120 lines `hostcall.c` (+ shared cores with P2/P3) | **Case 19 (FEX `Alias` fatal today)**, case 14 (allocate-code fetch 126), §6.4 truncation. Start-critical for FEX: aliasing happens on first guest-page backing (a03 §2.2). |
| **P8** | **Loader/stack migration** (02 §7/43 §12) — *prerequisite for P9*: delete host `mprotect(initprot)` (`loader.c:272`) — segments stay host-RW, register `kind=SEGMENT, guest_prot=initprot`; delete both host flip loops (`loader.c:362,370`) → registry `set_prot(ALL)` before binds / restore after (binds write via `wr_mem`, `loader.c:142-145,224,248`); split stacks into `GUARD(NONE,host-NONE)` + `STACK(RW)` (`main.c:122-123`, `hostcall.c:740-741`). | ~60 lines, 3 files | Segment-flip one-way breakage (§3.4), guard indistinguishable (§6.1), loader self-fault under P9. |
| **P9** | **Interpreter enforcement** (02 §8/43 §11), in three sub-steps: (a) fetch — registered+`EXEC` proceed; registered+!`EXEC` → labelled exit 139 (pc/range/kind/prot); unregistered → existing import/126 path byte-identical. (b) `rd_mem`/`wr_mem` checked (need READ/WRITE over the whole access, chain-walk) + `rd_mem_n`/`wr_mem_n`; loader/internal writes use raw variants (or rely on P8's bind window). (c) migrate bypass sites §5.3 (`interp.c:720,724,775,779,803-862,886+`) to checked helpers, grep-audit sign-off. Perf guard per 02 §8 (rdlock+search cost; COW snapshot is the named follow-up, never drop a check). | ~180 lines `interp.c`+`memory.c` | Cases 4, 5, 10, 16 semantics; FEX window-rights *fault generation* becomes real (delivery itself is 44, deferred). |
| **P10** | **`svc` sharing** (02 §6.5): SYS 197/74/73/75 in `svc_emulate` (`interp.c:45-54`) over P2/P3/P4/P6 cores, Darwin `-errno`+carry convention. | ~40 lines | Completeness only; not needed by Neo98 (libSystem imports). May trail one commit (02 §11). |

**Deliberately deferred (not needed for Neo98 to start):**

- **03 4 GiB-aligned sandbox reservation service** (candidate loop,
  ladder detector, spare hole): Neo98 contains no V8 cage (a01 §3:
  FEX/Unicorn/SDL; the 20 GiB FEX reservation needs no alignment, a03
  §2.2). P7's plain Mach doors suffice; build 03 when/if a sandboxed-V8
  guest is targeted. Plain hinted `mmap` alignment luck (§3.1) remains
  a documented V8-only gap until then.
- **44 fault classification + trap delivery:** P9's labelled 139s are
  the prerequisite, but delivering faults *into guest handlers* (FEX
  `SignalDelegator` ucontext surgery, a03 §2.3/§4-row5; Wasm trap
  handlers, 44 §7) is the 44 SF5/SF6 programme — needed for FEX's
  SMC/write-watch to *function*, not for its JIT to start emitting and
  executing blocks. Until then those faults are named guest-crashes
  (44 Phase-1 honesty note), and guest `sigaction` forwarding
  (`interp.c:71-72` clobber) remains a known FATAL-for-FEX-semantics
  gap tracked by a03, outside this patch set's scope.
- **Heap-code execution** (case 8): registering forwarded-`malloc`
  returns is out of spec scope for all four specs (02 §3.1 `REG_HEAP`
  reserved/unused). Both Neo98 backends mmap their code caches
  (a03 §2.1, a04 §3.1), so P1–P9 leave case 8 at exit 126 by design;
  revisit only with a concrete heap-code guest in hand.
- **Guest-TLS `__error` sync, `src/vm.h` bias window:** single-seam
  deferrals per 02 §6.4 / 03 §7 respectively; neither blocks JIT start
  (return-value `CHECK`s carry the control flow).

**Acceptance sketch** (fixtures in the style of Appendix A, all ×3):
P2+P3: cases 0–5,10,11,13,20 flip to spec outcomes (2/20 execute, 4/5/10
labelled-139, 11 `ENOMEM`, 13 executes). P4: case 12 → 71 both orders.
P5: case 6 → 60, case 18 → 78. P6: case 9 still 42; segment-`munmap`
fixture → `EINVAL`, loader intact. P7: cases 14/19 execute (42/82).
P8+P9: existing suite green (bind guests are the regression tripwire,
02 §11-R1); case 16 → labelled 139. Then the real-guest gate is Neo98
reaching FEX `Open()` completion (a03 §2.2 sequence) under
`TL_TRACE_IMPORTS=1` — syscall diet: one 20 GiB reservation, `MAP_FIXED`
side tables, callret `mprotect`, code-buffer `mmap(RWX|MAP_JIT)`s,
toggle traffic, `mach_vm_remap` aliases — with no 126/138/139 bare
deaths. (Getting FEX to *run Win98* additionally needs 44 delivery,
signals, atomics/futex — a03 §4; out of scope here.)

---

## Appendix A — Empirical guest cases (current tl)

Synthetic arm64 guest `/tmp/neo98-a08/jitprobe.c` (volatile code-word
stores `add x0,x0,#imm; ret`, called via fn ptr; exit code = outcome).
Run: `./tl-run /tmp/neo98-a08/jitprobe.arm64 <case>`. “Expected (02/43)”
= registry-v2 semantics.

| Case | Shape | Today | Expected (02/43) | Verdict |
|---|---|---|---|---|
| 0 | `mmap(RWX)` write+call | 42 ✅ | 42 | works |
| 1 | `PROT_NONE` res + `MAP_FIXED` RWX commit | 42 ✅ | 42 | works |
| 2 | `PROT_NONE` res + `mprotect(RWX)` commit | **138** bare SIGBUS `_exit`, no output | 42 | **fatal** (materialisation) |
| 3 | RW→RX publish→call→RWX patch→RX→call | 43 ✅ | 43 | works (by accident) |
| 4 | Store into RX, no flip | 46 (patched code ran) | labelled 139 | silently wrong |
| 5 | Fetch from RW, never X | 42 | labelled 139 | silently wrong |
| 6 | `supported_np()` | 61 (=0) | 60 (=1) | silently wrong |
| 7 | `MAP_JIT` RWX + APRR toggle write | 42 ✅ | 42 | works |
| 8 | Code in forwarded `malloc` | **126** fetch-gate (`interp.c:98`) | 126 by design (heap unregistered) — see §7 deferral | fatal (heap-code guests) |
| 9 | 2000× mmap/call/munmap churn | 42 ✅ | 42 | works (same-VA) |
| 10 | `mprotect(NONE)` then fetch | 42 (stale bytes) | labelled 139 | silently wrong |
| 11 | `mprotect` wild range | 33 (=0 success) | −1/`ENOMEM` | silently wrong |
| 12 | Res → `mprotect(RWX)` → `madvise(FREE_REUSABLE)` | 70 (=−1, host `EPERM`) | 71 (=0) | fatal chain (P3+P4) |
| 13 | `PROT_EXEC`-only mmap, read | **138** bare | readable zero page | **fatal** (strip→NONE) |
| 14 | `mach_vm_allocate` code buffer | **126** fetch-gate | 42 | **fatal** (unregistered) |
| 15 | Subrange `munmap` + `mprotect`-up recommit | 139 labelled slow-path (`memory.c:173`) | `ENOMEM` at mprotect (hole unregistered) | fatal by design until P3+P6 semantics |
| 16 | Fetch uncommitted hole in reservation | **138** bare | labelled 139 | **fatal**, mislabelled |
| 17 | `MAP_FIXED` over own `__TEXT` page | 77 (clobbered, alive) | −1/`EINVAL`, intact | silently wrong/dangerous |
| 18 | `with_callback_np(cb,&marker)` | 80 (r=0, cb never ran) | 78 (cb ran interpreted) | silently wrong (Intel) |
| 19 | `mach_vm_remap` alias src→dst | 81 (kr≠0) | 82 (bytes aliased) | **fatal** (arg truncation) |
| 20 | FEX callret shape: NONE res, `mprotect` middle RW, touch | **138** bare | 84 | **fatal** (Neo98-start blocker) |

## Appendix B — Host probes (x86_64 macOS, this host)

`/tmp/neo98-a08/probe.c` (4096 page size):

```
pthread_jit_write_protect_supported_np() = 0
madvise(FREE_REUSABLE) on PROT_NONE reservation = -1 EPERM;  MADV_DONTNEED = 0
mprotect(RWX) on PROT_NONE reservation = 0;  FREE_REUSABLE after = 0
mprotect(PROT_NONE) then FREE_REUSABLE = -1 EPERM   (ordering trap, 43 §5.3)
mmap(1GiB, PROT_NONE) base % 4GiB != 0;  hint 0x100000000 ignored
mprotect(len=0) = 0;  mprotect(unaligned) = -1 EINVAL
```

Darwin constants (SDK `<sys/mman.h>`): `MAP_ANON 0x1000`,
`MAP_PRIVATE 0x2`, `MAP_FIXED 0x10`, `MAP_NORESERVE 0x40`,
`MAP_JIT 0x800`; `VM_FLAGS_ANYWHERE 0x1`, `VM_FLAGS_OVERWRITE 0x4000`
(`<mach/vm_statistics.h>`). (An early fixture used Linux `MAP_ANON 0x20`
and failed `EBADF` host-side — fixture bug, corrected; worth knowing for
anyone hand-rolling constants.)

## References

- `agents-next/02-mmap-registry-v2.md` §3–§8 (registry, handlers,
  enforcement), §10 acceptance, §11 sequencing/R1.
- `agents-next/43-wx-mprotect.md` §3–§9 (two-prot model, materialisation
  §5.5 divergence from 02, APRR §7), §16 WX1–WX5, §17 gates.
- `agents-next/03-v8-sandbox-reservation.md` §3 (current-door analysis),
  §5.3 Mach doors, §6 candidate loop (deferred here).
- `agents-next/44-sandbox-faults.md` §2 (three fault sources today),
  §5 rules 7/8 (prot/desync classes P9 feeds), §7 delivery (deferred).
- `agents-next/48-region-cap.md` §2 G1–G3 (tombstone/split/thread leaks
  re-verified in §6.3 above).
- `agents-node/07-v8-jit-mmap.md` §2.1/2.2 (Strategies A/B), §3 (failure
  table — note the 256-cap rows are fixed in-tree; the prot rows are not),
  §4.4 (`mach_vm_remap` emulation), §8 fixtures 1–7 (Appendix A extends).
- `agents-neo98/01-release-dmg.md` §4–5 (imports, static FEX),
  `03-fex-backend.md` §2.1–2.2 + §4 rows 1–7 (FEX shapes),
  `04-unicorn-backend.md` §3.1 (TCG `MAP_JIT` shapes).
- Code anchors: `src/tl.h:45-53`; `src/memory.c:15-21,31-145,153-181`;
  `src/hostcall.c:390-400,576-609,714-733,735-758`;
  `src/loader.c:25,253-278,361-372`; `src/main.c:119-124`;
  `src/interp.c:45-54,69-104,710-862`; `src/host_call.s:7-44`;
  `src/vm.h` (unimplemented — no `vm.c`).
- Scratch evidence: `/tmp/neo98-a08/{jitprobe.c,probe.c,probe2.c,probe3.c}`
  (not committed; rebuild commands in Appendix A/B notes).
