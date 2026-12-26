# 05 — `__thread_init` execution on first bootstrap, and `__tlv_atexit` / `__cxa_thread_atexit` per-thread destructor lists + drain points

| | |
|---|---|
| Agent | 05/50 — `agents-next`, TLS lifetime (init-once-per-thread + thread-exit destructor drain) |
| Owns | (1) Execution of a guest image's `__DATA,__thread_init` functions **exactly once per (guest thread, image)**, triggered lazily by the first `_tlv_bootstrap` for that image on that thread; (2) the per-guest-thread `__tlv_atexit` / `__cxa_thread_atexit` registration lists and every point at which they are drained (secondary-thread exit epilogue, `pthread_exit`, main-thread return, libc `exit()`); (3) the ordering of those drains against the process `atexit`/`__cxa_atexit` list and the `pthread_key_*` destructors, and the freeing of TLS blocks/TCB afterwards. |
| Inputs | `agents-node/11-tls.md` (descriptor emulation, `_tlv_bootstrap` interception, image registration, invariants — this doc does not re-decide those); `agents-node/12-pthread-keys.md` (`tls` key virtualization, `tl_self_ctx`, the `pthread_exit` rewrite, exit-point epilogues — this doc reuses its `tl_cur_ctx()`/classifier/depth machinery verbatim); `agents-app/40-cpp-initializers.md` §7 (why guest destructor registrations must never reach the host); current `src/tl.c` (`scan_tlv_image`, `tl_tlv_bootstrap_impl`, `drain_tlv_dtors`, `guest_thread_entry`, `host_call_dispatch` intercepts — cited by name, line numbers drift) |
| Output | This spec. No code in this document's diff. §9 fixtures are the acceptance gate; §8 is the ordered work list against current code. |

**Decision in one paragraph:** `_tlv_bootstrap` stays the single trigger (11 §5.3):
first touch of an image on a thread allocates that thread's block (template
copy, `add_region`ed), **publishes the block pointer before running any init
function**, then runs the image's `__thread_init` entries in stored order
through `run_guest_fn2(fn, block_base, 0)`; recursive bootstrap for the same
image during an init function returns the being-initialized block and never
re-runs init. `__tlv_atexit(fn,obj)` and `__cxa_thread_atexit(fn,obj,dso)`
both push `{fn,obj,dso}` onto a LIFO stack owned by the calling guest
thread's `ThreadCtx` (the `tl_self_ctx` of 12 §5.4, extended per §5 below —
no separate `_Thread_local` list, so main and secondary threads share one
code path and one lifetime); they are drained through the interpreter at
exactly two choke points — the `guest_thread_entry` epilogue (secondary
threads, which also absorbs `pthread_exit` once it is rewritten as a
`pc==0` unwind per 12 §5.2) and the main-thread exit sequencer (normal
return and the `exit()` intercept) — in the fixed order *process atexit →
TLV destructors → pthread-key destructors*, with TLS blocks kept mapped
through both thread-exit drains and freed only after. Draining is
pop-then-run until the stack is empty (registrations made by a running
destructor are picked up by the same drain), guarded by a per-thread exit
state so a re-entrant `exit()`/`pthread_exit` from inside a destructor
cannot re-drain or deadlock.

**Assumption (one line):** a `__thread_init` function receives the TLS block
base in `x0` (11 §5.3's dyld convention, §4.3) — safe for callees that ignore
`x0`, and re-bootstrap-via-descriptor (the portable pattern) works under any
convention because the block is published first; §9.2 pins it by fixture.

---

## 1. Scope split (what is decided here vs in 11/12/40)

| Question | Owner | This doc's relation |
|---|---|---|
| Descriptor emulation in guest memory, `_tlv_bootstrap` thunk binding (import-cache pre-seed), per-thread blocks, `errno` cell, `TPIDR_EL0` decode | `agents-node/11` §5.1–§5.6 | **Assumed.** Only the bootstrap's *init-execution step* and block *sizing/offset* are re-specified here (§4), because current code gets both wrong (§2.2). |
| `pthread_key_create/getspecific/setspecific/delete`, generation counters, 4-pass key drain | `agents-node/12` §2–§5.5 | **Assumed**, including `tl_self_ctx` (12 §5.4.1), `tl_nested_depth` (12 §5.4.4), `tl_call_destructor` classification (12 §6), and the `pthread_exit` rewrite (12 §5.2) as a *prerequisite* (§6.2). |
| Process-wide `atexit`/`__cxa_atexit`/`__cxa_finalize` list and its LIFO drain | `agents-app/40` §7.3 | **Assumed as a separate list.** Thread destructors must not merge into it (40 §7.3 already defers `__cxa_thread_atexit` to TLS landing — this doc is that landing); §6 fixes their relative order at main exit only. |
| `__thread_init` **when/how functions run** (once per thread? triggered by what? reentrancy? lock held?) | **Here (§4)** | 11 §5.3 sketches it (publish-before-init, `run_guest_fn2` loop) but leaves the arg convention and the recursion state machine as fixture-checks (§7.1–7.2 of 11). |
| `__tlv_atexit`/`__cxa_thread_atexit` **list shape, registration validation, drain trigger points, drain order vs keys/atexit, block lifetime at exit** | **Here (§5–§7)** | 11 §5.5 states the intercepts + one-line teardown; 12 §5 fixes the epilogue *shape* for keys. Neither pins: main-thread `exit()` (currently drains nothing TLS — §2.2), `pthread_exit` bypass, registrations-during-drain, or TLV-vs-key order. |

---

## 2. Evidence

### 2.1 Probe (clang 17, arm64 cross-compile, this host x86_64)

Linked a `thread_local int pod=7`, `thread_local int zero`, and a
dynamically-initialized `static thread_local C c;` (ctor sets `v=42`, dtor
sets `v=99`) with `-target arm64-apple-macosx13.0 -nostdlib` + SDK
`-lSystem`. Findings that change the spec vs 11's open items:

1. **Modern clang/ld64 emits no `__thread_init` section at all** — neither in
   the `.o` nor the linked exe — for dynamic `thread_local`s. Dynamic init
   is the lazy inline pattern of 11 §1.2: a `___tls_guard` TLV descriptor,
   guard-byte test in the accessor, and a cold path that constructs inline
   and tail-calls `__tlv_atexit(~C, &c, image_base)` (`x0`=guest dtor,
   `x1`=object, `x2`=image base). So `__thread_init` (type `0x15`) is
   produced only by other/older producers (vendor runtimes, hand-written
   images) — but any image that *does* carry it must be handled exactly,
   and §9.2 hand-writes one. It also means the common path exercised by
   node/absl/V8 will have `n_inits == 0` and must not pay for, or break on,
   the init loop.
2. **Layout is concatenation `__thread_data(0x11) ++ __thread_bss(0x12)`**,
   descriptors (`__thread_vars`, 0x13) carry linker-final `offset` into it:
   probe = `pod@0` (data, 4 B), `zero@4`, `c@8`, `guard@12` (bss 0xC B),
   block size `0x10`. Every bootstrap return must be `block + desc.offset`
   (11 §1.1/§5.3); returning the bare block aliases all four variables.
3. There is **no offsets form for thread-init**: `0x16` is
   `S_INIT_FUNC_OFFSETS` (`__init_offsets`, process initializers, 40 §1).
   11 §5.1/§7.2's "`0x16` __thread_init_offsets" speculation is superseded:
   `__thread_init` entries are 8-byte pointer slots (type `0x15`) only,
   valid post-bind (§3).

### 2.2 Current `src/tl.c` vs required (audit at writing)

A first implementation exists (`scan_tlv_image`,
`tl_tlv_bootstrap_impl`, `drain_tlv_dtors`, the two intercepts) and gets the
*shape* right — chained bind pre-seeded to `tl_tlv_bootstrap_host`,
block published before the init loop, `_Thread_local` per-thread arrays,
drain in the `guest_thread_entry` epilogue. It is wrong or incomplete in
seven load-bearing places; §8 turns each into a work item:

| # | Current behaviour | Required (§) |
|---|---|---|
| G1 | Block size = `__thread_data.size` only (`__thread_bss` ignored); template copied from the *live guest VA* on every allocation | `block_size = data_size + bss_size`; template bytes are an owned post-bind snapshot in the registry (§3, §4.2) |
| G2 | Bootstrap returns the bare block pointer; descriptor `offset` never read | Return `blk + rd_mem(desc+16)`, validated `< block_size` (§4.2) |
| G3 | Blocks are `calloc`'d and never `add_region`ed (guest access falls to the slow `rd_mem`/`wr_mem` fault-recovery path) and never freed | `add_region` on alloc; `remove_region_range` + free after the exit drains (§4.2, §6.4) |
| G4 | Sections matched by **sectname only**; template is a borrowed guest pointer (snap lifetime) | Match by **type** `0x11/0x12/0x13/0x15`, store owned copies (§3; constants beyond `0x12` don't exist in `src/macho.h` yet) |
| G5 | TLS state lives in free-standing `_Thread_local` globals (`tlv_blocks`, `tls_tlv_dtors`); main thread has no `ThreadCtx` | Move into `ThreadCtx` + a static `g_main_ctx`, resolved via 12's `tl_self_ctx` (§5.2) |
| G6 | `drain_tlv_dtors()` exists in the secondary epilogue and at main **return** (`run_mode` tail), but the libc `exit()` intercept drains only the process atexit list — TLV destructors **never run on `exit()`** | `exit()` runs the full main-exit sequencer for the calling thread (§6.3) |
| G7 | `pthread_exit` intercept calls host `pthread_exit()` directly, bypassing the epilogue drain entirely (12 §1.3/§5.2) | Rewrite as `pc==0` unwind to the epilogue (§6.2) — prerequisite, owned by 12 |

---

## 3. Image registration (load time)

Registration itself is 11 §5.1; only the deltas needed by §4 are normative
here. One post-binds pass per image (main image after its
`apply_image_binds`, each dep in `dep_phase2` after binds — current call
sites in `scan_tlv_image` are correctly placed and stay):

```c
/* src/macho.h additions (only 0x12 exists today): */
#define TL_S_THREAD_LOCAL_REGULAR   UINT32_C(0x11)  /* __thread_data   */
#define TL_S_THREAD_LOCAL_VARIABLES UINT32_C(0x13)  /* __thread_vars   */
#define TL_S_THREAD_INIT_FUNCTIONS  UINT32_C(0x15)  /* __thread_init   */

typedef struct TlsImage {
    uint64_t desc_lo, desc_hi;     /* guest VA range of __thread_vars   */
    uint32_t data_size, bss_size;  /* block_size = data_size + bss_size */
    unsigned char *templ;          /* owned copy, data_size bytes (bss = zeros) */
    uint64_t *init_funcs; int n_inits;  /* post-bind guest VAs, strip_pac'd */
    int id;                        /* index into per-thread block arrays */
    struct TlsImage *next;
} TlsImage;
```

Rules:

1. **Match by section type** (`flags & SECTION_TYPE`), sectname for trace
   only (40 §1 discipline). Multiple sections of one type per image:
   concatenate in section-table order (data sections then bss sections —
   the layout `offset` was link-encoded against); trace if >1. Images with
   no `0x13` section register nothing (and consume no `id`).
2. **Owned copies.** `templ` is `malloc`'d and filled from mapped guest
   memory *after binds* (pointer-valued template initializers exist only
   then, 11 §5.1); `init_funcs` likewise copied post-bind, each entry
   `strip_pac`'d and validated to lie in a registered guest region — a bad
   entry is a corrupt image: fatal `126` naming image/section/index/value,
   at load, not at first touch. `NULL` slots are skipped with one trace
   line (the `__mod_init_func` precedent, 40 §6.2). The registry must not
   point into `LoaderSnap`/`g_file` (freed after dep phase 2).
3. **Descriptors:** one registry row per descriptor VA (24 B stride,
   `size/24` count; non-multiple remainder = loud skip + trace, 11 §5.1).
   Write the tl key at `desc+8` (guest-visible parity; bootstrap keys on
   VA, never on `key`). `offset` at `desc+16` is linker-final: read it at
   every bootstrap, never write it (G2).
4. **No run at load.** Registration copies bytes and pointers only.
   `__thread_init` functions are *not* run for the main thread at load
   time, and thread creation runs none of them: execution is strictly
   lazy-per-(thread,image) via §4. (Native dyld is likewise lazy: a thread
   that never touches an image's TLS never runs its init functions, and
   its destructors therefore never register.)

## 4. Bootstrap: first-touch allocation + `__thread_init` execution

### 4.1 Trigger and state machine

The `_tlv_bootstrap(desc)` intercept (11 §5.2/§5.3, current
`host_call_dispatch` row) is the only trigger. Per (guest thread, image),
exactly one transition `absent → initializing → ready` happens, on that
thread, on first bootstrap for any descriptor of that image:

```c
typedef enum { TLS_ABSENT=0, TLS_INITING=1, TLS_READY=2 } TlsImgState;
/* ThreadCtx additions (§5.2): unsigned char **tlv_blocks;
 * uint8_t *tlv_state;  (both indexed by TlsImage.id, grown on demand) */
```

### 4.2 Algorithm (normative)

```c
static uint64_t tl_tlv_bootstrap(uint64_t desc_va){       /* x0 on entry */
    desc_va = strip_pac(desc_va);
    TlsImage *img = tls_image_for_desc(desc_va);           /* §3 registry */
    if (!img) fatal126("tlv_bootstrap: descriptor %#llx in no TLS image (pc %#llx)", …);
    uint64_t off = rd_mem(desc_va + 16, 8);                /* linker-final */
    if (off >= img->data_size + img->bss_size)
        fatal126("tlv_bootstrap: offset %#llx >= block %#x", off, …);
    ThreadCtx *ctx = tl_cur_ctx();                         /* 12 §5.4.1 */
    if (!ctx) fatal126("tlv_bootstrap with no guest thread context");   /* §5.2 */
    ensure_tls_arrays(ctx, img->id);
    unsigned char *blk = ctx->tlv_blocks[img->id];
    if (!blk) {
        size_t alloc = align_up(img->data_size + img->bss_size, 0x1000);
        blk = calloc(1, alloc);                            /* bss tail = 0 */
        if (!blk) fatal126("tlv_bootstrap: block alloc failed");
        memcpy(blk, img->templ, img->data_size);           /* owned snapshot */
        add_region((uint64_t)blk, (uint64_t)blk + alloc);  /* G3 */
        ctx->tlv_state[img->id] = TLS_INITING;
        ctx->tlv_blocks[img->id] = blk;                    /* PUBLISH FIRST (11 inv. 4) */
        if (g_trace_imports && img->n_inits)
            trace("tlv: image %d first bootstrap on thread %p: block %p, %d init funcs", …);
        for (int i = 0; i < img->n_inits; i++)
            run_guest_fn2(img->init_funcs[i], (uint64_t)blk, 0);   /* §4.3 */
        ctx->tlv_state[img->id] = TLS_READY;
    }
    /* TLS_INITING re-entry (init func touched own image): fall through,
     * return the being-initialized block, never re-run the loop. */
    return (uint64_t)blk + off;
}
```

Consequences pinned by the shape above:

- **Once per (thread, image), in stored order, depth-first across images.**
  Thread A touching image 1 then image 2 runs `[img1 inits…, img2 inits…]`;
  an img1 init function touching img2 runs img2's loop to completion before
  img1's next init function (nested `run_guest_fn2`, no lock held — §4.4).
  Thread creation itself runs nothing (§3 rule 4).
- **Empty init list is the common case** (§2.1.1): allocation + template
  copy + publish, loop skipped, `TLS_READY` directly.
- **Block-before-init is load-bearing twice over:** inits that access their
  own image's variables via descriptors, and inits that *are* the lazy
  guard cold-paths' constructors, all re-enter bootstrap and must observe
  the same block (11 invariant 4). The state byte exists only to make the
  re-entry legible/debug-traceable; correctness comes from `tlv_blocks[]`
  being set before the loop.

### 4.3 Argument convention for `__thread_init` functions

`x0 = block base`, `x1 = 0`, `x30 = 0` sentinel, run on the per-thread
handler stack via `run_guest_fn2` (current call shape — keep). Rationale
and risk: dyld's convention per 11 §5.3; a callee expecting `void(void)`
ignores `x0` harmlessly under AAPCS64; a callee re-bootstrapping via
descriptor ignores `x0` entirely and is correct under *any* convention
because of publish-first. The only loser is a callee expecting some other
`x0` value (e.g. the descriptor) — no such producer is known, and §9.2's
hand-written fixture pins tl's convention for any future corpus image that
disagrees, at which point this is a one-line change in §4.2.

### 4.4 Concurrency and locking

- `tlv_blocks`/`tlv_state` are touched **only by their owning host thread**
  (1:1 guest↔host threads); no lock (11 §5.3). The registry is read-only
  after load: lookup needs no lock in the load-then-run model. A future
  guest `dlopen` registering an image mid-run must publish under a brief
  registry lock and lookup must take it — but **no registry (or any tl)
  lock is ever held across `run_guest_fn2`** (11 invariant 3; the
  `pthread_once` lock-across-guest-code is the anti-pattern, tolerable
  there only because re-entry is a no-op wait). This is the condition that
  makes §4.2's cross-image depth-first nesting deadlock-free.
- Two threads first-touching the same image concurrently run its init
  functions concurrently, each on its own block — exactly native. The
  guest init functions must be thread-safe in the same sense natively;
  tl adds no serialisation.
- `run_guest_fn2` saves/restores the whole `Cpu` by `memcpy` and does not
  swap `tl_self_ctx` (12 §5.4.2): an init function calling
  `pthread_setspecific`/`__tlv_atexit` operates on *its own* thread's
  arrays. When 11 §5.6's `cpu.tpidr` lands, `run_guest_fn2` must re-install
  it after its `memset` so init functions and destructors see the caller's
  TCB — until then the `_Thread_local tl_tcb_ptr` survives the swap
  untouched, which is already correct for the MRS lazy-alloc path.
- Faults inside an init function follow pre-existing nested-interpreter
  behaviour (12 §5.4.4): loud, guest-PC-labelled process exit, never a
  host crash or a silently half-initialized block returned as ready.
  Propagating `run_interp`'s rc out of `run_guest_fn2` is future work for
  all nested callers, not TLS-specific.

## 5. `__tlv_atexit` / `__cxa_thread_atexit` registration

### 5.1 ABI (verified shape, §2.1.1)

| Symbol | Signature | Guest args | Return written to `x0` |
|---|---|---|---|
| `__tlv_atexit` | `void (*)(void (*term)(void*), void *obj)` | `x0=fn, x1=obj` | `0` (void; harmless) |
| `__cxa_thread_atexit` | `int (*)(void (*dtor)(void*), void *obj, void *dso)` | `x0=fn, x1=obj, x2=dso` | `0` = success |

Names arrive in `host_call_dispatch` with the Mach-O leading `_` stripped
by `resolve_symbol`; accept both `__tlv_atexit`/`_tlv_atexit` and
`__cxa_thread_atexit`/`_cxa_thread_atexit` spellings (current intercept
already does — keep). Both symbols push onto the **same** per-thread list;
the only difference is `dso` (stored, `0` for `__tlv_atexit`).

### 5.2 List storage: inside `ThreadCtx`, resolved via `tl_self_ctx`

```c
typedef struct { uint64_t fn, arg, dso; } TlvDtor;
/* ThreadCtx (12 §2/§5.4) gains: */
    TlvDtor        *tlv_dtors;  int n_tlv_dtors, cap_tlv_dtors;  /* LIFO stack */
    unsigned char **tlv_blocks; uint8_t *tlv_state;              /* §4.1     */
    int tlv_exit_state;   /* 0=live, 1=draining, 2=drained (§6.1)  */
```

- Resolution is 12's `tl_cur_ctx()`: `tl_self_ctx` if set (secondary
  threads set it at `guest_thread_entry` entry, main at setup before any
  guest initializer runs — 12 §5.3/§5.4.1), else the `g_threads` scan
  fallback, else `NULL`. Registration with `NULL` ctx is **fatal-loud
  `126`** (there is no error channel on `__tlv_atexit`, and silently
  dropping a destructor is 11 §3.4's leak bug). This replaces the current
  free-standing `_Thread_local tls_tlv_dtors`/`tlv_blocks` (G5): the list
  then has exactly the thread's lifetime, is freed in the epilogue (§6.4),
  and needs no lock (owning-thread-only invariant, 12 §2).
- Push: doubling `realloc`; `fn` stored raw (PAC-stripped at drain time by
  the classifier, §7). Allocation failure: `fprintf` + `exit(126)` — same
  loud-fatal convention as `add_region` exhaustion; guest call sites
  ignore the return value (probe §2.1.1 tail-calls and discards it).
- **Never forward to the host, ever** (40 §7.2): host registration stores
  a guest arm64 `fn` in the host registry and executes arm64 bytes as
  x86_64 at host-thread exit. The intercept must precede generic
  forwarding, alongside the `_tlv_bootstrap` row.
- `__cxa_finalize(dso)` does **not** touch this list (thread destructors
  are thread-scoped; `dso` filtering belongs to a future `dlclose`
  feature). Storing `dso` now keeps that future filterable and makes
  trace output able to name the owning image.

## 6. Drain points and ordering

### 6.1 The sequencer (one function owns both thread-exit drains)

```c
static void tl_drain_thread_exit(ThreadCtx *ctx);   /* NEW, §6.2/6.3 callers */
```

```c
/* body (sketch): */
if (!ctx || ctx->tlv_exit_state != 0) return;        /* re-entrancy guard */
ctx->tlv_exit_state = 1;
for (int round = 0; round < 4; round++) {
    drain_tlv_dtors(ctx);          /* §7: pop-then-run until empty        */
    tl_drain_thread_keys(ctx);     /* 12 §5.5 (own 4-pass cap, key_state)  */
    if (ctx->n_tlv_dtors == 0) break;   /* a key dtor registered TLV dtors */
    /* else: loop — they were registered too late for this round's TLV pass */
}
ctx->tlv_exit_state = 2;
```

Order inside a round is fixed: **TLV destructors before pthread-key
destructors** (11 §5.5 teardown order). Justification: blocks stay mapped
through both (§6.4), so either order is memory-safe; TLV-first means a
thread_local object's destructor still sees its pthread-key values
(`getspecific` unstale, keys not yet cleared), and a key destructor may
still read thread_locals (blocks alive). The round loop exists because
the converse registration — a key destructor calling
`__tlv_atexit` — must not strand a freshly registered TLV destructor on a
dying thread; 4 rounds bound the alternation (a pathological
TLV↔key ping-pong warns once under `TL_TRACE_IMPORTS` and proceeds, same
bounded-loud style as 12 §5.5). A later **process** drain on the main
thread is sequenced by §6.3, not inside this function.

### 6.2 Secondary guest threads: the `guest_thread_entry` epilogue

Reorder/extend the existing epilogue (current order in
`guest_thread_entry`: `run_interp`, `drain_tlv_dtors()`, detached
bookkeeping, `munmap(stack)`, free-if-detached — placement already
correct, contents replaced):

```c
(void)run_interp();
ctx->retval = cpu.x[0];            /* capture FIRST (12 §5.4.3)          */
tl_drain_thread_exit(ctx);         /* REPLACES bare drain_tlv_dtors()    */
tl_self_ctx = NULL;
/* existing: detached bookkeeping under g_threads_lock, munmap(stk),
 * free(ctx) if detached, return (void *)ctx->retval;                     */
```

- **All paths converge here.** Normal return-to-sentinel (`x30=0`) and
  `pthread_exit` alike: 12 §5.2 rewrites the `pthread_exit` intercept to
  store `retval` and set `pc=0` (depth-0 secondary), so G7's bypass
  disappears and this epilogue is the single drain site. Until that
  rewrite lands, `pthread_exit` threads leak their TLV destructors — the
  two changes must land together (§8).
- **Join ordering:** the host thread returns from `guest_thread_entry`
  only after the drain, so a guest `pthread_join` cannot observe
  completion before destructors have run (12 §5.1, same for TLV).
- **Destructors run on the handler stack** (`run_guest_fn2`, §4.3), not
  the dying guest stack; the guest stack nonetheless stays mapped until
  after the drain (current `munmap` placement) so a destructor touching a
  stack-derived pointer behaves as natively (12 §5.1).
- **Detached threads** drain on their own thread before
  `thread_map_remove_locked`/`free(ctx)`; `free(ctx)` happens only after
  `tlv_exit_state==2`, i.e. after its blocks/dtor array are freed (§6.4).

### 6.3 Main thread: return-from-`main` and libc `exit()`

Two sites, one sequencer each around the process list:

| Site | Sequence (normative) |
|---|---|
| Return from `main` (`run_mode` tail, current `drain_atexit_filtered(0); drain_tlv_dtors();`) | `drain_atexit_filtered(0)` → `tl_drain_thread_exit(&g_main_ctx)` → *(if global list non-empty again) `drain_atexit_filtered(0)` once more* → return guest exit code (host runtime flushes) |
| libc `exit(status)` intercept (either thread) | `tl_exit_in_progress` guard set → `drain_atexit_filtered(0)` → `tl_drain_thread_exit(tl_cur_ctx())` → second `drain_atexit_filtered(0)` if re-armed → `fflush(NULL)` → `_exit(status)` |

- Rationale: process handlers first (they include global C++ objects
  whose destructors may still legitimately touch main-thread TLS — blocks
  alive throughout), thread destructors second, keys last (12 §5.3's
  atexit→keys order, with TLV inserted between, §6.1). The
  once-more atexit pass covers a TLV/key destructor that registers a
  process handler during the drain; bounded to one extra pass, then flush
  (handlers registered during *that* pass are abandoned with the process,
  as in 40 §7.3's undefined-behaviour reading).
- **`exit()` from a secondary thread** is process termination: drain the
  *calling* thread's TLV+keys, abandon other threads' (12 §5.3). Main's
  TLV list likewise does not run unless main itself called `exit`.
- **Re-entry:** `exit()` called from inside any drain (atexit handler,
  TLV dtor, key dtor) sees `tl_exit_in_progress` (or
  `tlv_exit_state!=0` on that ctx) and goes straight to `fflush`+`_exit`
  without re-draining — pop-then-run (§7) makes the lists consistent, but
  re-entering the sequencer would invert the pinned order. A
  `pthread_exit` from inside a destructor is *not* this case: depth>0
  unwinds only the innermost `run_interp` (12 §5.2), drain continues.
- **No-drain exits, pinned:** `_exit`/`_Exit` (current intercept correct),
  `abort()`, and raw `svc` SYS_exit run neither list (40 §7.3, 12 §5.3).
  §9.6(c) asserts the `_exit` absence so a future "helpfully drain
  everywhere" refactor fails a test.

### 6.4 Teardown after draining (secondary epilogue; main at process end may skip)

After `tl_drain_thread_exit` returns (`tlv_exit_state==2`):

1. For each image with a block: `remove_region_range(blk, blk+alloc_len)`
   then `free(blk)`; `free(tlv_blocks)`, `free(tlv_state)`. (Stale regions
   would fake-validity for reused heap VAs in `in_regions` — the exact
   hazard of 11 §5.5.3; `remove_region_range` exists today.)
2. `free(tlv_dtors)` (stack is empty; capacity may remain), `free(key_vals)`
   per 12, TCB page: `remove_region_range` + free (11 §5.4/§5.5.3).
3. Only then `munmap` the guest stack and free a detached `ctx` (§6.2).

On the main thread these frees are optional (process is exiting; leaking
at `_exit` is invisible) but harmless to run uniformly — except the
process must not free blocks *before* the §6.3 once-more atexit pass,
whose handlers may touch main TLS. The uniform rule "free only after all
drains at this exit" satisfies both.

## 7. Drain semantics: reentrancy, classification, pathological cases

```c
static void drain_tlv_dtors(ThreadCtx *ctx){
    while (ctx->n_tlv_dtors > 0) {
        TlvDtor d = ctx->tlv_dtors[--ctx->n_tlv_dtors];  /* pop BEFORE call */
        tl_call_destructor(d.fn, d.arg);   /* 12 §6 classifier, shared hook */
    }
}
```

1. **Pop-then-run, LIFO.** Registration order reversed at drain (probe
   order A,B registered → B runs first). A destructor registering a new
   TLV destructor appends to the stack and is popped next — pinned order
   B, C, A for B-registers-C (§9.4). This is the libc++abi/dyld
   `while(list) pop` shape; the drain is intentionally **unbounded**
   within a round. (11 §5.5's "cap 4 passes" is *not* carried over: that
   cap is POSIX's key-destructor re-serve rule, 12 §5.5 — TLV lists have
   no passes, and a self-re-registering destructor loops natively too.
   §6.1's 4-*round* bound applies only to the TLV↔key alternation.)
2. **Fn classification reuses 12 §6 verbatim** (`tl_call_destructor`):
   guest-region VA → `run_guest_handler`; known host import (e.g.
   `__tlv_atexit(free, p)`) → native host call; anything else → loud
   skip naming fn/arg and continue draining. Calling an unclassified word
   is the original crash (11 §3.4) and remains forbidden. Tag the
   diagnostic with which list (TLV vs key) for bisects.
3. **Destructor may freely call** guest code that registers more TLV
   dtors, `pthread_key_create/setspecific/delete`, `pthread_create`+`join`
   a short worker (fresh ctx, own lists — no interference), or
   `pthread_exit` (nested-unwind only, §6.3). It must not be run with any
   tl lock held: the drain holds none (`tlv_dtors` is owning-thread-only;
   key snapshots are per-call, 12 §5.5).
4. **Faulting destructor:** pre-existing loud guest-PC-labelled exit
   (139-class) during the nested `run_interp`; the thread does not
   silently continue half-drained (§9.10 pins). `TL_MAX_STEPS` resets per
   `run_guest_fn2` invocation, so each destructor gets a fresh budget —
   accepted divergence, identical for atexit/key drains (12 §5.4.5).
5. **Registrations after drain:** a registration arriving when
   `tlv_exit_state==2` on the dying thread can only come from a key
   destructor running in a *later* §6.1 round — handled by the round loop.
   After state 2 with no sequencer active, registration is impossible on
   a live guest thread; if it somehow occurs (foreign host thread calling
   guest code, future entry paths), `tl_cur_ctx()` fallback/`NULL` rules
   of §5.2 apply (loud `126` on `NULL`, never an orphan list).

## 8. Work list (ordered; all in `src/tl.c` + two constants in `src/macho.h`)

Prerequisite owned by 12: `tl_self_ctx`/`g_main_ctx`/`tl_nested_depth`,
`tl_call_destructor`, `tl_drain_thread_keys`, `pthread_exit` rewrite
(12 §9 items 1–4). This doc's items assume those names exist.

| ID | Change | Fixes |
|---|---|---|
| T1 | `scan_tlv_image`: type-based matching (`0x11/0x12/0x13/0x15`, constants added); `block_size = data+bss`; owned `templ`/`init_funcs` copies; validate+`strip_pac` init entries at load (bad → `126`); no `id` consumed by TLS-less images | G1, G4 |
| T2 | `tl_tlv_bootstrap_impl` → §4.2: read+validate `offset`, return `blk+off`, page-rounded alloc + `add_region`, publish-before-init state machine, **`x0=blk` init loop in stored order** | G1–G3 |
| T3 | Move `tlv_blocks`/`tls_tlv_dtors` into `ThreadCtx` (+`g_main_ctx` slots); bootstrap/registration resolve via `tl_cur_ctx()`; `NULL` ctx → loud `126` | G5 |
| T4 | Registration intercept: store `{fn,arg,dso}` (stop dropping `x2`); keep both-spellings match; OOM → loud `126` | §5 |
| T5 | `tl_drain_thread_exit` sequencer (§6.1) + `drain_tlv_dtors(ctx)` pop-then-run via `tl_call_destructor` (§7); replace bare `drain_tlv_dtors()` call sites | §6–§7 |
| T6 | Epilogues: `guest_thread_entry` — capture retval → sequencer → clear `tl_self_ctx` → existing bookkeeping; `run_mode` tail — atexit → sequencer → atexit-again-if-rearmed | §6.2, §6.3 |
| T7 | `exit()` intercept: full §6.3 sequence with `tl_exit_in_progress` guard (today: atexit only → `_exit`) | G6 |
| T8 | Teardown frees (§6.4): per-block `remove_region_range`+`free` after drains, then dtor-array/`key_vals`/TCB frees; secondary epilogue ordering already places `munmap(stack)` after | G3 |
| T9 | Trace (under `TL_TRACE_IMPORTS`, thread-tagged when >1 guest thread per 42/WK7): first bootstrap per (thread,image) with block VA + `n_inits`; registration count at drain; round-exhaustion warning | §4.2, §6.1 |

Deliberately **not** in this list: any change to descriptor binding or
`TPIDR_EL0` (11), key numbers/generations (12), the process atexit table
(40), lazy-guard guest machinery (`$tlv$init`/`___tls_guard` stays guest
code; tl's only duty is a stable, correctly-offset block), fork/`dlopen`
registration hooks (scan function must merely be *callable* then — 11 §7.6).

## 9. Tests (arm64 guests under `make test`, `TL_TRACE_IMPORTS=1`)

Each guest prints tagged lines / returns exact codes; assert counts and
order, not just "no crash" — the historical failures are deferred
(11 §3.1) or silent-aliasing (11 §3.2, G2).

1. **POD+bss+dynamic, offsets (G1/G2):** the §2.1 probe shape extended —
   `pod=7` (data), `zero` (bss), dynamic `C{v=42}`; main asserts/prints
   `7,0,42` and returns `49`. Today: all variables alias one 4-byte block.
2. **`__thread_init` once-per-thread (hand-written image):** asm
   `.section __DATA,__thread_init` entry that (a) records `x0` into a
   guest global, (b) stores a marker at `[x0+off_of_var]`, (c) increments
   a global counter. Touch the var from main + 2 workers. Assert:
   counter `==3`; each thread's var reads its own marker (isolation);
   recorded `x0` == bootstrap result for the offset-0 variable (pins §4.3);
   trace shows no `import __tlv_bootstrap -> host` line.
3. **Reentrant init:** an init function (same hand-written image) that
   touches another `thread_local` of the same image and one defined in a
   dep dylib. Assert no deadlock, init loop not re-run, values correct on
   main and a worker (depth-first order in trace).
4. **TLV LIFO + register-during-drain:** worker-thread `thread_local`s
   A,B with destructors recording tags into a guest array; B's dtor
   registers C (a function-local thread_local touched first inside B's
   dtor is the natural trigger). Assert exact drain order `B,C,A`, all
   before `pthread_join` returns (join-ordering, §6.2).
5. **`pthread_exit` path (G7):** worker touches a dynamic thread_local
   (dtor increments a guest atomic counter), then `pthread_exit(7)`.
   Assert join yields `7`, counter `==1` already at join return, clean
   process exit. (Fails today: host `pthread_exit` bypasses the drain.)
6. **Main exits:** dynamic thread_local dtor counter on main via
   (a) return from `main`, (b) `exit(3)` — assert dtor ran exactly once,
   after a registered process `atexit` handler, exit code `3` preserved
   (b) fails today per G6; (c) `_exit(3)` — assert dtor did **not** run.
7. **Key↔TLV order (§6.1):** main sets a pthread-key value whose dtor
   reads a thread_local (must read the live value — blocks alive), and a
   TLV dtor that calls `pthread_getspecific` (must still see the value —
   keys drain second). Assert both values correct; pin TLV→keys.
8. **Cross-image + churn (42/W0 shape):** dynamic thread_local defined in
   a dep dylib, used by main and by 20 sequential workers; dtor counter
   `==21`, init counter `==21`, no crash, no lingering region growth in
   trace (T8 frees). Also covers §3 post-bind template snapshot (pointer
   template initializer `thread_local void *p = &global;` reads back the
   slid address on a worker).
9. **Host-import + unknown fn (§7.2):** `__tlv_atexit(free, guest_malloc_p)`
   on a worker → no crash, allocation reusable; garbage fn word → loud
   skip diagnostic, drain continues with remaining destructors, exit 0.
10. **Crashing destructor:** null-deref inside a TLV dtor on a worker →
    exit `139` with guest PC labelled, no hang (12 §5.4.4 pre-existing
    nested-fault behaviour, pinned here for the TLV list).
11. **Zero-init images:** pure-POD `thread_local` guest (no `__thread_init`,
    no `__tlv_atexit`) across 4 threads — regression that §4's common path
    (alloc/copy/publish, empty loop) and §6's empty drains are no-ops.
12. **Forbidden-call audit:** `TL_TRACE_IMPORTS=1` full run shows
    `_tlv_bootstrap`, `__tlv_atexit`, `__cxa_thread_atexit` intercepted
    (never a `-> host` line), and `grep` shows no host call site registering
    a guest fn with host `__cxa_thread_atexit`/`__tlv_atexit` (40 §7.2).

## 10. Risks / fixture-checks

1. **`__thread_init` `x0` convention (§4.3):** pinned by §9.2 for tl's own
   convention; native-dyld comparison needs an Apple-Silicon oracle.
   Mitigated by publish-first (descriptor-driven inits are
   convention-independent). Revisit only if a corpus image with a `0x15`
   section disagrees.
2. **Producers of `0x15` sections are unknown in the current corpus**
   (clang 17 emits none, §2.1.1). If node/absl/V8 images all parse with
   `n_inits==0`, §4's loop is dead-but-harmless insurance — keep it: the
   cost is one integer compare per first-touch.
3. **TLV→keys order (§6.1)** is tl-pinned, not verified against Darwin
   (which interleaves via dyld's own pthread-key cleanup). Observable only
   when a key dtor and a TLV dtor inspect each other's state; §9.7 pins
   tl's order so a future Darwin probe that contradicts it is a one-line
   swap in §6.1 (blocks-alive invariant makes either order safe).
4. **Fork:** a `fork()` (host-call passthrough today) copies the calling
   thread's ctx; child's `tlv_blocks`/dtor list point at COW blocks whose
   sibling threads no longer exist. Acceptable MVP divergence (11 §7.5,
   12 §7) — documented, no `pthread_atfork` hook here.
5. **Region churn:** T2/T8 add+remove two regions per (thread,image);
   with `MAX_REGIONS=65536` and 42/W5-style churn this is sustainable
   *because* T8 removes. Skipping T8 while landing T2 reintroduces
   exhaustion — they land together.
6. **Exceptions from init/dtor guest code** are fatal until guest EH
   exists (40 §6.3) — same limitation as constructors/`atexit` handlers,
   no TLS-specific handling proposed.
7. **Late `dlopen`** images need §3 registration callable at that moment
   (11 §7.6); §4's per-image state arrays grow on demand (`ensure_tls_arrays`)
   so a late image `id` beyond a thread's current capacity is handled —
   but a thread that already drained (`tlv_exit_state==2`) cannot exist
   when a later dlopen registers, by construction of the epilogue.

## References

- `agents-node/11-tls.md` §1.1–1.3 (sections/descriptors/bootstrap
  contract), §3.1–3.4 (passthrough failures), §4 (invariants 2–4), §5.1
  (registration), §5.3 (bootstrap), §5.4 (TCB), §5.5 (intercepts +
  teardown), §5.6 (`TPIDR_EL0`), §7–§8 (risks/fixtures).
- `agents-node/12-pthread-keys.md` §2 (`ThreadCtx` extension), §5.1–5.3
  (epilogue, `pthread_exit` rewrite, main drains), §5.4 (`tl_self_ctx`,
  nested depth, retval capture, handler stack), §5.5 (key drain),
  §6 (`tl_call_destructor` classifier), §7 (namespace separation).
- `agents-app/40-cpp-initializers.md` §1 (section-type discipline),
  §6.2 (entry validation), §7.2–7.4 (host-registration crash class,
  process list, deferred `__cxa_thread_atexit`).
- `agents-next/42-worker-threads.md` §5.2/W0 (TLS drain under worker
  churn; `tl_self_ctx` as the O(1) home).
- SDK `mach-o/loader.h`: section types `0x11`–`0x16` (ll. 546–558),
  `struct tlv_descriptor` (l. 1656).
- Probe §2.1: clang 17.0.0 `-target arm64-apple-macosx13.0`, `otool -l` +
  `llvm-objdump -d` on the linked probe (no `__thread_init`; guard +
  `__tlv_atexit` tail-call; offsets 0/4/8/12, block `0x10`).
- `src/tl.c` (by name): `scan_tlv_image`, `tl_tlv_bootstrap_impl`/
  `tl_tlv_bootstrap_host`, `run_guest_fn2`, `drain_tlv_dtors`,
  `drain_atexit_filtered`, `guest_thread_entry`, `host_call_dispatch`
  (`_tlv_bootstrap` / `__tlv_atexit` / `exit` / `pthread_exit` rows),
  `run_mode` epilogue; `src/macho.h` section-type constants.
