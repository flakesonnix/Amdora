# 43 — Guest `mprotect` / W^X: registry-only protection, `MAP_JIT` stripping, and the APRR intercept

| | |
|---|---|
| Agent | 43/50 — guest-`mprotect` handling spec |
| Owns | The complete contract for every guest VM-protection call `tl` can receive: guest `mmap` (incl. `MAP_JIT` stripping), guest `mprotect`, and the adjacent `munmap`/`madvise`/icache calls whose *ordering* against `mprotect` is load-bearing — plus the `pthread_jit_write_protect_np` family intercept. **No host JIT machinery: this spec never requests host executable memory for guest pages.** |
| Inputs | `agents-node/07-v8-jit-mmap.md` (V8 Strategy A/B, the registry-only recommendation in its §5, signing matrix §6 — this doc is that recommendation turned into an implementable, current-code-referenced spec), `agents/05-vm-memory.md` §4.3/§7.1 (`src/vm.h` design: table prot is the authority, host prot may be a superset), `agents/14-signing-sandbox.md` §3, `agents/19-jit-roadmap.md` §5 (the *host* JIT's separate `MAP_JIT` budget), `agents-next/42-worker-threads.md` (`tl_self_ctx`, guest-errno cell), `src/vm.h` (`TL_VM_PROT_*`), `src/tl.c` (`host_call_dispatch` `mmap`/`mprotect`/`munmap`/`pthread_jit_write_protect_np` cases) |
| Output | This design. No code in this document's diff. §16 is the work list; §17 is the acceptance gates. |

**Decision in one paragraph:** guest protection and host protection are
decoupled, permanently. The registry gains a `guest_prot` column that is the
*only* authority on what the guest may fetch/load/store; host pages exist in
exactly two states — `PROT_NONE` (never-committed reservation slice) or
`PROT_READ|PROT_WRITE` (committed) — and guest `mprotect` is a
**registry-only** operation that splits/coalesces registry entries and, in the
single materialisation case (§5 step 6), upgrades host `NONE → RW`. Guest
`mmap` strips `MAP_JIT` (`0x0800`) and host `PROT_EXEC` before forwarding,
recording the request faithfully in `guest_prot`/`kind` (so a stripped
`MAP_JIT` RWX reservation is a registry `RWX`/`JIT` region the interpreter can
fetch from and store to — host never sees `RWX` or `MAP_JIT`). The APRR family
is intercepted whole: `pthread_jit_write_protect_supported_np()` returns `1`
always, `pthread_jit_write_protect_np()` is a no-op (`void` in the SDK — there
is no return value to model), and `pthread_jit_write_with_callback_np()` runs
its callback *interpreted* via the existing `run_guest_fn2`. This makes both
V8 strategies work with one mechanism: Strategy A's `MAP_JIT`+APRR sequence
becomes reservation → materialise-once → `madvise`/toggle traffic (§8), and
Strategy B's `mprotect` W^X flips become pure bookkeeping the interpreter
enforces (§9). Forwarding any of these calls to the host is rejected (§15):
it faults on the next patch store, dies under Hardened Runtime, and is a
category error — the interpreter reads guest bytes with `memcpy` and never
jumps the host CPU into a guest page, so host `PROT_EXEC` buys nothing.

---

## 1. Current state (verified against `src/tl.c` at writing)

Line numbers drift as parallel agents edit this file; cite by name. What
exists today, in `host_call_dispatch` next to the other intercepts:

| Guest call | Today | Consequence |
|---|---|---|
| `mmap` | Forwards with `prot &~ PROT_EXEC(4)` and `flags &~ MAP_JIT(0x800)` stripped; `MAP_FIXED` partially-overlapping a registered region → `-1/EINVAL`; on success `add_region(r, r+len)` | Stripping is already correct in direction (§4 codifies + extends it). But `Region{lo,hi}` carries **no prot/kind**, `len` is registered unrounded, and `MAP_FIXED` commits inside a reservation merely *merge* into it — no subrange prot bookkeeping |
| `mprotect` | Unconditional stub: `x0=0`, `pc=LR`. No validation, nothing recorded (nowhere to record it) | Strategy-B flips "work" only because committed host pages happen to stay RW. A `PROT_NONE` reservation slice never materialises (first store faults, §5); `mprotect(PROT_NONE)` decommits nothing (fetch still passes `in_regions`); invalid ranges silently succeed and the guest `CHECK`s pass until a later, confusing fault |
| `munmap` | Forwards to host first; on success `remove_region_range` (split-aware, has tombstones) | Registry-lags-host race window; no coverage validation (guest can host-`munmap` unregistered `tl` memory and the registry never learns) |
| `pthread_jit_write_protect_np` | Intercepted: `x0=1`, `pc=LR` | Effectively a no-op, correct in outcome — but `x0=1` is meaningless: the SDK prototype is `void pthread_jit_write_protect_np(int)` (`<pthread/pthread.h>`), so there is no result to return (§7) |
| `pthread_jit_write_protect_supported_np` | **Not intercepted** → generic trampoline → host x86_64 libpthread → `0` on Intel | Guest V8 was compiled assuming APRR exists (`agents-node/07` §1); any guest code branching on this gets the wrong answer for its own binary |
| `pthread_jit_write_with_callback_np` | **Not intercepted** → generic trampoline → host libpthread is handed a *guest arm64 callback VA as a host function pointer* | Worst case in this table: host CPU executes at a guest address — crash at best, arbitrary host-side execution at worst. Must be intercepted before the generic path (§7) |
| `madvise` | **Not intercepted** → forwarded verbatim | Accidentally right while host pages are RW, wrong after any host-RX/NONE state creeps in (§6 ordering trap), and unvalidated |
| `sys_icache_invalidate`, `__builtin___clear_cache` | **Not intercepted** | Forwarding host cache maintenance for guest bytes is meaningless (interpreter re-reads memory every fetch); intercept as no-ops (§6) |
| Raw `svc` (`SYS_munmap` 73 / `SYS_mprotect` 74 / `SYS_madvise` 75 / `SYS_mmap` 197) | `svc_emulate` implements only `exit`/`read`/`write`; all four fall through to "unimplemented" → `run_interp` returns 126 | V8/Node reach these via libSystem import stubs (the load-bearing path), but nostdlib guests must share the same helpers (§5.4) |

Registry today: `typedef struct { uint64_t lo, hi; } Region;`,
`MAX_REGIONS 65536`, sorted, merge-on-add, split-on-remove. `in_regions` is a
binary search that reads `g_regions`/`g_nregions` **without holding
`g_regions_lock`** while add/remove mutate under it — a pre-existing race
this spec's lock discipline (§3) fixes while touching the struct.
Enforcement today is only existence: fetch gate `in_regions(pc,4)` in
`run_interp` (fail → import lookup → exit 126), and `rd_mem`/`wr_mem` fast
path on `in_regions`, else try-and-recover through the armed `SIGSEGV`
jump buffer → exit 139. `CHECK_MEM` is deliberately a no-op ("may be host
heap ptr").

Loader segments are the mirror problem: `load_segments` and
`apply_image_binds` host-`mprotect` each segment to its real `initprot`
(`__TEXT` ends host-RX), so a guest `mprotect` stub flip to RW does not make
host pages writable — an interpreted store into `__TEXT` faults the *host*
(exit 139 via the fault handler) instead of following guest semantics.
§12 migrates segments to the same registry-prot model. Guest stacks today
register `guard+usable` as one region with the bottom page host-`PROT_NONE`
— §12 splits the guard out as its own kind.

---

## 2. The principle: two protections, one authority

`tl` is an in-process interpreter with identity VA: guest `pc`/pointers are
host pointers into registered regions, guest fetches are
`rd_mem(pc,4)`+`memcpy`, guest stores are `wr_mem`→`memcpy`. The host CPU
never executes a guest byte. Therefore:

- **Guest prot** (`guest_prot`, `TL_VM_PROT_READ|WRITE|EXEC` bits — values
  `0x1/0x2/0x4`, identical to Mach `VM_PROT_*` and Darwin `PROT_*`) is a
  record the interpreter *enforces in software* on fetch/load/store (§11).
  It starts life as the `prot` argument of guest `mmap`, `initprot` of a
  loader segment, or the `prot` argument of guest `mprotect` — and guest
  `mprotect` changes *only this record* (plus §5 step 6).
- **Host prot** is an implementation detail with two states per registry
  slice: `HOST_NONE` (a `PROT_NONE` reservation slice never yet committed —
  the only slice the guest cannot touch) and `HOST_RW` (committed; always
  `PROT_READ|PROT_WRITE`, never `PROT_EXEC`, never `MAP_JIT`). Host `RW` is
  a deliberate *superset*: the interpreter needs host-READ to fetch `RX`
  pages and host-WRITE to patch between flips, host `madvise`
  (`MADV_FREE_REUSABLE`) requires writable mappings (§6), and materialisation
  (`NONE → RW`) must preserve already-zeroed anon contents (§5). This is
  exactly `src/vm.h` §4.3's rule ("the table prot is the authority; host
  prot may be a superset") and `agents/05` §4.3's never-host-RWX rule,
  applied to the single-file interpreter.

Corollary worth stating once: a guest region may legitimately be
registry-`RWX` (Strategy A, §8) while its host pages are merely `RW`. That
is not a W^X violation introduced by `tl`; it is the guest-visible semantics
V8 itself requested, with enforcement (such as it is — both fetch and store
pass) done by the interpreter against the registry record. Host-RWX would be
the violation, and this spec makes it unrepresentable.

Exceptions to "host never changes prot for guest calls" — the complete list:

1. Materialisation `NONE → RW` inside the guest-`mprotect` handler (§5.6)
   and its `mmap(MAP_FIXED)` equivalent (kernel replacement, §4).
2. `tl`-internal host ops that are not guest calls at all: the guest-stack
   guard page (`PROT_NONE` forever, §12), loader bind phases *during*
   migration (§12 removes the guest-visible ones), and a future host-JIT
   arena owned by `tl` itself (`agents/19` §5) — which is never registered
   as guest memory (§13).

---

## 3. Registry v2 (prerequisite for everything else)

```c
typedef enum { RG_SEGMENT, RG_MAP, RG_JIT, RG_STACK, RG_HEAP, RG_GUARD } RgKind;
typedef enum { HOST_NONE = 0, HOST_RW = 1 } RgHostState;

typedef struct {
    uint64_t lo, hi;        /* guest(=host) VA, host-page-aligned, hi>lo */
    uint32_t guest_prot;    /* TL_VM_PROT_* as granted to the guest */
    uint32_t kind;          /* RgKind */
    uint32_t host_state;    /* RgHostState */
    uint32_t flags;         /* RG_JIT_ORIGIN (guest MAP_JIT was stripped) */
} Region;
```

Invariants (all mutations under `g_regions_lock`, which already exists):

- Sorted, non-overlapping, no tombstones (replace today's tombstone
  `remove_region_range` artefacts with real deletion/compaction while the
  struct changes — tombstones previously necessary for sortedness become
  removable once split/insert is written properly).
- Every `mmap`/`mprotect`/`munmap` boundary splits entries; adjacent
  entries with identical `(guest_prot, kind, host_state, flags)` coalesce.
  Coalescing must *not* merge across a kind change (a `SEGMENT` abutting a
  `MAP` stays two entries even at equal prot) — merge-on-add today ignores
  kind because there is none.
- Registration length is page-rounded up to the *host* page size (4 KiB;
  guest lengths are 16 KiB multiples, a superset granularity, so guest
  boundaries always land on host boundaries — splits never need sub-page
  entries).
- Cap behaviour changes from process-fatal to guest-visible: today
  `add_region` `exit(126)`s when full. Under this spec a handler that
  cannot fit its split returns the guest `-1`/`ENOMEM` *before* mutating
  anything or calling the host (pre-flight the entry count the operation
  needs; §16 WX2). The 65536 cap stays as a loud backstop (trace line on
  guest-visible failure), but a guest allocation must never kill `tl` for a
  recoverable `ENOMEM` the guest's own allocator can react to. Dynamic
  growth is allowed but not required by this spec.

Locking: `in_regions` and all lookup helpers take `g_regions_lock` (brief;
hot-path cost noted in §11). No lock is held across a *guest* call
(`run_guest_fn2`, host trampolines that can re-enter the interpreter) — host
`mprotect`/`mmap`/`munmap` syscalls inside these handlers are fine to hold
it across: they run no guest code, complete in bounded time, and holding it
makes the plan→host-op→registry-apply sequence atomic (§5). The one
concurrent-fetch window that remains (another thread fetching a slice in
the instant before a host `NONE→RW` materialisation completes) faults that
thread's `memcpy` host-side → exit 139 — the same race native code has with
a concurrent `mprotect`; accepted and documented at the call site.

Also bump a registry generation (`g_region_gen`, atomic) on every
`mprotect`/`munmap`/`mmap` mutation. The block cache (agents-next/33
lineage) will hang invalidation off it; the interpreter's existing
`g_store_gen` (bumped per `wr_mem`) is *not* a substitute — a
`mprotect(RX→RW)` grants writability without any store having happened yet.

---

## 4. Guest `mmap`: `MAP_JIT` stripping, codified and completed

Constants (verified in the local SDK `<sys/mman.h>`): `MAP_JIT 0x0800`
(same value on x86_64 and arm64 SDKs — the guest's flag bit means the same
bit host-side, which is precisely why stripping must be explicit),
`MAP_FIXED 0x10`, `MAP_NORESERVE 0x40`, `PROT_EXEC 0x4`.

Why strip, in descending order of fatality:

1. **Entitlement budget.** Under Hardened Runtime, host `MAP_JIT` needs
   `com.apple.security.cs.allow-jit`, and Apple documents effectively *one*
   `MAP_JIT` region per process. Forwarding the guest's flag spends that
   single region (and its entitlement requirement) on guest V8 pages that
   never execute host-side — and can starve `tl`'s own future block-JIT
   arena (`agents/19` §5, §6.3 of `agents-node/07`). Stripping keeps the
   budgets separate: guest JIT needs no entitlement at all (§14).
2. **Non-mprotectability.** On Apple Silicon a real `MAP_JIT` mapping is
   created VM-RWX and *cannot* be reconfigured with `mprotect` afterwards
   (even `RWX→PROT_NONE` is refused on macOS 11.2+; `agents-node/07` §1.1).
   Any host `MAP_JIT` page `tl` created would be a page-table trap for
   every later host op this spec needs (`madvise` discards,
   materialisation). Stripped pages stay ordinary anon/file pages.
3. **Signing immunity.** Host `PROT_EXEC` on anonymous pages is a
   `SIGKILL` ("Code Signature Invalid") under HR without
   `allow-unsigned-executable-memory`, and fails on Apple Silicon without
   `MAP_JIT` framing. Stripping host `EXEC` + `MAP_JIT` makes guest
   behaviour identical under unsigned, ad-hoc, and notarized `tl` (§14).

Handler algorithm (replaces today's `mmap` case; `x0..x5` = addr,len,prot,
flags,fd,offset):

1. `len == 0` → guest `-1`/`EINVAL` (pre-check; don't call the host, don't
   register zero-length). `addr+len` overflow (wrap) → `-1`/`EINVAL`.
   `prot` bits outside `R|W|X` → `-1`/`EINVAL`.
2. Derive host view: `hprot = (guest_prot == NONE) ? PROT_NONE :
   PROT_READ|PROT_WRITE`. (Two-state host, §2. A read-only guest file map
   gets host RW — the interpreter-bypass leak this re-opens for
   buffer-taking host imports is pre-existing and itemised in §11;
   host-`R`-only would break materialisation and `MADV_FREE_REUSABLE`
   uniformity to defend a path that is already open elsewhere.)
   `hflags = flags & ~MAP_JIT`. Everything else passes through verbatim —
   including `fd` for `MAP_ANON`: V8 passes `VM_MAKE_TAG(255)` in the fd
   slot as a `vmmap` tag (`agents-node/07` §1), the kernel ignores it for
   anonymous mappings, and a handler that validates `fd == -1` breaks V8.
   `MAP_SHARED` passes through: a shared file mapping's stores genuinely
   belong in the file, and host-RW is what makes that work.
3. `jit_origin = !!(flags & MAP_JIT)`. Kind: `JIT` if `jit_origin` **or**
   `guest_prot & EXEC`, else `MAP`. (Strategy-B code pages are committed
   `RWX`/`RX` without `MAP_JIT` — they are JIT pages in every sense that
   matters to §8/§9, and the kind is what §11's statement about registry
   RWX refers to.)
4. `MAP_FIXED` validation (codifies today's check, adds the split):
   - Range **fully contained** in a registered region (the V8 commit
     pattern: subrange of its own reservation) → honoured. The host call
     replaces those pages (fresh anon zeros, or file bytes for a file
     mapping — kernel `MAP_FIXED` semantics, which is what the guest
     asked for); registry *replaces* the subrange (`region_replace`
     splits the reservation into before/commit/after).
   - Range **partially overlapping** any registered region → `-1`/`EINVAL`,
     no host call (today's behaviour; a guest bug or an attack on `tl`'s
     segments, fail closed).
   - Range **disjoint** from all registered regions → honoured as today
     (guest fixed-address loads). Residual risk stated plainly: disjoint
     does not mean "not tl's own heap" — identity VA means any address the
     guest names is a host address, and until the `src/vm.h` window design
     lands there is no guest-window check to make. Recorded as open risk
     (§18), not solved here; changing disjoint behaviour today would break
     legitimate guest loads for no provable gain.
5. Pre-flight registry capacity for the splits this commit needs; on
   failure → `-1`/`ENOMEM` *before* the host call (no VA consumed, no
   rollback needed). Call host `mmap` via `tl_host_call` as today. On
   `-1` → propagate (guest-errno sync per §5 step 8), registry untouched.
6. On success register `[r, r+round_up(len))` with
   `guest_prot` = the guest's `prot` *verbatim* (EXEC/W bits retained —
   stripping is a host-side-only act), derived `kind`, `flags |= jit_origin`,
   `host_state = (hprot == PROT_NONE) ? HOST_NONE : HOST_RW`. Use the
   *returned* address `r` (kernel-chosen for non-FIXED hints), as today.
   `PROT_NONE` reservations (Strategy-A code range, compression cage) are
   therefore registered `guest_prot=NONE, host_state=HOST_NONE` — present
   in the registry, fence-able, but not yet touchable (§11 fetch/load/store
   checks reject `NONE`; §5.6 materialises on flip-up).

---

## 5. Guest `mprotect`: registry-only, with one materialisation exception

### 5.1 The rule

Guest `mprotect(addr, len, prot)` **never calls host `mprotect` to grant or
revoke guest EXEC/READ/WRITE on committed pages.** It validates, splits,
sets `guest_prot`, coalesces, bumps `g_region_gen`, returns `0`. The single
host call it may make is materialisation: a slice whose `host_state` is
`HOST_NONE` (never committed) flipping to any non-`NONE` guest prot gets a
host `mprotect(slice, PROT_READ|PROT_WRITE)` first (§5.6). Downgrades to
`PROT_NONE` make **no** host call — host pages stay RW underneath (§5.3).

### 5.2 Algorithm (import path; args `x0=addr, x1=len, x2=prot`)

1. `len == 0` → return `0` immediately (before alignment checks; POSIX and
   Darwin both treat zero-length as a successful no-op, and V8's
   `SetPermissions` early-outs on size 0).
2. `addr` not host-page-aligned → `-1`/`EINVAL`. (V8 only ever passes
   16 KiB-aligned ranges; guest libc might pass anything — native kernel
   rejects unaligned, so we reject.) `prot` bits outside `R|W|X` →
   `-1`/`EINVAL`. `addr + round_up(len)` overflow → `-1`/`EINVAL`.
3. Coverage pre-validation (under lock, *before any mutation*): walk the
   registry; every byte of `[addr, addr+round_up(len))` must lie in a
   registered region whose kind is not `GUARD` (§12). Partial coverage →
   `-1`/`ENOMEM`, **atomic: nothing applied**. Atomicity is load-bearing —
   V8 `CHECK`s the return value and proceeds on success; a half-applied
   flip (first half RX, second half still RWX) would corrupt its
   invariants silently. Fully-unregistered ranges also → `ENOMEM`
   (documented divergence: natively `mprotect` on a forwarded-`malloc`
   heap buffer succeeds; under `tl` such pointers are unregistered by
   design. V8 only protects its own mappings. If a real guest trips this,
   the bisect answer is a whitelist for that call site, not silent success
   — silent success is today's stub bug, §15.)
4. Plan the splits: overlapped entries are cut at `addr` and `addr+len_r`
   boundaries; each covered slice gets `guest_prot = prot`. Kind and
   `jit_origin` are preserved (an `RX` flip does not turn a `JIT` region
   non-JIT; a `MAP` region gaining `EXEC` stays `MAP` — kind records
   *provenance*, prot records *current rights*, and conflating them breaks
   §8's RWX-retention rule). Pre-flight entry capacity for the splits;
   insufficient → `-1`/`ENOMEM`, nothing applied.
5. Materialisation (see §5.6) for covered slices with
   `host_state == HOST_NONE && prot != NONE`, performed under the lock
   before the registry apply. Host `RW` is a safe superset, so a failure
   part-way (host `ENOMEM` on the syscall itself is not expected;
   defensive) leaves host state *ahead* of the registry, which is harmless
   — return the error without applying the registry change; a guest retry
   re-plans cleanly.
6. Apply `guest_prot` to the slices, coalesce neighbours, set
   `host_state = HOST_RW` on materialised slices, bump `g_region_gen`,
   return `0`, `pc = strip_pac(x30)` (existing dispatch convention).
7. Success/live-region cases that must all pass through here unchanged:
   segments (`RG_SEGMENT` included in coverage — the guest owns its
   segments' protections; §12), reservations spanning committed subranges
   (apply to every overlapped entry — the Wasm whole-module flip, §10),
   `RWX→RX` publish, `RX→RWX` patch, `→PROT_NONE` free, `NONE→RWX` recommit.
8. Errno: on every `-1` return, set host `errno` (existing dispatch
   convention, e.g. the `mmap` `EINVAL` case) **and** call
   `guest_errno_set(e)` — the helper that syncs the guest TLS `__error`
   cell at the trampoline boundary (owned by the TLS spec;
   `agents-node/11` §5.5 / `agents-next/42` `tl_self_ctx`). Until that
   helper lands, handlers set host `errno` only and gates assert on
   `x0`/`pc` behaviour; the helper call is added at each site when it
   exists. Do not invent a second errno path inside these handlers.

### 5.3 Why downgrades make no host call

(a) The host page must stay readable for the *next* flip back — a guest
`PROT_NONE` free followed by recommit (`MADV_FREE_REUSE` + `mprotect` up)
is the Strategy-B recycle loop (§9), and re-materialising from host
`PROT_NONE` via `mprotect` would work but adds a syscall and a lost-contents
question for zero benefit. (b) The guest's following
`madvise(MADV_FREE_REUSABLE)` *requires a writable mapping* on Darwin —
issued after a forwarded host `mprotect(PROT_NONE)` it fails `EPERM`
(`agents-node/07` §1.2); with host pages still RW it succeeds in **both**
guest orderings (before/after the flip), eliminating V8's fallback
divergence. (c) Host `PROT_EXEC` for an `RX` guest page buys nothing (the
interpreter `memcpy`-reads it) and is a signing liability (§14). Physical
footprint is not lost: the guest `madvise`-discards the pages next, which
*is* forwarded (§6) and frees RAM host-side regardless of guest prot.

### 5.4 Raw `svc` guests

`svc_emulate` gains cases `SYS_munmap` 73, `SYS_mprotect` 74, `SYS_madvise`
75, `SYS_mmap` 197 (SDK `<sys/syscall.h>`; the macOS class bits are already
stripped at `svc_emulate` entry) sharing the §4/§5/§6 helper cores. Adapter
convention: Darwin syscall ABI returns `-errno` in `x0` with carry clear on
success — helper status `e != 0` → `x0 = (uint64_t)-(int64_t)e`, `cpu.C = 1`;
success → `x0 = 0` (or the mapping address for `mmap`), `cpu.C = 0`. (The
pre-existing `read`/`write` svc cases return host-style `-1`; that
inconsistency predates this spec — new cases follow the kernel convention
and the old ones are not silently changed here.) This is completeness work:
Node/V8 never take this path, but a nostdlib synthetic guest exercising
`svc mprotect` must not exit 126.

### 5.5 Materialisation: host `mprotect` up, *not* fresh-anon remap

`agents-node/07` §5.2 suggested materialising never-committed slices via a
fresh `MAP_FIXED` anon mapping "so the zero-fill guarantee holds". This spec
deviates deliberately: **host `mprotect(slice, PROT_READ|PROT_WRITE)`**,
preserving contents. Rationale: for a never-committed anon slice both give
zeros (anon pages are zero before first touch), but they differ for a
slice that was committed, then flipped to guest `PROT_NONE`, then flipped
back up — native semantics *preserve* the bytes across the `NONE` round-trip
(only `madvise` discard / `munmap` destroys them), and real guests use
`PROT_NONE` as a guard/restore spelling. Fresh-anon would silently zero
such a slice. Host-`mprotect`-up matches native in both cases, costs one
syscall on the rare path, and the two-state host model (§2) makes it the
only host transition that exists. Fresh-anon replacement remains correct
exactly where the kernel defines it: guest `mmap(MAP_FIXED)` commits (§4).

---

## 6. Adjacent calls the ordering depends on: `munmap`, `madvise`, icache

**`munmap(addr,len)`** — flip today's order. Validate coverage ⊆ registered
union (kind ≠ `GUARD`), else `-1`/`EINVAL`. Remove/split the registry entry
**first** under lock (bump `g_region_gen`), then host `munmap` the validated
range and return its result. Registry-first means a racing fetch on the
range fails the §11 lookup (labelled 139) instead of reading a live-but-deregistered
page; the accepted residue is a thread already *inside* `rd_mem` on the
range when the host unmaps — same contract as native concurrent unmap,
documented at the call site. Subrange `munmap` inside a reservation splits
survivors (V8 Strategy A never does this — §8 — but Strategy B and general
guest code do).

**`madvise(addr,len,advice)`** — intercept (today: generic forward).
Validate coverage ⊆ registered union else `-1`/`ENOMEM`. Forward to host
only for `MADV_FREE_REUSABLE(7)`, `MADV_FREE_REUSE(8)`, `MADV_DONTNEED(4)`,
`MADV_FREE(5)` — and only on slices with `host_state == HOST_RW`. Slices in
`HOST_NONE` (discard issued against a never-committed reservation region —
Strategy A's whole-range discard after its pre-commit is `HOST_RW` by then,
but a discard against a still-`NONE` slice is a legal guest no-op) return
success without a host call: nothing is committed to discard, and forwarding
`FREE_REUSABLE` at a `PROT_NONE` host page would `EPERM` for no guest-visible
reason. `guest_prot` is unchanged by `madvise` in all cases; `DONTNEED`
zeroing is visible to later guest reads because reads hit the same host
pages. Host result forwarded verbatim otherwise (incl. `EAGAIN` on
`FREE_REUSE` — V8's recommit loop retries; `agents-node/07` §1.2). Unknown
advice → `-1`/`EINVAL`. The other advice values (0–3, 6, 9–11) are accepted
as no-op success on registered ranges in v1 (V8 does not issue them on code
pages); revisit if a guest's behaviour proves otherwise.

**`sys_icache_invalidate` / `__builtin___clear_cache`** — intercept as
`x0=0` no-ops. The interpreter re-reads guest memory on every fetch, so
guest writes are visible on all threads immediately; there is no host icache
state for guest bytes, and forwarding the host call with a guest range is at
best pointless. (Match both spellings defensively at the dispatch site,
after the existing leading-underscore normalisation.)

---

## 7. The APRR intercept: `pthread_jit_write_protect_np` family

SDK prototypes (verified `<pthread/pthread.h>`, macOS 11+):
`void pthread_jit_write_protect_np(int enabled)`;
`int pthread_jit_write_protect_supported_np(void)`;
`int pthread_jit_write_with_callback_np(pthread_jit_write_callback_t, void*)`.

On Apple Silicon these toggles are process-wide-but-per-thread mode switches
over *all* `MAP_JIT` pages (no address argument — `agents-node/07` §1.1).
Under `tl` there are no host `MAP_JIT` pages, the host pages are always RW,
and the registry `guest_prot` of JIT regions is managed by
`mmap`/`mprotect` — so the toggle has nothing to model. Handlers, in
`host_call_dispatch` **before** the generic trampoline:

- **`pthread_jit_write_protect_supported_np` → return `1`, always.**
  The guest binary was compiled with APRR assumed
  (`V8_HAS_PTHREAD_JIT_WRITE_PROTECT` is a compile-time fact about the guest
  target, `agents-node/07` §1); answering `1` matches its build-time
  assumption and turns every `RwxMemoryWriteScope` into a no-op (cheap, and
  correct — §8). Answering `0` (today's forwarded Intel answer) is
  survivable only because §5 also emulates the fallback strategy — but it
  contradicts the guest's own configuration macros and sends V8 down
  whole-module `RX↔RWX` flips it did not need to take. Never forward: on an
  Apple-Silicon host running under `jit-write-allowlist`, the *host* API is
  disabled and calling it crashes; the guest answer must not depend on host
  signing state (§14).
- **`pthread_jit_write_protect_np(enabled)` → no-op.** `enabled` (0 = write
  mode, 1 = execute mode) is ignored; **`x0` is not written** — the return
  type is `void`, so today's `x0=1` is inert trash in a caller-saved
  register; remove it for determinism (or set `0` — but document that no
  guest may read it). No per-thread nesting counter is modelled: APRR
  nesting in guest libpthread is a guest-side concern, and correctness
  under `tl` does not depend on toggle state at all — §11 checks stores
  against registry `guest_prot`, and Strategy-A JIT regions hold `RWX`
  continuously (§8), so an interleaved compile-thread write-scope and
  main-thread execution see the same thing native APRR provides: writes
  land, fetches land. This is also why the intercept is lock-free and
  thread-safe by construction — there is no state to race on.
- **`pthread_jit_write_with_callback_np(cb, ctx)` → run `cb` interpreted:**
  `x0 = run_guest_fn2(cb, ctx, 0)` (the existing helper saves/restores the
  full `Cpu`, runs on `tl`'s handler stack with `x30=0`, returns guest
  `x0` — the same pattern `pthread_once` and `qsort` comparators already
  use), then `pc = strip_pac(x30)`. This is a faithful emulation, not a
  stub: the callback is guest code `tl` can simply run, the allowlist
  section/entitlement machinery is a *host* code-signing feature with no
  guest analogue, and the callback's writes to JIT pages pass §11 because
  those regions are registry-`RWX`. Caveats recorded: the callback runs on
  the handler stack, not the calling guest thread's stack (a callback that
  inspects `SP`-derived addresses would notice — JIT write callbacks write
  through `ctx` pointers, so this is acceptable; a fixture asserts it,
  §17 WX-d); recursive `with_callback` from inside a callback is invalid
  per the SDK contract and not specially detected (native doesn't either).

---

## 8. V8 Strategy A walk-through (default Node: `MAP_JIT` + APRR)

Config: pointer compression + external code space → `V8_HEAP_USE_PTHREAD_JIT_WRITE_PROTECT`
(`agents-node/07` §2.1). Handler-by-handler:

| Guest sequence | `tl` handling | Registry after |
|---|---|---|
| `mmap(hint, code_range, PROT_NONE, PRIVATE\|ANON\|NORESERVE\|MAP_JIT, TAG255)` | §4: strip `MAP_JIT`, host `PROT_NONE`, `kind=JIT`, `jit_origin` set | `[range) NONE/HOST_NONE/JIT` |
| `mprotect(base, size, RWX)` (initial pre-commit) | §5: coverage ⊆ reservation; every slice `HOST_NONE` → materialise host RW (§5.5); set prot | `[range) RWX/HOST_RW/JIT` |
| `madvise(FREE_REUSABLE)` whole range (discard) | §6: `HOST_RW` → forward host (pages discard RAM, stay mapped) | unchanged |
| Per allocation: `madvise(FREE_REUSE)` ("recommit") | §6: forward, prot unchanged (already RWX) | unchanged |
| Write code in `RwxMemoryWriteScope`: `write_protect_np(0)` … stores … `(1)` | §7: both no-ops; stores pass §11 (`RWX` has WRITE); fetches pass (EXEC) | unchanged `RWX` |
| Free pages: `madvise(FREE_REUSABLE)` only | §6 forward discard; never `mprotect`/`munmap` subrange | unchanged |
| Teardown: `munmap(whole range)` | §6: validate, deregister, host `munmap` | gone |

Trace expectation under `TL_TRACE_IMPORTS=1`: one reservation, one
materialising `mprotect`, then `madvise`/toggle traffic and **no** further
`mmap`/`mprotect` for JS code (modulo Wasm's own per-module range, §10).
Today's code fails this sequence twice: the pre-commit `mprotect` is a stub
over still-`PROT_NONE` host pages (fault on first code store), and
`supported_np` answers `0`. Both are fixed above; no other Strategy-A
machinery exists.

## 9. V8 Strategy B walk-through (`mprotect` W^X flips)

Config: compression without external code space / non-APRR builds
(`agents-node/07` §2.2). The publish/patch/free loop:

| Guest sequence | `tl` handling |
|---|---|
| Reserve cage `mmap(PROT_NONE)` | §4: `NONE/HOST_NONE` |
| Commit `mmap(MAP_FIXED, RWX)` subrange — or `mprotect(RWX)` | §4 contained-`FIXED` replace, or §5 materialise-up. Either way `RWX/HOST_RW` |
| `mprotect(RX)` — *publish* ("mprotect to RX after writing code") | §5 registry-only; host stays RW. Fetches pass (EXEC), stores now correctly fault §11 until the guest flips back — a patch-without-flip is a guest bug and *looks* like one (labelled 139), not a host crash |
| `mprotect(RWX)` … patch … `mprotect(RX)` (tier-up) | flips are pure registry edits; patch stores between flips are `memcpy`s, never host faults |
| Free: `mprotect(PROT_NONE)` + `madvise(FREE_REUSABLE/DONTNEED)` (either order by V8 version) | §5 registry `NONE`, host retained RW → the following `madvise` succeeds host-side in **both** orders (§5.3). Then discard frees RAM |
| Recommit: `madvise(FREE_REUSE)` + `mprotect(RWX)` | host already `HOST_RW` (retained), so §5.6 makes **no** host call; registry flips back. Contents are whatever the discard left (zeros after `DONTNEED`) — native-identical |

Embedded-builtins copy is the canonical instance (`SetPermissions(RW)` →
`memcpy` → `SetPermissions(RX)`, `agents-node/07` §2.2 step 3) and falls out
of §5 with no special case. The `mach_vm_remap` variant of builtin remapping
is a Mach trap, not `mmap`/`mprotect`: `tl` has no Mach surface today; the
accepted emulation (`agents-node/07` §4.4) is *memcpy + set dest prot RX*
when its stub is added elsewhere — and until then a guest issuing it must
fail loudly at its (future) stub, never forwarded (it would operate on host
VM objects the guest does not own). Forwarding is the one option ruled out.

## 10. Wasm modules

Same two strategies, per-module ranges (`agents-node/07` §4.3): reserve →
pre-commit RWX → discard; lazy-compilation patches inside
`CodeSpaceWriteScope` (APRR no-op, §7) or, in fallback mode, whole-module
`RX↔RWX` flips around tier-up. The only new handler requirement vs §8/§9:
an `mprotect`/`madvise` range spanning many small registered subranges (or
one reservation with `NONE` holes) must apply to **every overlapped entry**,
splitting at boundaries — §5.2 steps 3–4 already require exactly this walk.
Jump-table pages patched through the same scope need no special case.

---

## 11. Interpreter enforcement (what `guest_prot` is *for*)

Recording prot without enforcing it is today's stub with better bookkeeping.
Enforcement points, all through checked helpers:

- **Checked vs raw helpers.** Split `rd_mem`/`wr_mem` into checked versions
  (interpreter execution path: every instruction load/store/atomic/SIMD
  access in the decode loop) and `*_raw` versions (`tl`-internal writes:
  loader binds, TLV template init, guest-stack setup, `host_call_dispatch`'s
  own writes such as `pthread_create`'s `*tid`). Internal callers run before
  or outside guest-prot semantics exist; guest-visible patching by guest
  *instructions* always goes through the checked path. Audit requirement:
  no direct `memcpy` to a guest address outside the two helpers and the
  itemised host-call bypass below (grep-audited in WX4, §16).
- **Fetch** (`run_interp` head): look up the region containing `pc` (4-byte
  insn). Registered && `EXEC` → proceed. Registered && !`EXEC` →
  `fprintf` (pc, region `[lo,hi)`, prot, kind) + return **139**. Unregistered
  → existing path unchanged (import lookup, then 126). Import check stays
  *after* the registered check in effect: import fn addresses are host
  pointers, never registered, so ordering between the two is unobservable —
  but the 139-vs-126 distinction is now meaningful and gates assert it.
- **Load/store** (checked `rd_mem`/`wr_mem`, `need` = `READ`/`WRITE`):
  if the access *starts* in a registered region, the **whole** access range
  must be covered by registered regions each satisfying `need` (walk
  entries; a straddle into a `NONE`/`GUARD`/unregistered neighbour fails);
  violation → labelled 139 (pc from `g_cur_pc`, faulting addr, need,
  region prot/kind). If the access starts unregistered → today's
  try-and-recover (host heap pointers returned by forwarded `malloc/providers`
  are real guest-visible pointers and must keep working). `EXEC`-only
  regions: fetch needs `EXEC` only (host RW makes the `memcpy` fetch work
  physically); data loads need `READ` — faithful to native.
- **Accepted leak (v1, unchanged from today):** buffer-taking host imports
  reached through the generic trampoline (`memcpy`, `memset`, `read`,
  `write`, …) write host pages directly and bypass the store check. The
  paths that matter for V8 — interpreted guest stores patching JIT code —
  are checked. Tightening trampolined buffers is separate work; §11's audit
  only guarantees the interpreter itself does not bypass.
- **Cost note:** every memory op gains a locked registry walk. The binary
  search already happens today for the fast path; the marginal cost is the
  lock + prot compare. If profiling (perf batch) indicts it, the follow-up
  is a seqlock/generation snapshot (§3's `g_region_gen`), not removal of the
  check. Correctness first; `TL_MAX_STEPS` budgets in gates are
  interpreter-relative anyway.

Store-to-`RX` and fetch-from-`RW` are henceforth *guest bugs with good
messages*, which is the entire point: under forwarding they were host
SIGSEGVs (139 with a host backtrace) or silent successes.

---

## 12. Loader segments and guest stacks migrate to the same model

Prerequisite ordering: segments must become host-RW *before* §11 store
enforcement is switched on for them, or enforcement faults on host prot
before it can check registry prot.

- **Segments:** `load_segments` drops its final host
  `mprotect(..., prot_of(initprot))` ("keep RW on failure" fallback goes
  with it); `add_region` becomes registration with
  `guest_prot = prot_of(initprot)` (Mach `VM_PROT_READ/WRITE/EXECUTE` =
  `1/2/4`, the same bits as `TL_VM_PROT_*`), `kind=SEGMENT`,
  `host_state=HOST_RW`. `apply_image_binds` drops *both* host flips (the RW
  phase and the restore phase): binds write via `wr_mem_raw` (§11) into
  always-RW host pages, and final protection is the registry record set at
  load. `__PAGEZERO` remains unregistered as today. Net behaviour: guest code
  that legitimately flips its own `__DATA_CONST`/`__TEXT` protections via
  guest `mprotect` (§5 includes `SEGMENT` in coverage) now gets native
  semantics instead of a host fault.
- **Guest stacks:** register the guard page as its own entry
  (`kind=GUARD, guest_prot=NONE, host_state=HOST_NONE`, host page stays
  `PROT_NONE` — `tl`'s own `mprotect` on its own guard, the §2 exception)
  and the usable stack as `kind=STACK, RW`. Guest `mprotect`/`mmap(MAP_FIXED)`
  coverage **excludes** `GUARD` entries (`ENOMEM`/`EINVAL`): the guest may
  not materialise, shrink, or unmap `tl`'s guard. (Today the guard is
  silently inside one merged region — a guest `mprotect` over the stack
  bottom would currently "succeed" into the guard page's host `PROT_NONE`
  fault. §17 WX3 pins the new behaviour.)
- **Handler stack** (`run_guest_fn2`'s private stack): never registered,
  never touched by guest calls — guest `mprotect` coverage fails on it
  (`ENOMEM`), which is correct: it is not guest memory.

## 13. Concurrency & the future host JIT (boundary conditions)

- Guest threads are host threads (§8/§9 sequences interleave freely):
  `mprotect` flips are atomic under `g_regions_lock`; a thread mid-fetch
  when a flip lands either passed the check just before (reads host-RW
  bytes — harmless) or just after (labelled 139 for store/fetch, the
  interpreter analogue of a native fault race). No host page ever changes
  prot under a thread except materialisation `NONE→RW` (§3) and `munmap`
  (registry-first, §6) — both documented races of the same class native
  code already tolerates.
- When `tl`'s own block JIT lands (`agents/19` §5, `agents-next/33`): its
  arena is `tl`-allocated host memory, **never registered** as a guest
  region, so guest `mprotect` over its VA (identity mapping means the
  guest *can* name it) fails coverage `ENOMEM` — fail-closed by §5.2 step 3
  with no new code. Invalidation hook for that future work is already
  specified: `g_region_gen` bump (§3) + existing `g_store_gen` per-store
  bump. Nothing in this spec grants the guest a path to the host arena;
  the single documented host `MAP_JIT` region + `allow-jit` entitlement
  remain reserved for it (§4, §14).

## 14. Signing consequence (condensed from `agents-node/07` §6)

| Host `tl` signing | This spec (§4–§7) | Forwarding guest calls (rejected) |
|---|---|---|
| Unsigned / ad-hoc (today) | works | appears to work on Intel — the trap that hid this design debt |
| Hardened Runtime, no `allow-jit` | **works** — host never requests JIT/exec memory for guests | guest `MAP_JIT` → `EINVAL` (V8 OOM); guest `RX` executed → `SIGKILL` Code Signature Invalid |
| HR + `allow-jit` | works; the one `MAP_JIT` region stays free for `tl`'s own JIT | works until the budget is spent, then `tl`'s own allocator fails |

Discriminating test (§17 WX6): HR-signed `tl` *without* `--entitlements`
running a JIT-compiling guest Node must pass unchanged. That test is
impossible under forwarding and trivial under this spec — it is the proof
that guest JIT and host signing are decoupled.

---

## 15. Explicitly rejected designs

| Design | Why rejected |
|---|---|
| Forward guest `mprotect`/`munmap`/`madvise` to host verbatim (pre-spec status quo for everything except the `mmap` strip) | §11 in one line: patch-after-`RX` host-faults (139), `FREE_REUSABLE`-after-`NONE` `EPERM`s, HR `SIGKILL`s, `MAP_JIT` pages refuse reconfiguration, and it's meaningless — the interpreter never executes guest bytes host-side |
| Today's stub: unconditional `mprotect → 0`, no record | Succeeds on `PROT_NONE` reservations that then fault on first touch; enforces nothing (`NONE` pages still fetch); silently accepts invalid ranges so guest `CHECK`s pass and failures surface far from the cause. This spec is its replacement, not its extension |
| Model APRR in the registry (toggle flips all JIT regions' prot) | The toggle carries no address and is per-thread; the registry is process-wide. Compile thread in "write mode" + main thread executing through the same region is *the* Strategy-A concurrency pattern — flipping the region to unexecutable breaks it. Registry-`RWX` + no-op toggle is the faithful model (§7, §8) |
| Return `supported_np() == 0` to force the Strategy-B fallback | Survivable (both strategies are emulated) but contradicts the guest's compile-time configuration, sends V8 down slow whole-module flips, and makes correctness depend on a guest fallback path most builds never exercise under `tl`. Answer `1`, emulate both anyway |
| Forward guest `MAP_JIT` under an `allow-jit` entitlement taken for the guest's sake | Spends the process's one documented `MAP_JIT` region + entitlement on pages that never execute host-side; `allow-unsigned-executable-memory`/`disable-executable-page-protection` variants are worse and must never ship (`agents/14` §13) |
| Materialise with fresh-anon `MAP_FIXED` (instead of host `mprotect` up) | Zeroes slices that native semantics preserve across a `NONE→RW` round-trip (§5.5). Fresh-anon is correct only where the kernel defines replacement: guest `mmap(MAP_FIXED)` |
| Dual-mapped RW/RX aliases for JIT pages | Solves a host-exec problem `tl` does not have; the registry prot *is* the second view (`agents-node/07` §7) |

---

## 16. Work list for the integrator (WX1–WX5)

Order matters: registry first, host-RW migration before enforcement.

| ID | Change | Gates |
|---|---|---|
| WX1 | Registry v2 (§3): prot/kind/host_state/flags, split/coalesce/replace primitives, locked lookups (`region_lookup`, coverage walk), `g_region_gen`; `add_region` gains prot/kind params at existing call sites with today's semantics (segments `initprot`, stack usable RW + guard split per §12 first half) | WX-a (below) |
| WX2 | `mmap` handler per §4 (codify strip, two-state host_prot, contained-`FIXED` replace, pre-flight capacity, guest-errno hook point) | WX-b |
| WX3 | `mprotect`/`munmap`/`madvise` handlers per §5/§6 incl. materialisation, atomic coverage, guard exclusion; `svc_emulate` cases 73/74/75/197 sharing cores | WX-b, WX-c |
| WX4 | APRR intercept per §7 (`supported→1`, toggle no-op without touching `x0`, `with_callback` via `run_guest_fn2`) + icache/clear-cache no-ops; loader host-prot migration (§12) | WX-d |
| WX5 | §11 enforcement: checked/raw helper split, fetch/load/store checks with 139-vs-126 distinction, full decode-loop audit for stray direct `memcpy`s to guest addresses | WX-a…WX-e |

Prerequisites owned elsewhere (verify at gate time, do not re-design here):
guest `__error` cell sync (`guest_errno_set`, agents-node/11 / agents-next/42
`tl_self_ctx`); `run_guest_fn2` nested-interpreter safety (§7 callback —
already the `pthread_once` pattern, confirm no `g_fault_armed` cross-talk
in WX5); buffer-import tightening (§11 leak — explicitly *not* in WX1–WX5).

## 17. Verification gates

Synthetic arm64 guests (cross-compiled `tests-src/` pattern unless noted):

| Gate | Fixture | Expected | Proves |
|---|---|---|---|
| WX-a | `mmap(RWX)` → write `add x0,x0,#1; ret` bytes → `mprotect(RX)` → call → `2`. Store into the `RX` region **without** flipping → exit 139 naming pc/addr/prot/kind. `mprotect(RWX)` → patch immediate → `mprotect(RX)` → call → new value. Fetch from a fresh `RW` (no-X) region → 139, not 126 | As stated | §5 publish/patch loop + §11 enforcement/139-vs-126 |
| WX-b | Strategy A shape: `mmap(PROT_NONE\|MAP_JIT\|NORESERVE)` 64 MiB → assert `supported_np()==1` (guest prints it) → `mprotect(RWX)` whole → `madvise(FREE_REUSABLE)` → nested `write_protect_np(0)` ×2 … write code at +16 KiB/+32 KiB … `(1)` ×2 → execute both. Then Strategy B subrange: `mmap(MAP_FIXED,RWX)` commits at +48 KiB, flip `RX`, execute. Repeat commits ×300 | All execute, exact results, no 126 (cap regression), clean exit | §8 + §9 both, registry splits, `jit_origin` |
| WX-c | Ordering/negatives: `madvise(FREE_REUSABLE)` **before and after** `mprotect(PROT_NONE)` both return 0 to guest; `MADV_DONTNEED` reads back 0; unaligned `mprotect` → `-1/EINVAL`; partial-coverage `mprotect` → `-1/ENOMEM` **and** the covered half's prot provably unchanged (subsequent store succeeds); unknown prot bits → `EINVAL`; `len==0` → `0`; `mprotect` onto stack **guard** page → `ENOMEM`, guard intact (recursion still faults 139 as before); load from `NONE` region → 139 | As stated | §5.2 atomicity, §5.3 ordering, §12 guard exclusion |
| WX-d | `pthread_jit_write_with_callback_np`: callback writes code bytes into a JIT region, returns 7 → guest sees 7, code executes after. `sys_icache_invalidate` guest call → returns, execution unaffected | As stated | §7 callback emu, §6 no-ops |
| WX-e | `munmap` a committed subrange → branch to it → 139 (not 126); re-`mmap` same VA → fresh zeros, executes new bytes. Guest `svc` `SYS_mprotect` (74) flip up a reservation slice → write+execute. `MAP_FIXED` partially overlapping a loader segment → `EINVAL`, loader bytes intact, `tl` survives | As stated | §6 munmap, §5.4 svc, §4 FIXED validation |

Real guests:

| Gate | Command | Expected | Proves |
|---|---|---|---|
| WX-f | arm64 Node hello-world + JIT-forcing workload, `TL_TRACE_IMPORTS=1` (optional `--trace-code-range-allocation`) | `§8` trace diet: one reservation, one RWX pre-commit, then `madvise`/toggle traffic only; clean exit | End-to-end Strategy A on a real guest |
| WX-g | Wasm module tiering liftoff → turbofan | Module runs, tier-up patches land, no 139 | §10 whole-module flips / write scopes |
| WX-h | `codesign --options runtime` `tl` **without** `--entitlements`; re-run WX-f; then re-sign **with** `allow-jit` and re-run | Both pass unchanged | §14 — guest JIT needs zero host entitlement; no budget spent |

Each synthetic gate runs ×3 (thread races in flips/toggles are the point).

## 18. Open risks / unresolved

1. **Unregistered-range `ENOMEM` divergence (§5.2 step 3).** Natively
   `mprotect` on forwarded-`malloc` heap succeeds; here it fails. V8 is
   unaffected; a guest libc doing this (malloc trim/madvise-on-heap patterns)
   would surface at its gate as a clean `-1/ENOMEM` — bisectable to a
   call-site whitelist, never a silent wrong-success.
2. **Disjoint `MAP_FIXED` onto non-guest host memory (§4 step 4).** Known
   residual of identity VA; the `src/vm.h` window (guest base + bias) is the
   real fix and belongs to that design, not this handler.
3. **Callback stack illusion (§7).** `with_callback` runs on `tl`'s handler
   stack. A guest callback deriving addresses from its own `SP` would
   misbehave; none known in V8 (it doesn't use this API at all). WX-d pins
   the written-through-`ctx` shape.
4. **Host-call buffer bypass (§11).** Trampolined `memcpy`/`read`/… write
   guest `RX`/`NONE` pages without a registry check. Pre-existing; closing
   it means per-import buffer validation (buffer-taking-import tiering),
   tracked outside this spec. The interpreter's own accesses — the ones V8
   JIT patching uses — are checked.
5. **Guest 16 KiB vs host 4 KiB page splits.** Registry splits at host
   pages; guest `mprotect` ranges are 16 KiB-aligned, so no guest-visible
   sub-page behaviour arises today. If a future guest `mprotect` sends
   4 KiB-granular ranges inside a 16 KiB guest page, registry truthfully
   records host-page granularity — more precise than the guest arch, still
   *-EINVAL*-free. No action unless observed.

## 19. References

- `agents-node/07-v8-jit-mmap.md` §1–2 (primitives, Strategy A/B),
  §4 (sequence walk-throughs), §5 (this spec's parent recommendation),
  §6 (signing matrix), §8 (fixture list — WX-a…WX-e extend it).
- `agents/05-vm-memory.md` §4.3, §7.1, §7.4; `src/vm.h`
  (`TL_VM_PROT_*`, `tl_vm_protect`, `tl_vm_mmap_alloc`).
- `agents/14-signing-sandbox.md` §3.2–3.3, §13; `agents/19-jit-roadmap.md` §5
  (host-side `MAP_JIT` arena — the budget §4 protects).
- `agents-next/42-worker-threads.md` §5.2 (`tl_self_ctx`, guest `__error`
  cell — §5.2 step 8's `guest_errno_set` home).
- SDK (locally verified): `<sys/mman.h>` (`MAP_JIT 0x0800`, `MAP_FIXED 0x10`,
  `MADV_DONTNEED 4` / `MADV_FREE_REUSABLE 7` / `MADV_FREE_REUSE 8`),
  `<sys/syscall.h>` (`SYS_munmap 73`, `SYS_mprotect 74`, `SYS_madvise 75`,
  `SYS_mmap 197`), `<pthread/pthread.h>` (`pthread_jit_write_protect_np`
  → `void`, `..._supported_np` → `int`,
  `pthread_jit_write_with_callback_np` + allowlist-entitlement note).
- `src/tl.c` today: `Region`/`add_region`/`remove_region_range`/`in_regions`
  (~59–126), `load_segments` (§1), `svc_emulate` (exit/read/write only),
  `host_call_dispatch` `mmap` strip + `MAP_FIXED` check, `mprotect` stub,
  `munmap`, `pthread_jit_write_protect_np` cases, `run_guest_fn2`
  (Cpu save/restore + handler stack), `apply_image_binds`,
  `guest_thread_entry` stack+guard registration.
