# 08 (agents-app) — Host→Guest IMP Trampolines

Design for the reverse crossing: **host (x86_64) libobjc/AppKit calling a
guest (arm64) IMP**. Everything in `agents/07-trampolines.md` runs the other
way (guest stub → host function, marshalled by the interpreter). This
document is its mirror image: guest method IMPs must be replaced by
*native x86_64 trampoline stubs* so that a host-side `objc_msgSend` dispatch
never transfers control to arm64 bytes.

> Direction warning, because the two designs are easy to confuse:
> host = Intel x86_64, Darwin SysV ABI (`rdi…r9`, `xmm0–7`, `rax`).
> guest = arm64 interpreted by `tl`, Darwin AAPCS64 (`x0–x7`, `v0–v7`, `x8`).
> `agents/03-cpu-state.md` §7.2 already sketches host→guest entry
> (zeroed guest CPU, `x30` sentinel); this document fixes the IMP-specific
> stub, metadata rewrite, and full signature-driven marshaling.

## 1. The problem

An IMP is just a function pointer:

```objc
typedef id (*IMP)(id self, SEL _cmd, ...);
```

When host AppKit/libobjc dispatches a message — a delegate callback
(`windowShouldClose:`, `applicationShouldTerminate:`), a data-source query
(`tableView:numberOfRowsInSection:`), a subclass override invoked by a
host superclass implementation, a `target/action` selector, a timer
selector — the *host* runtime loads the IMP out of the (host-visible)
method list and calls it natively. If that word still holds the guest
IMP's arm64 address, the CPU fetches arm64 encodings as x86_64 and dies
instantly (or worse, executes them as something else). There is no
interpreter in that path to intercept: the call is a plain `call *%rax`
inside libobjc.

The fix has three parts, in order:

1. **Rewrite** every guest method's IMP slot in class metadata to point at
   a native x86_64 trampoline stub (§2, §3).
2. The stub **saves all host argument registers**, enters a common gate
   (§4), which builds a fresh guest CPU (`x0 = receiver`, `x1 = _cmd`,
   …), allocates a guest stack, runs the interpreter until the guest
   function returns (§5), converts results back (§6.4), and returns to
   the host caller with host callee-saved registers intact.
3. Marshaling is **signature-driven** (parsed from the method's `@encode`
   type string, §6.2) — FP/SIMD arguments, struct-by-value arguments and
   struct returns make blind register forwarding incorrect, unlike the
   integer-only core of agent 07.

### 1.1 Assumptions (owned by companion designs, not this one)

- Guest classes that host code must message have a **host-visible**
  counterpart registered with the host x86_64 libobjc (proxy class via
  `objc_allocateClassPair` on a host superclass, or unified metadata the
  host runtime can read). A purely guest-memory class is invisible to
  host AppKit no matter what its IMP words contain; this document only
  fixes what the IMP words must hold *once host dispatch can reach them*.
- **Receiver/argument object translation** (host `id` ↔ guest proxy `id`,
  `isa` and ivar layout) is provided by the proxy design (cf.
  `agents/17-frameworks-gui.md` §3.2, §6). The trampoline calls a
  translation hook per object-typed argument (§6.5); the default identity
  mapping exists only for tests and for pointers that are already valid
  in both worlds (buffers in the shared process address space).
- The interpreter can be **re-entered**: a guest IMP suspended inside a
  host import call (`host_call_dispatch` in `src/tl.c`) routinely
  re-enters guest code when the host calls back. §5 and §8 depend on,
  and specify the minimal refactor for, this.

Non-goals: blocks (a host block passed as an argument, or returned by a
guest IMP, needs block proxies — §9), Swift witness/thunk IMPs, and
host→guest *C function pointer* callbacks (`qsort` comparators etc.),
which need the analogous non-IMP trampoline.

## 2. Metadata rewrite

### 2.1 What gets rewritten

Every `method_t` whose IMP is a guest address and which host dispatch
could ever load:

- instance and metaclass (`+`) method lists of every class in
  `__objc_classlist` (and classes registered dynamically later, §2.3);
- method lists of categories in `__objc_catlist` (a category on a host
  class is precisely a case host AppKit will dispatch into);
- protocol method lists (`__objc_protolist`) where IMP ≠ NULL — usually
  they are not dispatched directly, but rewriting is harmless and keeps
  one invariant: *no guest IMP is ever visible in host-readable
  metadata*.

The rewritten value is the address of a native stub (§3), written over
`method_t.imp`. The original guest IMP is preserved in the trampoline
registry (§3), keyed by the address of the IMP slot itself.

**One source of truth.** Where the same method list is read by both the
emulated guest runtime and the host runtime, both must see the stub.
The guest-side dispatcher (emulated `objc_msgSend`) is taught to
recognise stub addresses (§2.4) rather than executing them; there is
never a second, guest-only copy of the list kept in sync by hand.

### 2.2 Load-time scan

Run **after** chained fixups/class registration for the image, before
any guest thread starts or any host code is given the classes:

```
for each classref in __objc_classlist:  rewrite_methods(class); rewrite_methods(metaclass)
for each category in __objc_catlist:    rewrite_methods(category)
for each protocol in __objc_protolist:  rewrite_methods(protocol)

rewrite_methods(list_owner):
  for each method_t m in list:
     imp = resolve_imp(m)          // see below
     if imp == NULL or imp is already a stub: continue   // idempotent
     if imp is inside a guest stub/import range: continue // not a guest IMP
     entry = tl_imp_register(orig_imp=imp, slot=&m->imp,
                             class=..., name=..., types=...)
     generate stub(entry)                                   // §3
     store stub address into m->imp (slot made writable, below)
```

`resolve_imp` must handle the three encodings libobjc uses:

- absolute `IMP` (after fixups, the common case);
- **relative** method lists (`METHOD_LIST_REL`): `imp = (uintptr_t)&m->imp
  + stored_offset`. A host stub address will generally *not* fit in a
  signed 32-bit relative offset from guest metadata, so the list is
  converted: clear the REL flag in the list header and store absolute
  8-byte IMPs with `entsize == sizeof(method_t)`. The conversion helper
  lives in exactly one place (shared with the runtime emulation) so the
  flag/entsize bit layout is fixed against the real libobjc headers at
  implementation time, not duplicated per call site.
- PAC-tagged/chained-fixup values: strip with the loader's existing
  `strip_pac` policy before comparing or storing the original.

Metadata pages are typically `__DATA_CONST` (read-only post-load).
Rewriting temporarily `mprotect`s the containing pages RW, writes all
slots, restores the original protection, and (x86_64 being coherent)
needs no icache maintenance — but the *interpreter's* view must not be
stale-cached anywhere; this scan precedes execution, so there is no race.
A second image registering a category onto an already-scanned class
re-runs the scan for that list only; the `imp is already a stub` check
makes it idempotent.

### 2.3 Dynamic registration and swizzling

Load-time scanning is not sufficient: guest code creates and mutates
methods at runtime. The emulated-runtime entry points that *install* an
IMP must be hooked so the invariant of §2.1 holds continuously:

| Hooked operation | Behaviour |
|---|---|
| `objc_registerClassPair`, category load callback | scan the new method lists (§2.2) before returning |
| `class_addMethod`, `objc_addMethod` | register stub for the new `method_t`; write stub into the slot; the guest caller still receives success/`NO` as usual |
| `method_setImplementation`, `class_replaceMethod` | registry lookup by slot: keep the *original guest* IMP of the slot, install a stub for the new guest IMP, return the **previous trampoline-visible IMP** to guest code (it may call through it — §2.4 makes that work) |
| `method_exchangeImplementations` | swap the two slots' registry originals, regenerate/repoint both stubs; never wrap a stub address as if it were a guest IMP |
| `class_replaceMethod` with an IMP obtained from a host method | if the value is already a registered stub, alias it (two slots, one stub) instead of creating a nested entry |

Rule for all hooks: **the registry maps slot → original guest IMP**, and
a value already in the stub pages is never treated as a guest IMP.

Residual risk, stated plainly: guest code that copies a raw guest IMP
value out of metadata *before* rewriting (or caches `IMP`s in ivars)
keeps a working guest pointer — fine for guest-direct calls (§2.4 makes
both forms callable), but host code handed that raw value out-of-band
bypasses the trampoline. Host dispatch always goes through the method
list, so this only affects code that deliberately extracts IMPs; the
host-side runtime queries (`method_getImplementation` on a host class)
return the stub because that is what the host list contains.

### 2.4 Guest-direct calls through a rewritten IMP

Guest code legitimately calls IMPs directly:
`IMP f = method_getImplementation(m); f(self, _cmd, …)` compiles to a
guest `BLR` to the slot value — now a host stub address. The interpreter
loop in `src/tl.c` already range-checks `pc` per step (host imports);
extend it with the IMP stub range: if `pc` is a stub address, dispatch
to the *same* invocation core as §5 but with arguments already in guest
registers (`x0…x7`, `v0…v7`, `x8`, stack at guest `sp`) — no SysV
conversion, just a nested guest call with `x30` preserved as the return
pc. This makes swizzled wrappers (`origIMP(self,…)` chains) work
regardless of which representation they captured.

## 3. Stub generation and registry

### 3.1 Per-method stubs (x86_64, executable pages)

One 16-byte stub per registered method, in `PROT_READ|PROT_EXEC`
anonymous pages allocated once per image (grown only under the registry
lock, before publication — stubs are never patched after publication):

```
stub_N:   movabs $entry_ptr, %r11     ; 49 BB imm64   (10 bytes)
          jmp    tl_imp_gate_common   ; E9 rel32      (5 bytes)
          ud2                         ; 0F 0B         (trap if fallen into)
```

`r11` is caller-saved in SysV and carries no argument in any ObjC or
SysV x86_64 convention, so clobbering it is free (the gate saves it
anyway, §4). Carrying the *entry pointer* (not an index) avoids a table
bounds check and index decode in the hot path. The common gate is a
single x86_64 assembly routine (`src/imp_trampoline.s`, new); only the
`movabs` differs per method.

Pages are filled RW, `mprotect`ed RX, and entries are published
atomically (`_Atomic int state`, release store) following the pattern of
agent 07 §5: the resolution/signature-parse lock is never held while
guest code runs.

### 3.2 Registry entry

```c
typedef struct TlImpEntry {
    uint64_t orig_imp;        /* guest VA of the real method body          */
    uint64_t slot;            /* guest VA of &method_t.imp (rewrite site)  */
    uint64_t guest_class;     /* owning class/metaclass (diagnostics)      */
    uint64_t stub;            /* host stub address written into the slot   */
    char    *sel_name;        /* selector string (copied)                  */
    char    *types;           /* method type encoding (copied)             */
    TlImpSig sig;             /* parsed signature (§6.2), immutable once set */
    _Atomic int state;        /* UNPARSED → READY / UNSUPPORTED            */
} TlImpEntry;
```

Registry lookups needed: by stub address (gate, §4), by slot (hooks,
§2.3), and by host SEL for the SEL translation cache (§6.5). Entries are
immortal for the life of the process (class unloading is unsupported;
`dlclose` of a guest image does not remotely occur in this design).

## 4. Common gate (x86_64 assembly)

Entered *only* via a stub (§3.1), i.e. with `r11 = TlImpEntry*`, exactly
as if the stub were the method: SysV entry state, `[rsp]` = host return
address, `[rsp+8…]` = SysV stack arguments, `rsp % 16 == 8`.

The gate does the minimum that must be in assembly, then calls one C
function. It must not assume the interpreter preserves anything.

```
tl_imp_gate_common:            ; r11 = entry, rsp ≡ 8 (mod 16)
  push %rbp; mov %rsp,%rbp
  push %rbx; push %r12; push %r13; push %r14; push %r15   ; SysV callee-saved we will touch
  sub $FRAME, %rsp             ; save area (below), keep 16-alignment for the C call

  ; Capture host stack-arg pointer BEFORE further rsp movement:
  ; stack args live at entry_rsp+8 == rbp + 8 + (pushes) + 8.
  lea  STACKARGS(%rbp), %rax;  mov %rax, ctx.host_stack
  mov  entry(%rbx-reg), …      ; static per-entry data is read in C via ctx.entry = r11

  ; Save every register that carries or may carry an argument:
  mov %rdi, ctx.gp[0];  mov %rsi, ctx.gp[1];  mov %rdx, ctx.gp[2]
  mov %rcx, ctx.gp[3];  mov %r8,  ctx.gp[4];  mov %r9,  ctx.gp[5]
  mov %rax, ctx.al                    ; AL = #vector regs (variadic FP count)
  movups %xmm0..%xmm7 → ctx.xmm[0..7] ; full 128 bits each
  fnstcw / stmxcsr → ctx.host_fpctl   ; guest FP emulation must not leak host state
  mov errno → ctx.host_errno          ; restored on return (§5.3)
  call tl_imp_invoke                  ; C: builds guest CPU, runs interp, fills ctx.ret
  ; tl_imp_invoke returns void; results are in ctx.ret_gpr[0..1], ctx.ret_xmm[0..1],
  ; ctx.ret_class says which of them the host caller of this method expects.

  restore mxcsr/fpctl, errno
  mov ctx.ret_gpr[0]→%rax; mov ctx.ret_gpr[1]→%rdx     ; SysV: 2nd GP return is rdx
  movups ctx.ret_xmm[0]→%xmm0; movups ctx.ret_xmm[1]→%xmm1
  add $FRAME,%rsp; pop %r15…%rbx; pop %rbp; ret
```

Notes:

- Saving `xmm0–7` unconditionally (128 B) is cheaper than deciding from
  the signature whether FP registers were used; the C side decides which
  saved registers mean anything (§6).
- The gate clobbers no callee-saved register without restoring it
  (above), and clears DF per SysV on entry/exit — the interpreter's C
  code is what it is, but the gate guarantees *its own* contract to the
  host caller regardless.
- `ctx` lives in the gate's stack frame. There is no global scratch (§8).

## 5. Guest invocation (C side)

`tl_imp_invoke(TlImpCtx *ctx)` (`src/imp_trampoline.c`, new):

### 5.1 Building the guest CPU

1. **Look up / parse the signature** (§6.2). `UNSUPPORTED` ⇒ §9 handling,
   never a guess.
2. **Fresh guest CPU** for this invocation — a new `Cpu` (the
   `src/tl.c` struct: `x[31]`, `sp`, `pc`, NZCV, `v[32][2]`), zeroed.
   Zero is the defined entry state (cf. `agents/03` §1): `nzcv/fpsr/fpcr`
   start at 0, no leftover host or outer-guest values. Note `Cpu`
   currently has no `fpsr/fpcr` fields; if/when they land (§4 of agent
   03) they are simply part of the zeroing.
3. **Guest stack**: allocate from a per-thread guest-stack arena
   (the loader already mmaps 8 MiB guest stacks for guest threads,
   `guest_thread_entry` in `src/tl.c`; IMP invocations slice smaller
   stacks from a bump arena and return them to a free list — see §8 for
   sizing). `sp` 16-byte aligned. Layout at guest entry:

   ```
   [sp]        outgoing stack arguments (AAPCS, §6.3) …room for N bytes…
   [sp-16]     synthesized caller frame: [x29]=0 (prev FP), [x29+8]=0 (LR=sentinel)
   below       headroom for the callee's own frames (never touched by us)
   ```
4. **Entry registers**: `pc = sig-independent entry = entry->orig_imp`;
   `x30 = 0` — the interpreter loop's existing top-level sentinel
   (`run_interp` breaks on `pc == 0`; `guest_thread_entry` already uses
   `x30 = 0` the same way). `x29 = sp-16` (frame above), so a guest
   `RET` chain terminates cleanly at the sentinel. Then per §6:
   `x0 = translated receiver`, `x1 = translated _cmd`,
   `x2…x7` / `v0…v7` / guest stack slots for the rest, `x8 = sret`
   buffer if the return type needs it (§6.4).
5. **Swap**: save the calling thread's current guest CPU pointer (it is
   the *outer* guest invocation, suspended inside a host import call —
   its `pc`, `sp`, registers are all live state we must not touch),
   install the fresh CPU as current, run, then restore the outer
   pointer. Implementation: replace the file-scope `_Thread_local Cpu
   cpu` in `src/tl.c` with a TLS `Cpu *tl_current_cpu` (all existing
   interpreter accessors already funnel through it once changed; this
   is a mechanical refactor, and it is also what §2.4 guest-direct IMP
   calls need). Copy-in/copy-out of a ~1 KiB struct is an acceptable
   substitute if the accessor refactor is deferred — but the pointer
   swap is the cleaner contract and should be done first.

### 5.2 Running, and how it ends

`run_interp` today stops at `pc == 0` and returns the low byte of `x0`
as a process exit code; that is main-thread semantics, wrong nested.
Refactor the core loop into:

```c
TlRunStatus tl_run_guest(Cpu *cpu);   // runs until pc hits the 0 sentinel or a fatal
                                      // returns TL_RUN_OK / TL_RUN_UNSUPPORTED / TL_RUN_FAULT
```

with the fatal paths (unsupported instruction, bad pc, `BRK`) returning
a status instead of exiting, *when called nested*. The top-level caller
keeps today's exit-code behaviour by mapping status→exit at the outer
frame only. The SIGSEGV fault handler installation in `run_interp` is
idempotent and can stay per-call.

Success condition for this invocation: `tl_run_guest` returns
`TL_RUN_OK` with `pc == 0`. Anything else is §9 — the gate must **not**
fabricate a return value and resume AppKit: abort with a diagnostic
naming class, selector, and guest pc (a loud crash in the trampoline is
recoverable debugging-wise; a garbage `rax` deep in AppKit is not).

### 5.3 State hygiene around the invocation

- **Host errno**: saved by the gate (§4), restored before return. Guest
  code's own `errno` accesses go through the existing guest variable
  binding; the host caller's TLS errno is not the guest's to clobber.
- **Host FP control** (`x87` cw / `MXCSR`): saved/restored by the gate.
  Guest `fpcr` starts 0 (§5.1); interpreter FP helpers that use host SSE
  must program from guest fields and will be undone by the restore.
- **Step budget** (`TL_MAX_STEPS`): applies cumulatively across nested
  invocations (one global counter is fine); a nested overrun aborts per
  §5.2, naming the IMP.

## 6. ABI marshaling: SysV x86_64 → Darwin AAPCS64

### 6.1 The two register maps

`IMP(self, _cmd, a, b, …)`. Without struct-return indirection:

| | host caller (SysV/Darwin x86_64) | guest callee (AAPCS64/Darwin) |
|---|---|---|
| receiver | `rdi` | `x0` |
| `_cmd` | `rsi` | `x1` |
| GP args 3… | `rdx rcx r8 r9`, then stack `[rsp+8]` slots | `x2…x7`, then stack `[sp]` slots |
| FP/vector args | `xmm0…xmm7` (independent numbering) | `v0…v7` (independent numbering) |
| struct-return ptr | `rdi` (inserted first; self→`rsi`, `_cmd`→`rdx`) | `x8` (does not consume `x0–x7`) |
| return | GP:`rax` (+`rdx` pair); FP:`xmm0` (+`xmm1`); sret ptr:`rax` | GP:`x0` (+`x1`); FP:`v0` (+`v1`); sret:`x0` = `x8` |

Independent FP/GP numbering on both sides is the single most important
fact: the *i*-th FP argument is never the *i*-th argument overall.

### 6.2 Signature source and classifiers

The method's type encoding (`entry->types`, e.g.
`{CGRect={CGPoint=dd}{CGSize=dd}}40@0:8{CGPoint=dd}16@32`) is parsed
once, under the registry lock, into a fixed table:

```c
typedef enum { TL_ACL_GP, TL_ACL_FP, TL_ACL_SIMD, TL_ACL_STRUCT, TL_ACL_UNSUPPORTED } TlArgClass;
typedef struct {
    TlArgClass cls;
    uint32_t   size, align;
    /* per-ABI placement, computed by the two classifiers below */
    uint8_t host_reg;    /* GP index 0..5 or FP index 0..7, or TL_REG_STACK */
    uint8_t guest_reg;   /* x index 2..7 or v index 0..7,   or TL_REG_STACK */
    uint32_t host_stack_off, guest_stack_off;
} TlArgSig;   /* args[0]=self, args[1]=_cmd are classified too (they anchor counters) */
typedef struct {
    TlArgSig *args; int nargs;            /* includes self/_cmd */
    TlArgSig  ret;
    int ret_needs_sret_host, ret_needs_sret_guest;
    size_t host_stack_bytes, guest_stack_bytes;
    int variadic;                          /* only from a known-selector table, §6.3 */
} TlImpSig;
```

Parser scope: primitives (`cCsSiIlLqQfdBv*`), objects `@`, SEL `:`,
class `#`, pointers `^type`, arrays `[n type]`, structs `{name=…}`,
unions `(name=…)`. Opaque/typedef names without a size, bitfields,
`long double` (`f` is fine; 80-bit x87 is not — SysV passes it on the
stack as a 16-byte x87 encoding that AAPCS64 cannot represent),
`_Complex`, and half-precision (`e`/``) make the entry `UNSUPPORTED`
(§9) — loud failure beats silent misclassification, exactly as in
agent 07 §6.2.

Two classifiers, one per ABI, walk the same type tree:

- **AAPCS64 (Darwin, per `agents/03` §5)**: homogeneous floating-point
  aggregates (HFA: ≤4 identical FP elements, nested) → `v` regs, one per
  element; composites ≤16 B that are not HFA → `x` regs (`ceil(size/8)`;
  Darwin permits an odd starting register, unlike generic AAPCS);
  >16 B → stack/memory; `sizeof(result) > 16` (or non-registerable) →
  `x8` indirection.
- **SysV x86_64**: eightbyte classification (`INTEGER`/`SSE`/`SSEUP`,
  merging rules), >2 eightbytes or unaligned/bitfield cases → `MEMORY`
  (stack by value; sret pointer for returns).

Both classifications are stored; §6.3/§6.4 are then mechanical copies
between the two placements, via an in-memory temp for anything composite
(see the struct example below — direct register-to-register copies are
only valid when both sides agree on the class).

### 6.3 Arguments

The trampoline reads only what the signature says exists — no blind
stack window (contrast agent 07): for each argument after self/`_cmd`,
by class:

- **GP** (integers, pointers, `BOOL`, enums, `id`/`SEL`/`Class`):
  host GP register `rdi…r9` in order, or host stack slot `[ctx.host_stack
  + host_stack_off]` (8-byte slots, natural size within the slot);
  → guest `x[n]` for `n = 2,3,…`, or guest stack at `guest_stack_off`.
  Sub-64-bit values are copied verbatim (SysV already sized them;
  guest `w` reads ignore the top half — zero/sign extension is the
  guest caller's business, §2 of agent 03). Object-typed (`@`, `#`, `:`)
  values pass through the translation hook (§6.5); all other pointers
  are identity (same process; guest memory is host-mapped).
- **FP scalar** (`float`/`double`): host `xmm[k]` low 64 bits →
  guest `v[k']` low bits (upper bits zeroed; narrow-write rules are the
  interpreter's). (`float` vs `double` matters only for the guest
  instruction's view width, already encoded in the guest code.)
- **SIMD/vector** (≤128-bit, the only kind AAPCS64/Darwin ObjC methods
  use): host `xmm[k]` full 128 bits → guest `v[k']` full 128 bits.
  Wider vectors (SysV passes `__m256` in memory) → `UNSUPPORTED`.
- **Struct/union by value**: reconstruct the value's bytes in a small
  stack temp — from host GP registers, `xmm` registers, and/or host
  stack slots per the SysV classification — then distribute per AAPCS:
  to `x` pair / `v` set if register-classified, else `memcpy` to the
  guest outgoing stack area at `guest_stack_off`. This temp is also
  what makes the mixed-class case work, e.g.:

  ```
  struct Mix { long i; float f; }        // SysV: eightbyte0 INTEGER (rdi-side), eightbyte1 SSE (xmm0)
                                         // AAPCS: 8B total, non-HFA → x pair
  host: rdx=0x1122334455667788 (i), xmm0.lo=0x3f800000 (f=1.0f)
  temp[0..8)=i, temp[8..12)=f  →  guest x2=i, x3=(uint64)f-bits
  ```
  No register-to-register shortcut survives that example; the temp is
  the design, not an optimisation miss.
- **Stack packing**: host stack slots are 8-byte units; guest stack
  arguments are packed at natural size/alignment (Darwin). The
  trampoline therefore materialises each stack argument *individually*
  at its computed `guest_stack_off` — never a blind `memcpy` of the host
  stack window (which would misalign everything after the first
  sub-8-byte argument). `guest_stack_bytes` is rounded so `sp` stays
  16-byte aligned (agent 03 §6); the area sits at `[sp]` per §5.1.
- **Variadic IMPs**: type encodings list only the fixed arguments, so a
  variadic method is only handled if a small known-selector table flags
  it (fixed count = encoding count). Then: named args as above; the
  remaining host GP registers (SysV continues varargs in registers,
  `AL` = vector count) and remaining `xmm`s are spilled to the guest
  stack in order as 8-byte slots (`float` promoted to `double` by the
  host caller already; bits copied as-is), because Darwin AAPCS64 puts
  *every* variadic argument on the stack (agent 03 §5.4). Unknown
  variadic ⇒ `UNSUPPORTED`. (In practice AppKit delegate/datasource
  IMPs are non-variadic; this path exists for correctness, not volume.)

### 6.4 Returns (including struct returns)

Collect per the AAPCS classification, deliver per SysV, always through a
temp when the classes differ in kind:

| return type | guest produces | host caller expects | trampoline does |
|---|---|---|---|
| GP ≤ 8 B (`id`, `long`, `BOOL`, ptr) | `x0` | `rax` | copy; object-typed → reverse translation hook (§6.5) |
| GP pair / `__int128` | `x0:x1` | `rax:rdx` | copy both (note: 2nd SysV GP return is `rdx`) |
| FP scalar | `v0` | `xmm0` | copy low 64 bits |
| HFA (e.g. `CGPoint` = 2×`double`) | `v0,v1` | `xmm0,xmm1` (SysV SSE+SSE) | copy element-wise |
| SIMD ≤128 | `v0` | `xmm0` | copy 128 bits |
| composite ≤16 B, mixed eightbytes (e.g. `struct Mix`) | `x0:x1` | `rax` + `xmm0` | via temp bytes (§6.3 example, reversed) |
| large / MEMORY (>16 B, or SysV-MEMORY) | writes via `x8`, returns `x0==x8` | sret ptr in `rdi` on entry; sret ptr in `rax` | see below |

The sret row in detail — the one case where SysV and AAPCS *both*
indirect, but through different registers and different buffers:

1. Host entry: `rdi` = caller's sret buffer (host heap), self shifted to
   `rsi`, `_cmd` to `rdx` (§6.1). The signature parse (§6.2) has already
   accounted for this shift when assigning host registers.
2. Trampoline allocates a **guest-visible buffer** (guest heap arena,
   sized+aligned per the type), sets guest `x8` = that buffer. The host
   buffer is *not* handed to the guest directly: guest code may store
   the pointer, pass it onward, or retain it past return, and none of
   that may alias host-caller memory untranslated.
3. After `TL_RUN_OK`: validate guest `x0 == x8` (the AAPCS contract;
   mismatch ⇒ §9 abort — trusting a guest-returned pointer into host
   memory is how trampolines become exploits), `memcpy` guest buffer →
   host sret buffer (`ctx.gp[0]`), free the guest buffer, set host
   `rax` = host sret pointer.
4. Cross cases fall out of the same machinery using the temp:
   SysV-MEMORY but AAPCS-registers (≤16 B): host passed `rdi`=sret,
   guest returns in regs; copy regs→temp→host sret, `rax`=`rdi`.
   AAPCS-MEMORY but SysV-registers cannot happen (AAPCS threshold is
   >16 B, which is SysV MEMORY too) — asserted in the classifier, not
   handled at runtime.

### 6.5 Receiver, `_cmd`, and object-valued arguments/returns

Pointers in this process are numerically valid on both sides (guest
memory is mapped in the host process), but *meaning* is runtime-relative
— the trampoline translates by type, never by guessing:

```c
uint64_t tl_imp_xlate_in (TlImpEntry *e, int arg_index, TlArgClass cls, uint64_t host_ptr);
uint64_t tl_imp_xlate_out(TlImpEntry *e,             TlArgClass cls, uint64_t guest_ptr);
```

- **`@`/`#` (objects)**: default identity; when the proxy design
  registers a translator, `host_id → guest_proxy_id` for self and `@`
  args, reverse for `@` returns (and for `self` returned from a
  `self`-returning method, keeping identity coherent). `nil` (0) maps
  to 0 in both directions, always.
- **`:` (SEL)**: host SELs and guest SELs are different uniqued objects
  over the same strings. Translate by string: `sel_getName(host_sel)` →
  cached lookup in the guest selector table (`host_sel → guest_sel`
  map, populated under the registry lock, published atomically);
  reverse map for SEL-typed returns by the same string. Never pass a
  host SEL pointer into guest code (it would compare unequal to every
  guest SEL and crash `strcmp` walks in the emulated runtime).
- **All other pointers** (`char*`, `void*`, struct pointers incl. the
  §6.4 sret buffers): identity or guest-buffer substitution as specified
  per case above; the guest interpreter dereferences host-process
  addresses under its existing fault-recovery path.

## 7. Worked examples

**`-(long)indexOfObject:(id)obj inRange:(NSRange)r;`** types `q24@0:8@16{ _NSRange=QQ}24`
Host in: `rdi=self, rsi=_cmd, rdx=obj, xmm-none, rcx=r.location, r8=r.length`
→ guest: `x0=self', x1=_cmd', x2=obj', x3=r.location, x4=r.length`
(`NSRange` is 16 B INTEGER+INTEGER on SysV and a register pair on AAPCS —
both sides agree, temp still used). Return `x0` → `rax`.

**`-(CGPoint)convertPoint:(CGPoint)p toView:(id)v;`** types `{CGPoint=dd}32@0:8{CGPoint=dd}16@24`
Host in: `rdi=self, rsi=_cmd, xmm0=p.x, xmm1=p.y, rdx=v`
→ guest: `x0=self', x1=_cmd', v0=p.x, v1=p.y, x2=v'`
(HFA on both sides; independent numbering puts `v` at `x2`, not `x3`.)
Return `v0,v1` → `xmm0,xmm1`.

**`-(NSRect)frame;`** types `{CGRect=…}48@0:8` (4×`double` HFA)
Host: no sret (SysV: SSE×4 in `xmm0–3`) → guest: `v0–v3` written,
return `v0–v3` → `xmm0–xmm3`. Contrast a >16 B non-HFA struct return,
which takes the §6.4 sret path on both sides.

## 8. Reentrancy, threads, lifecycle

- **Nesting is the normal case**, not an edge case:
  guest → host import → AppKit → IMP trampoline → guest → host import →
  … Each level owns: one gate stack frame (§4), one heap/TLS guest CPU
  (§5.1), one guest stack slice. Depth is capped (recommend 64; each
  level's host-stack cost is the gate frame + interpreter C frames, and
  secondary host threads may have only 512 KiB of stack — the cap turns
  host stack overflow into the §9 loud abort). Count is TLS.
- **Threads**: host AppKit may dispatch an IMP on a thread that never
  ran guest code. The gate therefore needs no pre-existing guest CPU —
  §5.1 always builds a fresh one, and the TLS "outer CPU" is simply
  NULL (restore-to-NULL on exit). Guest stacks come from a global arena
  with a lock-free free list (allocate-on-demand `mmap` per slice is
  acceptable v1; the lock is never held across guest execution).
- **Autorelease pools / exceptions** belong to the proxy/runtime design;
  the trampoline's obligations are narrower: preserve host errno and FP
  control (§5.3), and never unwind through host frames (§5.2, §9).
- **Fork**: a forked child inherits RX stub pages and the registry;
  entries mid-parse at fork are the usual `pthread_atfork` hazard —
  v1 assumes no thread is inside `tl_imp_invoke` signature parsing
  across a guest `fork` (same assumption as agent 07 §8).
- **Guest image unload / class disposal**: unsupported (registry and
  stubs are process-lifetime, §3.2).

## 9. Failure modes

| Situation | Behaviour |
|---|---|
| Unknown/opaque type in encoding, bitfields, `long double`, `_Complex`, half-float, vector >128 bit | entry `UNSUPPORTED`; gate aborts with `class selector types` diagnostic. Never blind-forward. |
| Guest IMP faults, unsupported instruction, `BRK` | `tl_run_guest` status ≠ OK → gate aborts (diagnostic + `abort()`), host state not resumed with fabricated results |
| Guest `pc` leaves guest memory (e.g. guest IMP stores host block pointer and calls it) | same abort path, pc in diagnostic |
| Guest throws ObjC exception (`objc_exception_throw` in emulated runtime) | v1: abort path as above, exception name/message in diagnostic. Converting to a host `NSException` throw across the gate is a follow-up requiring the runtime design to define the mapping — silently returning garbage is not an option. |
| sret contract violated (`x0 != x8` on return) | abort; do not `memcpy` from a guest-chosen pointer (§6.4) |
| Nesting depth exceeded | abort with depth + selector |
| IMP slot already a stub (`method_setImplementation` aliasing) | alias, don't re-wrap (§2.3) |
| Variadic method not in known table | `UNSUPPORTED` (§6.3) |
| Block-typed argument/return (`@` whose object is a block) | passes through translation hook; guest deref of host block faults loudly via interpreter bad-pc — documented unsupported until block proxies exist |

## 10. API surface (`src/imp_trampoline.h`)

| Function | Caller | Notes |
|---|---|---|
| `tl_imp_scan_image(image)` | loader | §2.2 rewrite pass for one image |
| `tl_imp_register(slot, orig_imp, class, sel, types)` | scan + runtime hooks | allocates entry + stub (§3), stores stub in slot |
| `tl_imp_on_method_set(slot, new_guest_imp)` | emulated runtime | §2.3 replace/exchange semantics, returns previous visible IMP |
| `tl_imp_stub_for_slot(slot)` / `tl_imp_entry_for_stub(addr)` | hooks / interpreter | registry lookups (§2.4, §3.2) |
| `tl_imp_invoke(ctx)` | asm gate only | §5–§6; void, results in ctx |
| `tl_imp_invoke_from_guest(cpu, entry)` | interpreter stub-range check | §2.4 identity-marshal entry |
| `tl_imp_set_obj_translator(in, out)` | proxy design | §6.5 hooks; NULL = identity |
| `tl_imp_parse_sig(types, &sig)` | registry | §6.2 parser + both classifiers |

Gate assembly: `src/imp_trampoline.s` (stub template + common gate,
§3.1/§4). Depends on the `tl.c` refactors in §5.1 (TLS `Cpu*`) and §5.2
(`tl_run_guest` status return) — both are prerequisites, listed in §11.

## 11. Implementation order and verification

1. Refactor `tl.c`: TLS `Cpu*` + `tl_run_guest` status loop (behaviour-
   preserving; existing CLI tests must pass unchanged).
2. Signature parser + classifiers with golden-vector unit tests
   (encodings for `NSRange`, `CGRect`, `struct Mix`, vectors, opaque
   types → `UNSUPPORTED`).
3. Registry + stub generation + load-time scan (§2.2), on a guest
   binary with one implemented method; host test harness calls it via
   `objc_msgSend` on the proxy class and checks the result.
   Fixtures: `-(long)add:(long)a to:(long)b` (GP), `-(double)twice:(double)x`
   (FP), `-(CGPoint)…` (§7), >16 B struct sret return, `SEL`-typed and
   `id`-returning methods, direct guest call through captured IMP
   (§2.4), swizzle exchange (§2.3), nested guest→host→guest (depth ≥3),
   exception abort, unsupported-encoding abort.
4. Runtime hooks (§2.3) once the emulated-runtime design lands; the
   scan-only path already covers static classes/categories.

## 12. Explicit follow-ups (not v1)

1. Host `NSException` conversion for guest-thrown exceptions (§9).
2. Block proxies so block arguments/returns cross (§9) — and with them,
   the non-IMP host→guest C-callback trampolines (`qsort` comparators).
3. Known-selector variadic table growth driven by real AppKit headers,
   if any variadic IMPs surface (§6.3).
4. `long double` / `_Complex` / half-float classification if a corpus
   binary actually needs them (§6.2).
5. Lazy signature parse → eager at registration, if profiling shows
   parse cost on first dispatch to be noticeable (expected: no).
