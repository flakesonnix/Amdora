# 04 — `_tlv_bootstrap` intercept for POD `thread_local`s

| | |
|---|---|
| Agent | 04/50 — TLS bootstrap (POD) spec |
| Owns | Implementation spec for the `_tlv_bootstrap` intercept handling **POD** (constant-initialised + zero-initialised) `thread_local`/`__thread` variables: post-bind descriptor scan, key assignment, owned template copy, per-thread block allocation, publish-before-init, `block + desc->offset` return. **Spec only — no code in this document's diff.** |
| Inputs | `agents-node/11-tls.md` §1.1–§1.3 (verified Darwin facts), §3.1–§3.2 (failure modes), **§5.1–§5.3 (normative design — this spec is its POD narrowing)**, §7 items 1/2/6/7, §8 items 1/2/4/7; `src/tl.c` at spec-writing time (anchors §2) |
| Output | Implementable spec: rewrite of three existing regions in `src/tl.c` (`TlvDesc` registry `:170-171`, `tl_tlv_bootstrap_impl` `:918-938`, `scan_tlv_image` `:2440-2467`), ~120 lines. Fixtures in §9 are the acceptance gate. |

**Decision in one paragraph:** implement `agents-node/11-tls.md` §5 exactly as
far as POD variables need it, and reuse the partial implementation already in
the working tree as the diff base — correcting its four correctness bugs
(§2.2) rather than redesigning around it. At load time, **after** binds are
applied (`dep_phase2` `:2538`, `run_mode` `:2666` — the two existing
`scan_tlv_image()` calls, unchanged), scan the image's `__thread_vars`
descriptors by section type, assign each a nonzero tl key at `desc+8`, and
register one process-lifetime `TlsImage` holding an *owned copy* of the
template (`__thread_data` bytes ++ zero `__thread_bss` tail), the descriptor
range, and the `__thread_init` list (empty for POD). Descriptor field 0
already reaches tl's stub because `resolve_symbol` (`:206-209`) special-cases
`tlv_bootstrap` before any host/guest lookup, and `host_call_dispatch`
(`:1002-1005`) already intercepts it by name before generic marshaling. The
rewrite is inside `tl_tlv_bootstrap_impl` (`:918-938`): range+alignment
lookup by stripped descriptor VA, read `offset` at `desc+16`, lazily
`mmap`+`add_region` a per-(host-thread × image) block, copy the template,
**publish the block pointer before running any `__thread_init` functions**
through `run_guest_fn2`, and return `block + offset` on every call. Dynamic
init guards, `__tlv_atexit` drainage, `pthread_key_*`, the `errno` cell, and
TPIDR_EL0 are explicitly out of scope (§1) — they layer on top of the stable
per-thread storage this spec returns, and each has its own owner.

---

## 1. Scope

**In scope (POD only)**

- Descriptor scan of `__thread_vars` (type `0x13`), `__thread_data` (`0x11`),
  `__thread_bss` (`0x12`), `__thread_init` (`0x15`) for the main image and
  every dep image loaded via `load_guest_deps`/`dep_phase2`.
- Key assignment: unique nonzero keys written to `desc+8` (guest-visible;
  bootstrap itself keys on descriptor VA, per 11-tls §1.2).
- Per-thread block allocation: lazy, on first bootstrap per (guest thread,
  image); owned template copy; `__thread_bss` zero tail; publish-before-init;
  `run_guest_fn2` execution of `__thread_init` entries (mechanically run if
  present — for POD fixtures the list is empty).
- The `block + offset` return on *every* call (the guest wrapper calls the
  thunk unconditionally, 11-tls §1.2/§1.3).

**Out of scope (owned elsewhere; do not build here)**

- Dynamic-init machinery (`$tlv$init`, `___tls_guard`, the `__thread_init`
  arg-convention proof, offsets-form `0x16` sections) — 11-tls §5.5/§7
  items 1–3. This spec runs init funcs if the section exists, but POD
  acceptance (§9) does not depend on their semantics.
- `__tlv_atexit`/`__cxa_thread_atexit` registration semantics and drainage,
  `pthread_key_*` virtualization, `___error` cell, errno sync — 11-tls §5.5.
  The existing intercepts (`:1006-1012`, `drain_tlv_dtors` `:942-947`, called
  at `:2304`/`:2727`) are untouched; POD vars register no destructors.
- `MRS/MSR TPIDR_EL0` and the TCB page — `agents-next/06-tpidr-tcb.md`.
  Clang never emits TPIDR-relative TLS on Mach-O (11-tls §1.2); nothing here
  needs a TCB. If `06`'s `GuestTls` lands first, `tlv_blocks` (§4) migrates
  into it — the POD algorithm is identical either way.
- Late guest `dlopen` registration (11-tls §7.6): `scan_tlv_image` must stay
  callable under a snapshot/restore like `dep_phase2` (`:2534-2535/:2555`),
  but wiring a `dlopen` intercept is not this spec.
- Block teardown: POD v1 **leaks** per-thread blocks for process lifetime
  (main thread) / host-thread lifetime (workers). `munmap`+`remove_region_range`
  after destructor drainage is 11-tls §5.5's follow-up; region pressure is
  negligible at `MAX_REGIONS 65536` (`:60`) for POD-scale image×thread counts.

## 2. Baseline: what the working tree does today, and what is wrong

Line anchors verified against the working tree at spec-writing time
(`src/tl.c` has uncommitted changes vs `agents-node/11-tls.md`'s HEAD
baseline, where `_tlv_bootstrap` was still a host passthrough crashing as in
11-tls §3.1 — that failure mode is already gone). Cite by function name when
implementing; numbers drift.

### 2.1 What already exists and stays

| Piece | Anchor | Verdict |
|---|---|---|
| Stub identity: `tl_tlv_bootstrap_host` forwards to `tl_tlv_bootstrap_impl` | `:167-168` | Keep. Exists so the pc→name map works; never reached via the SysV gate because dispatch intercepts first (§5). |
| `resolve_symbol` special case for `tlv_bootstrap` | `:206-209` | Keep, exact position (§5.1). |
| `import_name_for_pc` | `:252-259` | Unchanged. Stub VA is not in any guest region, satisfying its `:253` guard. |
| `host_call_dispatch` intercept + epilogue | `:1002-1005` | Keep (`cpu.x[0]=…; cpu.pc=strip_pac(cpu.x[30]); return;`). |
| `run_interp` import gate | `:1228-1245` | Unchanged: `pc` = stub VA ∉ regions → name → dispatch. |
| Per-thread blocks array (`_Thread_local void **tlv_blocks` + growth loop) | `:916-917`, `:924-930` | Keep shape; growth logic reused verbatim (§6). |
| Publish **before** init | `:935` before `:936` | Keep the order (11-tls invariant 4). |
| Scan call sites, post-bind | `dep_phase2 :2537-2538`, `run_mode :2665-2666` | Keep exactly (§3.1). |
| Key write `wr_mem(desc+8, ++counter, 8)` | `:2462-2463` | Keep mechanism (§3.3). |
| `drain_tlv_dtors` call sites | `:2304`, `:2727` | Untouched (out of scope, §1). |

### 2.2 The four bugs this spec fixes

1. **Descriptor offset dropped — every var in an image aliases one address.**
   `:931` (fast path) and `:937` (slow path) both `return blk;`. The §1.1
   probe shape (11-tls: `pod_tls=7`@0, `c_tls=3`@4 in `__thread_data`,
   `pod_zero`@8 in `__thread_bss`) would read/write all three vars at
   `blk+0`. This is the §3.2 aliasing bug in a new costume: single-var images
   appear to work.
2. **`__thread_bss` ignored — block too small, bss vars out of bounds.**
   Scan captures only `__thread_data` (`:2445`); `template_size` is the data
   size, so the probe's block is 8 bytes and `pod_zero`@8 lives past the
   `calloc` (`:932-934`). Bss vars must extend `block_size` with a zero tail
   (11-tls §1.1: offset indexes `__thread_data ++ __thread_bss`).
3. **Host-heap block, never registered as guest memory.**
   `calloc(1,sz)` (`:933`) with no `add_region`. The interpreter happens to
   dereference stray host pointers via its fault-recovering path
   (`rd_mem`/`wr_mem` `:127-139`), so this half-works — but `in_regions`
   never recognises the block, guest code comparing/classifying the pointer
   against its own mappings misbehaves, and teardown can never be symmetric.
   11-tls §5.3 requires page `mmap` + `add_region` (identity VA model, same
   as guest stacks at `:2293-2296`/`:2669-2672`).
4. **Silent `NULL` on unknown descriptor, no PAC strip, no bounds check.**
   `:919-922` returns `NULL` (guest then dereferences `NULL+offset`);
   `desc` is matched verbatim — a PAC-carrying descriptor VA misses forever;
   `offset` is never read, let alone validated `< block_size`. 11-tls §5.3
   makes all three loud fatals (exit 126 idiom, cf. `:84-85`, `:1253`).

Secondary defects (fixed by the §4 restructure, no separate policy): the
flat `g_tlv[8192]` table (`:170-171`) silently drops descriptors past 8192
(`:2456`); every descriptor record *borrows* the template by guest VA
(`template_addr`, `:2460`) instead of owning a copy (11-tls §5.1 "copy,
don't borrow" — a guest write through any alias of the image's
`__thread_data` page must not corrupt future threads' initial values); a
shared `init_funcs` pointer is duplicated per descriptor (`:2461`); and an
image id is burned even for images with no `__thread_vars` (`:2451`).

## 3. Registration: descriptor scan + key assignment (load time)

Rewrite `scan_tlv_image` (`:2440-2467`) in place; keep the name and both call
sites. It operates on the *current* image's globals — `g_sections`/`g_slide`
are already the right image's at both call sites (`load_file` fills
`g_sections` at `:367`; `map_guest` sets `g_slide` at `:485-489`;
`dep_phase2` restores the dep's snapshot at `:2535` before scanning).

### 3.1 Ordering (normative)

Scan runs **after `apply_image_binds()` completes for that image** — true
today at both sites (`dep_phase2` `:2537-2538` guards on `ok`;
`run_mode` `:2665-2666`). Do not move it earlier: `__thread_data` can carry
pointer initialisers (`thread_local void *p = &global;`) whose slid/bound
values exist only post-bind, and `__thread_init` pointer entries are valid
guest VAs only post-bind (11-tls §5.1). Key/offset fields commute with
binds (binds touch field 0 only), so post-bind scanning loses nothing.

### 3.2 Section collection (by type, not name)

Walk `g_sections[0..g_nsections)` once, switching on
`sec->flags & SECTION_TYPE` — the idiom already used at `:542`, `:2544`,
`:2709` — with SDK constants from `<mach-o/loader.h>` (included at `:28`;
values at SDK `loader.h:546-553`). The current name-`strcmp` matching
(`:2445-2446`, `:2454`) is replaced: names are cosmetic, types are contract.

| Type | Macro | Action |
|---|---|---|
| `0x11` | `S_THREAD_LOCAL_REGULAR` (`__thread_data`) | `data_va = sec->addr + g_slide`; `data_size = sec->size` |
| `0x12` | `S_THREAD_LOCAL_ZEROFILL` (`__thread_bss`) | `bss_size = sec->size` (no file bytes; `map_guest` already zero-fills the segment page) |
| `0x13` | `S_THREAD_LOCAL_VARIABLES` (`__thread_vars`) | `desc_lo = sec->addr + g_slide`; `desc_count = sec->size / 24` |
| `0x15` | `S_THREAD_LOCAL_INIT_FUNCTION_POINTERS` (`__thread_init`) | copy `size/8` guest VAs post-bind (mechanism only, §1) |
| `0x14` | `S_THREAD_LOCAL_VARIABLE_POINTERS` | **No action** — bootstrap keys on descriptor VA, not the pointer slot (11-tls §5.1) |

Validation (all fatal `exit(126)` with `tl-run:` diagnostics — a malformed
TLS section must not degrade into a later unknown-descriptor fault):
`sec->size % 24 != 0` for `0x13`; `block_size = data_size + bss_size`
overflowing `uint32_t` or equal to 0 while `desc_count > 0`; a second `0x13`
section in one image (POD v1: one range per image — if a fixture ever shows
two, extend `TlsImage` with a ranges list then, do not guess now). Images
with no `0x13` section register nothing and consume no image id.

### 3.3 Template copy + key assignment

```c
img->templ = calloc(1, img->block_size);            /* bss tail already zero */
memcpy(img->templ, (void*)(uintptr_t)data_va, data_size);  /* post-bind bytes */
for (i = 0; i < desc_count; i++) {
    uint64_t desc = desc_lo + i*24;
    uint64_t key  = ++g_tlv_key_counter;            /* starts at 1; 0 = invalid */
    wr_mem(desc + 8, key, 8);                       /* field 1 only — see below */
}
```

- `wr_mem` (`:134-139`) is the existing writer; the descriptor pages are in
  regions, so it takes the fast path. Registration is single-threaded
  (loader, before any guest thread exists), so the counter needs no lock —
  same assumption the current `:2462` already makes.
- **Never write field 0** (`thunk` — the bind pass owns it, §5) **or field
  16** (`offset` — linker-final, read-only here and trusted-but-checked at
  bootstrap, §6). Keys are assigned for guest/dyld-visible fidelity
  (nonzero, unique per descriptor, stable for process lifetime); bootstrap
  lookup (§6) uses range+alignment, not the key — the key is never read back
  by tl in this spec.
- `init_funcs`: `malloc`+`memcpy` from `sec->addr + g_slide` exactly as
  `:2447-2448` does today (post-bind, so entries are slid guest VAs), stored
  once per **image** (not per descriptor). Stored verbatim; PAC-stripped at
  call time (§6) because `run_guest_fn2` sets `cpu.pc = fn` raw (`:888`).
- **Idempotency:** if `desc_lo` is already in the registry, return without
  re-registering (protects a future `dlopen` re-scan; today each image is
  scanned exactly once). Registration itself is under a new
  `g_tls_registry_lock`, held only for the list insert — bootstrap lookup
  (§6) takes it briefly for the search and **never across `run_guest_fn2`**
  (11-tls invariant 3; the `pthread_once` intercept holding its lock across
  guest code at `:1013-1031` is the anti-pattern, tolerable there only
  because re-entry is a no-op).

## 4. Registry state (replaces `:170-171`)

```c
typedef struct TlsImage {
    uint64_t image_base;        /* g_image_actual at registration (trace/debug) */
    uint64_t desc_lo, desc_hi;  /* guest VA range of __thread_vars [lo,hi) */
    uint32_t block_size;        /* data_size + bss_size */
    uint32_t data_size;         /* template bytes copied */
    unsigned char *templ;       /* owned: block_size bytes, bss tail zero */
    uint64_t *init_funcs; int n_inits;
    int id;                     /* index into per-thread tlv_blocks[] */
    struct TlsImage *next;
} TlsImage;
static TlsImage *g_tls_images = NULL;
static int g_ntls_images = 0;
static uint64_t g_tlv_key_counter = 0;
```

This is 11-tls §5.1's struct verbatim, minus nothing. Delete `TlvDesc`,
`g_tlv[8192]`, `g_ntlv`, `g_tlv_image_counter` (`:170-171`) — the range list
replaces the per-descriptor table, eliminating the 8192 silent-drop cap
(§2.2). The forward declarations at `:167-169` (`tl_tlv_bootstrap_impl`,
`tl_tlv_bootstrap_host`, `run_guest_fn2`) stay where they are. Per-thread
state needs **no new struct**: keep `_Thread_local void **tlv_blocks` /
`tlv_blocks_cap` (`:916-917`) indexed by `TlsImage.id`:

```c
static void **tlv_blocks_for(int id){          /* called only by owning thread */
    if (id >= tlv_blocks_cap) { /* existing doubling growth, :924-930, NULL-fill */ }
    return tlv_blocks;
}
```

`id`s are dense (assigned only on registration, §3.2), so `blocks[id]` is
the block for that image on *this* host thread or `NULL`. No eager
allocation at thread entry: `guest_thread_entry` (`:2290-2313`) and
`run_mode`'s `memset(&cpu,...)` (`:2695`) are **not** touched — blocks are
lazily allocated on first bootstrap (§6), which is before any guest
instruction can observe them being absent. (Eager TCB allocation is
`agents-next/06`'s concern, not this spec's.)

## 5. Thunk binding: how field 0 reaches tl (no change, one constraint)

Descriptor field 0 is a bind fixup slot targeting `_tlv_bootstrap` (11-tls
§1.1). Every bind path in `tl.c` resolves through `resolve_symbol` —
chained (`apply_chained :488`, `import_vals[i] = resolve_symbol(name)+iadd`),
classic (`apply_bind_stream` DO_BIND family `:445-448`), indirect fallback
(`:549`) — so one special case covers all spellings:

- `resolve_symbol` (`:202-251`) strips one leading `_` (`:204`), checks the
  import cache first (`:205`), then the tlv special case (`:206-209`) —
  **before** guest-symbol lookup (`:210`) and host `dlsym` (`:231-241`).
  Keep that exact position. Note the stored name is `"tlv_bootstrap"`
  (post-strip); the `"_tlv_bootstrap"` arm of both `:206` and the dispatch
  `:1002` is dead for Mach-O-spelled imports but harmless — keep both arms.
- **Pre-seed timing (11-tls §5.2's hard constraint) is satisfied lazily:**
  the first bind of any image containing `__thread_vars` hits `:206` and
  caches the stub, so no `run_mode`-entry pre-seed pass is needed. What must
  never happen is a `dlsym` fallback for this name — the special case
  returning before `:231` is the whole guarantee. Trace acceptance: under
  `TL_TRACE_IMPORTS=1` there is no `import … _tlv_bootstrap -> host` line
  (the `:247` path is unreachable for this symbol) — §9 checks it.
- Addend caveat (fixture-check, §10): chained/classic callers add `iadd`/
  `addend` to the resolved value (`:488`, `:445-448`). A nonzero addend
  would make field 0 ≠ stub VA and `import_name_for_pc` would miss. The
  linker emits addend 0 for `_tlv_bootstrap`; POD v1 asserts this by fixture
  (§9.1) rather than special-casing callers.
- Consistency bonus preserved: guest code comparing `[desc]` against the
  `_tlv_bootstrap` GOT slot sees the same stub VA on both sides (11-tls §5.2).

Dispatch integration is the existing intercept (`:1002-1005`), placed after
`sysctlbyname` (`:981`) and before `pthread_once` (`:1013`) — critically,
**before** the generic marshaling tail (`:1187-1206`, `tl_host_call`).
`tl_tlv_bootstrap_host` (`:168`) then exists only as the pc→name identity;
if any stray path ever calls it as a real host function it forwards to the
same impl and returns harmlessly.

## 6. Bootstrap algorithm (rewrite of `:918-938`)

```c
static void* tl_tlv_bootstrap_impl(void*desc_ptr){
    uint64_t desc = strip_pac((uint64_t)(uintptr_t)desc_ptr);   /* :288 */
    TlsImage *img = NULL;
    pthread_mutex_lock(&g_tls_registry_lock);
    for (TlsImage *t = g_tls_images; t; t = t->next)
        if (desc >= t->desc_lo && desc < t->desc_hi) { img = t; break; }
    pthread_mutex_unlock(&g_tls_registry_lock);
    if (!img || (desc - img->desc_lo) % 24 != 0)
        fatal126("tlv_bootstrap: descriptor %#llx in no TLS image (pc %#llx)", desc, cpu.pc);
    uint64_t off = rd_mem(desc + 16, 8);                          /* :127 */
    if (off >= img->block_size)
        fatal126("tlv_bootstrap: offset %#llx >= block %#x (image %d)", off, img->block_size, img->id);

    void **blocks = tlv_blocks_for(img->id);    /* _Thread_local, §4 */
    unsigned char *blk = blocks[img->id];
    if (!blk) {
        uint64_t len = align_up(img->block_size, 0x1000);         /* :49 */
        blk = mmap(NULL, len, PROT_READ|PROT_WRITE, MAP_ANON|MAP_PRIVATE, -1, 0);
        if (blk == MAP_FAILED) fatal126("tlv_bootstrap: block mmap failed: %s", strerror(errno));
        memcpy(blk, img->templ, img->block_size);  /* bss tail zero in templ */
        add_region((uint64_t)(uintptr_t)blk, (uint64_t)(uintptr_t)blk + len);  /* :64 */
        blocks[img->id] = blk;                     /* PUBLISH BEFORE INIT */
        for (int i = 0; i < img->n_inits; i++)     /* empty for POD */
            run_guest_fn2(strip_pac(img->init_funcs[i]), (uint64_t)(uintptr_t)blk, 0);
        if (g_trace_imports) fprintf(stderr,
            "tl-run: tlv_bootstrap image %d block %#llx size %#x desc %#llx off %#llx\n",
            img->id, (ull)blk, img->block_size, (ull)desc, (ull)off);
    }
    return blk + off;                              /* EVERY call */
}
```

Normative points, in order:

1. **Strip first** (`strip_pac :288`): descriptor VAs arriving via guest
   code may carry PAC bits; `strip_pac` only strips when the result is in
   regions, which a registered descriptor always is.
2. **Range + 24-alignment lookup** over the (few) registered images —
   replaces the O(n) exact-VA scan of `:921` and the 8192 cap. Misaligned
   or out-of-range descriptors are fatal (126), never a `NULL` return.
3. **Offset is read from guest memory every call** (`rd_mem(desc+16,8)`)
   and bounds-checked `off < block_size` — field 16 is linker-final, but
   the check turns a corrupt descriptor into a labelled fatal instead of
   an out-of-bounds guest write. Alignment of `blk+off` is the linker's
   choice encoded in `offset`; the page-aligned `mmap` base satisfies it.
4. **Allocate → copy → register → publish → init.** `mmap`+`memcpy`+
   `add_region` before the store to `blocks[id]`; the store **before** the
   init loop is invariant 4 (11-tls §4): a recursive bootstrap for the same
   image from inside an init func finds the block and returns
   `blk+its_offset` without re-running init or deadlocking.
5. **Capture `desc`/`off`/`img`/`blk` in C locals before any init call.**
   `run_guest_fn2` (`:883-893`) saves/restores `cpu` wholesale
   (`memcpy` at `:885`/`:891`), so the outer dispatch's `cpu.x[0]` (the
   descriptor) and `cpu.x[30]` (return pc) survive nested guest execution —
   but only locals are guaranteed immune to *our own* subsequent reads.
   The dispatch epilogue (`:1003-1004`) sets `cpu.x[0]` from the impl's
   return and `cpu.pc` from `x30` after the impl returns.
6. **No lock across `run_guest_fn2`.** The registry lock is released after
   the search; `blocks` is touched only by its owning host thread (1:1
   guest threads, `guest_thread_entry :2290`); `img->templ`/`init_funcs`
   are read-only after registration. Cross-image init (`A`'s init touches a
   `B` var) re-enters bootstrap on the same host thread and allocates `B`
   independently — no extra machinery (11-tls §5.3).
7. **Init-func argument** `x0 = blk` (dyld convention as understood) is
   passed via `run_guest_fn2(fn, blk, 0)` exactly as `:936` does today.
   For POD the loop body never executes; validating the convention is the
   dynamic-init fixture's job (11-tls §7.1, §10).
8. Fast path (block exists) is: registry search + one `rd_mem` + return —
   the wrapper calls the thunk on *every* access, so this path is the hot
   one and must stay allocation-free. Trace line only on first allocation.
9. `block_size == 0` cannot reach here (rejected at registration, §3.2);
   the old `sz ? sz : 64` fallback (`:932`) is deleted, not preserved.

Cross-image access needs nothing extra: the defining image's `__ZTW<var>`
wrapper loads *its own* descriptor (11-tls §1.2), so the range lookup finds
the defining image regardless of the caller's image. Imported-var pointer
slots (`0x14`) are likewise untouched.

## 7. Per-thread lifecycle

- **Main thread:** blocks allocate lazily on first touch from guest
  initialisers or `main` — both run after `run_mode`'s binds+scan
  (`:2665-2666`) and after its `memset(&cpu,0,…)` (`:2695`), so registration
  always precedes first bootstrap. No allocation hook at `:2695`.
- **Guest workers:** each host thread starts with `tlv_blocks == NULL`
  (`_Thread_local`, `:916`); first touch allocates. No hook in
  `guest_thread_entry` (`:2290`) — its epilogue order (`run_interp` →
  capture retval → `drain_tlv_dtors :2304` → stack `munmap :2309`) is
  unchanged, and blocks deliberately leak past it (§1) so any future
  destructor drainage still finds them mapped.
- **Isolation:** distinct host threads allocate distinct `mmap` blocks from
  the same read-only template — per-thread storage by construction, fixing
  11-tls §3.2's shared-copy aliasing. Two descriptors of one image on one
  thread share one block at distinct offsets (the §2.2 bug 1 fix).

## 8. Trace and error policy

- Fatal (all `fprintf(stderr,"tl-run: …")` + `exit(126)`, the file's
  existing idiom — **never** a `NULL`/0 return to guest code, which would
  recreate a silent null-deref): unknown/misaligned descriptor, `offset`
  out of bounds, block `mmap` failure, and the §3.2 registration-time
  malformations. Messages carry `desc`, `off`, image id, and `cpu.pc` where
  available (bootstrap impls run on the dispatching guest thread, so
  `cpu.pc` is the calling wrapper's return context — actually `cpu.pc`
  still holds the stub VA at dispatch entry; the guest caller is
  `strip_pac(cpu.x[30])`. Print both: stub pc and LR).
- Trace (`g_trace_imports`, i.e. `TL_TRACE_IMPORTS=1`): one line per
  (thread, image) first allocation (§6 pseudocode). No per-call logging —
  the wrapper calls bootstrap on every TLS access.
- Registration trace is optional; if added, one line per image under the
  same flag: `tlv image <id> base %#llx desc [%#llx,%#llx) n=<count> block=<size>`.

## 9. Verification (acceptance gate)

New fixtures under `tests-src/`, built by `make guest-tests` (Makefile
`:20-23`, arm64 cross-build) and run under `make test` (`:25-36`). These are
11-tls §8 items 1, 2 (POD part), 4, 7 narrowed to this spec:

1. **Probe-shaped POD guest** (11-tls §8.1): `thread_local int pod_tls = 7`,
   `__thread int c_tls = 3`, zero-bss `thread_local int pod_zero`;
   write 11/22/33 to the three, read back, print the sum.
   Acceptance: prints `66`, exit 0 — *distinct storage per var* is the
   assertion (catches §2.2 bugs 1+2: aliasing gives `99`/wrong sum, missing
   bss gives a corrupted/OOB third var). Under `TL_TRACE_IMPORTS=1`: no
   `import … _tlv_bootstrap -> host` line (§5).
2. **Post-bind template probe:** `thread_local void *p = &global_var;`
   (pointer initialiser lives in `__thread_data`). Acceptance: `p` equals
   the *slid* guest address of `global_var` (catches scan-before-binds and
   preferred-base template regression, §3.1).
3. **Bss-only image:** a dep/main image whose only TLS var is zero-init.
   Acceptance: reads 0, write/read round-trips, neighbouring data var
   untouched (block_size = bss_size, `data_size = 0` path in §3.3).
4. **Two-thread isolation** (11-tls §8.2, POD part): main + 2 workers via
   `pthread_create` (`:1096-1107` intercept), each stores its own magic in
   the same `thread_local int`, joins, main asserts its own value intact
   and workers' values distinct. Acceptance: exact, clean exit
   (catches §3.2 page-copy aliasing across threads).
5. **Cross-image / dep-chain** (11-tls §8.4/§8.7): probe rebuilt as a dep
   dylib with an exported `thread_local`, loaded by a trivial main image
   through `load_guest_deps` → `dep_phase2` scan (`:2538`) → main reads/
   writes it. Acceptance: same storage from both images, per-thread
   isolation preserved, template is the dep's post-bind copy.
6. **Suite:** `make test` green (hello/fib/args/malloc/float/neon/thread,
   Makefile `:27-36`) — the §4/§6 rewrite must not disturb the existing
   import/dispatch paths.

Publish-before-init re-entrancy (§6 point 4) has no pure-POD fixture (POD
init lists are empty by construction); its proof is code-order inspection
plus 11-tls §8.3's dynamic-init fixture when that lands (§10).

## 10. Risks and fixture-check items

1. **`__thread_init` arg convention** (`x0 = block base`, §6 point 7) —
   11-tls §7.1. Unvalidated by POD fixtures; the dynamic-init fixture
   (11-tls §8.3) decides it. If wrong, only the init loop changes.
2. **Offsets-form thread-init** (`0x16`/`__thread_init_offsets`, mirroring
   `S_INIT_FUNC_OFFSETS` handling at `:2545-2547`/`:2710-2712`) — 11-tls
   §7.2. Out of POD scope; add only if a corpus image carries it (the §3.2
   walk ignores unknown types today, which for POD is correct).
3. **Chained-bind addend ≠ 0** for `_tlv_bootstrap` (§5) would break
   pc→name matching silently (guest pc = stub+addend ∉ import table →
   `run_interp` bad-jump fatal at `:1251-1253`, loud but misattributed).
   Fixture 9.1's trace check catches it; fix then is to force addend 0 for
   this import in `apply_chained :488` — do not preemptively special-case.
4. **`run_guest_fn2` discards interpreter failure** (`(void)run_interp()`
   `:889`): a faulting init func leaves partial state with the block
   published. Pre-existing behaviour for all guest callbacks; POD init
   lists are empty, so this spec neither fixes nor worsens it. Noted so the
   dynamic-init owner inherits it knowingly.
5. **Multiple `__thread_vars` sections** in one image: rejected at
   registration (§3.2). Mach-O linkers emit one; if a fixture disagrees,
   `TlsImage` grows a ranges array — the bootstrap loop (§6) is the only
   other touch point.
6. **Late `dlopen`:** registration is snapshot-global (`g_sections`,
   `g_slide`) like `dep_phase2`; a future guest-`dlopen` path must
   snap/restore around `scan_tlv_image` exactly as `dep_phase2 :2534-2555`
   does. Nothing in §3–§6 assumes load-time-only beyond that.
7. **Fork:** blocks/registry copy-on-write into a forked child; dead
   threads' blocks leak there. Accepted MVP divergence (11-tls §7.5).

## 11. Implementation checklist

1. **Registry** (`:170-171`): replace `TlvDesc`/`g_tlv` block with the §4
   `TlsImage` list + `g_tlv_key_counter` (`uint64_t`) + `g_tls_registry_lock`.
   Keep fwd decls `:167-169`.
2. **`scan_tlv_image`** (`:2440-2467`): rewrite per §3 — type-based walk,
   `block_size = data + bss`, owned `templ` copy, per-image init list,
   key assignment loop, range/id assignment, idempotency guard, fatals.
   Call sites `dep_phase2 :2538` and `run_mode :2666` unchanged.
3. **`tl_tlv_bootstrap_impl`** (`:918-938`): rewrite per §6 — `strip_pac`,
   range+alignment search, `rd_mem` offset + bounds, `mmap`+copy+
   `add_region`+publish+init, `return blk + off`. Reuse the
   `tlv_blocks` growth logic (`:924-930`) via §4's helper.
4. **Verify, don't touch:** `resolve_symbol :206-209` ordering (§5),
   dispatch intercept `:1002-1005` placement before the generic tail
   (`:1187+`), `import_name_for_pc :252-259`, `run_interp` gate
   `:1228-1245`, `guest_thread_entry :2290-2313` epilogue, `run_mode`
   entry/drain sites (`:2695`, `:2727`).
5. **Optional:** `TL_S_THREAD_LOCAL_*` (0x11/0x13/0x14/0x15) constants in
   `src/macho.h` beside the existing `TL_S_THREAD_LOCAL_ZEROFILL 0x12`
   (`:157`) for parser/info consumers — `tl.c` itself uses the SDK macros
   via `<mach-o/loader.h> :28`, so this is not on the critical path.
6. **Fixtures** §9.1–§9.5 in `tests-src/` + `make test` green.

Estimated diff: ~60 lines registry+scan, ~50 lines bootstrap, ~5 lines
helpers/call-site comments; deletions of the `:170-171` table and the
`:918-938` body. No changes to `src/macho.h` (critical path), the loader,
bind passes, or the interpreter.
