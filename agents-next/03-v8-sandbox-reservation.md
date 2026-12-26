# 03 — V8 Sandbox Reservation Service in tl: 1 TiB `PROT_NONE` + 4 GiB-Aligned Cages

Agent 03/50 · `agents-next/` series (implementation specs distilled from the
investigation series)
Scope: the single tl component that *serves* a sandboxed-V8 guest's giant
virtual reservations — the ~1 TiB (+ guards) sandbox reservation and every
4 GiB-aligned cage request (main cage, TrustedCage, non-sandbox cage) —
through a `mach_vm_map` candidate loop with a hard 4 GiB alignment contract,
plus detection of V8's partially-reserved-sandbox fallback ladder.
Reference analysis: `agents-node/19-v8-sandbox.md` (guest expectations §1,
failure modes §4, recommended handling §6.1 items 1, 6, 7). This spec
narrows 19 §6.1.1/6.1.6/6.2.7 to an implementable contract; sub-commit
policy inside a reservation (`mprotect`/`MAP_FIXED`/`munmap` translation,
fault classification) is owned by the VM-tracker spec and
`agents-node/07-v8-jit-mmap.md`, and is referenced here only where the
reservation service must expose predicates to it.

Status: normative for the implementer. Constants marked *(heuristic)* are
detection thresholds, never serving thresholds.

## 0. Verdict

- **tl gets one reservation service**, `tl_vm_reserve_aligned()`, sitting
  in front of the existing `mmap` import handler. It intercepts three
  guest doors — `mmap`, `mach_vm_map`, `mach_vm_allocate` (plus `svc`
  `SYS_mmap`) — *classifies* the request, and for sandbox-class requests
  performs the host allocation itself with Mach calls. It never forwards
  a sandbox-class guest call verbatim to the host.
- Serving rule is size-agnostic: any anonymous `PROT_NONE` request
  **≥ 1 GiB** is served 4 GiB-aligned (§4). The service never pattern-
  matches one exact total (current V8 desktop: 1 TiB + 64 GiB + 64 GiB +
  224 GiB trailing guard = 1376 GiB; older versions differ, 19 §1.2).
- Alignment is a *postcondition*, not a hope: a successful return always
  satisfies `base % 4 GiB == 0` (or the guest-requested larger power-of-two
  mask). If alignment cannot be obtained the service fails the request
  (`ENOMEM` / `KERN_NO_SPACE`) rather than returning an unaligned base
  the guest will trust with mask-decode paths (19 §4 I2, R1).
- Allocation strategy, in order: spare pre-reserved hole → guest hint
  (exact semantics preserved) → one masked kernel-chosen allocation →
  randomized aligned candidates → deterministic 4 GiB-stepped sweep
  (§6). Every candidate attempt is a non-overwriting `VM_FLAGS_FIXED`
  `mach_vm_map`; `VM_FLAGS_OVERWRITE` is never set.
- The service runs a **fallback-ladder detector** (§8): if tl itself
  failed a full-size (≥ 256 GiB *(heuristic)*) sandbox reservation and
  the guest then retries smaller and succeeds, tl logs that the guest is
  now running a *partially reserved* sandbox with degraded isolation.
  `TL_REQUIRE_V8_SANDBOX=1` turns the detector from a warning into a
  refusal: ladder retries at ≥ 8 GiB are failed too, forcing V8's own
  fatal OOM instead of a silently de-isolated engine (19 R2).

## 1. Platform facts (x86_64 macOS, probed)

Probed on the dev host (macOS 15.8.5, x86_64, host page size 4096) with
throwaway C programs calling the host kernel directly; ASLR makes the
exact addresses run-varying, the *properties* are the contract:

- `mach_vm_map(ANYWHERE|RANDOM_ADDR, mask=0xFFFF_FFFF, size, NONE, NONE)`
  honours the mask: returned `address & 0xFFFF_FFFF == 0` for sizes
  1 MiB, 1 GiB, and **1376 GiB** (one run: `0x13f00000000`, end
  `0x29700000000`). The mask argument is an alignment mask:
  `alignment-1`, power-of-two minus one; the kernel returns an address
  whose masked bits are zero.
- `mach_vm_map(VM_FLAGS_FIXED)` at a free aligned candidate succeeds
  atomically; at an occupied candidate it returns `KERN_NO_SPACE` and
  leaves the existing mapping intact (same non-clobbering family as the
  `mach_vm_allocate(FIXED)` probe in `agents/05-vm-memory.md` §1).
  `VM_FLAGS_OVERWRITE` is the only flag that replaces mappings and must
  never be set by this service.
- Plain `mmap(addr=NULL)` guarantees only page alignment, and a
  non-`MAP_FIXED` hint below the task minimum user address is ignored
  (05 §1 probes). This is the entire reason the service exists: the
  `mmap` door cannot promise 4 GiB alignment.
- `MAP_FIXED_NOREPLACE` does not exist on Darwin (05 §1). `MAP_FIXED`
  silently unmaps whatever occupies the target. The service therefore
  never uses host `mmap(MAP_FIXED)` on an address it has not just
  reserved via Mach.
- A 1376 GiB `PROT_NONE` reservation commits no physical pages; RAM is
  not the constraint, contiguous VA is (§6). User VA on x86_64 macOS is
  47-bit (`< 2^47`); the sweep bound is a compile-time per-arch constant
  (§6), never hard-coded into candidate arithmetic elsewhere.
- `mach_vm_map` takes 11 arguments; the generic host-call gate forwards
  6 registers plus looked-aside stack args (`tl_host_call`,
  `src/tl.c:39`). A guest `mach_vm_map` forwarded through that gate
  gets its `cur_protection`/`max_protection` stack arguments mangled.
  Intercepting and implementing the call tl-side (§5) removes this
  class of bug by construction — the service calls the *host kernel*
  `mach_vm_map` from tl's own C code, with correct arguments.

## 2. Guest request shapes this service must serve

From 19 §1 (details there; V8 version varies, invariants do not):

| Request | Size (current V8, desktop arm64) | Alignment | Doors seen |
|---|---|---|---|
| Sandbox reservation incl. both guard bands, one shot | 1 TiB + 2×64 GiB guards + 224 GiB trailing = **1376 GiB**, `PROT_NONE`, nothing committed | 4 GiB (sandbox base == cage base == `x28`) | `mmap` hinted at a random 4 GiB-aligned address, or Mach subspace allocation |
| Main pointer-compression cage (non-sandbox builds) | 4 GiB + guard regions | 4 GiB | either |
| TrustedCage | 4 GiB + ~1 MiB-scale guards, allocated above 4 GiB | 4 GiB | either |
| Wasm memory reservations (unsandboxed guests) | ~8 GiB VA per memory, `PROT_NONE` beyond current size | page (allocator-internal) | `mmap` |

Invariants the service preserves, regardless of version constants:

1. The whole requested range (sandbox + guards are requested atomically)
   is **one contiguous reservation**; tl records the whole range and
   does not attempt to split cage/guards itself (§9).
2. Sandbox base == cage base and is 4 GiB-aligned; the mask-decode path
   `addr & -4 GiB` (19 §1.1, I2) is only correct under this alignment.
3. Nothing is committed by the reservation; sub-commits happen later
   inside the owned range (sibling spec).
4. In-sandbox maximum permission is RW — enforced by the sibling
   tracker spec, but the service must never return a reservation with
   host `PROT_EXEC` (§7).

## 3. Current tl behaviour (what this spec replaces)

`src/tl.c:1049-1070` today: the `mmap` import handler strips
`PROT_EXEC`/`MAP_JIT`, partially guards `MAP_FIXED` against registered
regions, then forwards verbatim via `tl_host_call` and registers
`[r, r+len)`. Consequences for a sandbox guest (19 §2.1, §4 I1/I2):

- the kernel may return any page-aligned hole — alignment is luck;
- `mach_vm_allocate`/`mach_vm_map` have **no** handler: they fall to the
  generic gate, which (a) truncates `mach_vm_map`'s arguments (§1) and
  (b) only "works" for `mach_vm_allocate`'s out-pointer by the identity
  model accident (guest VA == host VA, so the host callee writing
  through guest `x1` happens to write host memory);
- raw `svc` guests die: `svc_emulate` (`src/tl.c:611-618`) implements
  only exit/read/write; `SYS_mmap` (197) is unimplemented;
- no record distinguishes a sandbox reservation from any other mapping,
  so no ladder detection is possible.

The region registry itself is no longer the 256-entry array cited in 19:
it is a merging, locked, 65536-cap table (`src/tl.c:60-90`) that exits
126 when full. The reservation service registers into it exactly once
per reservation (§9) and keeps its own richer record alongside.

## 4. Classifier: what counts as sandbox-class

Applied at each door, before any forwarding. A request is
**sandbox-class** iff all of:

- size ≥ `TL_V8_RSV_MIN_SIZE` = **1 GiB** (host-page-rounded);
- anonymous: `mmap` door has `MAP_ANON` set (`fd` then is ignored,
  including V8's `VM_MAKE_TAG(255)` pseudo-fd — treat anon-by-flag, not
  by `fd == -1`); Mach doors have `object == MACH_PORT_NULL`;
- no file backing (`offset == 0` on the `mmap` door);
- initial protection is `PROT_NONE`, or the door is `mach_vm_allocate`
  (which has no prot argument; see prot rule in §5.3);
- not a commit inside an existing reservation: `MAP_FIXED` requests
  whose range lies inside a recorded reservation go to the sibling
  commit path, never back into this service (§9).

Everything else keeps today's behaviour (verbatim-ish forwarding with
`PROT_EXEC`/`MAP_JIT` stripped and the existing `MAP_FIXED` guard),
including large **file-backed** mmaps and sub-GiB allocations — the
service must not misclassify ordinary large file mappings as cages
(19 §8 fixture 4).

Alignment requirement for a sandbox-class request:

```
align = 4 GiB
if guest supplied a Mach mask:  align = max(4 GiB, mask+1)  // mask must be 2^k-1, else EINVAL
if guest supplied an mmap hint ≥ align: hint is tried first (§6) but
    never enlarges align and is never returned unaligned
```

A sandbox-class request whose guest mask is not of the form `2^k - 1`
fails `EINVAL`/`KERN_INVALID_ARGUMENT` with a trace line; V8 never does
this.

Exactness: a request is *exact* iff the guest asked for a fixed address
(`VM_FLAGS_FIXED` without `VM_FLAGS_ANYWHERE` on a Mach door, or
`MAP_FIXED` on the `mmap` door outside any reservation). Exact requests
try only the guest address (§6 phase 1) and fail in place — never
relocate.

## 5. Service interface and door adapters

### 5.1 Core API (new `src/vm_reserve.h`, alongside `src/vm.h`)

```c
typedef enum { TL_V8RSV_SANDBOX, TL_V8RSV_CAGE, TL_V8RSV_TRUSTED_CAGE,
               TL_V8RSV_LARGE_ANON } TlV8RsvKind;   // diagnostic label only

typedef struct {
    uint64_t base;        // host VA == guest VA (identity model, §7)
    uint64_t size;        // page-rounded allocated size
    uint64_t req_size;    // guest-requested size, pre-rounding
    uint64_t align;
    uint64_t hint;        // guest hint, 0 if none
    uint32_t id;          // monotonic, for trace correlation
    TlV8RsvKind kind;
} TlV8Reservation;

/* Returns TL_VM_OK / _ERR_NOMEM / _ERR_INVAL / _ERR_OS (vm.h enum).
 * On success *out is registered (§9) and owned by the service.
 * exact!=0: only the hint is tried. prot_none!=1 (allocate door,
 * sub-full sizes): reservation is created RW, max ALL (§5.3). */
TlVmStatus tl_vm_reserve_aligned(size_t size, uint64_t align,
                                 uint64_t hint, int exact,
                                 int prot_none, TlV8Reservation *out);
void tl_vm_release_reservation(uint32_t id);        // whole range only (§9)
const TlV8Reservation *tl_vm_reservation_at(uint64_t addr); // NULL if none
int  tl_vm_addr_in_reservation(uint64_t addr, uint64_t len); // for §9 policy
```

Detector calls (§8) are *inside* the service: every sandbox-class
request outcome is fed to the ladder state machine before returning to
the guest, so no door adapter can bypass it.

### 5.2 `mmap` door (import handler, before the existing case body)

Reads guest `x0=hint, x1=len, x2=prot, x3=flags, x4=fd, x5=offset`.
If sandbox-class (§4) and not `MAP_FIXED`-inside-a-reservation:

- `exact = (flags & MAP_FIXED)`, `prot_none = !(prot & (PROT_READ|PROT_WRITE))`
  (sandbox-class already implies prot==NONE here);
- call the service; on success `x0 = base`, register the region;
- on failure `x0 = -1` and guest `errno = ENOMEM` (guest TLS cell, per
  the host-call agent's errno convention — never bare host `errno`);
- `MAP_JIT` in flags is irrelevant (stripped as today); the service
  allocates via Mach and no host JIT page is ever created.

### 5.3 Mach doors

**`mach_vm_map`** — guest args `x0=task, x1=&address, x2=size, x3=mask,
x4=flags, x5=object, x6=offset, x7=copy`, stack args
`cur_protection, max_protection, inheritance`. The adapter:

- validates `task` is the self task the guest obtained from
  `mach_task_self()` (forwarded host port); anything else →
  `KERN_INVALID_TASK`;
- requires `object == MACH_PORT_NULL`, else *not* sandbox-class: fall
  through to a diagnostic + `KERN_INVALID_ARGUMENT` (a memory-object
  map is never a V8 reservation; forwarding it through the mangling
  generic gate is worse than failing cleanly);
- reads `cur_protection` from the guest stack-arg area using the same
  fetch the generic gate uses for stack args; if that fetch is
  unavailable, default `cur = VM_PROT_NONE` for sizes ≥ 256 GiB and
  `VM_PROT_READ|WRITE` below (logged);
- sets `exact` from `flags` (§4), refuses `VM_FLAGS_OVERWRITE` with
  `KERN_NO_SPACE` + `DENY` trace (V8 never overwrites reservations);
- on success writes `base` through guest `x1` (identity model: guest
  pointer is host-mapped) and returns `KERN_SUCCESS` in `x0`; on
  failure returns `KERN_NO_SPACE`, `*address` unchanged.

**`mach_vm_allocate`** — `x0=task, x1=&address, x2=size, x3=flags`.
Same task/out-pointer handling. Prot rule: allocate has no cur-prot
argument and its contract is RW memory. The service preserves it
*except* at sandbox scale: sizes ≥ 256 GiB *(heuristic)* are normalized
to `PROT_NONE` (the subspace allocator protects subranges itself
immediately after; returning a writable 1 TiB hole gains the guest
nothing and widens the pre-protection window), smaller sandbox-class
sizes are created `cur=RW, max=ALL` so a generic allocate-door caller
that writes immediately still works. The chosen prot is traced either
way (`prot=normalized-NONE|guest-default-RW`, §11).

### 5.4 `svc` door

`SYS_mmap` (197) in `svc_emulate` routes through the same classifier
and service (nostdlib/minimal guests; 19 §2.1). Return convention is
the existing one: result or `-errno` in `x0`, carry clear on success.

## 6. Candidate loop

`tl_vm_reserve_aligned(size, align, hint, exact, prot_none, out)`:

```
size_r = align_up(size, host_page)            // queried, never hard-coded (05 §1)
if (align == 0 || align & (align-1)) return ERR_INVAL
if (size_r > USER_VA_MAX)            return ERR_NOMEM   // can never fit

phase 0 — spare (skipped if exact): §10
    if spare exists and size_r <= spare.size: consume it, goto verify-ok(via=spare)

phase 1 — guest hint (always tried when hint != 0):
    if hint % align != 0:
        if exact: return ERR_INVAL→(door-mapped)      // fixed unaligned: never relocate, never return
        hint = align_up(hint, align)                   // first random/sweep seed only, NOT tried as-is
    kr = mach_vm_map(FIXED, addr=hint, mask=align-1, size_r,
                     cur=max=(prot_none? NONE : RW), object=NULL)
    if kr == SUCCESS: goto verify-ok(via=hint)
    if exact: return fail(kr)                          // KERN_NO_SPACE / INVALID → door-mapped failure

phase 2 — kernel-chosen, masked (skipped if exact):
    a = 0
    kr = mach_vm_map(ANYWHERE|RANDOM_ADDR, &a, mask=align-1, size_r, NONE/RW..., NULL)
    if kr == SUCCESS and a % align == 0: goto verify-ok(via=anywhere)
    if kr == SUCCESS: mach_vm_deallocate(a, size_r); trace "kernel ignored mask…"
    // fall through: a kernel that ignores the mask must never leak its
    // unaligned answer to the guest (I2).

phase 3 — randomized candidates (skipped if exact):
    for i in 0..63:
        cand = align_down(arc4random64() % (USER_VA_MAX - size_r), align)
        kr = mach_vm_map(FIXED, cand, ...)
        if SUCCESS: goto verify-ok(via=random)

phase 4 — deterministic sweep (skipped if exact):
    for cand = align; cand + size_r <= USER_VA_MAX; cand += align:
        kr = mach_vm_map(FIXED, cand, ...)
        if SUCCESS: goto verify-ok(via=sweep)
    // KERN_INVALID_ADDRESS (below task minimum / above limit) just advances.
    // Worst case is (2^47 / 2^32) ≈ 32768 failing Mach traps — bounded,
    // fast, and only reached when everything above already failed.
fail: trace, feed detector (§8), return ERR_NOMEM
```

Notes:

- Phase 1 uses `mach_vm_map(FIXED)` directly rather than probe-then-map:
  FIXED without `OVERWRITE` *is* the atomic test-and-reserve (05 §1).
  A separate `mach_vm_allocate` probe would only add a race window.
- `mask = align-1` is passed in phases 1/3/4 too: with FIXED the kernel
  requires the address to satisfy the mask, which is exactly the
  alignment assertion we want enforced kernel-side.
- Random candidates are drawn fresh per attempt (no seed state); V8
  itself randomizes its hint, so a randomized landing zone matches
  guest expectations and avoids hammering one contended hole.
- **Verify-ok**: assert `base % align == 0` and `base + size_r` does not
  wrap/exceed `USER_VA_MAX`. Optionally (trace on) one `vm_region_64`
  query *at base* to confirm the region is at least `size_r` — never
  walk/enumerate the hole (19 §4 I9: a 1.4 TiB walk makes dumps and
  diagnostics hang).
- `USER_VA_MAX`: compile-time per-arch — `(1ULL<<47)` on x86_64 today.
  Arm64-host support changes only this constant (and the page-size
  query, already runtime).
- Thread safety: the loop runs under the VM lock (05 §7.4). Host
  allocations from other tl threads cannot interleave a mapping into a
  candidate between phases because each phase is a single atomic Mach
  call, not check-then-map.

## 7. Alignment and address-model contract

- Returned `base % align == 0` is a **postcondition of the API** (§5.1),
  checked in verify-ok on every success path, including the spare.
- Identity model (v1, current `tl.c`): guest VA == host VA, so the base
  returned to the guest *is* the host reservation address; `x28`,
  sandboxed-pointer arithmetic, and mask-decode all operate on it
  directly (19 §6.1). The service must not slide, bias, or mask these
  values — and no tl path may apply a 36-bit-style pointer mask to a
  service return (19 §4 I5/R9: `strip_pac`/fixup masks are for image
  pointers only).
- Bias model (future `vm.h` window, 19 §6.3): if adopted, host
  candidates are stepped in host space and the guest return is
  `host - bias`; this is only sound if `bias % 4 GiB == 0` and
  `host_base % 4 GiB == 0`. That constraint is recorded here so the
  window agent does not silently break the alignment postcondition;
  designing it is out of scope for this spec.
- Guest pointer *values* derived from the base (cage base in `x28`,
  EPT/TPT entries holding host pointers) are stored by guest code in
  guest memory the interpreter reads back numerically. The service
  guarantees the base value; it does not translate stored pointers
  (none exist yet at reservation time).

## 8. Fallback-ladder detection

### 8.1 What the guest does on failure (19 §1.2)

If the full reservation fails, V8 halves into *partially reserved*
(emulated-subspace) sandboxes, down to `kSandboxMinimumReservationSize`
= **8 GiB**, then fatal OOMs. A guest running on a partial sandbox keeps
executing JS with the isolation guarantees removed — green tests, wrong
security posture (19 R2). tl cannot prevent the guest from trying; it
can (a) make the full reservation succeed (§6 — prevention), and
(b) *notice* when its own failure note (§11) is followed by a ladder
retry. Detection is a heuristic over tl's own request outcomes, not
proof of guest internals.

### 8.2 State machine (per process, inside the service)

Constants: `FULL_DETECT = 256 GiB` *(heuristic — desktop full requests
are ≥ 1 TiB; anything at this scale is a sandbox attempt, and smaller
"full" sizes on other platforms are still *served* aligned via the
1 GiB threshold, they just don't arm the detector)*;
`LADDER_FLOOR = 8 GiB` (V8's minimum reservation).

States: `INIT → FULL_SERVED | FULL_FAILED`. Events are sandbox-class
request outcomes (`size`, served/failed), fed under the VM lock.

- **D1 (arm):** a request with `size ≥ FULL_DETECT` *fails* → state
  `FULL_FAILED`, remember `failed_size`. Trace:
  `v8-sandbox: full reservation of %#llx failed — guest may fall back to a partially-reserved sandbox`.
- **D2 (detect):** in `FULL_FAILED`, a later sandbox-class request with
  `LADDER_FLOOR ≤ size < failed_size` that we *serve* → the guest is on
  the ladder. Log once (sticky), set `partial_suspected`:
  `v8-sandbox: partially-reserved sandbox suspected — isolation degraded (full %#llx failed, serving %#llx)`.
  The flag is reprinted in the `TL_TRACE_VM` exit summary. Sizes
  `< LADDER_FLOOR` (e.g. the 4 GiB TrustedCage, which is allocated in
  normal successful init too, in either order) never trigger D2.
- **D3 (ambiguous first sighting):** the first sandbox-class success
  ever observed is in `[LADDER_FLOOR, FULL_DETECT)` with no prior full
  attempt in this process → trace-only note (`possible partially-reserved
  sandbox; no full attempt observed — heuristic only`). Never fatal
  under `TL_REQUIRE_V8_SANDBOX` alone: non-sandbox cage/Wasm builds can
  legitimately first-touch at these sizes, and both Mach doors + svc
  all feed the same classifier, so a genuinely-missed full attempt
  should not happen in-process.

### 8.3 `TL_REQUIRE_V8_SANDBOX=1` semantics

In `FULL_FAILED`, ladder candidates (D2 shape, before serving) are
**refused** with `ENOMEM`/`KERN_NO_SPACE` plus
`v8-sandbox: TL_REQUIRE_V8_SANDBOX: refusing partially-reserved reservation %#llx`.
V8 then continues its own ladder to the 8 GiB floor and fatals with its
OOM message — a visible death preceded by tl's named diagnostic, which
is the desired CI/test-gate behaviour. Refusing (rather than exit()ing
mid-init from inside a host call) keeps the failure attributable to the
guest's allocation path and leaves the host process able to log/exit
cleanly. Default is trace-only; the security owner ratifies whether
this env ships or stays a test knob (19 §9).

False-positive budget: multi-isolate/multi-worker guests make repeated
full attempts (one per IsolateGroup in multi-cage builds); a second
full attempt failing while the first succeeded sets `FULL_FAILED` and
its ladder retry would trip D2 — which is *correct*: that second
sandbox really is partially reserved. What D2 must never do is fire on
TrustedCage/cage allocations in a healthy init — the
`LADDER_FLOOR` bound and the prior-failure precondition exist for
exactly that.

## 9. Registration, ownership, release

- Each successful reservation gets a `TlV8Reservation` record (§5.1) in
  a dynamic array (grow or fatal — never silent drop), id monotonic
  from 1. Recorded: `base, size_r, req_size, align, hint, kind_label`,
  `via` phase, detector state at serve time.
- `add_region(base, base+size_r)` is called once (existing merging
  registry, `src/tl.c:64`) so fetch validation sees the range; the
  reservation record is the richer authority for VM policy.
- Multiple isolates = multiple records/holes; there is no singleton
  assumption. Trace-warn when > 4 full-size reservations are live
  simultaneously (VA accounting sanity, still served if VA allows).
- **Release is whole-range only**: `tl_vm_release_reservation(id)`
  `mach_vm_deallocate`s the entire `[base, base+size_r)` in one call
  and drops the record + registry range. Subrange `munmap`/
  `vm_deallocate` inside a reservation is *not* release — the sibling
  tracker spec translates it to `mprotect(PROT_NONE)` (19 §4 I4) using
  `tl_vm_addr_in_reservation()` from §5.1. The service exposes the
  predicate; it does not implement decommit policy.
- Release-then-reserve must be able to land on the same hole (sweep
  finds it) — fixture 13.6.
- The service sets a process flag `g_v8_reservation_made` on first
  success: the host must not `fork()` afterwards (a 1.4 TiB reservation
  makes macOS fork crawl, 19 §4 I9); workers are spawned fresh.

## 10. Optional spare pre-reservation

`TL_PRE_RESERVE_V8_SANDBOX=<GiB>` (0/absent = off, default off) makes
tl, **after** the guest segment window is placed and before guest code
runs, reserve one aligned hole of that size via phase 2, held in a
spare slot. Rationale: on a fragmented/heavily-loaded host the on-demand
call happens after host frameworks have peppered VA; the full-size hole
is easiest to catch early (05 §3 "reserve early", at TB scale). Cost
when unused: one PROT_NONE hole held to process exit (VA only, no RAM;
≤ 1.5 TiB of 128 TiB user VA).

- Default size when the env is set to `1` (on): 1536 GiB — covers the
  current 1376 GiB total plus guard-size drift across V8 versions.
- Failure to pre-reserve is **non-fatal**: log and continue; on-demand
  service (§6) remains the real mechanism. Pre-reservation is a
  fragmentation countermeasure and a test knob, not a requirement.
- Consumption is phase 0 of §6 (`via=spare`); exact requests never
  consume the spare. A spare larger than the request is consumed whole
  (record keeps the spare's full size; the guest's `req_size` is kept
  separately) — splitting spares complicates ownership misreads.

## 11. Diagnostics and configuration

`TL_TRACE_VM=1` lines (one per event; guest VA == host VA in v1),
following the formats sketched in 19 §7:

```
vm: reserve id=1 base=%#llx size=%#llx align=%#llx req_size=%#llx hint=%#llx via=mmap|mach_vm_map|mach_vm_allocate|svc phase=spare|hint|anywhere|random|sweep prot=NONE|RW-allocate-default result=ok
vm: reserve FAILED size=%#llx align=%#llx via=mmap|mach_vm_map|mach_vm_allocate|svc kern=%d|errno=%d phase=exhausted|exact-refused|mask-ignored
vm: DENY mach_vm_map overwrite-refused|unaligned-exact|non-self-task at …
v8-sandbox: full reservation of %#llx failed — guest may fall back …
v8-sandbox: partially-reserved sandbox suspected — isolation degraded (full %#llx failed, serving %#llx)
v8-sandbox: TL_REQUIRE_V8_SANDBOX: refusing partially-reserved reservation %#llx
vm: release id=1 base=%#llx size=%#llx
vm: v8 reservations live=%d committed-cap n/a (sibling spec) partial_suspected=%d   (exit summary)
```

| Env | Default | Meaning |
|---|---|---|
| `TL_TRACE_VM` | off | all lines above (sibling CLI doc ratifies the name) |
| `TL_REQUIRE_V8_SANDBOX` | off | §8.3 refusal mode |
| `TL_PRE_RESERVE_V8_SANDBOX` | off (`1` = 1536 GiB) | §10 spare hole |
| `TL_V8_RSV_MIN_SIZE` | 1 GiB | *test-only*: lowers classifier threshold so synthetics need not reserve GiBs to exercise the loop |
| `TL_V8_RSV_FORCE_FAIL_ABOVE` | unset | *test-only*: service fails sandbox-class requests above this size → drives the ladder deterministically (§13) |
| `TL_V8_RSV_MAX_CANDIDATES` | unset (unbounded sweep) | *test-only*: bounds phases 3+4 so the unaligned-only fixture terminates quickly |

Test-only knobs are documented as such in `--help`/CLI doc; they change
no default behaviour.

## 12. Limits and interactions

- **`RLIMIT_AS`** counts `PROT_NONE` reservations. If a worker limit
  sits below VA appetite the service fails at phase 4 and the detector
  fires — correctly, but noisily. Workers running V8 guests must set
  `RLIMIT_AS ≥ ~4 TiB` or none; the real memory bound is the sibling
  spec's committed-bytes cap (19 §4 I9). The service does not raise
  limits itself.
- **Committed bytes** are not this service's accounting (the reservation
  commits nothing). It exposes live-reservation totals for the sibling
  cap's watermark logging.
- **Core dumps / `vmmap` walks**: never enumerate the hole (§6
  verify-ok note). Diagnostics come from the reservation records.
- **Guest `fork`/`exec`**: default-deny stays with the security spec;
  the service's post-reservation no-fork flag (§9) is the tl-side half.

## 13. Acceptance checks

Synthetic arm64 guests (hand-written Mach-O / `tests-src/` style, no V8)
plus the real-guest smoke. Unless noted, assert
`base % 4 GiB == 0`, the range is `PROT_NONE` (a probe store faults in
the interpreter's classification, not a host crash), and
`TL_TRACE_VM=1` shows the expected phase.

1. **mmap door, full size:** request 1376 GiB `PROT_NONE|MAP_ANON` with
   an aligned hint. Returns aligned base ≡ hint if free (phase=hint),
   else any aligned base. Commit first/last page via the sibling path
   and touch — works. (One real-size run; scaled sizes via
   `TL_V8_RSV_MIN_SIZE` for the rest of this list.)
2. **Mach doors:** same request via `mach_vm_map` (cur=NONE) and via
   `mach_vm_allocate` — aligned return, `*address` written correctly,
   `KERN_SUCCESS`. `mach_vm_allocate` below `FULL_DETECT` returns RW
   memory writable immediately; at/above it, normalized `NONE`.
3. **Fragmented hints:** pin dummy 1-page FIXED mappings at the guest
   hint and at the first *k* sweep candidates (scaled align via test
   env is acceptable here only if the real-align variant also passes
   once). Reservation lands at an aligned candidate beyond them, host
   mappings intact (`vm_region_64` before/after differs only by the new
   reservation).
4. **Unaligned-only failure:** occupy the first page of every aligned
   candidate up to `TL_V8_RSV_MAX_CANDIDATES` → request fails clean:
   `ENOMEM` (mmap door, guest errno set) / `KERN_NO_SPACE` (Mach doors,
   `*address` untouched), host survives, no partial commit, FAILED
   trace line present. Repeat with the cap unset at real scale in a
   throwaway process only if cheap (32768 occupied first-pages is
   ~128 MiB of VA pins — acceptable once).
5. **Mask dishonour:** phases are exercised with a stubbed host call
   that returns an unaligned anywhere-result once — service deallocates
   it and completes via a later phase; guest never sees the bad base.
6. **Release/reuse:** reserve A, release A whole, reserve again →
   succeeds (may be same hole); subrange `munmap` inside a reservation
   does *not* free VA (sibling spec owns the translation; here assert
   `tl_vm_addr_in_reservation` classification and that the hole is
   still owned afterwards).
7. **Ladder detection:** guest mimics V8: request BIG →
   `TL_V8_RSV_FORCE_FAIL_ABOVE` fails it → request BIG/2 → request
   8 GiB-class. Assert D1 then D2 trace lines, sticky flag in exit
   summary. Re-run with `TL_REQUIRE_V8_SANDBOX=1`: the BIG/2 and 8 GiB
   requests are refused (`ENOMEM`), the refusal line names each size,
   host process exits cleanly with tl's code, never serving the partial
   reservation.
8. **No false positive:** healthy sequence full-OK → 4 GiB TrustedCage
   → settle: no D2/D3 lines, `partial_suspected=0`. Non-sandbox cage
   build sequence (4 GiB-class only): alignment still enforced, detector
   silent. Large **file-backed** mmap (2 GiB, fd ≥ 0): passthrough
   path, no alignment promise, no reservation record, detector silent.
9. **Spare:** `TL_PRE_RESERVE_V8_SANDBOX=1` at startup on a fragmented
   VA layout (dummy pins at low aligned candidates): first sandbox
   request returns `phase=spare` with the pre-reserved base; exact-hint
   requests do not consume it. Pre-reserve failure (pin everything via
   test hooks) → warning only, guest still loads.
10. **Multiple isolates:** two full reservations live simultaneously,
    distinct aligned bases; release in opposite order; no registry
    overlap (`add_region` merge must not fuse them — gap between holes
    is unmapped, assert a probe between them faults as unmapped).
11. **svc door:** nostdlib synthetic issuing `SYS_mmap` 197 for a
    sandbox-class size gets the aligned base (today: unimplemented-svc
    exit 126).
12. **Real guests:** sandbox-built arm64 `d8` (smallest standing fixture,
    19 §9) starts and runs JS incl. a `≥2 GiB ArrayBuffer` allocation;
    pointer-compression Node build likewise. Official (non-compression)
    Node build unaffected. 20× reserve/release cycles leak no mappings
    (05 §9.8 pattern at TB scale: `vm_region_64` mapping count stable).

## 14. Decisions and open questions

- **Detector thresholds** (`FULL_DETECT` 256 GiB, `LADDER_FLOOR` 8 GiB)
  live in one place in the service header; when the standing corpus
  moves V8 versions, re-verify against `kSandboxSizeLog2` /
  `kSandboxMinimumReservationSize` of that version (19 §9). Serving
  thresholds (1 GiB / 4 GiB align) do not move with versions.
- **`USER_VA_MAX` per arch** and the arm64-host page size (16 KiB) change
  only constants; candidate arithmetic is arch-free. Arm64-host
  `MAP_JIT`/APRR interactions are the JIT spec's problem (07 §6), not
  this service's — it never creates executable host pages.
- **`cur_protection` stack-arg read** for the `mach_vm_map` door (§5.3):
  implementer confirms the guest stack-arg fetch path used by the
  generic gate covers arg 8; the documented default (NONE at full
  scale, RW below) is the fallback if it does not.
- **Spare default**: off, opt-in — ratify with the worker/security spec
  whether V8-class workers should set it unconditionally (cost: one
  held VA hole per worker process).
- **`TL_REQUIRE_V8_SANDBOX` shipping**: trace-only vs fatal-refusal
  default is the security owner's call (19 §9); this spec defines the
  mechanism either way.
- Sibling-spec dependencies (not decided here): sub-commit policy,
  guard-band classification inside the reservation, committed-bytes
  cap, fault classification, guest-errno cell mechanics.

## References

- `agents-node/19-v8-sandbox.md` — guest layout (§1), identity-model
  fragility (§2), interactions I1–I9 (§4), risks R1/R2/R8 (§5),
  recommended reservation service + downgrade detection (§6.1.1, §6.1.6,
  §6.2.7), diagnostics and fixtures (§7–8).
- `agents-node/07-v8-jit-mmap.md` — what happens to sub-commits,
  `mprotect`/`madvise` inside the reservation; V8 `VM_MAKE_TAG(255)`
  pseudo-fd (§1); why host `PROT_EXEC` is never created for guest pages.
- `agents/05-vm-memory.md` §1 (Darwin probes: no `MAP_FIXED_NOREPLACE`,
  non-clobbering Mach FIXED allocation, task-minimum VA, page size is
  runtime), §3 (reserve-early, candidate stepping), §7.4 (VM lock).
- V8 sources (check against the guest binary's own version):
  `include/v8-internal.h` (`kSandboxSize`, guard constants,
  `kSandboxMinimumReservationSize`, cage alignment),
  `src/sandbox/sandbox.cc` (fallback ladder),
  `src/heap/trusted-range.{h,cc}` (TrustedCage placement),
  `src/base/platform/platform-darwin.cc` (page-allocator doors).
- Darwin headers: `<mach/mach_vm.h>` (`mach_vm_map` mask/flags,
  `mach_vm_allocate`), `<mach/vm_statistics.h>` (`VM_FLAGS_*`),
  `<sys/syscall.h>` (`SYS_mmap 197`).
- Current code seams: `src/tl.c:39` (`tl_host_call` arity),
  `src/tl.c:60-90` (region registry), `src/tl.c:611-618`
  (`svc_emulate`), `src/tl.c:1049-1070` (`mmap` handler replaced by
  §5.2), `src/vm.h` (`TlVmStatus`, `TL_VM_PROT_*`).
