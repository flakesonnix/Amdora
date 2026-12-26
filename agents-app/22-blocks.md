# 22 — Blocks: guest `_NSConcrete*Block` → host trampolines

Status: **Design, not implemented.** Current code has no block support:
`README.md` lists "GCD/libdispatch blocks" under *not yet*, and
`src/tl.c:host_call_dispatch()` blind-forwards every import it does not
special-case. This document designs the missing piece and the
prerequisite refactor it forces. It creates no code; proposed files are
listed in §12.

Direction reminder (the actual repo, cf. `README.md`): the **guest is
arm64 Mach-O**, the **host is x86_64 Intel macOS**, guest code is
*interpreted* (`run_interp()`, `_Thread_local Cpu cpu`), and host calls
go guest→host through `host_call_dispatch()` → `tl_host_call[_fp]()`.
Everything below is written for that direction. Where older design
docs were written for the opposite direction (e.g. `agents/17` §3.2),
the block problem is symmetric and the conclusions carry over.

---

## 1. TL;DR / decision

1. A guest block is a **data struct whose `invoke` field is a guest
   arm64 function pointer** (`__<fn>_block_invoke`), plus inline
   captures. No host code can call it directly: executing arm64 bytes
   as x86_64 crashes. Blind-forwarding a guest block pointer to any
   host API is therefore always wrong, and blind-forwarding the guest
   `_Block_copy`/`_Block_release` imports to the host BlocksRuntime is
   actively corrupting (§4.2).
2. Guest→guest block calls need **nothing**: the interpreter already
   executes `blr invoke` natively in guest code.
3. Guest→host block calls get a **trampoline pair**, one per crossing:
   - *Guest side:* materialize a guest **heap** block by emulating
     `_Block_copy` (run the guest copy helper in the interpreter,
     move `__block` variables, retain nested blocks). A stack block
     may die before an async host call fires; a heap block cannot.
   - *Host side:* copy the block struct into host memory, replace
     `isa` with the host `&_NSConcreteMallocBlock`, point `invoke`
     at a **host stub**, and point the descriptor at a host-owned
     clone whose copy/dispose helpers are host stubs. The host API
     only ever sees a well-formed x86_64 heap block.
   - *The stub*, when the host calls it (any thread, any time),
     marshals host SysV arguments to guest AAPCS64 per a per-API
     signature record, points a guest CPU at the *original guest
     heap block's* `invoke` with `x30 = sentinel`, and **runs the
     interpreter** until the guest `ret` hits the sentinel.
4. Host APIs that take blocks must be **catalogued and intercepted**
   in `host_call_dispatch()` (tier W in `agents/08`), never blind
   trampolined (tier T). An uncatalogued API receiving a
   block-shaped argument fails loudly (§9.3), it does not crash
   inside libdispatch.
5. Where a `dispatch_*_f` sibling exists, prefer it: the same
   `TlGuestBlockRef` registry is carried as the `_f` context pointer
   and no fake host block is needed at all (§9.2). The general
   fake-block trampoline is still required for block-only APIs
   (animations, completion handlers, enumeration — mostly v2/ObjC,
   §9.4).

---

## 2. Why the obvious shortcuts fail

| Shortcut | What actually happens |
|---|---|
| Pass guest block ptr to host `dispatch_async` | Host `_Block_copy`s it (reads guest descriptor — readable, identity-mapped memory works that far), then a worker calls guest arm64 `invoke` as x86_64 → garbage execution / SIGILL. The copy helper, if invoked, is also guest code called as x86_64. |
| Blind-forward guest `_Block_copy` import to host runtime | Same as above, plus the host runtime writes host `isa`/refcount encoding into the guest block and may call the guest copy helper natively. Silent heap corruption, not a clean crash. |
| Replace only `invoke`, keep guest `isa`/descriptor | Host `_Block_release` checks `isa`/`flags` against *host* runtime globals and calls `descriptor->dispose` (guest code) natively. Descriptor must be a host clone (§6). |
| Point the stub at the guest *stack* block | `dispatch_async` returns immediately; the creating frame unwinds; the stub later interprets captures from a dead stack slot. Wrong results that look plausible. Hence guest heap materialization (§5) is not optional for async APIs. |
| Run the guest copy helper natively from C | It is arm64 code. It must run in the interpreter like any other guest function (§5.2, §7). |
| Marshal captures field-by-field | Impossible in general: capture layout is compiler-private per literal (only offsets in `invoke`/copy helper know it). The design never interprets captures — it copies bytes and lets guest code interpret them. This is the same "blind forwarding" philosophy as `agents/07` §6, applied to memory instead of registers. |

One asymmetry makes this tractable: guest memory is currently
**identity-mapped in the host process** (`tl.c` `mmap`s segments at
slid VAs, stacks and host-`malloc` results are host VAs handed to the
guest). A guest pointer *is* a dereferenceable host pointer today.
§10.3 states what breaks if a future out-of-process/guest-arena mode
removes that; the trampoline design is written so only the
copy-in/copy-out step changes then.

---

## 3. Block ABI primer (what the guest compiler emits)

Verified against clang 17 output for `-fblocks -target
{x86_64,arm64}-apple-macosx13.0` (same layout both slices; only the
*code* at `invoke` and the calling convention differ). Runtime-private
constants below (`BLOCK_*`, `BLOCK_FIELD_*`) are from compiler-rt
`Block_private.h`; they must be copied into our header at
implementation time and pinned by the §11 fixtures, not re-derived.

### 3.1 Block struct (header + captures)

```c
struct TlGuestBlockLayout {          /* __block_impl + descriptor ptr */
    void *isa;                       /* &_NSConcrete*Block (see 3.4)  */
    int   flags;                     /* §3.2                          */
    int   reserved;
    void *invoke;                    /* guest pc: __*_block_invoke, or host stub in a mirror */
    void *descriptor;                /* struct TlBlockDescriptor, offset 24 */
    /* captures follow at offset 32, layout private to the literal */
};
```

Stack literal stores (x86_64 clang, offsets from block base):
`isa@0, flags@8, reserved@12, invoke@16, descriptor@24`, first
capture `@32`. A `void(^)(int)` block capturing an `int` and a
`__block int` has descriptor size 44.

Calling convention: `invoke(block, arg1, …)` — the block pointer is
the implicit first argument (`x0`/`rdi`), captures are read by the
invoke body relative to it. Guest→guest this is just a normal call.

### 3.2 Flags (word at +8)

| Bit | Name | Meaning |
|---|---|---|
| 0..16 | `BLOCK_REFCOUNT_MASK 0xfffe` | refcount stored shifted: value `flags & 0xfffe`, refcount ≈ that /2; bit 0 is `BLOCK_READONLY`. Increment = `+= 2`. |
| 24 | `BLOCK_NEEDS_FREE` | heap block; `_Block_release` frees at refcount 0 (after dispose helper). |
| 25 | `BLOCK_HAS_COPY_DISPOSE` | descriptor has copy/dispose helpers (offset 16/24 in descriptor). |
| 26 | `BLOCK_HAS_CTOR` | ctor present (rare, C++-ish literals); **v1: reject loudly** (§13). |
| 28 | `BLOCK_IS_GLOBAL` | `isa == &_NSConcreteGlobalBlock`, no captures to copy, never freed. Verified: global literal flags `0x50000000`. |
| 29 | `BLOCK_HAS_STRET` | large-struct return; invoke takes hidden result pointer (x8 on AAPCS, first SysV arg on x86_64 — §7.4). |
| 30 | `BLOCK_HAS_SIGNATURE` | descriptor has a signature string (§3.3). Verified: stack literal flags `0x42000000` = bits 25+30. |

### 3.3 Descriptor

```c
struct TlBlockDescriptor {           /* in guest __DATA,__const */
    uint64_t reserved;               /* +0  */
    uint64_t size;                   /* +8  size of the BLOCK struct */
    void (*copy)(void *dst, const void *src);   /* +16 if HAS_COPY_DISPOSE */
    void (*dispose)(const void *block);         /* +24 if HAS_COPY_DISPOSE */
    const char *signature;           /* +32 with copy/dispose, else +16 */
};                                   /* clang also emits one trailing zero word; ignore it */
```

Signature strings are ObjC type encodings with the block itself as
`@?`, e.g. `"v12@?0i8"` = `void (block, int)`, `"v8@?0"` = `void
(block)`. This doc uses them only for *validation* (call-site
signature wins, §7.3); §13 notes the open question of signature-driven
generic marshaling.

`__block` variables are byref structs: first word is the
`__forwarding` pointer (points at the stack object while stack-bound,
redirected to the heap copy after a block copy), then flags/size,
optional copy/dispose helpers if the variable needs them, then the
variable. Guest code always dereferences through `forwarding`, which
is why moving a byref to the heap (in `_Block_object_assign`, §5.3)
is transparent — and why *our* host mirror must contain the same
forwarded pointer values the guest heap block has.

### 3.4 The `_NSConcrete*Block` globals

`_NSConcreteStackBlock`, `_NSConcreteMallocBlock`,
`_NSConcreteGlobalBlock`, `_NSConcreteAutoBlock`,
`_NSConcreteFinalizingBlock`, `_NSConcreteWeakBlockVariable` are
32-word runtime arrays (`Block.h`); only their *address* matters —
`isa` is compared by pointer equality, fields are never read. The
guest imports at least the first three as **data symbols**. §4.1
covers binding; §3.5 covers embedded runtimes.

### 3.5 Blocks whose runtime is embedded in the guest

Many binaries link the BlocksRuntime statically: `isa` values point
into the guest's own `__DATA`, `invoke`/descriptor are guest
addresses, and identity is structural, not "pointer equals an import
cell". Consequence used throughout this doc: **at a catalogued API
site we assume the argument is a block and validate it structurally
(§6.1)**; `isa` equality is only a hint and an unknown-API safety net
(§9.3), never the primary test.

---

## 4. Prerequisites in the loader / import layer

### 4.1 Binding `_NSConcrete*Block` data symbols

These must **not** be bound like functions (current
`resolve_symbol()` returns a host fn pointer for every import). Add a
loader data-symbol table (tier E, `agents/08`): for each
`_NSConcrete*` symbol, allocate a distinct 16-byte cell in a TL-owned
guest page, bind the guest relocation to the *cell address*, zero the
cell. Guest `isa` values are then guest addresses in a known set
`{stack_cell, malloc_cell, global_cell, …}` that §9.3's safety net
and `_Block_copy` emulation can classify — and the host runtime never
sees a guest `isa`, because mirrors get host `isa` (§6.2).

Symbols defined *inside* the guest (§3.5) are untouched; their cells
are discovered structurally.

### 4.2 Intercepting the BlocksRuntime imports — do this first

`_Block_copy`, `_Block_release`, `_Block_object_assign`,
`_Block_object_dispose` must be dispatch-table entries in
`host_call_dispatch()` (like `pthread_create` today), implemented as
guest-memory emulations (§5) that set `pc = x30` and return. Until
this lands, **any** guest binary importing them can corrupt memory
via blind forwarding (§2) — this is a correctness landmine
independent of GCD. `block_signature` helpers, if imported, resolve
to the guest descriptor string pointer (read-only passthrough) or
fail loudly; log which.

### 4.3 Interpreter must become nestable

Current `run_interp(void)` loops on the global `_Thread_local Cpu
cpu` until `pc == 0`. A block stub needs "run guest function F with
args A until it returns, then give control back", possibly nested
inside an outer interpreter run on the same host thread (sync APIs,
copy helpers). Required refactor (no semantics change):

```c
int tl_interp_run_until(TlCpu *cpu, uint64_t sentinel_pc);
    /* main-thread entry becomes tl_interp_run_until(&cpu, 0) */
```

with the sentinel check **first** in the loop (before
`import_name_for_pc` and before the `in_regions` fatal), a
`TL_BLOCK_SENTINEL` page `mmap`d `PROT_NONE` and deliberately *not*
registered in `g_regions`. Nested entry saves the whole `TlCpu`
struct (≈700 B: `x[31]`, `v[32][2]`, `sp/pc/flags`) on the host stack
and restores it wholesale on exit; result registers are copied out
before restore. `g_fault_jb`/`g_fault_armed` and host `errno` are
saved/restored the same way. Depth cap: `TL_BLOCK_MAX_DEPTH 16`,
loud fatal beyond it (copy-helper recursion on deeply nested blocks).

Prerequisite fix while there: `add_region()` never removes regions
(cap 256 in `tl.c`). Block worker threads allocate guest stacks
lazily (§7.2); without region removal/refcounting they exhaust the
table. Either remove-on-free or register one arena for all trampoline
stacks (§10.2).

---

## 5. Guest-side materialization: emulating `_Block_copy`

Goal: from any guest block pointer, produce a **stable guest heap
block** we own one reference to, with all copy side-effects done
(§5.3), or prove it is global. This is also exactly the semantics of
the guest-visible `_Block_copy` import.

### 5.1 Algorithm (`tl_guest_block_copy(guest_ptr) -> guest_heap_ptr`)

1. Validate (§6.1 reads): header + full `descriptor->size` inside
   registered guest regions; `invoke` (PAC-stripped) in an executable
   region; descriptor readable; size sane (≥32, ≤ region remainder,
   ≤ `TL_BLOCK_MAX_SIZE` 16 MiB — a guest-supplied size is untrusted
   input to two allocators).
2. `BLOCK_IS_GLOBAL` → return pointer unchanged, mark ref
   `is_global=1, copy_done=0`. Globals are immutable; no heap copy,
   no dispose, ever.
3. Already `BLOCK_NEEDS_FREE` → atomically increment the guest
   refcount word (`__atomic_fetch_add` on the flags word at +8,
   identity-mapped memory), return unchanged, `copy_done=1`
   (dispose pairing is the guest runtime's own `_Block_release`).
4. Stack (or auto/finalizing) block → allocate `size` bytes from the
   guest heap (today: host `malloc`, recorded in a guest-allocation
   side table so `free` pairing is explicit; a future guest arena
   swaps this one call, cf. `agents/08` malloc note), `memcpy` the
   struct, then:
   - write guest `&_NSConcreteMallocBlock` cell (§4.1) into `isa`,
     set `BLOCK_NEEDS_FREE`, clear refcount bits, set refcount 1;
   - if `BLOCK_HAS_COPY_DISPOSE`, **run the guest copy helper in the
     interpreter** (§5.2) with `x0=dst, x1=src` — it calls
     `_Block_object_assign` per non-trivial capture;
   - `copy_done=1`.
5. Return a new `TlGuestBlockRef { guest_block, hosts:0,
   is_global, copy_done }` (§6.3). The caller (host wrapper) owns
   this one guest reference until the last host mirror dies (§6.4).

### 5.2 Running a guest helper function

Copy/dispose helpers and `invoke` all use the one mechanism of §7:
setup `TlCpu` (save-if-nested), `x0…` per the helper's fixed
prototype, `x30 = TL_BLOCK_SENTINEL`, `sp` = current guest `sp`
minus a frame reserve (≥128 B red zone + outgoing args, 16-aligned —
never write into the suspended caller's frame, whose locals may
*be* the stack block being copied), `tl_interp_run_until()`.
Helpers return `void`; a helper that faults exits 139 with the usual
guest-PC diagnostic — there is no recoverable error channel, guest
runtime semantics have none either.

### 5.3 `_Block_object_assign` / `_Block_object_dispose` emulation

Called from guest copy/dispose helpers via the import intercept
(§4.2). Dispatch on `kind & BLOCK_FIELD_MASK` (runtime constants;
verified examples: scalar `__block` capture passes `8` = BYREF,
block capture passes `7` = BLOCK, strong object passes `3` =
OBJECT — pin all of these with fixtures before trusting):

| Kind | assign (copy helper) | dispose (dispose helper) |
|---|---|---|
| BYREF (8) | If the byref is stack-bound (`forwarding` points at itself in a guest stack region): allocate `byref->size` on guest heap, memcpy, set heap copy's `forwarding` to itself, **repoint the stack object's `forwarding` at the heap copy**, set heap `isa`-equivalent flags (needs-free) — i.e. move it. If already heap: increment its refcount. If the byref has copy/dispose helpers, run the guest byref copy helper nested with `(heap_byref, src_byref)` semantics per runtime. | If heap byref: run guest byref dispose helper if present (nested), decrement/free. If it still points at stack: no-op. |
| BLOCK (7) | `tl_guest_block_copy(nested)` recursively (§5.1 — recursion depth counts against `TL_BLOCK_MAX_DEPTH`). | `tl_guest_block_release(nested)` (§5.4). |
| OBJECT (3) | Pointer passthrough in v1 C scope. No retain: host/guest ObjC objects are split-brain (`agents/17` §3.2) and the v2 ObjC bridge owns retain semantics; a `__strong` capture in a v1 binary means the binary was already out of scope. Log under `TL_TRACE_IMPORTS`. | Passthrough, same reasoning. |
| WEAK / other | Loud fatal naming the block and kind. Never guess. | Loud fatal. |

### 5.4 `tl_guest_block_release` (guest pairing)

Mirror of §5.1 step 3/4: global → no-op. Heap → decrement refcount;
at 0, if `copy_done`, run the guest dispose helper nested (§5.2),
then free to the guest heap allocator and drop the side-table entry.
Stack → no-op (matches runtime: releasing a stack block does
nothing). This function is called from exactly two places: the
`_Block_release` import emulation, and host-mirror finalization
(§6.4) when the last host mirror dies. The pairing invariant —
**dispose runs iff copy ran, exactly once, on the heap block** — is
the central correctness property of the whole design; every fixture
in §11 asserts it via counters.

---

## 6. Host mirror construction

For each guest→host API call we build one host block the host API
can copy, release, store, and invoke without ever touching guest
code or guest pointers-to-code.

### 6.1 Structural validation (shared with §5.1)

`tl_guest_block_parse(ptr, &parsed)` fills
`{isa, flags, invoke, descriptor, size, copy, dispose, signature}`
using fault-safe probing reads (a `tl_mem_probe_read64` that
recovers via the existing `sigsetjmp` fault pad and returns *false*
instead of `exit(139)` — the current `rd_mem` is fatal-only and
cannot be used on untrusted guest pointers). Checks: alignment 8;
header and `size` bytes fully inside one registered region;
`descriptor` readable, its conditional fields present per flags;
`invoke`/helpers (PAC-stripped via existing `strip_pac`) inside
executable guest regions; signature (if flagged) a bounded readable
C string (≤4 KiB, inside its region). Any failure at a *catalogued*
API site is a loud fatal with the API name — the guest passed us
garbage, and continuing would crash inside host code with no guest
PC in the report.

### 6.2 Building the mirror

1. **Temp stack-shaped host block.** `malloc(size)`, `memcpy` from
   the guest heap block (§5 — never from a maybe-dead stack block),
   then overwrite: `isa = host &_NSConcreteStackBlock` (address
   resolved once from host libSystem), flags = guest flags with
   `NEEDS_FREE|IS_GLOBAL|REFCOUNT_MASK` cleared and
   `HAS_COPY_DISPOSE` **set** (host descriptor supplies stubs, §6.2.2),
   `invoke = tl_block_invoke_stub` (§7.1), `descriptor = host clone`.
2. **Host descriptor clone** (cached per guest descriptor address —
   descriptors are per-literal templates shared by all instances;
   the cache is process-lifetime, values are immutable):
   `reserved=0, size=guest size, copy=tl_block_copy_stub,
   dispose=tl_block_dispose_stub, signature=strdup(guest signature)`
   (or NULL with `HAS_SIGNATURE` cleared in the temp flags if the
   guest had none). The clone is what host `_Block_copy` reads
   `size` from and what `_Block_release` calls for dispose; the
   guest descriptor address must never appear in a host block.
3. **Normalize via the host runtime:** register the temp address in
   the §6.3 table, call host `_Block_copy(temp)`. The runtime
   mallocs, memcpys, and calls `tl_block_copy_stub(dst, src)` —
   which registers `dst` as another mirror of the same
   `TlGuestBlockRef` (`hosts++`, §6.3) and does **not** rerun any
   guest copy helper (already done in §5; rerunning would double-move
   byrefs and double-retain). Free the temp, unregister it
   (`hosts--`). Result: a genuine host heap block, refcount 1 owned
   by the wrapper, encoding produced by the runtime itself — we
   never hand-forge refcount bits. (`_Block_copy` on our temp cannot
   take its global fast-path: we cleared `IS_GLOBAL` even for guest
   globals, whose mirror is intentionally a private heap block;
   the guest global itself is never freed, §5.1 step 2.)
4. Store the call-site signature (§7.3) in the mirror's registry
   entry — signatures belong to the *API*, not the block; the same
   guest block passed to two APIs must have two mirrors with two
   signature records.

### 6.3 Registry

```c
typedef struct TlGuestBlockRef {     /* one per guest heap/global block we own */
    uint64_t guest_block;            /* NEVER the host mirror address */
    uint64_t guest_invoke, guest_desc;
    int is_global, copy_done;        /* dispose pairing, §5.4 */
    _Atomic int hosts;               /* live host mirrors */
    int disposed;
} TlGuestBlockRef;

typedef struct TlHostBlock {         /* one per host mirror address */
    void *host_block;
    TlGuestBlockRef *guest;
    const TlBlockSig *sig;           /* §7.3, per-API */
} TlHostBlock;
/* hash table host_block -> TlHostBlock*, one mutex; lookup+pin only,
   never held across tl_interp_run_until() (§10.1) */
```

### 6.4 Finalization (host `dispose` stub)

`tl_block_dispose_stub(host_block)` is called by host
`_Block_release` when the mirror's refcount hits 0, *before* the
runtime frees the mirror. It: looks up and unregisters the entry
(pin, unlock), `hosts--`; if `hosts == 0`, finalize the
`TlGuestBlockRef`: `tl_guest_block_release(guest_block)` (§5.4 —
runs guest dispose helper nested, frees guest heap block unless
global), free the ref. It must not call host `_Block_release`
recursively, and must not free the mirror itself (runtime does).
Wrapper protocol (§8): the intercepting wrapper holds the initial
refcount-1 and calls host `_Block_release(mirror)` **after** the
host API returns; APIs obeying the block contract copy before
retaining and release only their own copy, so the wrapper's release
is the last one unless the API still holds its copy async — in
which case finalization simply happens later, on the worker thread
that releases it. An API that releases the caller's block itself
violates the contract every block API lives by; such an API would
double-release here, which is why §9's catalog is audited per
framework header rather than assumed.

---

## 7. The host invoke stub: interpreting guest code from host threads

### 7.1 Entry stub (x86_64 SysV assembly, `src/block_stub.s`)

One generic stub for all signatures (the mirror's `invoke`):

```c
typedef struct TlBlockCallFrame {
    uint64_t gp[6];            /* rdi..r9 on entry; gp[0] is the host block */
    uint64_t xmm[8][2];        /* xmm0..7, low halves used for f64 */
    uint64_t stack[16];        /* first 16 stack-arg slots ([rsp+8] at entry) */
    uint64_t al;               /* variadic FP register count — captured, rejected (§7.4) */
} TlBlockCallFrame;
```

Assembly: save callee-saved regs it uses, `rsp` 16-align for the C
call, copy registers + 128 B of stack args into a frame, call
`tl_block_invoke_c(frame, &result)`, load `rax`/`xmm0` from the
result, `ret`. A C-only stub per signature was rejected: the
prototype is erased at the `invoke` call site in host code, and a
wrong-prototype C callee silently drops args in registers it doesn't
declare. Capturing everything makes the stub signature-agnostic;
interpretation happens in C where the signature record lives.

### 7.2 Obtaining a guest execution context

The stub runs on whatever host thread the API uses: a libdispatch
worker (foreign — no `TlCpu`), the calling guest thread itself
(sync APIs whose host code invokes inline), or the host main thread
(runloop-driven completions). Two cases, keyed by a `_Thread_local
TlExecCtx *tl_current_exec`:

- **Nested (same thread already interpreting):** save `*cpu`
  wholesale (§4.3), set up the block call in it, run, restore.
  This is the `dispatch_sync` / enumeration / copy-helper case and
  the recursion that makes `TL_BLOCK_MAX_DEPTH` necessary.
- **Foreign thread:** lazily allocate a per-thread pool context —
  reuse the `guest_thread_entry` pattern from `tl.c`: `mmap` an
  8 MiB guest stack + guard page, `add_region`, zeroed `TlCpu`,
  `sp` = aligned top. Cached in host TLS, reused sequentially,
  never touched concurrently (one host thread = one context).
  Pool memory is process-lifetime (worker threads come and go;
  freeing stacks under a dying thread is a v2 concern — log pool
  growth under `TL_TRACE_IMPORTS` until §4.3's region fix lands).

### 7.3 Marshaling per signature record

```c
typedef enum { TL_BRET_VOID, TL_BRET_INT, TL_BRET_PTR, TL_BRET_FP, TL_BRET_SRET } TlBlockRetKind;
typedef struct TlBlockSig {
    const char *api;                 /* "dispatch_apply" — diagnostics */
    uint8_t nargs;                   /* excluding the block itself */
    uint8_t arg_kind[8];             /* TL_BARG_INT/PTR/FP64/FP32/OUT_BOOL (§8) */
    uint8_t nstack;                  /* stack slots beyond r9/x7 */
    TlBlockRetKind ret;
} TlBlockSig;
```

Setup for the nested run (`x0` is always the **guest** block):

| Host (SysV) | Guest (AAPCS64) | Notes |
|---|---|---|
| `rdi` = host mirror | `x0` = guest heap block ptr | Captures are read from the guest block; the mirror is only host-side identity. |
| `rsi,rdx,rcx,r8,r9` (+ stack slots) | `x1..x7` (+ guest `[sp]` slots) | Integer/pointer args verbatim — identity-mapped memory (§2). FP→`v0…` per kind (FP64 kinds map `xmm0` low qword). |
| hidden sret in `rdi` (stret only) | `x8` = guest stack result buffer | §7.4. |
| — | `x29 = 0`, `x30 = TL_BLOCK_SENTINEL`, `sp` 16-aligned minus frame reserve, all other regs 0 | `NZCV` zeroed so behavior is deterministic. |

Return: run until `pc == sentinel`; take `x0`→`rax`, `v0`→`xmm0`
(per `ret` kind), or copy the sret buffer guest→host (§7.4); restore
the saved/none context; restore host `errno` to its entry value
(guest `errno` lives in the guest cell via the `__error` emulation —
host errno across the stub is translator scratch, same rule as
`agents/07` §6.3). If the guest body calls `exit()`, the process
exits inside the nested run and never returns — identical to guest
`exit()` from interpreted code today; libdispatch does not care.

Validation: if the guest descriptor has a signature string and it
disagrees with the call-site record at the return/argument-count
level (cheap parse: first type char + `@?` position + total size
field — full type decode is §13), fail loudly at *wrap* time, not
mid-invoke on a worker thread. Call-site record wins ties; most
guest blocks compiled for GCD carry no signature at all in C
(only ObjC++ literals reliably do).

### 7.4 Rejected shapes (v1, loud)

- **Variadic blocks** (`al != 0` or signature `...`): no reliable
  register/stack split without a typed prototype. Fatal at wrap.
- **Struct-by-value arguments / `BLOCK_HAS_STRET` returns**, except
  sret-with-known-size from a catalogued signature: ABI
  classification (SysV vs AAPCS register pairing) is exactly the
  deferred work in `agents/07` §7. Catalogued void/int/ptr/fp
  signatures (all of §9.1) never hit this.
- **`BLOCK_HAS_CTOR`** literals: fatal at wrap (§13).
- Return through `x8` for non-sret kinds: zeroed, never read.

---

## 8. Wrapper protocol at an API site

Every catalogued API gets a handler in `host_call_dispatch()`
*special-cased by name before the generic path*, following the
existing `pthread_create` pattern — it reads `cpu.x[]`, and must set
`cpu.x[0]` (result per the host prototype, e.g. `void` functions
still write `pc=x30`) and `cpu.pc = strip_pac(cpu.x[30])`:

```c
/* sketch: dispatch_async(queue, block) */
TlGuestBlockRef *g = tl_guest_block_copy(cpu.x[1]);     /* §5 */
void *mirror = tl_host_block_wrap(g, &sig_dispatch_async); /* §6 */
host_dispatch_async((void*)cpu.x[0], mirror);           /* host fn from import table */
tl_host_block_release_transfer(mirror);                 /* host _Block_release */
cpu.x[0] = 0; cpu.pc = strip_pac(cpu.x[30]);
```

Per-API argument blocks get their own signature record and lifetime
class (§9.1). Cleanup on error paths: if `wrap` fails after
`guest_block_copy`, release the guest ref via §5.4 — a leaked guest
heap block per failed call is a slow leak in a long-running guest,
and the dispose-pairing invariant is easier to keep if every
failure path is visibly paired.

---

## 9. API catalog

### 9.1 libdispatch (v1 target — CLI-reachable today)

All are tier W, intercepted by name. "Args" exclude the block
(`x0` at invoke). Lifetime: **A** = may invoke after caller returns
(guest copy mandatory — it always happens anyway, §5).

| API | Block signature | Life | Notes |
|---|---|---|---|
| `dispatch_async(q, b)` | `void(void)` | A | `_f` sibling exists (§9.2). |
| `dispatch_sync(q, b)` | `void(void)` | A | Runs on queue's thread; nested-context path (§7.2) on same-thread queues (serial/main) — deadlock if guest syncs to the queue it already runs on is *native* deadlock, preserved faithfully. |
| `dispatch_barrier_async(q, b)` | `void(void)` | A | As async. |
| `dispatch_after(when, q, b)` | `void(void)` | A | Mirror retained by timer source until fire. |
| `dispatch_apply(n, q, b)` | `void(long)` | A | **Concurrent**: host invokes on many workers at once → per-thread contexts (§7.2), guest captures shared exactly as native. `x1 = index`. |
| `dispatch_once(once_t*, b)` | `void(void)` | S | Host writes the once token in guest memory (identity VA, `long` layout matches — validate token ptr in regions). Blocks after the first call are wrapped, never invoked, released by the wrapper — guest dispose runs correctly (§6.4). |
| `dispatch_group_async(g, q, b)` | `void(void)` | A | As async. |
| `dispatch_group_notify(g, q, b)` | `void(void)` | A | Fires once, maybe never if group never empties — mirror lives in registry until then; process exit reclaims all. |
| `dispatch_source_set_event_handler(s, b)` / `_cancel_handler` | `void(void)` | A | Stored by source; released on source release/cancel. `_f` variants exist. |
| `dispatch_read/write(ch, b)` | `void(dispatch_data_t, int)` | A | `dispatch_data_t` is a host object passed through as opaque ptr (guest must hand it back to host APIs, interprets nothing). |
| `dispatch_io_write/read` (block path) | `void(bool done, dispatch_data_t, int)` | A | As above; `bool` zero-extends. |

Not blocks: `dispatch_*_f` function pointers (host continues to
call the guest-supplied *host* ctx fn — if a guest passes its own
function pointer there it is a guest ABI bug, same as native),
`dispatch_get_*`, queue creation, `dispatch_source_create` handlers
are plain C fn pointers in the `_f` forms.

### 9.2 The `_f` shortcut (preferred where it exists)

`dispatch_async_f(q, ctx, fn)` takes a plain C function
`void(void*)` — no block layout at all. Intercept maps it to:
materialize guest block (§5), pass `TlGuestBlockRef*` (pinned in a
"orphan list" instead of the block registry) as ctx, host calls
`tl_block_f_invoke(ctx)` which is §7.3 with the fixed signature,
then finalizes the ref (§5.4). This skips §6 entirely — no forged
host block, no refcount encoding risk — and is the recommended
implementation for every row of §9.1 that has an `_f` twin
(async/sync/after/apply/once/source handlers). The fake-block path
remains mandatory for block-only APIs (§9.4) and is the design the
prompt asks for; the two share §5 and §7 verbatim, differing only
in how the host is handed a callable.

### 9.3 Unknown block-taking APIs: safety net

Generic dispatch on an uncatalogued symbol: before blind-forwarding,
probe each `x0..x7` and the first stack slots with
`tl_looks_like_guest_block()` (known `_NSConcrete*` cell (§4.1), or
structural §6.1 parse succeeding *and* `invoke` landing in guest
text). Hit → fatal diagnostic
`tl-run: uncatalogued block-taking API '<sym>' block@<guest> invoke@<guest>
— add a signature record (agents-app/22 §9)` exit 126-class, never a
host crash. False negatives (embedded-runtime blocks at an API we
never catalogued) are the accepted residual: the defense is the
catalog audit — when adding any import that takes a function
pointer, grep the framework header for `(void (^)` / `typedef …
(^)` and add a row here. Function-pointer APIs (`qsort` comparator,
`pthread_create` start, `atexit`, `sigaction`) are *not* blocks and
want the sibling design: a host C stub minting a guest-callable
trampoline per unique `(fn, ctx)` — same §7.2 context machinery,
no captures, no copy/dispose. Noted here so the two are never
conflated (a block's `invoke` alone, stored as a bare fn ptr, loses
its captures and must be rejected, §7.4 spirit).

### 9.4 Block-only APIs (v2, gated on the ObjC bridge)

These need §6's fake host block (no `_f` twin) *and* a receiver/
selector bridge that does not exist yet (`agents/17` §6.2). Listed
now so the block layer is built to their signatures; implementing
the APIs themselves is the ObjC agent's job.

| API shape | Block signature | Notes |
|---|---|---|
| UIView animation `animations:` | `void(void)` | Invoked synchronously on main thread to capture values; completion later on runloop. |
| Animation `completion:` | `void(BOOL finished)` | `x1 = 0/1`. |
| `enumerateObjectsUsingBlock:` | `void(id, NSUInteger, BOOL *stop)` | OUT_BOOL (§7.3 kind): guest writes stop through a *guest scratch cell*; stub copies scratch→host `*stop` after each invoke (never hand the guest a host stack address to write through — §10.3). |
| `sortedArrayUsingComparator:` et al. | `NSInteger(id, id)` | Return translation `x0`→`rax` exercised; called repeatedly, possibly on any thread. |
| URL-session / geography completion handlers | `void(…host objects…, NSError *)` | Objects are opaque host pointers to the guest in v1 identity mode; any guest deref goes through the future ObjC bridge, not raw memory. |
| `NSOperationQueue addOperationWithBlock:` | `void(void)` | Async, retained by queue/operation. |

---

## 10. Worked sequences

**Async (`dispatch_after` over a stack block with a `__block`
counter):** guest helper builds stack block → intercept §8 →
`tl_guest_block_copy` runs guest copy helper (byref moved to guest
heap, stack byref `forwarding` repointed) → mirror §6.2 →
`dispatch_after` → caller frame returns, stack reused/scribbled →
timer fires on worker → stub §7: foreign context, `x0`=guest heap
block, sentinel run increments heap byref → `ret` to sentinel →
host releases mirror → dispose stub → guest dispose helper runs →
guest heap freed. Observable result: counter correct despite frame
death (fixture F7, §11).

**Sync (`dispatch_sync` to a serial queue from the main guest
thread):** intercept suspends main `TlCpu` inside
`tl_host_call_gate` host stack → worker thread stub takes
foreign-context path (a *different* host thread has a different
`TlCpu`) → guest block runs, may itself call host imports
(nested dispatch on that thread takes the nested-context path for
its own inline invokes) → returns → worker releases mirror →
dispose stub runs guest dispose helper **on the worker thread**
while main `TlCpu` is still suspended in the gate — safe because
contexts are per-thread (§7.2) and no lock is held (§10.1) →
`dispatch_sync` returns → wrapper drops transfer ref → `pc=x30`.

**Global block:** `isa` global cell / `BLOCK_IS_GLOBAL` → §5.1
returns it untouched; mirror is a private heap copy (§6.2 step 3
clears the flag); invokes interpret the global; finalization frees
only the mirror. Loop at process exit: registry entries for
never-released mirrors are simply leaked, same as host mallocs at
`exit`.

---

## 11. Threading, reentrancy, and the identity assumption

### 11.1 Locks

Registry mutex is held only to insert/remove/pin — never across
`tl_interp_run_until`, host API calls, or guest helper runs (guest
code re-enters the registry via nested `_Block_copy` intercepts;
holding it would self-deadlock, the same rule as `agents/07` §8).
`TlGuestBlockRef.hosts` and mirror pins are atomic; finalization
claims the ref by transitioning `disposed` under the mutex, then
runs guest dispose lock-free. Import resolution (`dlsym`) keeps its
existing lock discipline; the stub does resolution *at wrap time on
the calling guest thread*, never on a cold worker thread.

### 11.2 Deadlock honesty

Guest code that `dispatch_sync`s to a queue it is running on,
`dispatch_apply` to a 1-thread pool from inside the apply block,
etc. deadlocks exactly as native. The translator adds no locks to
guest-visible paths, so it adds no new deadlock classes — but
developer expectation-setting matters: a hang inside a block invoke
prints (under `TL_TRACE_IMPORTS`) the API, guest block, and guest
`invoke` PC so it is distinguishable from an interpreter hang.

### 11.3 The identity-mapped-memory assumption (state it or lose)

Everything above assumes guest VA == host VA for the pointers that
cross (blocks, captures, `once_t`, dispatch objects the guest merely
holds). True for the current in-process `tl.c`. If a future mode
moves guest memory out-of-process or into a non-identity arena:
`memcpy` in §5/§6 becomes copy-in/copy-out via the region registry,
capture *pointer values* inside copied blocks need relocation
(guest ptrs in captures stay guest ptrs; host-mirror captures would
need a translation table — the §6.3 registry is exactly where that
table lives, which is why mirrors key off it), and §9.4's OUT_BOOL
scratches become mandatory rather than recommended for *all*
pointer args. The stub signature gets a `TL_BARG_GUEST_PTR` kind for
that day; v1 records it as INT/PTR passthrough. Flag this in code
comments at the copy sites, not just here.

---

## 12. Proposed files and API surface

New files only (spec artifacts, mirroring `src/trampoline.h` style);
`tl.c` gains the intercept hooks and the §4.3 refactor. No existing
file is redesigned beyond `run_interp` → `tl_interp_run_until` and
`add_region` removal.

| File | Contents |
|---|---|
| `src/block_trampoline.h` | `TlBlockSig`, `TlGuestBlockRef`, parse/copy/wrap/release/invoke-c prototypes, `TL_BLOCK_*` constants incl. compiler-rt flag values pinned from `Block_private.h`. |
| `src/block_trampoline.c` | §5 emulation, §6 mirror+registry, §7.3 C core, §9.1 intercept handlers (called from `host_call_dispatch`). |
| `src/block_stub.s` | §7.1 x86_64 capture stub (host is built `-arch x86_64`). |
| `src/tl.c` (edits) | `_Block_*` + `dispatch_*` dispatch entries (§4.2, §8); `_NSConcrete*` data binding (§4.1); `tl_interp_run_until` refactor + sentinel (§4.3); `tl_mem_probe_read64`; safety net (§9.3). |

Core prototypes:

```c
int  tl_guest_block_parse(uint64_t guest_ptr, TlParsedBlock *out);   /* §6.1, probe reads */
TlGuestBlockRef *tl_guest_block_copy(uint64_t guest_ptr);            /* §5.1, import impl too */
void tl_guest_block_release(TlGuestBlockRef *ref);                   /* §5.4 */
void *tl_host_block_wrap(TlGuestBlockRef *ref, const TlBlockSig *sig); /* §6.2 -> host mirror */
void  tl_host_block_release_transfer(void *host_block);              /* §6.4 wrapper side */
uint64_t tl_block_invoke_c(TlBlockCallFrame *f, TlBlockResult *r);   /* §7, called by stub */
int  tl_interp_run_until(TlCpu *cpu, uint64_t sentinel_pc);          /* §4.3 */
```

---

## 13. Failure modes

| Situation | Result |
|---|---|
| Guest block → guest cancel/invoke | Interpreted directly; no trampoline involved. |
| Block arg to catalogued API, valid | §5 copy → §6 mirror → host API → stub interprets on invoke; dispose pairing holds. |
| Block arg to uncatalogued API, recognized | Loud fatal naming API + block + invoke (§9.3), exit 126-class. |
| Block arg to uncatalogued API, embedded runtime (missed) | Host sees guest invoke → crash inside host code. Residual risk; catalog audit is the mitigation (§9.3). |
| Guest `_Block_copy/release/object_assign` import | Emulated (§5); never blind-forwarded. |
| Stack block async, frame died before invoke | Correct: §5 heap copy means captures never referenced the stack (fixture F7 scribbles the stack to prove it). |
| Malformed block (bad size/descriptor/invoke) at catalogued API | Loud fatal at wrap with API name + guest PCs; no host call made. |
| Variadic block / struct-arg block / `BLOCK_HAS_CTOR` | Loud fatal at wrap (§7.4). |
| Guest block faults while interpreting (bad capture deref) | Existing fault path: guest-PC diagnostic, exit 139. No host-side recovery — matches guest runtime semantics. |
| `dispatch_once` block never invoked | Wrapped, released by wrapper after host returns; guest dispose helper runs via §5.4 (copy ran, so dispose must). |
| Same guest block to two APIs concurrently | Two mirrors, two refs (guest refcount 2 via §5.1 step 3 path on the heap block); each finalize decrements independently. |
| Host-origin block invoked by guest code | Not v1: `pc` lands outside guest regions → existing 126 diagnostic. Reverse trampolines are §14. |

---

## 14. Testing fixtures

Cross-compiled arm64 guests (`clang -target arm64-apple-macosx13.0
-fblocks`, same harness as `tests-src/`), each also runnable
natively on an arm64 reference for golden output where available.
`TL_TRACE_IMPORTS=1` output asserted for the wrap/invoke lines.

- **F1 internal:** stack + global + `__block` blocks invoked by
  guest code only (regression: no trampoline touched, counters
  exact).
- **F2 runtime imports:** `_Block_copy` a stack block, exit scope,
  mutate via heap block, `_Block_release` → dispose helper counter
  (global incremented by a captured-pointer write… use a guest
  global int written by dispose helper) == 1, no leak detectable
  under repeat 10⁴×.
- **F3 `dispatch_async`:** serial queue, semaphore-joined;
  order + `__block` counter == N; interleaved `printf` from block.
- **F4 `dispatch_apply`:** 1000 iterations, `__block` long bumped
  under a guest mutex; exact total; exercises concurrent foreign
  contexts.
- **F5 `dispatch_once`** in a 100-iteration loop: block body count
  == 1, dispose count == 100 (wrapped-but-never-invoked path).
- **F6 `dispatch_after(50ms)` + nested block** (outer captures inner
  block; inner captured by outer's copy helper, BLOCK kind §5.3).
- **F7 stack-death:** helper creates block capturing local, passes
  to `dispatch_after`, returns; caller scribbles its stack frame
  (memset a large volatile buffer) before timer fires; captured
  values still exact.
- **F8 global block to `dispatch_async`** ×100: invokes fine,
  process exits clean (mirror finalize frees only host side).
- **F9 safety net:** tiny host shim symbol taking a block-shaped
  arg, uncatalogued → diagnostic + non-zero exit within ms, host
  shim never called (assert via marker file absence).
- **F10 malformed:** hand-built fake block (bad descriptor size /
  invoke outside text) passed to `dispatch_async` → wrap-time
  fatal naming `dispatch_async`, no crash in libdispatch.
- **F11 sync reentrancy:** block body calls `dispatch_sync` to a
  *different* serial queue and `printf`; main thread `dispatch_sync`
  to queue whose block does the same — depth-2 nesting, counters
  exact, no state corruption (assert caller `x` regs preserved by
  a post-call checksum local).
- **Gated (v2):** F12 animation/completion + enumeration with
  `BOOL *stop` (stop honored after iteration 3) once the ObjC
  bridge lands; F13 host block → guest invoke (reverse) ditto.

---

## 15. Phasing and open questions

**Phase 1 (this design):** §4 prerequisites, §5 emulation
(BYREF + BLOCK kinds; OBJECT passthrough-logged), §6+§7 mirrors,
§9.1 GCD catalog preferring `_f` (§9.2), F1–F11.

**Phase 2:** §9.4 ObjC APIs with the bridge; reverse trampolines
for host-origin blocks and bare function-pointer callbacks
(`qsort` comparators etc. — §9.3 note); OBJECT retain/release
through the guest ObjC runtime emulation (agents-app ObjC docs);
guest-arena copy-in/copy-out if identity mapping ever goes away
(§11.3).

Open questions, deliberately not guessed here:

1. `BLOCK_HAS_CTOR` — which literals set it (ObjC++ global blocks
   with C++ captures?) and what the extra descriptor field is.
   Phase 1 rejects; revisit with a C++ guest fixture.
2. Descriptor trailing zero word clang emits (48 B vs the 40 B of
   `Block_descriptor` when signature present): clone zero-fills
   48 B; confirm against the host runtime's actual reads.
3. Signature-driven generic marshaling: parse `@encode` signatures
   to *derive* §7.3 records for uncatalogued-but-recognized blocks,
   instead of fatal §9.3? Attractive for the ObjC long tail, but a
   wrong guess marshals silently wrong args — the fatal is safer
   until corpus data says otherwise.
4. Step budget across nested runs: per-`tl_interp_run_until` local
   counters (§4.3) let pathological block loops evade
   `TL_MAX_STEPS`. Share an atomic counter if a fixture shows it
   matters.
5. `dispatch_main()` as guest main: host `dispatch_main` never
   returns on the thread that is also the guest main interpreter
   thread. Nested-context path handles block invokes, but guest
   `exit()` inside a main-queue block and runloop-mode edge cases
   need a fixture before claiming support.
6. Byref/global-block-variable (`_NSConcreteWeakBlockVariable`,
   auto blocks) semantics under §5.3 — classified as unsupported
   until an ObjC fixture exists.

---

## 16. Summary

Guest blocks are structs with a guest-code `invoke` pointer and
opaque captures; host APIs cannot execute them, copy them safely,
or release them. The fix is a paired trampoline: **emulate
`_Block_copy` in the interpreter** to obtain a stable guest heap
block (copy/dispose helpers run as guest code, `__block` variables
move, pairing invariant enforced), then **mirror it into a real
host heap block** whose `invoke` and descriptor helpers are host
stubs, and let that stub **interpret the original guest block** on
whatever thread the host chooses, marshaling args/returns per a
per-API signature record. libdispatch goes first (preferring its
`_f` variants, which are the same registry with a simpler
transport); block-only AppKit/Foundation APIs reuse the identical
machinery once the ObjC bridge exists. Anything uncatalogued fails
loudly at the boundary instead of crashing inside host code — the
same discipline `agents/07` established for guest→host function
stubs, applied to closures.
