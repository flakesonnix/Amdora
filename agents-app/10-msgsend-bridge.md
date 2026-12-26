# 10 — `objc_msgSend` Bridge: Guest → Host Trampoline Interception

**Scope.** A guest (arm64/Darwin AAPCS64) program sends an Objective-C
message. Its code does `bl _objc_msgSend` (or a sibling entry point), which
the loader has bound to a host trampoline: the interpreter sees PC land on
the host `objc_msgSend` address and would normally run the generic
AAPCS64→SysV host-call path (`tl_host_call` / `tl_host_call_fp` in
`src/host_call.s`, dispatched by name in `host_call_dispatch()` in
`src/tl.c`). **This document designs the interception that must happen
instead** — before any host call — because `objc_msgSend` is not an
ordinary C function:

1. The **receiver may be a host object or a guest object**. A guest
   object's class lives in the emulated guest runtime and its methods'
   IMPs are *guest* (arm64) code. Handing such a receiver to the host
   runtime's `objc_msgSend` either misses the method entirely or, worse,
   resolves a guest IMP and calls it natively as x86_64 SysV code →
   crash inside interpreted guest code's address space.
2. The **selector is a guest string**. A guest `SEL` is a pointer to an
   interned C string in guest memory. It is not a host `SEL`.
3. **Arguments arrive in AAPCS64 banks** (`x0–x7`, `v0–v7`, `[sp]` overflow,
   `x8` indirect-result) and must be re-placed in **SysV banks**
   (`rdi,rsi,rdx,rcx,r8,r9`, `xmm0–xmm7`, stack overflow, hidden `sret`)
   according to the *method's signature* — including FP/vector/struct
   arguments and struct/FP returns, where the correct host entry point
   (`objc_msgSend` vs `objc_msgSend_stret` vs `objc_msgSend_fpret`) is a
   function of the return type under SysV rules, which do **not** match
   the arm64 rules the guest caller obeyed.

**Verdict:** never blind-forward a message to the host. Intercept every
`_objc_msgSend*` import in dispatch, classify (entry-point variant,
receiver domain, selector), resolve the method *in the bridge* to learn
the IMP's origin, then execute in exactly one of two domains:

- **Guest IMP** → re-enter the interpreter at the IMP with guest registers
  intact (`pc := IMP`; `x30` already holds the caller's return address).
- **Host IMP** → obtain the method's type encoding, capture arguments from
  the guest banks into a canonical form, re-place them per SysV, call the
  correct host `objc_msgSend*` variant through a new full-frame gate,
  convert the result back into the guest banks.

Everything else (guest runtime class/method-list layout, proxy objects for
host↔guest object identity, ARC/release interception, blocks,
host→guest callback trampolines) is owned by sibling agents in this
series and is referenced here only as named dependencies (§11).

---

## 1. Where interception happens

### 1.1 The existing dispatch seam

Two dispatch designs exist in this tree and the bridge must hook both at
exactly one place each:

| Path | Where PC-hit is detected | Hook |
|---|---|---|
| Shipped `tl.c` | `run_interp()`: `import_name_for_pc(cpu.pc)` → `host_call_dispatch(name, fn)` (`src/tl.c:635`) | Top of `host_call_dispatch()`, before the `pthread_*`/`dlsym`/math-FP/variadic special cases: if `name` is a msgSend symbol, call `tl_objc_msgsend_dispatch()` and return. |
| `trampoline.h` design | `tl_trampoline_dispatch(table, cpu, idx)` (`src/trampoline.h:237`) | Same check on `entry->symbol` before `tl_host_call_gate()`. |

`host_call_dispatch` already proves the pattern: it intercepts
`pthread_create`, `dlsym`, known libm names, and printf-family variadics
by exact name *instead of* generic marshaling. msgSend joins that list —
it is a dispatch operation, not a call.

Two consequences of the shipped detection mechanism, handled explicitly:

- **Detection is by PC value.** The loader binds the guest's
  `_objc_msgSend` import slot to the host function address
  (`dlsym("objc_msgSend")` via `resolve_symbol()`), so guest `bl` to the
  stub lands the interpreter PC exactly on the host address and
  `import_name_for_pc` matches. The bridge must run *before* that
  address is ever called.
- **Address-taken messages.** Guest code that takes `&objc_msgSend` as a
  function pointer (rare but legal; also how a hand-built IMP trampoline
  might be installed) sees the host address, and calling through it still
  lands PC on the host address → still intercepted. If `_objc_msgSend`
  appears as a *method IMP* in a guest method list (e.g. installed by
  `method_setImplementation` with the imported address), IMP-origin
  classification (§4.3) recognises the value as a known msgSend host
  address and treats it as "bridge lookup starts here" rather than as
  executable code.

### 1.2 Entry-point classification

The loader/dispatch table maps each imported name to a `TlMsgSendKind`.
Names below are as stored after the existing one-leading-`_` strip
(`resolve_symbol`/`tl_trampoline_add` conventions).

| Guest symbol | Guest convention (arm64 caller) | Notes |
|---|---|---|
| `objc_msgSend` | `x0=self, x1=sel, x2..=args`; `x8=sret` if indirect struct return; FP ret in `v0` | The only variant arm64 clang emits for ordinary messages. |
| `objc_msgSendSuper2` | `x0=self, x1=super_class, x2=sel, x3..=args`; `x8` as above | What modern clang emits for `[super …]`. Sel is **not** in `x1`. |
| `objc_msgSendSuper` | `x0=&objc_super{receiver,super_class}` (guest memory), `x1=sel, x2..=args` | Legacy/public form; also emitted by clang for some targets. |
| `objc_msgSend_stret` | *Not emitted by arm64 clang* (`OBJC_ARM64_UNAVAILABLE` in `objc/message.h`). If a hand-written guest imports it, assume SysV-legacy layout: `x0=sret, x1=self, x2=sel, x3..=args` | Must still classify, never blind-forward. |
| `objc_msgSendSuper_stret` | Legacy: `x0=sret, x1=&objc_super, x2=sel` (assumed layout as above) | Same. |
| `objc_msgSend_fpret`, `objc_msgSend_fp2ret` | *Not used on arm64* per `objc/message.h` (x86-64-only: `long double`, `_Complex long double` returns). If imported by guest asm, `x0=self, x1=sel` | Their presence is a hint about the *host* return handling, §6.4. |
| `_objc_msgForward`, `_objc_msgForward_stret` | `x0=self, x1=sel` | IMP value, not normally called directly; classified so a guest IMP-slot containing it is recognised (§8). |

Crucial asymmetry the design is built around: **on arm64 the variant is
chosen by the guest caller's convention, but the host variant must be
chosen again by the bridge from the SysV classification of the return
type.** Guest `objc_msgSend` + `x8` can become host `objc_msgSend_stret`;
guest plain `objc_msgSend` returning `CGRect` in `v0–v3` (HFA) can become
host `objc_msgSend_stret` too (§7.2). The guest symbol name therefore
contributes only *input layout*, never the output entry point.

---

## 2. Canonical message form

All variants are normalised, before any decision, into one canonical
description. This is the only internal representation the rest of the
bridge uses.

```c
typedef enum { TL_MSG_PLAIN, TL_MSG_SUPER2, TL_MSG_SUPER,
               TL_MSG_STRET_GUEST, TL_MSG_SUPER_STRET_GUEST } TlMsgVariant;

typedef struct {
    TlMsgVariant variant;
    uint64_t receiver;        /* after super-struct deref / stret shift  */
    uint64_t super_class;     /* SUPER/SUPER2 only; else 0               */
    uint64_t guest_sel;       /* guest SEL pointer (string in guest mem) */
    uint64_t guest_sret;      /* x8 buffer, or x0 for guest stret; 0 n/a */
    /* argument source homes, in source order, *excluding* self/sel:
       GP args from x2.., FP args from v0.., overflow from [sp] --
       interpreted per signature in §6. Nothing is copied yet.          */
} TlMsgCanon;
```

Normalisation per variant (register `x2..` shift for SUPER2/stret forms
is *not* done by rewriting guest registers here — see §6.1; capture reads
through the variant offset):

| Variant | receiver | super_class | sel | first GP arg home |
|---|---|---|---|---|
| PLAIN / FP | `x0` | — | `x1` | `x2` |
| SUPER2 | `x0` | `x1` | `x2` | `x3` |
| SUPER | `rd_mem(x0+0)` | `rd_mem(x0+8)` | `x1` | `x2` |
| STRET_GUEST | `x1` | — | `x2` | `x3`; `guest_sret = x0` |
| SUPER_STRET_GUEST | `rd_mem(x1+0)` | `rd_mem(x1+8)` | `x2` | `x3`; `guest_sret = x0` |

`rd_mem` is the interpreter's fault-recovering guest read (`src/tl.c:76`);
a faulting super-struct pointer is a guest bug → fatal diagnostic naming
the variant, never a host dereference.

For PLAIN on arm64, `guest_sret = cpu.x[8]` when (and only when) the
resolved return type is an indirect-result type — but `x8` is only
meaningful once the signature is known (§5), so normalisation records
raw `x8` and §6 decides. A stale `x8` in a non-struct-returning message
must be ignored.

---

## 3. Selector translation

| Step | Rule |
|---|---|
| Read | Copy the NUL-terminated string at `guest_sel` byte-by-byte via `rd_mem`, cap 4096 bytes; unterminated/over-cap/NULL → fatal `bad SEL` with PC. Never pass the guest pointer onward. |
| Host SEL | `sel_registerName(copy)` on first sight; cache `guest_sel ptr → {host SEL, owned string}` in a bridge table (mutex-guarded, §9). Host SELs are interned by the host runtime; the bridge only ever passes host SELs to host code. |
| Guest SEL | Guest method lookup (§4) matches on the guest string / guest-interned pointer through the emulated runtime's own table — the bridge passes `guest_sel` unchanged to that layer. |
| SEL-valued *arguments* | If a later argument's encoding type is `:` (SEL), apply the same translation to that argument's value during capture (§6.2). `sel_getName` round-trips are the runtime agent's concern. |

Why not pass the guest pointer as the host SEL "since it's all one
address space"? Three independent failures: the host runtime interns and
may retain/free its own copy and compare SELs by pointer identity against
*its* table; guest strings are mutable guest memory the guest may reuse;
and a guest SEL that was never host-interned will miss every host method
cache that keys on the canonical host SEL. Copy-and-register is cheap
after the first sighting and is the only sound option.

---

## 4. Receiver discrimination and bridge-side resolution

This is the heart of the design. **The bridge performs its own method
lookup.** Delegating lookup to host `objc_msgSend` is what crashes:
the host runtime would look up the receiver's class in the *host* table,
find (or not find) an IMP, and tail-call it with SysV registers. If that
IMP is a guest IMP — a guest class's method, or a guest category method
on a host class — the first guest instruction executed natively is an
arm64 encoding interpreted as x86_64. Interception exists precisely to
make that call impossible.

### 4.1 Receiver domains

Every non-nil receiver is exactly one of:

| Domain | Meaning | Identification |
|---|---|---|
| `HOST` | Real host object/Class minted by host code (returned to guest by an earlier bridged call/syscall). Numeric value passes through. | Exact hit in host-object registry; fallback: pointer outside all guest regions **and** `object_getClass()` (host runtime) returns a class in the host-class registry (§4.2). |
| `GUEST` | Object allocated in guest heap/`__DATA` by the emulated guest runtime; `isa` → guest class (in guest regions). | Exact hit in guest-object registry; fallback: pointer in guest regions (`in_regions`, `src/tl.c:67`) and first word (`isa`) is a guest-class-registry hit. |
| `PROXY` | Guest-allocated wrapper the bridge (proxy agent) registered against a host object it represents to guest code (guest subclass of a host class, or a host object materialised as a guest-shaped object). | Exact hit in proxy map `{guest_ptr ↔ host_id}`. Unwrap for host IMPs, keep guest pointer as `self` for guest IMPs. |
| `CLASS_GUEST` / `CLASS_HOST` | The receiver *is* a Class (message to a class object → metaclass dispatch). Stored as distinguished registry membership of the receiver value itself, checked before any dereference. | Receiver value ∈ guest-class set / host-class set. |
| `TAGGED` | Tagged pointer (small-value optimisation; host flavours such as small integers exist on x86_64 libobjc). Low bits are payload; **must never be dereferenced** looking for `isa`. | Tag-mask test learned from the host runtime / registered tagged schemes; exact registry hit wins over the mask test. Host-tagged → `HOST` domain (host `msgSend` handles them internally). Guest-tagged schemes trap in phase 1 unless the guest-runtime agent registers a scheme. |
| `NIL` | `0`. | §8.1. |

### 4.2 Discrimination algorithm (order is normative)

Registries are authoritative; address heuristics are only a fallback for
values the bridge has not seen minted (e.g. a host singleton obtained via
a bridged `objc_getClass` result that bypassed registration, or a guest
object allocated by guest code through the emulated runtime). *Never*
deref an unclassified pointer with a raw host load — use the
fault-recovering `rd_mem`-style read, because a wild guest pointer
recovers via the interpreter's SIGSEGV `siglongjmp` path, while a raw
host deref in bridge code kills the translator process.

```
classify(receiver):
  if receiver == 0                          -> NIL
  if receiver in host_registry (exact)      -> HOST        (incl. host Classes, host tagged)
  if receiver in guest_registry (exact)     -> GUEST       (incl. guest Classes)
  if receiver in proxy_map (exact)          -> PROXY
  if is_tagged(receiver)                    -> HOST if host-tag scheme else TRAP
  if in_guest_regions(receiver):
      isa = rd_mem_safe(receiver)           -> fault => TRAP(bad receiver)
      if isa in guest_class_set             -> GUEST
      if isa == guest_proxy_class           -> PROXY (then proxy_map lookup; miss => TRAP)
      else                                  -> TRAP(unknown guest isa: ptr, isa)
  else:
      cls = host_object_getClass(receiver)  -> only now is a host call safe
      if cls in host_class_set              -> HOST
      else                                  -> TRAP(unknown receiver domain)
```

Notes:

- Class-as-receiver needs no dereference at all: registry membership of
  the value itself decides, and the *start class* for lookup becomes its
  metaclass in the same domain.
- For `SUPER`/`SUPER2`, discrimination runs on `receiver`, and
  `super_class` is discriminated the same way. A guest `objc_super`
  naming a host superclass (guest subclass `[super …]`) is the common
  mixed case, §4.4.
- Registries are populated at mint time by the owning agents: host
  registry on every bridged return of a host `id` (§6.5), guest registry
  by the emulated runtime's allocation path, proxy map by the proxy
  agent. Bridge dispatch only *reads* them (plus inserts on host-return
  registration). Weak-key semantics for the host registry (objects die)
  are the proxy/ARC agent's problem; here a stale entry is harmless
  because membership is checked by exact pointer and a freed-and-reused
  host address re-registers identically.

### 4.3 Bridge-side resolution: IMP origin decides the domain

Resolution walks the class chain **in superclass order across domains**
(a guest class's `super` pointer may name a host class and vice versa for
shadow/host-mirror classes), consulting, per class:

1. **Guest/shadow method table** for that class — guest classes'
   emulated method lists, plus guest *categories on host classes*
   registered by the category-load hook as shadow entries keyed
   `(host_class, sel_string) → guest IMP`. A hit here is a **guest IMP**
   even though the class is a host class. This check must precede the
   host runtime lookup, or a guest category override on a host class
   would be shadowed by the host IMP the bridge then calls — and the
   inverse order (host first) is exactly the crash §4 exists to prevent
   when the category *is* the implementation.
2. **Host runtime** (`class_getInstanceMethod` / `class_getClassMethod`
   for metaclass starts, then `method_getImplementation` +
   `method_getTypeEncoding`) if the class is a host class. A hit is a
   **host IMP**.

The first hit in chain order wins (normal override semantics, including
across the domain boundary). The result is cached (§9) as:

```c
typedef enum { IMP_GUEST, IMP_HOST, IMP_BRIDGE_FORWARD, IMP_NONE } TlImpOrigin;
typedef struct {
    TlImpOrigin origin;
    uint64_t imp;          /* guest PC or host fn ptr, per origin */
    char *encoding;        /* owned copy, host IMPs only (§5)     */
    uint64_t host_class;   /* class that provided a host IMP      */
    uint64_t generation;   /* runtime-generation stamp, §9        */
} TlResolvedMethod;
```

IMP-origin classification for values pulled from guest method lists:
pointer inside guest executable regions → `IMP_GUEST`; equal to a known
host msgSend address (§1.1) → bridge re-lookup; equal to a known host
IMP (from `method_getImplementation` on the host side) → `IMP_HOST`;
equal to `_objc_msgForward` (guest or host flavour) → forwarding (§8);
anything else → trap at resolution time, not at call time.

**Execution-domain rule:**

| IMP origin | Receiver domain | Action |
|---|---|---|
| GUEST | GUEST / CLASS_GUEST | Guest jump (§7.1). No signature needed. |
| GUEST | PROXY | Guest jump with `self` = guest proxy pointer (guest IMPs expect guest-shaped self). |
| GUEST | HOST / CLASS_HOST | Guest jump **only if** the shadow entry is flagged layout-compatible (the proxy/layout agent has registered an ivar-offset shadow for the host class, or the entry is a registered ivar-free category). Otherwise trap `guest IMP on host receiver (class, sel)`. Rationale: the guest IMP computes host-ivar offsets from *guest-compiled* layout metadata; that is sound only where bridge layout shadowing guarantees the offsets. |
| HOST | HOST / CLASS_HOST | Host call (§6). Normal path. |
| HOST | PROXY | Host call with unwrapped host id as `self`, after the layout check in the next row. |
| HOST | GUEST / CLASS_GUEST | **Mixed-super case.** Host IMP expects host object layout (`isa` → host class, host ivar offsets, host refcount word conventions). Permitted only when the guest class is registered layout-compatible with the host superclass (guest allocation lays out inherited host ivars first, at host offsets — proxy/layout agent guarantee) **and** the bridge performs the `isa` swap of §4.4. Otherwise trap naming class+sel. Refcount-family selectors (`retain`/`release`/`autorelease`/…) never take this path — they are intercepted by the ARC agent before reaching here. |
| NONE | any | Forwarding (§8). |

### 4.4 The mixed-superclass `isa` swap

When a guest subclass instance messages a host superclass method (the
`[super …]` from a guest class extending a host class is the canonical
case), the host IMP will read `self`'s ivars at host offsets and may
send further messages starting at `self->isa`. The bridge:

1. Verifies layout compatibility registration (above).
2. Saves the guest `isa` word, writes the *host superclass* pointer into
   word 0 of the (guest-heap) object — legal because in this translator
   guest and host share one VA space; the guest object is real memory.
3. Calls the host IMP directly (not via host `objc_msgSend`, whose lookup
   would start at the swapped superclass and could pick a *different*
   override than the bridge resolved, double-dispatching past guest
   overrides that the bridge deliberately skipped by starting at
   `super_class`).
4. Restores the guest `isa` on *every* exit path, including host
   exceptions/longjmp past the gate (the gate must run restoration in a
   cleanup handler; a host exception escaping §10 is fatal anyway, but
   the word must not be left swapped if execution resumes).

Nested messages sent by the host IMP back to this object re-enter the
bridge as fresh interceptions with the swapped `isa` — host-domain
classification of a guest allocation. This is safe only because (a) the
object is in the guest registry, which §4.2 checks *before* the
region/`isa` heuristic — registry-before-heuristic ordering is load-bearing
here — and (b) layout compatibility guarantees host ivar reads land
correctly. Objects concurrently messaged from another guest thread
during the swap window are the documented hazard: the swap is not atomic
with respect to other threads, so §4.4 is restricted to classes the
layout agent marks single-thread-safe or the bridge takes the proxy
agent's per-object lock. Default when in doubt: trap.

---

## 5. Signature acquisition

A signature (parsed `@encode` type string) is required **iff** a host
call will be made. The guest-jump path needs none — registers already
match the guest IMP's expectations exactly (after variant
renormalisation, §7.1). This is a major simplification: the entire
encoding problem exists only on the host path.

Sources, in order:

| IMP origin / receiver | Source |
|---|---|
| HOST IMP (any receiver) | `method_getTypeEncoding()` on the host `Method` the bridge resolved in §4.3. Always available for real host methods. |
| No method (forwarding to host) | Blind path (§8.2): no encoding exists by definition. |
| HOST IMP via SUPER2 start-class | Same host `Method` lookup, but starting the walk at `super_class` (§4.3) — encoding from that method. |

**Encoding parser** (bridge-owned, `objc_encoding.c`): parse return type
then argument types, skipping offset digits after each type and skipping
qualifier letters (`r n N o O R V`, and `b<n>` bitfields inside
aggregates). Produce per-argument descriptors:

```c
typedef enum { ARG_GP, ARG_FP, ARG_HFA, ARG_VECTOR, ARG_MEMORY,
               ARG_UNSUPPORTED } TlArgClass;   /* guest-side capture class */
typedef struct TlTypeDesc TlTypeDesc;          /* parsed type tree (§6.3)  */
typedef struct {
    TlTypeDesc *type;      /* canonical parsed type                */
    int is_self, is_sel;   /* args 0/1 by position, for object/SEL args */
} TlArgDesc;
typedef struct {
    TlTypeDesc *ret;
    TlArgDesc *args; size_t nargs;   /* includes self, _cmd    */
    int variadic;                    /* encoding ends with "..." */
} TlMethodSig;
```

Supported phase-1 types: `v c C s S i I l L q Q f d B` scalars, `* @ # :`
(`char*`/object/Class/SEL), `^T` pointers, `@?` blocks (host path traps —
guest blocks need block-proxy conversion, sibling agent), `[n T]`
arrays, `{name=T…}` structs, `(name=T…)` unions, typed vectors
(trap phase 1, §10), `?` (trap), opaque `{name}` structs whose size the
layout tables cannot determine (trap when size is load-bearing).

---

## 6. Host path: AAPCS64 capture → canonical → SysV placement

### 6.1 Capture (guest banks → canonical typed values)

Walk the canonical argument list `[self, _cmd, args…]` **once, in source
order**, with three independent guest counters — GP (`x[gp_base..]`
where `gp_base` is 2/3 per variant, §2), FP (`v0..`), and stack offset
(`sp+0..`, 8-byte slots) — mirroring how the *guest caller* placed them
under Darwin AAPCS64:

- **GP scalars / pointers / objects /Classes /SELs:** next GP home, else
  next stack slot. Object/Class/SEL *values* are converted at capture
  (§6.2); all other GP values are bit-copied widened to their type size
  (guest sub-64-bit scalars arrive sign/zero-extended per AAPCS64; the
  bridge does not re-truncate).
- **FP scalars (`f`/`d`):** next `v` home (low 32/64 bits), else stack.
- **HFA** (homogeneous FP/vector aggregate, ≤4 members, possibly nested
  arrays/structs of one scalar type): consecutive `v` homes per member;
  if fewer than the member count remain, the *whole* HFA goes to the
  stack (AAPCS64 all-or-nothing rule).
- **Small GP aggregates** (≤16 bytes, non-HFA, integer/pointer members):
  consecutive GP homes, split into 8-byte eightbytes in register order.
  (Darwin arm64 permits an odd starting GP register for some 16-byte
  aggregates where generic AAPCS64 requires an even pair; capture follows
  the guest counter literally — no alignment forcing — so either caller
  behaviour is read correctly. The *host* placement in §6.3 is where
  SysV eightbyte rules apply.)
- **MEMORY aggregates** (larger, or non-HFA over 16 bytes): copied from
  successive stack slots.
- **Vectors:** consecutive `v` homes (16-byte each) — phase-1 **trap** on
  the host path (NEON object methods are a later spike; §10), but
  capture rules are stated here so the trap is precise.
- **`long double` / `_Complex *` / `__int128`:** guest homes are `v`
  pair / `v` pair / GP pair respectively. Capture is well-defined;
  host placement for `long double` and complex-long-double needs the
  x87/`fpret`/`fp2ret` machinery of §6.4 — phase-1 traps on *host*
  `long double` arguments (stack-passed 80-bit, value conversion
  arm64-quad↔x87 needed), capture-only otherwise.

Stack-slot reading assumes the Darwin overflow convention (successive
8-byte slots at `[sp]`, per `agents/07-trampolines.md` §6.2). A guest
caller that packed sub-8-byte stack arguments at natural size would
misalign every later slot; detecting that is impossible without more
than the encoding, so the encoding-driven walk *is* the contract, and
the ABI-divergence risk is logged against the loader's known GUI corpus
rather than papered over.

The output of capture is a canonical value array: each argument as
`{ TlTypeDesc*, uint64_t word[2] }` (≤16 bytes inline) or a pointer to a
host-side copied buffer (aggregates, ≤ some cap; over-cap traps). Values
are **copied out of guest memory/registers**, never referenced in place,
except raw pointers (§6.2). Variadic tails: §6.6.

### 6.2 Value conversions at capture

| Type | Conversion |
|---|---|
| `@` (object), `#` (Class) | `tl_objc_to_host_id(v)`: `HOST`→v; `PROXY`→unwrapped host id; `GUEST`→ registered host proxy if the proxy agent created one, else **trap** `guest object argument to host method (class, sel, arg#)`; `nil`→0; host-tagged→v. The reverse (host object → guest IMP) never happens on this path. |
| `:` (SEL) | §3 translation. |
| `*`, `^T` (pointers) | **Verbatim.** Guest and host share one VA space in this translator (guest segments are slid reservations in the host process), so a guest `char*`/buffer pointer is a valid host pointer during the call. Lifetime is the guest caller's responsibility, exactly as natively. |
| Aggregate members | Recursively: pointer/word members verbatim (they are VAs in the shared space); object members inside structs get the `@` conversion; the aggregate bytes themselves are layout-converted in §6.3 if the two ABIs' layouts differ. |

### 6.3 SysV placement (canonical → host frame)

Walk the canonical list again, in source order, with SysV counters
(`gp`: `rdi rsi rdx rcx r8 r9`; `fp`: `xmm0..xmm7`; stack slots assigned
in source order across both banks — the mixed-overflow ordering rule of
`agents/16-float-neon.md` §5.1 applies unchanged). Per argument, classify
under SysV/Darwin-x86_64:

- Scalars → their bank, else next stack slot (8-byte slot; `float`
  stack args zero-extended from the low 32 bits).
- Aggregates ≤16 bytes, SysV-classified per eightbyte:
  `INTEGER` eightbyte → next GP reg (else classified MEMORY→stack),
  `SSE` eightbyte → next `xmm` (else stack), `_float128`/vector
  eightbytes → `xmm`. >16 bytes, or any eightbyte falling off its
  register bank → **MEMORY**: whole aggregate copied to the stack in
  source-order slot position.
- **Hidden `sret` first** if the return type is MEMORY-class under SysV
  (§6.4): consumes `rdi`, shifting `self→rsi`, `sel→rdx`, GP args onward.
  This is the single most error-prone shift in the design; it is done by
  the same counter machinery (insert a synthetic first GP argument),
  never by hand-adjusted indices.

**Layouts.** Both ABIs' size/alignment/field-offsets are computed from
the parsed type tree (`size_align(abi)`) and compared per aggregate:

- Identical layouts (the overwhelmingly common case: pointers, integers,
  `double` structs, same endianness) → byte copy.
- Differing layouts (bitfield packing, `long double` alignment subtleties,
  vector alignment, i128 alignment) → recursive field-wise copy between
  the two offset tables. Unions whose layouts differ trap phase 1.
- Uncomputable (opaque struct) → trap when the aggregate is passed or
  returned by value; pointers to opaque types are fine (§6.2).

### 6.4 Host entry-point selection and return conversion

Chosen from the SysV classification of the *return type* alone:

| SysV return class | Host entry | Host-side buffer | Guest-side write-back |
|---|---|---|---|
| MEMORY (>16 B, unaligned, >2 eightbytes, …) | `objc_msgSend_stret` (or `…Super_stret`) | Bridge-allocated aligned host buffer of SysV size | Layout-convert (memcpy if identical) into the guest destination: `x8` buffer for PLAIN/SUPER guest forms, `x0` buffer for guest-stret forms. Set guest `x0 := dest ptr` (AAPCS64 indirect-result convention) and zero nothing else. |
| `long double` | `objc_msgSend_fpret` | — | x87 `st(0)` (80-bit) → arm64 quad `long double` in `v0` (16 B). Numeric conversion helper required; phase-1 traps (see §10) rather than approximate. |
| `_Complex long double` | `objc_msgSend_fp2ret` | — | `st(0)/st(1)` pair similarly. Phase-1 trap. |
| everything else (`void`, GP, `float`/`double`, ≤16 B register aggregates, `__m128`) | `objc_msgSend` (or Super/Super2 form) | — | `rax→x0`; second INTEGER eightbyte `rdx→x1`; `xmm0→v0` low, `xmm1→v1` low (full 128 bits for vector returns); HFA returns distributed across `v0..` per member count; `void` writes nothing but `x0` is still updated from `rax` (harmless, matches generic dispatch). |

The gate captures **both** `rax`/`rdx` and `xmm0`/`xmm1` on every host
call (§6.5), so write-back is driven purely by the parsed return type.
Object returns register the value as a known host object (§6.5) and pass
the numeric VA through unchanged — same VA space, no proxy materialises
merely because a host `id` crossed to the guest (proxies are created by
the proxy agent only where guest-shaped identity is required).

Worked contrast (§7.2 develops it): `NSRange` (16 B, two `unsigned long`)
is a register return on *both* ABIs (`x0:x1` guest, `rax:rdx` host) →
plain `objc_msgSend`. `CGRect` (32 B, four `double`s) is an **HFA**
return in `v0–v3` on arm64 guest but **MEMORY** under SysV → guest calls
plain `objc_msgSend`, bridge must call host `objc_msgSend_stret`. Size
alone predicts neither.

### 6.5 The host-call gate (new)

`tl_host_call_fp` (`src/host_call.s:49`) is insufficient in four ways: it
carries at most 6 GP args but no second-eightbyte return, loads `xmm`
from only the low qword of each FP slot, captures only `xmm0`'s low
qword, and has no sret/stack-byte frame or x87 capture. The bridge gets
its own gate, extending that file's pattern:

```c
typedef struct {
    uint64_t gp[6];                 /* rdi rsi rdx rcx r8 r9            */
    uint64_t xmm[8][2];             /* full 128-bit lanes, xmm0..xmm7   */
    const void *stack; size_t stack_bytes;  /* outgoing SysV stack args */
    int nvec;                       /* AL: vector regs used (variadic)  */
} TlHostFrame;
typedef struct {
    uint64_t rax, rdx;
    uint64_t xmm0[2], xmm1[2];
    unsigned char x87[2][16];       /* st0/st1 raw slots (fpret/fp2ret) */
} TlHostRet;
void tl_host_call_full(void *fn, const TlHostFrame *f, TlHostRet *r);
```

Gate obligations (mirroring `tl_host_call_fp`'s discipline, plus):
save/restore interpreter callee-saved regs and MXCSR; lay out the stack
area with `rsp ≡ 8 (mod 16)` at `call`; `movaps`/`movups` full 128-bit
lanes into `xmm0–7` (zeroing the rest); `rax := nvec` for every call
(non-variadic host `msgSend` ignores `AL`, variadic callees need it);
capture `rax, rdx, xmm0, xmm1`; for `fpret`/`fp2ret` variants capture
`st(0)/st(1)` with `fstpt`; `vzeroupper` if the callee touched AVX
state (host framework code may). No lock of any bridge table is held
across the call (§9). The old gates are untouched; generic C dispatch
keeps using them.

CPU-state snapshot: `tl.c` keeps one `_Thread_local Cpu cpu`. A host IMP
may call back into guest code (delegate/block) on the same thread,
re-entering the interpreter and clobbering `cpu` before returning.
(The callback mechanism itself is a sibling agent's design.) The bridge
therefore snapshots the full guest CPU (`x[]`, `v[][]`, `sp`, `pc`,
`x30`) onto its host stack frame *before* the gate call and restores it
after, writing back only the §6.4 result registers. The guest-jump path
needs no snapshot — execution never leaves the interpreter loop.

Host fn resolution for the variants (`objc_msgSend`, `…_stret`, `…_fpret`,
`…_fp2ret`, `…Super`, `…Super_stret`, and `objc_msgSendSuper2` if
present) is via `dlsym(RTLD_DEFAULT, …)` once, cached at bridge init.
libobjc is always loaded into the host process; absence is a fatal
initialisation error, not a per-call fallback. The SUPER2 host form is
optional: when absent, the bridge uses `objc_msgSendSuper` with a
host-stack `struct objc_super {host_self, host_super_class}` — semantically
identical. Direct-IMP calls (§4.4) use the resolved host IMP pointer
through the same gate instead of a variant entry; the *frame* is built by
exactly the same §6.3 walk (hidden `sret` first when applicable), because
a stret IMP and `objc_msgSend_stret` agree on frame layout.

### 6.6 Variadic methods

A variadic method (`…` in its encoding — `stringWithFormat:`,
`initWithFormat:arguments:`, `appendFormat:`, `NSLog`-family) breaks the
closed-world assumption of §6.1: the tail's count and types are not in
the encoding. Guest placement (Darwin rule): fixed args in banks, every
variadic argument in successive 8-byte stack slots at `[sp]` (doubles
promoted, already in D slots). Host placement: GP tail args continue in
GP regs, FP in `xmm`, overflow to stack, `AL` = FP regs used.

Phase-1 policy — **allowlist only**, keyed by selector string, each entry
specifying how to type the tail:

| Selector family | Tail typing |
|---|---|
| `*WithFormat:` / `*Format:` with a `%@`/`%f`-style format as the preceding fixed `NSString*` argument | Parse the format from the guest string contents (the `try_printf_fp` format-scan logic in `src/tl.c:470` is the template): `%` conversions up to the known classes (`@`→object-convert, `f/e/g/a`→double from stack slot, `d/i/u/x/s/p/c`→GP, `*`→GP width). Positional `$` and `%Lf` trap, as there. |
| Other variadic selectors | Trap `variadic host method not allowlisted (class, sel)` under `TL_TRACE_OBJC`. Mis-typing a vararg tail silently corrupts the call; refusing is correct (same philosophy as SysV-variadic-unknown in `agents/07`). |

Blind forwarding of a variadic tail (guest stack slots → host stack) is
*not* a phase-1 option even as a fallback: host variadic callees read GP
tail args from registers first, so a stack-only forward drops arguments.

---

## 7. Guest path: jumping to a guest IMP

### 7.1 Renormalisation and jump

For PLAIN guest calls nothing needs fixing: `self`/`sel`/args already sit
where the guest IMP expects them, `x30` (set by the guest caller's `bl`
to the stub) is the return address, and `x8` is already the sret buffer
if the caller set one. The bridge sets `cpu.pc = strip_pac(imp)` and
returns to the interpreter loop; the IMP's `ret` lands back in the guest
caller. Tail-called messages (`b stub`, `x30` = original caller) work
identically.

For SUPER2 / guest-stret forms the sel and args are GP-shifted by one
slot (§2). Jumping to the IMP therefore requires renormalising to the
plain convention **before** the jump: rewrite `x0..x7` from the canonical
capture (§6.1 capture with guest target placement, signature needed
here — the one place the guest path needs an encoding; guest method
encodings come from the emulated runtime's method metadata, §5 source
table applies mutatis mutandis), and memmove the guest overflow stack
window down by one 8-byte slot (the slot that held the first overflow
arg in shifted form becomes `x7`'s value; remaining stack args shift
toward `[sp]`). The window size comes from the signature's guest stack
footprint; `rd_mem`/`wr_mem` perform the move inside validated guest
regions. SUPER (struct) form needs no shift — `x0` must be rewritten
from the super-struct's `receiver` field, `x1` is already `sel`.

If the guest method's encoding is unavailable (method list without type
strings — legal in ObjC), renormalisation for PLAIN still works (nothing
to shift), but SUPER2/stret renormalisation cannot size the stack move
→ trap naming class+sel. Plain-form guest messaging, the overwhelming
common case, never needs an encoding at all.

### 7.2 Worked examples

**E1 — host class message, FP argument and object return**
`[NSNumber numberWithDouble:2.5]`. Receiver = host `Class` `NSNumber`
(∈ host registry → metaclass start). Guest: `x0=cls, x1=sel, v0=2.5`.
Bridge resolution (§4.3): no shadow entry; host `+numberWithDouble:`
found, encoding `@24@0:8d16` (object return, one `double` arg):
capture `v0` as the `double` argument; SysV placement `rdi=cls,
rsi=hostSel, xmm0=2.5`; variant = plain (object return, not MEMORY);
gate call; `rax` → guest `x0`, registered as host object. The FP-return
mirror `-[NSNumber doubleValue]` (encoding `d16@0:8`, no FP args) takes
the same plain variant and writes `xmm0` → guest `v0` per §6.4.
`TL_TRACE_OBJC` line:
`objc host-call NSNumber +numberWithDouble: sig=@24@0:8d16 args=1`.

**E2 — struct return, ABI disagreement** `[[obj frame] …]` returning a
`CGRect` (32 B, four `double`s). Guest caller: plain `objc_msgSend`, no
`x8` (HFA return in `v0–v3`). Bridge: SysV return class MEMORY →
`objc_msgSend_stret` with `rdi`=bridge buffer; placement shifts
`self→rsi, sel→rdx`; on return, layout-compare (identical: four
consecutive `double`s) → 32-byte copy split into `v0–v3` low lanes.
Inverse `NSRange` (16 B): guest `x0:x1`, host `rax:rdx`, plain variant,
no buffer either side.

**E3 — guest class, plain self-message.** Receiver ∈ guest registry,
class `Widget` (guest), sel `draw`. Shadow/guest lookup finds guest IMP
`0x…` (in guest regions). Variant PLAIN → `pc := IMP`, done. No
encoding parsed, no host call, `x30` untouched.

**E4 — guest subclass `[super init]`.** Guest caller uses SUPER2:
`x0=self(guest), x1=GuestWidgetClass, x2=sel`. Bridge classifies
receiver GUEST, start class = host `NSObject` (guest class's `super`).
Resolution from `NSObject`: no shadow `init`; host IMP found → HOST row
of §4.3 table. If `GuestWidget` is layout-compatible with `NSObject`
(the common root-class case), §4.4 `isa`-swap applies: save guest `isa`,
write host `NSObject*`, call host IMP directly through the gate with the
canonical frame (`self` = the guest allocation's address, args captured
from `x3..`), restore `isa`, write `rax→x0` (the returned `self`). If
not layout-compatible — trap, naming `GuestWidget -init`. Via SUPER2 the
guest caller also expects plain convention at the IMP; irrelevant here
(host path captures canonically, §6.1) — renormalisation (§7.1) is only
for guest IMPs reached via SUPER2, where the same example with a guest
superclass IMP would memmove the stack window by one slot first.

---

## 8. Nil, forwarding, and the no-method cases

### 8.1 Nil receiver

Native semantics: messaging `nil` is a no-op returning zero. The bridge
replicates it without any signature: `x0 := 0`, `v0 := 0` (both lanes),
`sret` buffer **untouched** (matching native `objc_msgSend` nil handling;
a guest caller that needs a zeroed struct zero-initialised it itself, as
the compiler-emitted code does). Variants SUPER/SUPER2 with nil
`receiver` field behave identically. No registry, no dereference, no
encoding parse — nil is checked first in §4.2.

### 8.2 No method found

| Receiver domain | Behaviour |
|---|---|
| HOST, no host method and no shadow entry | Delegate to the host: call the host variant with a *blind but spill-correct* frame — GP args `x2..x7` → `rdx,rcx,r8,r9` + stack slots `[sp]` window, FP `v0–v7` → `xmm0–7` at the same indices, `guest_sret` present → host stret form with bridge buffer → copy back. The gate captures both `rax` and `xmm0`, and the bridge writes back both `x0` and `v0`; the host runtime's forwarding (`forwardInvocation:` etc.) then behaves exactly as natively on the host side, including `doesNotRecognizeSelector:` exceptions on truly unhandled selectors. Blind is safe *here only* because there is no host IMP whose signature could be violated — the runtime, not an IMP, consumes the frame. |
| GUEST, no guest method | Enter the emulated runtime's forwarding: if it provides a forwarding IMP (`_objc_msgForward` analogue in guest code), renormalise (§7.1) and jump to it. Phase-1 default when the guest runtime agent provides none: fatal diagnostic `-[Class sel]: unrecognized selector` with guest PC, exit 126 — loud, never a silent `0`. |
| Mixed (guest receiver, walk ends in host superclass, no method) | Host blind-forward above, with §4.4's compatibility precondition; the host runtime raises `doesNotRecognizeSelector:` against the host superclass — acceptable phase-1 semantics, logged. |

A resolved IMP equal to `_objc_msgForward`/`_objc_msgForward_stret`
(either flavour) is classified `IMP_BRIDGE_FORWARD` in §4.3 and routed
here by receiver domain rather than executed.

---

## 9. Caches, locking, and invalidation

Following the `tl_trampoline.h` discipline (immutable entries after
publication, lock only during resolution, never across a call):

| Cache | Key | Value | Locking |
|---|---|---|---|
| Selector | guest SEL ptr | host SEL + owned string | Bridge mutex; double-checked insert. |
| Method resolution | (start class, start domain, sel string, generation) | `TlResolvedMethod` (§4.3) | Bridge mutex during lookup only; copied out before any jump/call. Signature (`TlMethodSig`) parsed once and cached with the entry. |
| Host variant fns | variant enum | host `objc_msgSend*` ptr | Resolved once at init. |
| Registries (host/guest/proxy) | pointer value | domain + links | Owned by their agents; bridge reads under their locks, copies the verdict out, drops the lock. |

**Invalidation:** a global runtime *generation* counter, bumped by every
intercepted runtime mutation the sibling agents expose
(`objc_allocateClassPair`, `class_addMethod`, `method_setImplementation`,
category load, `class_replaceMethod`, swizzling helpers). Cache entries
stamp the generation they were resolved under; a mismatch is a miss.
Without this, a swizzled method would dispatch stale — the class of bug
that makes bridge layers undebuggable. Coarse (whole-cache) invalidation
is acceptable: mutations are load-time phenomena in practice.

**Threading:** guest threads run on real host threads (`_Thread_local`
Cpu). Cache fills are mutex-guarded; the call itself (host gate or guest
jump) is lock-free and lock-none-held. The §4.4 `isa` swap is the one
operation that is not thread-atomic and is gated accordingly.

**Trace:** `TL_TRACE_OBJC=1` emits one line per message:
`objc <path> <class> <sel> imp=<origin>@<addr> sig=<encoding|-> recv=<dom>`
with `<path> ∈ {nil, guest-jump, host-call, host-forward, trap}`.
Defaults off; cost when off is a single branch.

---

## 10. Failure modes and phase-1 traps

All traps are fatal diagnostics to stderr (exit 126, matching the
interpreter's unsupported-instruction convention) naming guest PC,
class, selector string, and encoding where known. **No trap ever leaves
guest registers half-rewritten**: validation (signature parse, domain
classification, layout computation) completes before any guest-visible
state is mutated, and host-path capture writes only bridge buffers until
the call commits to §6.4 write-backs.

| Situation | Result |
|---|---|
| Bad/NULL SEL, unterminated string | Fatal `bad SEL`. |
| Unknown receiver domain / bad `isa` | Fatal (§4.2). |
| Guest IMP, host receiver, no layout shadow | Fatal `guest IMP on host receiver (class sel)` — the would-be crash, converted to a diagnostic. |
| Host IMP, guest receiver, not layout-compatible | Fatal (§4.4). |
| Encoding missing for a *host* call (non-forwarding) | Fatal `no signature (class sel)` unless `TL_OBJC_BLIND=1` debug env, which selects the §8.2 blind frame. Guessing FP/struct placement without a signature is worse than refusing. |
| Unsupported encoding type on host path (vectors, `@?` blocks, `long double` args, opaque-by-value) | Fatal naming the type. Blocks and vectors are sibling-agent follow-ups, not silent drops. |
| `long double` / complex-long-double return (fpret/fp2ret) | Phase-1 trap; the gate captures x87 state (§6.5) so the follow-up is a conversion helper, not a redesign. |
| Variadic host method, selector not allowlisted | Fatal (§6.6). |
| Guest object argument to host object parameter, no proxy | Fatal (§6.2). |
| SUPER2/stret guest jump, encoding unavailable for stack renormalisation | Fatal (§7.1). Plain-form guest jumps are unaffected. |
| Host exception escapes the gate | Unwind information does not cross the interpreter/gate frames; treated as fatal translator error phase 1 (§11). `@try/@catch` bridging is out of scope. |

---

## 11. Dependencies, non-goals, and implementation order

**Dependencies (sibling agents in this series), assumed as contracts:**

1. *Guest runtime agent* — guest Class/metaclass layout in guest memory,
   method-list format and lookup-by-sel-string, guest IMP encodings,
   forwarding IMP provision, guest object allocation hook that registers
   in the guest registry.
2. *Proxy/layout agent* — host↔guest object proxy maps, host-mirror
   classes, layout-compatibility registration (§4.3–4.4), ivar-offset
   shadows for guest categories on host classes.
3. *ARC/lifetime agent* — `retain`/`release`/`objc_storeStrong` etc.
   interception (these selectors must never reach §4.3's host-IMP row
   for guest receivers), autorelease pools, host-object registry
   lifetime.
4. *Callback agent* — host→guest IMP trampolines (the mirror problem:
   host code calling a guest IMP natively). §4.3's shadow entries are
   *registered* there; this document only dictates that host dispatch
   consults them first. Also blocks (`@?` args) and re-entrant
   interpreter invocation behind §6.5's CPU snapshot.
5. *Exceptions agent* — `@try/@catch`, `objc_exception_throw` across the
   bridge. Phase-1: fatal (§10).

**Explicit non-goals here:** implementing host `msgSend` itself (the host
runtime's caches/lookup are reused for host IMPs reached via the variants;
the bridge's §4.3 lookup exists to route *around* guest IMPs, and its
results are cached so the common host path pays one hash lookup, not a
runtime walk); Swift dispatch; `objc_msgSendv`/`objc_msgSendv_fpret`
(looked up by `NSInvocation` machinery — if a guest imports them, trap
phase 1; the invocation agent owns them); distributed objects/NSXPC
selectors (they are ordinary host methods once a signature exists, but
their argument *semantics* are the broker agent's).

**Implementation order in `src/tl.c` terms:**

1. Name table + `TlMsgKind` classification at the top of
   `host_call_dispatch()`; `TL_TRACE_OBJC` plumbing. Nil path (§8.1)
   first — it alone unblocks a large fraction of real guest code
   (`if (obj) [obj …]` idioms and zero-initialised receivers).
2. Canonicalisation (§2), selector translation (§3), registries'
   read-side (§4.2), bridge resolution with `IMP_GUEST` jump (§7.1 PLAIN
   only) and `IMP_NONE` guest trap. Fixtures: guest-only classes.
3. Encoding parser (§5) + capture/placement for GP/FP scalars and
   register-class aggregates + plain host variant (§6.1–6.5 without
   stret/fpret). Gate `tl_host_call_full` lands here.
4. Stret selection + layout conversion (§6.3–6.4), SUPER/SUPER2
   renormalisation and capture offsets, guest-category shadow entries.
5. §4.4 mixed-superclass swap (last: it depends on the layout agent),
   variadic allowlist (§6.6), forwarding delegation (§8.2).

**Acceptance fixtures:** nil messaging (`[nil doThing]`, struct-return
variant); guest class with guest methods incl. `[super …]` to a guest
superclass; host `NSNumber`/`NSString` factory and accessor messages
covering FP arg, FP return, `NSRange` register return, `CGRect`
HFA→stret return, `NSString stringWithFormat:` variadic; guest category
overriding a host method (shadow-first resolution); guest subclass of a
host class messaging an inherited host method *and* the trap case when
layout compatibility is withheld; unrecognized-selector diagnostics on
both domains; swizzle-then-message (generation invalidation); two guest
threads messaging concurrently (cache contention + §4.4 lock behaviour).
Each fixture asserts guest-visible registers/memory byte-for-byte against
the arm64-native expectation, since "didn't crash" is not evidence of
correct marshaling.
