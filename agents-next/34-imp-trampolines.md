# 34 — Host→guest IMP trampolines implementation spec: host stubs in method lists, SysV-saving common gate, nested interpreter invocation

| | |
|---|---|
| Agent | 34/50 — next-batch implementation spec |
| Owns | The buildable design for the reverse crossing: **host (x86_64) libobjc/AppKit calling a guest (arm64) IMP**. (1) Registry + native stub generation, (2) rewriting/constructing every host-visible method list so its IMP words hold host stubs, never arm64 addresses, (3) the x86_64 assembly common gate that saves all SysV argument state, (4) signature-driven SysV↔AAPCS64 marshaling, (5) nested guest invocation through the shared nestable-interpreter engine. **Not owned:** guest-class snapshot/dispatch (→ `35`), host proxy-class creation and instance translation (→ proxy specs, `agents-app/43`), categories graft *policy* (→ `agents-app/38`; this spec only supplies the stub it grafts), block IMPs/invoke (→ `36`), exceptions conversion (§12). |
| Inputs | `agents-app/08-imp-trampoline.md` (the design this spec implements; § references below are to it unless named otherwise), `agents-app/07-objc-classlist.md` (metadata layouts, §4 small/large method lists — the source of the §4 deviations from 08), `agents-next/35-guest-objc-runtime.md` (route A snapshot + route D proxies, §1/§3), `agents-next/36-blocks-runtime.md` §4.2 (nestable engine this spec consumes), `agents-app/38-categories.md` (graft consumer), `src/tl.h`, `src/hostcall.c`, `src/host_call.s`, `src/trampoline.h` |
| Output | This spec. No code in this diff. Build order §11, acceptance gates §11 are the contract for the implementer. |

**Decision in one paragraph:** three layers, in dependency order.
**Layer 1 (rewrite):** every method a host class may dispatch gets a registry
entry and a 32-byte native x86_64 stub; that stub — never the guest IMP — is
what lands in every host-visible method list (proxy classes built by
`class_addMethod`, categories grafted onto host classes, expanded large-form
list copies). Guest ro lists in `__TEXT`/`__objc_const` are **never patched**
(07 §4.1: modern lists are 12-byte relative entries; a host stub address does
not fit a rel32 `impOff`, and the pages are RO) — the 35 snapshot keeps the
original guest IMP as the guest-side source of truth, and the host-visible
list is *built from* the snapshot. **Layer 2 (gate):** one assembly routine,
`tl_imp_gate_common`, entered with `r11 = TlImpEntry*`; it saves every SysV
argument register (`rdi–r9`, `rax`, `xmm0–7`), host errno and FP control into
a stack-resident context, calls one C function, and restores callee-saved
state + returns (`rax`/`rdx`/`xmm0–3`) exactly per SysV.
**Layer 3 (invoke):** C marshals by parsed type signature (independent GP/FP
numbering, struct temp reconstruction, dual-sret handling), then runs the
guest IMP **nested** through the shared engine from 36 §4.2
(`run_interp_until(sentinel)` + `tl_guest_call`, extended with a stack-arg
payload) — one engine, one sentinel, one depth counter for blocks and IMPs
alike. Anything unclassifiable aborts loudly inside the gate with class +
selector + types + guest pc; a fabricated return is never resumed into
AppKit (08 §5.2/§9).

Deviations from 08, deliberate and stated up front: **(a)** stubs are 32 bytes
(`movabs r11` + `movabs r10` + `jmp *r10`), not 16-byte `jmp rel32` — an
`mmap`'d arena is not guaranteed within ±2 GB of the gate, and the 32-byte
form needs no range check (§3.2); **(b)** guest ro lists are not rewritten in
place — only translator-owned large lists are patched/expanded (§4.2);
**(c)** the nested-run mechanism is 36's (`tl_guest_call` over the global TLS
`Cpu`, save/restore by `memcpy`), not 08 §5.1's TLS `Cpu*` pointer swap —
36 §4.2 already ruled that refactor out of scope as thousands of lines
touched, and two nested engines would be worse than either.

---

## 1. What exists today (verified in source, working tree at writing)

Re-grep before implementing: `src/tl.c` is being split into
`memory.c`/`loader.c`/`interp.c`/`hostcall.c`/`main.c` by sibling agents.
Line numbers are this working tree.

| Fact | Evidence |
|---|---|
| **No IMP trampoline exists.** No `imp_trampoline.*`, no stub arena, no host→guest IMP path anywhere in `src/`. Messages to guest-defined objects still return nil on the guest→host side. | `grep` over `src/`: no `TlImp`, `tl_imp_`, `imp_trampoline` |
| Guest-defined receiver → nil: `try_msgsend` checks `in_regions(isa,1)` and returns 0 with a `TL_TRACE_IMPORTS` note (the 35 §3.4 walk replaces this later; irrelevant here except that nothing today depends on guest IMPs being host-callable). | `src/hostcall.c` `try_msgsend` (isa region check) |
| CPU state is `typedef struct Cpu { x[31]; sp; pc; N,Z,C,V; v[32][2]; }`, one `_Thread_local Cpu cpu` (`src/tl.h:61-62`). No `fpsr`/`fpcr` fields — see §6.5. `trampoline.h`'s `TlCpu` (x/sp/pc only) is a spec artifact, **not** the live struct; use `Cpu`. | `src/tl.h:61-62`; `src/trampoline.h:64-68` |
| `run_interp(void)` loops until `pc==0`, returns `cpu.x[0]&0xFF`, reinstalls the fault `sigaction` per entry; step counter is **local per call**. The nestable refactor (`run_interp_until`, sentinel, `tl_guest_call`) is specified in 36 §4.2 but **not yet landed** — this spec consumes it; if IMP work lands first, it implements R1 (§11 step 1) minimally and 36 reuses it. | `src/tl.h:64`; `src/interp.c` `run_interp`; 36 §1/§4.2 |
| Nested-run precedent exists but is not reusable: `run_guest_fn2(fn,a0,a1)` saves `cpu` wholesale, zeroes it, runs at the **top of a per-thread 8 MiB handler stack every time** (not in `g_regions`), `x30=0`; max 2 args, no FP/stack-arg setup, and re-entry clobbers a suspended outer handler frame. IMP invocation needs the 36 engine, not this. | `src/hostcall.c` `run_guest_fn2`; 36 §1 |
| Foreign-thread precedent: `guest_thread_entry` mmaps 8 MiB + guard page, `add_region`s it, zeroes `cpu`, `x30=0`, runs; on exit it `munmap`s but never `remove_region_range`s (leak — do not copy). Host AppKit threads calling IMPs are foreign threads (§6.3). | `src/hostcall.c` `guest_thread_entry`; 36 §1 |
| Existing asm gates run the **other direction** and must not be reused: `tl_host_call` / `tl_host_call_fp` marshal guest→host ints/FP and return `rax`/`xmm0`. The IMP gate is a new file (§5) with the opposite contract. | `src/host_call.s:1-106` |
| Host-runtime access today is `dlsym`-cached pointers (`p_sel_registerName_fn`, `p_object_getClass_fn`, `class_getInstanceMethod`, `method_getTypeEncoding`, `NSGetSizeAndAlignment` via `objc_rt_init`, dlopen of `/usr/lib/libobjc.A.dylib`). IMP work extends this cache (`class_addMethod`, `class_replaceMethod`, `class_getMethodImplementation` …) — same pattern, no new link dependency. | `src/hostcall.c:211-227` |
| Type helpers to reuse/extract already exist but are narrow: `objc_skip_quals`, `objc_type_end`, `objc_classify` (HFA detection only, sized via `NSGetSizeAndAlignment`, FP return handling limited to a `float`/`double`/≤16 B HFA subset in `try_msgsend`). The IMP classifiers (§7.2) are new code built on extracted helpers (§8), not a copy-paste of `objc_classify`. | `src/hostcall.c:232-269, 365ff` |
| Modern method lists are **small/relative**: `entsize_and_flag = 0x8000000c`, 12-byte entries `{int32 nameOff, typesOff, impOff}` relative to their own fields, in `__TEXT,__objc_methlist`; SEL via `__objc_selrefs` slot deref. Large lists are 24-byte absolute `method_t {SEL, types, IMP}`. Walkers must enter lists through their owning struct only. | 07 §4.1/§4.2 |
| Region registry: `MAX_REGIONS 65536`, `add_region`/`remove_region_range`/`in_regions` exist; entries carry no protection info. `rd_mem`/`wr_mem` are fatal-on-bad-address (exit 139 via armed `sigsetjmp` pad); there is no non-fatal probe — validation in this spec uses `in_regions` checks only. | `src/tl.h:45-55`; 36 §1 |
| Build: automake-generated `Makefile` (`tl_SOURCES = src/memory.c src/loader.c src/interp.c src/hostcall.c src/main.c src/tl.h`, `tl_LDADD = host_call.o`, pattern rule at `Makefile:1310` for `host_call.o`). New files join via `Makefile.am` + regeneration (§8). Tests: `make test` → `tests/run-tests.sh`; fixtures in `tests-src/`, built objects under `testdata/`. | `Makefile:107-110, 507-508, 1310` |

---

## 2. Invariant and ownership

One rule, inherited from 08 §2.1 and 35 §3.1, restated as an assertion the
code must be able to check:

> **No guest IMP address ever appears in a method list, cache bucket, or
> `Method` object that host libobjc (or any host code) can read.** Every such
> slot holds either a genuine host IMP or a registered IMP stub (§3).
> Conversely, no stub address ever appears in the 35 guest snapshot — guest
> dispatch (route A) interprets the snapshot's original guest IMP, and
> guest-visible `method_getImplementation` returns the guest IMP (35 §7.2).

Consequences the implementer must honour:

- **Two views, one registry.** The snapshot (`TlMethod { sel_text, types,
  imp /*guest*/ }`, 35 §3.2) is the guest-side truth. The registry entry
  (§3.1) binds `(owner, sel_text, types, orig_guest_imp)` to one host stub.
  Swizzles update **both** views from one operation (§4.4) — never one
  without the other.
- **Host-side honesty.** `method_getImplementation` called by *host* code on
  a proxy/grafted class returns the stub, because that is what the host list
  contains. That is correct: host code calling it works (it lands in the
  gate). Nothing may "helpfully" substitute the guest IMP host-side.
- **Publish before realize.** A stub may only enter a host list before that
  class is realized/cached for dispatch. Host libobjc flushes its own caches
  on `class_addMethod`/`class_replaceMethod`, so additions after realize are
  safe *through those APIs*; direct in-place patches (§4.2 path 4) are
  load-time-only, before any thread starts.
- **Receiver translation is not identity-by-assumption.** Pointers are
  numerically valid on both sides (identity-mapped process), but meaning is
  runtime-relative. Object-typed values pass through the registered
  translator hooks (§7.4); the default identity hook is for tests and
  genuinely dual-valid pointers only (08 §1.1, §6.5).

---

## 3. Registry and stub generation

### 3.1 Registry entry

One entry per registered method. Entries are **immortal** (process lifetime;
class unload/`dlclose` of guest images unsupported, 08 §3.2/§8) and allocated
individually with `malloc` so entry pointers baked into stubs never move.

```c
typedef enum { TL_IMP_SIG_UNPARSED = 0, TL_IMP_SIG_READY = 1,
               TL_IMP_SIG_UNSUPPORTED = 2 } TlImpSigState;

typedef struct TlImpEntry {
    uint64_t stub;                  /* host VA of the 32 B stub (§3.2)      */
    _Atomic uint64_t orig_imp;      /* guest VA of the real method body;
                                       swizzle-swapped atomically (§4.4)    */
    uint64_t slot;                  /* VA of the patched imp word, or 0 if
                                       the entry lives only in a host-owned
                                       list (proxy/graft, §4.2 paths 1–2)   */
    uint64_t guest_class;           /* snapshot owner (guest VA) or 0       */
    void    *host_class;            /* proxy/graft target Class, or NULL    */
    void    *host_sel;              /* canonical host SEL, or NULL          */
    char    *sel_text;              /* strdup'd selector text               */
    char    *types;                 /* strdup'd type encoding (host lists
                                       keep this pointer — must outlive)    */
    char    *owner_desc;            /* strdup'd "Class(Category)" for
                                       diagnostics                          */
    _Atomic int sig_state;          /* TlImpSigState, lazy parse (§7.1)     */
    pthread_mutex_t sig_lock;       /* parse only; never held across a
                                       guest run                            */
    TlImpSig sig;                   /* §7.2; valid iff sig_state == READY   */
    struct TlImpEntry *next_slot;   /* slot-hash chain (slot != 0 only)     */
} TlImpEntry;
```

Lookups, all lock-free on the dispatch path:

- **by stub address** (gate, §5): arithmetic — `(addr − arena_base) / 32`
  indexes a chunk table, then `entry->stub == addr` is asserted. No search,
  no lock. Out-of-range or misaligned → loud fatal (a corrupt IMP word).
- **by slot** (in-place patch path, swizzle hooks): hash keyed by `slot`,
  under the registry lock at registration/hook time only.
- **by `(host_class, host_sel)`** (graft/proxy install, §4.2): hash or small
  linear table under the registry lock at install time only. The dispatch
  path never takes the registry lock.

Registration-time validation (fail the *registration*, loudly, naming
owner+selector — never create a half-entry):

| Check | Rule |
|---|---|
| `orig_imp` | `strip_pac(orig) == orig` after canonicalisation, `in_regions(orig, 4)`, and **not** inside any of: guest import-stub ranges (`src/trampoline.h` tables), the IMP stub arena, the return-sentinel page (§6.1). A value failing this is not a guest IMP — hosting it would recurse or jump into the interpreter's own machinery. Host IMPs are never registered (they are copied verbatim by the installing path instead). |
| `types` | non-NULL, bounded NUL-terminated string. Content is validated lazily at first dispatch (§7.1) — registration must not reject an image over one exotic method host code may never send. |
| duplicate `(owner, sel)` | same `orig_imp` → return the existing entry (alias, idempotent re-scan, §4.3). Different `orig_imp` → the caller is a swizzle/replace: route through §4.4, do not create a second entry for one slot. |

### 3.2 Stub generation

One **32-byte** stub per entry in anonymous arena chunks (256 KiB = 8192
stubs per chunk), `PROT_READ|PROT_WRITE` while filling, `mprotect`ed
`PROT_READ|PROT_EXEC` before the chunk is published. Stubs are never patched
after publication; swizzles swap `orig_imp` in the entry, not stub bytes.

```
stub_N:   movabs $entry_ptr, %r11     ; 49 BB imm64        (10 bytes)
          movabs $tl_imp_gate_common, %r10   ; 49 BA imm64 (10 bytes)
          jmp    *%r10                ; 41 FF E2           ( 3 bytes)
          int3 × 9                    ; padding to 32 B
```

- `r11`/`r10` carry no SysV argument in any ObjC call, so clobbering them at
  the stub is free; the gate saves `r11` first thing (§5) and `r10` is dead
  after the jump. (This is 08 §3.1's encoding plus the second `movabs`,
  trading 16 bytes/entry for freedom from the ±2 GB `rel32` range constraint
  on an `mmap` arena — deviation (a) in the decision paragraph.)
- The gate address is baked at generation time; ASLR is settled by then and
  `fork` inherits both arena and baked addresses unchanged (§9).
- Chunk publication order is part of the contract: fill slots RW → set entry
  fields → `mprotect(RX)` → only then link the stub into any host list.
  No thread can observe a stub before the chunk is RX and the entry READY-
  to-dispatch (sig parse is lazy, but the *address* is valid from publication;
  a first dispatch blocks on `sig_lock`, §7.1).

Stub-range predicate for the interpreter (§4.5) and for registration
validation: `tl_imp_stub_entry_for_addr(uint64_t addr)` returns the entry iff
`addr` is 32-aligned inside a published chunk and slot `N` was ever handed
out; else NULL. Mid-slot addresses are a loud fatal at dispatch, NULL at
validation.

---

## 4. Method-list rewrite and installation

"Rewrite" (08 §2) becomes four installation paths, chosen by *who owns the
list host dispatch reads*. All four end at the same invariant: host-visible
IMP words contain stubs (§2). The guest ro lists themselves are never
written (deviation (b)).

### 4.1 Registration API

```c
typedef struct {
    const char *sel_text;     /* selector text (not a SEL pointer)          */
    const char *types;        /* method type encoding                       */
    uint64_t    orig_imp;     /* guest IMP VA (pre-stripped)                */
    uint64_t    guest_class;  /* snapshot owner VA, or 0                    */
    const char *owner_desc;   /* diagnostic only, may be NULL               */
} TlImpMethodDesc;

TlImpEntry *tl_imp_register_method(const TlImpMethodDesc *desc);
    /* copies strings, allocates entry + stub (§3), returns entry.
       Idempotent per §3.1 duplicate rules. NULL on validation failure. */
```

Callers: the proxy builder (35 route D — one call per snapshot method of a
proxied class), the category grafter (38 — one call per grafted method), the
load-time scan fallback (§4.3). This spec does not create proxy classes or
decide graft policy; it supplies `register + install` as one helper each:

```c
int tl_imp_install_on_host_class(TlImpEntry *e, void *host_class, int is_metaclass);
    /* class_addMethod / class_replaceMethod with e->stub (§4.2 path 1/2);
       records host_class/host_sel on the entry. 0 ok, <0 loud failure. */
```

### 4.2 The four installation paths

| # | Host-visible list | Mechanism | Notes |
|---|---|---|---|
| 1 | Proxy class created for route D (35 §1 row D) | `class_addMethod(proxy, host_sel, stub, types)` per snapshot method, at proxy creation | `host_sel = sel_registerName(sel_text)` (cached, §7.4); `types` = `e->types` copy. Metaclass methods go on `object_getClass(proxy)`. |
| 2 | Category on a **host** class (38 graft) | `class_addMethod` if selector absent on that class, else `class_replaceMethod` | Exactly 38's graft decision; this spec only ensures both calls receive `e->stub`, never `orig_imp`. Displaced host IMP is 38's record, not ours. |
| 3 | Expanded large-form list copy (translator-owned) | Allocate `{uint32 entsize_and_flag = 24, uint32 count}` + `count` × `{SEL host_sel, const char *types, IMP stub}`; swap the owner's list pointer (under registry lock, before publication) | Used when a host-visible list must exist as data (test harnesses enumerating a method list directly, future same-arch registration). The copy is translator-owned RW memory; the guest small list in `__TEXT` is left bit-identical. SELs in the copy are host-canonical — host enumeration APIs require it (07 §7.2). |
| 4 | In-place patch of an already host-visible **large** list | For each entry with guest `imp`: register, then store `stub` into `&method_t.imp` through a page-window `mprotect(RW→RX)` helper; record `e->slot` | Only when the list is translator-owned or in writable guest memory **and** patching happens before the image's first thread/dispatch (load time). Absolute 24-byte lists only — small/relative lists never take this path (07 §4.1; a rel32 cannot encode a host stub). This is 08 §2.2's patch, narrowed to where it is encodable and safe. |

Path selection is the *caller's* recorded decision (proxy builder / grafter /
scan), stored on the entry (`slot` ≠ 0 ⇔ path 4). Mixing paths for one
`(owner, selector)` is forbidden.

### 4.3 Load-time scan fallback

For images/fixtures with no proxy builder yet, provide 08 §2.2's scan adapted
to snapshot-first: **after** fixups are applied exactly once and before any
guest thread starts (36 §6.1.2(a) stride caveat applies to arm64e metadata
walks), walk `__objc_classlist` / `__objc_catlist` / `__objc_protolist`
entering lists only through owning structs (07 §4.2), decoding small and
large entries per 07 §4. For each method whose class is (or is about to be)
host-visible: `tl_imp_register_method` + install via the appropriate §4.2
path. Idempotent by the §3.1 duplicate rule, so a second image's category
onto an already-scanned class re-runs only that list. Swift-tagged classes
(`RO_IS_SWIFT*`, 07 §3.3) are skipped loudly, exactly as 35 §3.2 rejects them
in snapshot — never decoded as ObjC ro here either.

### 4.4 Runtime mutation (swizzle mirror)

The emulated-runtime hooks (35 §3.6) and host-side mutation must move both
views together (§2). Rules here are the D-route mirror of 35 §3.6:

| Operation | Registry behaviour |
|---|---|
| Guest-emulated `method_setImplementation(m, new_guest_imp)` | Find entry by snapshot method; `atomic_store(&e->orig_imp, new_guest_imp)`; **return the previous guest IMP** to guest code (never the stub — 35 §7.2). Signature unchanged (types belong to the method, not the IMP) — no re-parse. |
| Host `method_setImplementation` on a proxy/grafted method | Host libobjc returns the previous IMP = our stub (host reality, accepted). Then treat the new value: guest IMP → swap into `orig_imp` as above; already a registered stub → alias (two slots may share one entry; do not wrap a stub in a new entry); foreign host IMP → record displacement and mark the entry `host_owned` (further host dispatch uses the host IMP natively; the guest snapshot still points at the guest IMP — log the divergence once). |
| `method_exchangeImplementations` (either side) | Lock both entries in stub-index order, swap `orig_imp` atomically, unlock; bump the 35 dispatch generation. Exchanging a stub with a foreign host IMP follows the row above per side. |
| `class_addMethod` at runtime (guest-emulated) | Snapshot insert (35) **and**, if the class has a proxy, `tl_imp_register_method` + path-1 install before returning success. No proxy → registration deferred to proxy creation (snapshot is complete, §4.1). |
| `class_addMethod` failure host-side (`NO`) | Loud fatal naming class+selector: registry/host disagreement is a translator bug, not guest semantics (cf. 38 §9). |

While a swap is in flight, a concurrent dispatch reads either the old or new
`orig_imp` — the same race native swizzling permits. The lock is never held
across a guest run.

### 4.5 Guest-direct calls through a captured stub

Guest code can legitimately hold an IMP value that is a stub (captured
host-side, traded through a swizzle, stored in an ivar). A guest `BLR` to it
must not execute its bytes. Placement in the interpreter loop head
(`run_interp_until`, 36 §4.2) is normative — stub test is one range compare,
cheaper than the import-name scan, and must precede the not-in-region fatal:

```c
while (1) {
    if (cpu.pc == TL_GUEST_RETURN_SENTINEL) break;        /* §6.1: first */
    if (!sentinel && cpu.pc == 0) break;                  /* legacy      */
    TlImpEntry *ie;
    if ((ie = tl_imp_stub_entry_for_addr(cpu.pc)) != NULL) {
        tl_imp_invoke_from_guest(ie);                     /* §6.2 step 8 */
        continue;
    }
    ... existing import-name check, step budget, in_regions ...
}
```

`tl_imp_invoke_from_guest` semantics (§6.2): arguments are already in guest
registers/stack at the guest caller's `sp` — **no SysV conversion, no stack
reserve subtraction**. Save outer `Cpu`, build inner from a copy of outer
with `pc = orig_imp`, `x30 = sentinel` (the LR-identity residual is 36
§4.2's, accepted there and here), run to sentinel, copy result regs
`x0–x7`/`v0–v7` back into the restored outer, set `outer.pc =
strip_pac(outer.x[30])` — the same ending every `host_call_dispatch` arm
uses. Outer callee-saved guest regs (`x19–x28`) come from the saved copy,
which is equivalent to the IMP's own AAPCS prologue preserving them.
Misaligned stub-range pc → the §10 fatal, not a guess.

---

## 5. Common gate (x86_64 assembly, `src/imp_trampoline.s`)

Entered only via a stub (§3.2): `r11 = TlImpEntry*`, SysV entry state
(`rsp ≡ 8 (mod 16)`, `[rsp]` = host return address, stack arguments at
`rsp+8`, `al` = number of vector registers). The gate does the minimum that
must be assembly, then calls one C function. It must not assume the
interpreter preserves anything, hold any lock, or use any global scratch —
the context is its own stack frame, so the gate is reentrant and
thread-confined by construction (08 §4, §8).

### 5.1 Context block (pinned offsets)

```c
typedef struct TlImpCtx {
    TlImpEntry   *entry;        /*   0  */
    uint64_t     *host_stack;   /*   8  (&entry_rsp[8]: 7th GP stack arg) */
    uint64_t      gp[6];        /*  16  rdi rsi rdx rcx r8 r9              */
    uint64_t      al;           /*  64  rax on entry (vector-reg count)    */
    /*                            72  padding (16-align xmm)               */
    unsigned __int128 xmm[8];   /*  80  xmm0..7, full 128 bits             */
    uint64_t      ret_gp[2];    /* 208  rax, then rdx (SysV 2nd GP return) */
    unsigned __int128 ret_xmm[4]; /* 224  xmm0..3 (4×double HFA cf. §7.3)  */
    int           host_errno;   /* 288  */
    uint32_t      host_mxcsr;   /* 292  */
    uint16_t      host_x87cw;   /* 296  */
    /*                            298..303 padding                         */
} TlImpCtx;                     /* sizeof = 304, alignment 16             */
```

`static_assert`s on every offset above and on `sizeof(TlImpCtx) == 304` are
part of the deliverable — the assembly hard-codes these numbers.

### 5.2 Listing (contract; AT&T syntax, Mach-O underscores)

```asm
        .section __TEXT,__text
        .globl _tl_imp_gate_common
        .align 4
_tl_imp_gate_common:            /* r11 = entry, rsp ≡ 8 (mod 16)          */
        cld                     /* DF = 0 on entry per SysV; re-assert    */
        pushq %rbp              /* rbp := entry_rsp − 8; stack args at    */
        movq  %rsp, %rbp        /*   16(%rbp) regardless of later pushes  */
        pushq %r12              /* only callee-saved regs we touch        */
        subq  $312, %rsp        /* 304 ctx + 8 pad; rsp ≡ 0 (mod 16)      */
        leaq  8(%rsp), %r12     /* r12 = ctx base (callee-saved)          */

        movq  %rax, 64(%r12)    /* AL first — rax is overwritten below    */
        movq  %r11, 0(%r12)     /* entry                                  */
        leaq  16(%rbp), %rax
        movq  %rax, 8(%r12)     /* host_stack                             */
        movq  %rdi, 16(%r12)    /* gp[0..5] = rdi rsi rdx rcx r8 r9       */
        movq  %rsi, 24(%r12)
        movq  %rdx, 32(%r12)
        movq  %rcx, 40(%r12)
        movq  %r8,  48(%r12)
        movq  %r9,  56(%r12)
        movups %xmm0, 80(%r12)  /* xmm[0..7], unconditional 128 B:         */
        movups %xmm1, 96(%r12)  /* deciding from the signature whether FP  */
        movups %xmm2, 112(%r12) /* regs were used costs more than saving   */
        movups %xmm3, 128(%r12) /* them (08 §4); C decides what is meant   */
        movups %xmm4, 144(%r12)
        movups %xmm5, 160(%r12)
        movups %xmm6, 176(%r12)
        movups %xmm7, 192(%r12)
        stmxcsr 292(%r12)
        fnstcw  296(%r12)
        /* errno: call __errno() (GOT/stub-indirect exactly as clang emits
           for a direct call — pin the spelling against `clang -S` output
           in build step 3, §11); store *ret at 288(%r12). */
        ... __errno call ...
        movl  (%rax), %ecx
        movl  %ecx, 288(%r12)

        movq  %r12, %rdi
        call  _tl_imp_invoke    /* C: §6.2; fills ret_gp / ret_xmm.
                                   Never returns on fatal paths (§10).    */

        /* restore host FP control + errno */
        ... __errno call ...
        movl  288(%r12), %ecx
        movl  %ecx, (%rax)
        ldmxcsr 292(%r12)
        fldcw   296(%r12)

        movq  208(%r12), %rax   /* ret_gp[0] → rax                        */
        movq  216(%r12), %rdx   /* ret_gp[1] → rdx                        */
        movups 224(%r12), %xmm0 /* ret_xmm[0..3] → xmm0..3 — unconditional; */
        movups 240(%r12), %xmm1 /* C zeroes the slots the signature does  */
        movups 256(%r12), %xmm2 /* not produce (§6.2 step 1)              */
        movups 272(%r12), %xmm3
        addq  $312, %rsp
        popq  %r12
        popq  %rbp
        cld
        ret
```

Alignment audit (do not "optimise" without redoing it): entry `rsp ≡ 8`;
two pushes → `≡ 8`; `sub 312` (`312 ≡ 8`) → `≡ 0` at the `call`, which is
what SysV requires of the caller side. `r13–r15`/`rbx` are never touched,
hence never saved — that is the whole callee-saved story (08 §4). The two
`__errno` calls (save/restore) are the only external calls besides
`tl_imp_invoke`; all argument preservation happens before the first of them.

---

## 6. Nested guest invocation

### 6.1 Engine contract consumed (36 §4.2 — do not build a second one)

- `run_interp_until(uint64_t sentinel)` — 36's refactored core; legacy
  `run_interp()` is `run_interp_until(0)` and behaviour-identical.
- **One shared sentinel**: a single `PROT_NONE` page, address
  `TL_GUEST_RETURN_SENTINEL`, deliberately **not** `add_region`ed (36 §4.2
  rationale + LR-identity residual, accepted there and adopted here).
  `x30 = TL_GUEST_RETURN_SENTINEL` for every nested run this spec starts.
  (36 names its constant `TL_BLOCK_SENTINEL`; whoever lands first defines
  the shared name in `src/tl.h` and the other spec's alias is a `#define`.)
- `tl_guest_call(const TlGuestCall *, TlGuestResult *)` with 36's algorithm
  (depth gate → save `Cpu` by `memcpy` → zero → set regs/`x30` → stack
  selection → `run_interp_until(sentinel)` → capture results **before**
  restore → restore). IMP work requires **one extension** to 36's struct,
  added here so both specs agree:

  ```c
  /* TlGuestCall additions (36 supplies x[8], v[8], x8, frame_reserve): */
  const void *stack_payload;  /* bytes copied to [sp] after stack
                                 selection; NULL iff stack_len == 0       */
  size_t      stack_len;      /* outgoing AAPCS stack args, §6.2 step 4   */
  ```

  `frame_reserve ≥ stack_len + 256` (36's minimum slack) rounded to 16.
- **One shared depth counter**: `tl_guest_call_depth`, cap
  `TL_GUEST_CALL_MAX_DEPTH = 64` total across blocks + IMPs. (36 §4.2
  sketched 16 for blocks alone; nested guest→host→AppKit→IMP chains (§6.3)
  legitimately exceed that. Whoever lands second raises the constant and
  updates the other's text.) Depth exhaustion is a §10 abort naming the
  selector — never a silent truncation.

### 6.2 `tl_imp_invoke` algorithm (C side, numbered = the contract)

Signature: `void tl_imp_invoke(TlImpCtx *ctx)` (`src/imp_trampoline.c`).
Returns only on success, with `ctx->ret_gp`/`ret_xmm` filled; every failure
path aborts in place (§6.4) — the gate never sees a status code.

1. **Zero the return slots** (`memset` the `ret_gp`/`ret_xmm` region): the
   gate loads `rdx`/`xmm0–3` unconditionally (§5.2), so unused slots must be
   deterministic zeros, not stack garbage.
2. **Ensure signature** (§7.1): lazy-parse under `e->sig_lock`. `UNSUPPORTED`
   → §10 abort (class, selector, types in the diagnostic).
3. **Re-validate** `orig_imp = atomic_load(&e->orig_imp)`: `in_regions`
   recheck (cheap; catches a swizzle to a since-unmapped value) — failure is
   the §10 abort, never a jump.
4. **Translate + stage arguments** (§7.3): build `TlGuestCall call = {0}`.
   Self/`_cmd`/object args through the §7.4 hooks. Composite args are
   reconstructed into a temp (stack buffer ≤ 256 B, heap above — §7.3) and
   distributed per guest pieces; stack-classified args are materialised
   individually into a zeroed staging buffer at their `guest_off`
   (never a blind `memcpy` of the host stack window — 08 §6.3).
5. **sret buffers** (§7.3): guest-sret → allocate from the sret arena
   (§6.3), `call.x8 = buf`; host-sret-only → remember `ctx->gp[0]` (the
   caller's buffer) for step 7.
6. **Run**: `call.fn = orig_imp`, `call.frame_reserve = align16(call.stack_len
   + 256)`; `rc = tl_guest_call(&call, &result)`. `rc != 0` → §6.4.
7. **Harvest returns** (§7.3): validate the AAPCS sret contract when
   guest-sret was used (`result.x[0] == call.x8`, else §10 abort — never
   `memcpy` from a guest-chosen pointer); copy guest buffer → host sret
   buffer, free the arena slice; register-return cases go through a temp
   when host/guest classes differ in kind. Object returns reverse-translated
   (§7.4). Write `ctx->ret_*` per the host placement.
8. (`tl_imp_invoke_from_guest`, §4.5: steps 2–3 only, then the manual
   copy-out/copy-in run described there — it does not use `tl_guest_call`
   because `sp` and the full register file are the guest caller's.)

### 6.3 Stacks, arenas, foreign threads

Nested guest→host→guest is the normal case (08 §8): guest imports a host
call, AppKit dispatches into a guest delegate, the IMP calls another host
import… Each level owns one gate frame (§5), one saved `Cpu` (36's
`memcpy`), one guest stack window. Stack selection is 36 §4.2's, restated
for the IMP payload:

- **Nested** (a guest run is active on this host thread — inside the
  interpreter, in a host import, inside AppKit): `sp = align16(saved.sp −
  frame_reserve)`, window validated with `in_regions(sp, frame_reserve)`
  else §10 abort. Never reuse `saved.sp` (the suspended frame's locals may
  be the very buffer being passed).
- **Foreign** (host thread that never ran guest code — AppKit main thread in
  a host-spun runloop, a GCD worker): the thread's cached `TlExecCtx` stack
  (36 §7.2), `sp = top − frame_reserve`, payload staged at `[sp]`. The IMP
  layer must not `mmap` a fresh 8 MiB stack per dispatch.
- **Host stack depth**: each nesting level costs gate frame + interpreter C
  frames on the *host* stack. Secondary host threads may have only 512 KiB;
  the §6.1 depth cap (64) turns overflow into a named abort. Threads known
  to fire IMPs should be created with enlarged stacks (36 §6.1/45 §6.1
  precedent) — noted, not enforced here.

Two process-lifetime arenas, each `mmap` RW + `add_region` **once** at init
(no per-call region entries — the 65536 cap is for images, not calls):

- **sret arena** (step 5): 1 MiB bump allocator with a size-class free list.
  A slice is freed back to the list after the step-7 copy-out. Contract:
  the guest must not retain the `x8` pointer past return — AAPCS sret
  buffers are caller-owned, and the host caller here is the trampoline,
  which consumes and releases. Alignment per the type's `align`.
- **Guest SEL-string arena** (fallback for §7.4 if 35's guest selector table
  is absent): bump allocator handing out process-lifetime copies of selector
  text, cached by string; guest `_cmd` values point here. If 35 lands first,
  this arena is deleted and `tl_guest_sel_for_text()` (35 §3.3) is called
  instead — one or the other, never both (two guest SEL universes for one
  image is the bug 11 §7 exists to prevent).

### 6.4 Failure mapping — abort, never fabricate

`tl_guest_call` returns 0 only on sentinel return. Everything else is a
loud process abort **inside the gate** (`fprintf(stderr, ...)` +
`abort()`), naming `owner_desc`, selector, types, `orig_imp`, current guest
`pc`, and nesting depth:

| Condition | Behaviour |
|---|---|
| Signature `UNSUPPORTED` (§7.1) | abort at first dispatch to that method |
| `tl_guest_call` rc = step-budget (124-class) | abort; note `steps` is per-activation (36 §4.2 honesty note) — a pathological IMP loop is bounded by its own run, not by cumulative budget, in v1 |
| `tl_guest_call` rc = bad-pc / unsupported-insn / BRK / HLT (126-class) | abort with guest pc (the interpreter already printed its line; the gate adds IMP context) |
| Guest memory fault (`rd_mem`/`wr_mem` pad) | **Existing fatal path stands** (exit 139 / `_exit(128+sig)` from `fault_handler`) — there is no recoverable channel to add in v1, and the gate simply never resumes. Documented, not hidden. |
| Guest `objc_exception_throw` reaches the emulated runtime | abort naming the exception if known; conversion to a host `NSException` throw is follow-up §12.1 (08 §9) |
| sret contract violated (`result.x[0] != x8`) | abort; do not copy from a guest-chosen pointer |
| Depth cap exceeded (§6.1) | abort with depth + selector |
| `orig_imp` fails §6.2 step-3 re-validation | abort |

Rationale (08 §5.2, unchanged): a garbage `rax` resumed into AppKit is
undebuggable; a named abort in the trampoline is not.

### 6.5 State hygiene

- **Host errno / MXCSR / x87 control word**: gate save/restore (§5.2). Guest
  `errno` accesses go through the guest binding, never host TLS.
- **Guest entry state**: the engine zeroes `Cpu` (NZCV `false`, `x19–x28`
  zero — a leaf entry like a thread start, 36 §4.2 step 3). `Cpu` today has
  **no `fpsr`/`fpcr` fields** (§1); this spec adds none. When/if FP-status
  fields land (FP spec), they join the zeroing and nothing else here changes.
- **DF**: cleared by the gate on entry and exit (§5.2). The C side obeys
  SysV as compiled; the guarantee being made is gate-shaped, not
  interpreter-shaped.
- **Autorelease pools / exceptions**: the proxy/runtime specs own them; this
  layer's obligations are errno/FP hygiene and never unwinding through host
  frames (§6.4).

---

## 7. Signature parsing and SysV ↔ AAPCS64 marshaling

08 §6 is adopted with one structural correction: a composite argument's
SysV placement is per-*eightbyte* (INTEGER in a GP reg, SSE in an `xmm`
reg — possibly both for one struct), so placement is stored as piece lists,
not the single `host_reg`/`guest_reg` pair of 08 §6.2.

### 7.1 Parse lifecycle

Lazy, once per entry, under `e->sig_lock`: `UNPARSED → READY | UNSUPPORTED`
(atomic publish, release — 08 §3.1 pattern). The lock is never held across a
guest run; concurrent first-dispatches serialise on the parse only. Parse
failure is sticky (`UNSUPPORTED` → §6.4 abort at every dispatch). Eager
parse at registration was considered and rejected: it would reject images
over a method host code never sends (08 §12.5's anticipated non-issue is
acceptable at first-dispatch cost).

### 7.2 Types, classifiers, placement storage

Parser scope (08 §6.2, unchanged): primitives `cCsSiIlLqQfdBv*`, `@`, `:`,
`#`, `^type`, `[n type]`, `{name=…}`, `(name=…)`, with qualifiers
(`r n N o O R V`) and frame offsets skipped. Recursion depth cap 32;
malformed input → `UNSUPPORTED`. `UNSUPPORTED` classes: opaque/typedef
names with no size, bitfields, `long double`, `_Complex`, half-precision,
vectors > 128 bit, HFA leaves > 4. Sizes/alignments come from the parsed
tree itself (the existing `NSGetSizeAndAlignment` shortcut is *not* reused
for anything the classifiers must decompose — it cannot answer placement
questions).

Two classifiers walk the same tree (08 §6.2 rules, summarised):

- **AAPCS64/Darwin**: HFA (≤4 identical FP leaves, nested) → `v` regs, one
  per element; non-HFA composite ≤ 16 B → `x` regs (`ceil(size/8)`, odd
  starting reg permitted on Darwin); > 16 B → stack; `sizeof(result) > 16`
  or non-registerable → `x8` indirection.
- **SysV x86_64**: eightbyte classification with merging; > 2 eightbytes,
  unaligned, or bitfield → MEMORY (stack by value; sret pointer for
  returns). A 128-bit vector is one `xmm` piece.

```c
typedef enum { TL_PIECE_GP, TL_PIECE_FP, TL_PIECE_STACK } TlPieceKind;
typedef struct {
    TlPieceKind kind;
    uint8_t     reg;    /* GP idx 0..5 (rdi..r9) / FP idx 0..7, or unused */
    uint32_t    off;    /* byte offset within the argument temp / stack   */
    uint32_t    len;    /* bytes this piece carries                       */
} TlPiece;
typedef struct {
    uint32_t size, align;
    int      obj_kind;  /* 0 = none, 1 = `@`, 2 = `#`, 3 = `:`            */
    TlPiece  host[4];  int nhost;   /* SysV placement, pieces in order    */
    TlPiece  guest[4]; int nguest;  /* AAPCS placement                    */
} TlArgSig;
typedef struct {
    TlArgSig *args; int nargs;      /* includes self (0) and _cmd (1)     */
    TlArgSig  ret;
    int ret_sret_host, ret_sret_guest;
    size_t host_stack_bytes, guest_stack_bytes;
    int variadic;                   /* §7.3 known-table methods only      */
} TlImpSig;
```

Placement counters are anchored by classifying self/`_cmd` like any other
argument (08 §6.2) — which also absorbs the SysV sret shift (`rdi` = sret
ptr, self→`rsi`, `_cmd`→`rdx`) before GP numbering starts. A piece count
over 4 on either side is `UNSUPPORTED` by construction (HFA ≤ 4; SysV
registerable composites ≤ 2 eightbytes; MEMORY collapses to one stack piece).

### 7.3 Argument/return transfer

The transfer engine is temp-centric (08 §6.3/§6.4 — register-to-register
shortcuts are invalid whenever the two classifiers disagree on kind):

```
for each arg i (after self/_cmd anchoring):
    zero temp[size]                       (≤256 B stack; malloc above)
    for each host piece:  copy piece bytes from ctx.gp / ctx.xmm /
                          ctx.host_stack + host_off   into temp + piece.off
    object-typed scalar pieces: translate the pointer value (§7.4)
    for each guest piece: copy temp + piece.off  into call.x / call.v /
                          staging + guest_off
for each return (mirror image, §6.2 step 7):
    collect guest pieces into temp, validate sret contract if any,
    memcpy temp → host sret buffer if ret_sret_host,
    distribute per host pieces into ctx.ret_gp / ctx.ret_xmm
```

Rules that follow from the piece model and are not negotiable:

- **Independent numbering is the whole game**: the *i*-th FP argument is
  never the *i*-th argument. `convertPoint:toView:` (§7.5) puts the second
  argument in `v0` and the third in `x2`.
- **Sub-64-bit scalars** copy verbatim; extension is the guest caller's
  business on both ABIs (08 §6.3).
- **Stack packing is per-argument at natural alignment** into staging;
  `guest_stack_bytes` is rounded so the guest `sp` stays 16-aligned
  (§6.2 step 6's reserve arithmetic).
- **sret cross cases** all fall out of the temp: SysV-MEMORY+AAPCS-regs
  (≤16 B): host sent `rdi` sret ptr, guest returned in regs → regs→temp→
  host buffer, `ret_gp[0] = rdi`. Guest-sret+host-regs is impossible
  (AAPCS threshold > 16 B is SysV MEMORY too) — asserted in the classifier,
  not handled at runtime.
- **Variadic IMPs**: type encodings list fixed args only. A `.` marker in
  the encoding (existing `try_msgsend` convention) or a table hit is
  required; the table (`static const struct { const char *sel; int
  n_fixed; }`, initially **empty**) marks known variadic selectors. For a
  known one: fixed args as above; remaining host GP/`xmm` state (SysV
  registers continue in order, `al` = vector count from the gate) is
  spilled to the guest stack as 8-byte slots in order — Darwin AAPCS64
  puts *every* variadic argument on the stack. Unknown variadic →
  `UNSUPPORTED`. (AppKit delegate/datasource IMPs are non-variadic in
  practice; this path is correctness, not volume.)

### 7.4 Object and SEL translation hooks

```c
uint64_t tl_imp_xlate_in (TlImpEntry *e, int arg_index, int obj_kind, uint64_t host_ptr);
uint64_t tl_imp_xlate_out(TlImpEntry *e, int obj_kind, uint64_t guest_ptr);
typedef uint64_t (*TlImpObjXlate)(TlImpEntry *e, int arg_index, uint64_t ptr);
void tl_imp_set_obj_translators(TlImpObjXlate in_fn, TlImpObjXlate out_fn);
```

- **Default (NULL hooks): identity.** Correct for dual-valid pointers:
  identity-mapped guest buffers, `nil` (0↔0 always, checked first).
- **Proxy-registered hooks** (sibling spec owns the mapping): `@`/`#`
  args + self `host_id → guest_proxy_id`; `@` returns (and self-returns)
  reverse. Applied per scalar object piece only — never inside struct
  bytes (a struct containing an `id` field is *not* deep-translated;
  documented limitation, matches 08 §6.5's scope).
- **`:` (SEL)** is never identity: host SEL → text (`sel_getName` via the
  cached host-runtime pointers) → guest SEL VA (`tl_guest_sel_for_text()`
  from 35 §3.3, or the §6.3 fallback arena). Reverse for SEL returns. A
  host SEL pointer passed raw into guest code compares unequal to every
  guest SEL (07 §7.2) — this is a correctness cliff, not a style point.
  Host SELs themselves come from the shared `sel_registerName` cache used
  by `try_msgsend` (§8) — one text→host-SEL cache, not two.

### 7.5 Worked examples (acceptance fixtures reuse these)

- **`-(long)indexOfObject:inRange:`** `q24@0:8@16{_NSRange=QQ}24` — host:
  `rdi rsi rdx rcx r8` → guest: `x0 x1 x2 x3 x4`. Both sides agree the
  range is a GP pair; the temp is still used.
- **`-(CGPoint)convertPoint:toView:`** `{CGPoint=dd}32@0:8{CGPoint=dd}16@24`
  — host `xmm0,xmm1,rdx` → guest `v0,v1,x2`. Return `v0,v1 → xmm0,xmm1`.
- **`struct Mix { long i; float f; }`** — SysV: eightbyte0 INTEGER (GP),
  eightbyte1 SSE (`xmm0`); AAPCS: 8 B non-HFA → GP pair. Temp:
  `temp[0..8)=i, temp[8..12)=f` → `x2=i, x3=(u64)f_bits`. The
  discriminating fixture: any register-to-register shortcut fails it.
- **`-(NSRect)frame`** — 4×`double` HFA: `xmm0–3 ↔ v0–3`, no sret either
  side (hence `ret_xmm[4]` in §5.1). Contrast a >16 B non-HFA return:
  dual-sret path, `x8` guest buffer, `rdi` host buffer, validated
  `x0 == x8` before copy-out.

## 8. API surface, files, build

| Function | Caller | Notes |
|---|---|---|
| `tl_imp_register_method(desc)` | proxy builder / grafter / scan | §4.1; entry + stub, no installation |
| `tl_imp_install_on_host_class(e, cls, is_meta)` | proxy builder (path 1) / grafter (path 2) | `class_addMethod`/`class_replaceMethod` with stub |
| `tl_imp_install_expanded_list(e, owner_list_ptr)` | scan fallback / harnesses | §4.2 path 3 |
| `tl_imp_patch_list_in_place(list_va, count)` | scan fallback, load-time only | §4.2 path 4; records `e->slot` |
| `tl_imp_on_guest_set_imp(e, new_guest_imp)` → prev guest IMP | 35 emulated runtime | §4.4 |
| `tl_imp_on_host_set_imp(e, new_imp)` | host-side hook (if surfaced) | §4.4 alias/swapped/foreign rules |
| `tl_imp_stub_entry_for_addr(addr)` | interpreter loop head (§4.5) / validation | arithmetic, lock-free |
| `tl_imp_invoke(ctx)` | asm gate only | §6.2; void, results in ctx |
| `tl_imp_invoke_from_guest(e)` | interpreter stub-range check | §4.5/§6.2 step 8 |
| `tl_imp_parse_sig(types, &sig)` | registry (lazy) | §7.2; pure — unit-testable without guest state |
| `tl_imp_set_obj_translators(in, out)` | proxy design | §7.4; NULL = identity |
| `tl_guest_sel_for_text(text)` *(35's, consumed not owned)* | `tl_imp_xlate_*` | §7.4; fallback arena §6.3 if absent |

Files: `src/imp_trampoline.h`, `src/imp_trampoline.c`,
`src/imp_trampoline.s` (gate only — stubs are byte-generated in C, §3.2),
plus the shared-type extraction: move `objc_skip_quals` / `objc_type_end` /
the `objc_rt_init` host-pointer cache / text→host-SEL cache out of
`src/hostcall.c` into `src/objc_types.{c,h}` used by both `try_msgsend` and
this spec (mechanical move, no behaviour change; `objc_classify` itself
stays hostcall-local because its HFA-only answer is insufficient here —
§1). Build: add `src/imp_trampoline.c src/objc_types.c` to `tl_SOURCES` in
`Makefile.am` and regenerate (or hand-edit the generated `Makefile`
identically, matching how the sibling split did it), and an
`imp_trampoline.o` rule mirroring `host_call.o` (`Makefile:1310`). No new
link libraries: host libobjc entry points are resolved through the existing
`dlsym` cache pattern (§1).

---

## 9. Concurrency, lifecycle, fork

- **Lock discipline (one sentence):** the registry lock and `sig_lock` are
  held only for registration, installation, swizzle bookkeeping, and
  signature parsing — **never across a guest run**, because guest code
  re-enters dispatch (35 §3.4's rule, same reason).
- **Threads:** the gate needs no pre-existing guest state (§5 ctx is on the
  host stack; §6.3 stack selection handles both nested and foreign). The
  only TLS is what the engine already has (`cpu`, depth) plus the §6.1
  counter. Gate, registry dispatch lookups, and arenas are safe for
  concurrent first-dispatch from N host threads: sig parse serialises,
  stub slots are published before any list links them, `orig_imp` reads are
  atomic.
- **Entries/stubs/arenas are process-lifetime.** No deregistration, no
  class unload, no stub-slot reuse. A guest image unload that host libobjc
  believes in would orphan stubs — unsupported, loudly, per 08 §8.
- **Fork:** the child inherits RX stub chunks, entries, and baked gate
  addresses (all position-independent post-load state). Hazards are the
  usual ones: a fork *during* sig-parse or chunk-fill under lock — v1
  assumes no guest `fork` races IMP registration (same assumption class as
  08 §8 / 36's atfork notes). `pthread_atfork` hardening is a follow-up if
  a corpus binary forks mid-dispatch.

## 10. Failure-mode summary

| Situation | Behaviour |
|---|---|
| Opaque/bitfield/`long double`/`_Complex`/half/>128-bit vector in encoding | entry `UNSUPPORTED`; first dispatch aborts naming class+sel+types (§6.4) |
| Guest IMP faults, unsupported insn, BRK/HLT, bad pc | engine rc ≠ 0 → abort with IMP context (§6.4); memory faults take the existing 139 path |
| Guest pc lands in stub arena mid-slot | abort (§4.5) — a corrupt IMP word, never a guess |
| Guest throws (`objc_exception_throw`) | abort v1; host-`NSException` conversion §12.1 |
| sret `x0 != x8` | abort; no copy from guest-chosen pointer |
| Nesting depth > 64 | abort with depth + selector |
| Unknown variadic | `UNSUPPORTED` (§7.3) |
| Block-typed arg/return reaching guest code raw | passes the §7.4 hook if one recognises it; otherwise guest deref faults loudly via interpreter bad-pc — block proxies are 36's layer (§12.2), not this spec's |
| Registration validation fails (§3.1) | registration returns NULL, caller fails the load/install loudly — no half-entry, no stub published |

## 11. Build order and acceptance

**Step 1 — engine prerequisite (R1).** If 36 §4.2 has landed, consume it;
else implement minimally: `run_interp_until(sentinel)` loop-head change +
shared sentinel page + `tl_guest_call` with the §6.1 stack-payload
extension, depth cap 64. Gate: `make test` green, legacy `run_interp`
callers byte-behaviour-identical (nested-run fixture: a `qsort`-comparator
style callback at depth 3).

**Step 2 — type extraction + parser.** Move helpers per §8; implement
`tl_imp_parse_sig` + both classifiers. Gate: golden-vector unit tests over
encodings for `NSRange`, `CGRect`, `CGPoint`, `struct Mix`, `__int128`
return, 128-bit vector, nested HFA, `[4d]`, opaque `{Opaque}`, bitfield
struct, `long double` → `UNSUPPORTED`, malformed string → `UNSUPPORTED`.
Parser tests need no guest binary.

**Step 3 — registry, stubs, gate asm.** Arena + entries + `_tl_imp_gate_common`
(`clang -arch x86_64 -S` the errno call spelling and pin it).
Gate: a C harness `dlopen`s/registers a hand-written guest function
(a tiny arm64 blob loaded through the test loader) and calls the stub
directly from C as an `IMP`-shaped function pointer: GP add, FP twice —
**and** the preservation harness: caller sets sentinel values in
`rbx`/`r12–r15`, `errno`, MXCSR rounding mode; calls through the stub; all
five come back intact.

**Step 4 — marshaling + nested invoke.** §6.2/§7.3 complete. Acceptance
fixtures (guest arm64 binary defining a class; host harness dispatching via
the registered stub through a proxy-shaped host class or path-3 list):
(1) GP `add:to:`; (2) FP `twice:`; (3) `CGPoint` HFA round-trip;
(4) `NSRange` GP-pair struct arg; (5) `struct Mix` (§7.5 — the
discriminator); (6) >16 B struct-return sret (guest buffer copied out,
host buffer correct, `x0 == x8` validated); (7) SysV-MEMORY/AAPCS-register
sret cross-case; (8) SEL-typed argument (guest `_cmd` equality asserted
inside the guest IMP against its own selref) and `id` return identity;
(9) nested depth ≥ 3: guest → host import (harness callback) → stub →
guest → host import → stub; (10) foreign-thread dispatch: a fresh host
`pthread` with no guest history calls the stub 1000×; (11) 8-thread
concurrent dispatch smoke (§9); (12) swizzle: `method_exchangeImplementations`
guest-side + host-side both visible, guest `method_getImplementation`
returns the guest IMP, host returns the stub; (13) guest-direct: guest
code calls an IMP captured host-side (§4.5) and gets the right result.

**Step 5 — installation paths.** Proxy/graft consumption (§4.2 paths 1–2)
behind the sibling specs' builders; scan fallback + expanded-list path 3
for harnesses; path 4 only with a synthetic large-list fixture proving
load-time-only patching. Negative controls run as child processes:
unsupported-encoding method → SIGABRT with the §6.4 diagnostic on stderr;
sret-contract violation (guest IMP scribbles `x0`) → abort; depth-cap
recursion → abort naming the selector.

**Step 6 — regressions.** `make test` (full C fixture suite) and the
host-only MiniApp shape (`make app`) unchanged — IMP code must be inert
until a guest class is host-visible.

Traceability: `TL_TRACE_IMP=1` logs registration (owner, sel, stub,
orig_imp), first parse result, and per-dispatch depth/staging sizes at the
same verbosity as `TL_TRACE_IMPORTS` lines elsewhere; default silent.

## 12. Explicit follow-ups (not v1)

1. **Host `NSException` conversion** for guest-thrown exceptions (§6.4) —
   needs the runtime spec to define the mapping.
2. **Block proxies as IMP arguments/returns** (36's host-block clones) and
   `method_getImplementation` of block-backed IMPs.
3. **Proxy instance translation** landed by the proxy spec replaces the
   §7.4 identity default; this spec's hooks are the seam, already shaped.
4. **16-byte rel32 stubs** (§3.2) if profiling shows arena footprint
   mattering — requires the ±2 GB arena-placement guarantee.
5. **Cumulative step budget** across nested activations (§6.4) if a corpus
   binary evades `TL_MAX_STEPS` by nesting.
6. **`pthread_atfork` hardening** (§9) and eager sig-parse if first-dispatch
   parse cost ever shows up in a profile.

**Summary of the rule:** guest IMPs are never host-callable and host lists
never contain them — every host-visible IMP word is a stub (§2/§4); the
stub's only job is to land in one assembly gate that saves the whole SysV
argument state (§5); and the gate's C half marshals by signature into a
fresh, sentinel-terminated nested guest run (§6/§7) — reusing the one
nestable engine (36) over the snapshot the guest runtime owns (35), and
aborting by name whenever it cannot be sure, instead of resuming AppKit on
a guess.


