# 41 — Objective-C Exceptions in Interpreted Guest Code

Status: **Design. Not implemented.** Today `TranslationLayer/src/tl.c`
has no `objc_*` exception handling at all: `host_call_dispatch()` would
forward an imported `_objc_exception_throw` to the host x86_64 libobjc
like any other C function, and `run_interp()` installs only
SIGSEGV/SIGBUS handlers. The README's "Objective-C/Swift runtime code:
not yet" is the current state. This document fixes how it should work
once guest Objective-C is in scope.

Context (matches `README.md`, not the hypothetical profiles in some
earlier agent docs): the **guest is an arm64 Mach-O** (Apple Silicon
binary, possibly fat with the arm64 slice selected), the **host is an
Intel x86_64 Mac**, and guest code is **interpreted instruction by
instruction** by `tl-run`'s C loop (`run_interp`). There are no host stack frames per
guest call: a guest `bl`/`blr` retires as an interpreted instruction,
`pc` lands on a trampoline/import slot, the interpreter calls the host
function on the host stack via `tl_host_call`, writes the result to
guest `x0`, and resumes interpretation at guest `x30` (LR).

## 0. Verdicts up front

| Question | Answer |
|---|---|
| `@throw` / `@try` entirely inside guest code | **Implementable in TL**, by *intercepting* `_objc_exception_throw` at the trampoline and running a TL-implemented guest unwinder over the simulated guest stack. Never by forwarding the throw to host libobjc. |
| `_objc_exception_throw` forwarded to host libobjc (current behaviour if a guest imports it) | **Broken by construction.** Host libobjc throws on the host stack; the host unwinder sees `tl_host_call` → `host_call_dispatch` → interpreter loop, finds no guest landing pads, and the process aborts. The guest `@catch` never runs because it is not on any host stack. |
| Guest `__eh_frame` / `__unwind_info` / `__gcc_except_table` used by host libunwind | **No.** Host libunwind expects host Mach-O images, host PCs and a host register context. TL needs its own guest unwinder reading those tables from guest memory (§4). |
| Guest personalities (`__objc_personality_v0`, `__gxx_personality_v0`) called as host functions | **No.** A personality is a callback of the unwinder, invoked with an `_Unwind_Context` describing its own ABI's registers. TL reimplements the personality *semantics* natively in host code against the guest LSDA; it does not call the host personality with a fabricated context (§3.3). |
| `NSException` thrown by **host** AppKit/Foundation during a trampoline call: caught by guest `@catch`? | **Never in v1** (§5.2). The host object lives in the host runtime; handing its pointer to guest landing-pad code corrupts both runtimes. Default: a host-side catch in the trampoline wrapper converts it to a clean TL-fatal diagnostic + abort. |
| Same host exception: caught by **host**? | **Yes, and it must be** — deliberately, in a thin ObjC++ wrapper around the host call (§5.2), so the process dies with a good diagnostic instead of dying inside libunwind. The wrapper exists to *stop* the exception, not to deliver it. |
| Guest exception escaping into a host callback (reverse trampoline) | Stops at the synthetic boundary frame; converted or fatal in v1. It does **not** automatically resume unwinding in the suspended outer guest invocation (§5.3). |
| Future: host `NSException` delivered to guest `@catch` | Only as a **new guest** `NSException` object built by the emulated guest runtime, with name/reason/userInfo copied lossily. Requires the guest-runtime/proxy work; identity is never preserved (§5.2, option B). |

---

## 1. How ObjC exceptions are compiled on Darwin arm64

Three artifacts matter. Confusing them is the root of most bad designs
in this area, so they are separated here and referenced throughout.

### 1.1 `@throw` → `_objc_exception_throw`

`@throw expr;` compiles to evaluating `expr` (an `id`) and calling the
imported, noreturn function

```c
extern void _objc_exception_throw(id exception);   // libobjc
```

`@throw;` (rethrow of the exception currently being handled) passes the
current exception, tracked by the runtime's per-thread exception state
(§3.4) — the compiler arranges for `@throw;` inside a `@catch` to load
that object. Passing `nil` is defined by libobjc to raise an
`NSInvalidArgumentException`; TL's interception must replicate that
case explicitly rather than dereferencing a nil guest pointer (and
must pin the exact semantics against a reference binary, §9).

Properties TL relies on, and must preserve:

- **Never returns.** There is no `x0`-result / resume-at-LR path. A
  trampoline dispatch that treats it like `printf` (call host, write
  `x0`, `pc = x30`) is wrong even if the host call "worked".
- The exception object is a **guest `id`** — a pointer into guest
  memory whose first word is a guest-runtime `isa`. TL code must never
  read it as a host `id`/Class (§6).
- Codegen after the call is unreachable; the throw helper that emitted
  it has no landing pad for itself.

Whether libobjc's *implementation* of `_objc_exception_throw`
internally forwards to the C++ runtime (`__cxa_throw` with a synthetic
type-info, as in Apple's version-dependent implementation) is an
implementation detail of one libobjc build. TL must not depend on it:
TL intercepts at the `_objc_exception_throw` boundary visible to guest
code and implements the semantics itself. That also keeps TL correct
regardless of which macOS version the guest was built against.

### 1.2 `@try/@catch/@finally` → landing pads + LSDA, not setjmp

Modern clang (deployment targets this project cares about) uses
DWARF zero-cost EH, not setjmp/longjmp handler chains:

- The `@try` body is ordinary straight-line guest code.
- Each `@catch` clause, each `@finally`, and implicit cleanups
  (`@synchronized` exit, ARC release of locals on the unwind path,
  `-fobjc-arc` strong-variable releases) become **landing pads**:
  basic blocks in the *same function*, reached only by the unwinder,
  never by fall-through. LLVM's `landingpad { ptr, i32 }` catches the
  exception pointer and a selector (filter index) that the personality
  computed; the landing-pad code branches on the selector:
  `0` = cleanup (`@finally` / cleanup only), `>0` = the `@catch`
  clause whose LSDA type-table entry is that index, and code that
  matches no clause calls `_Unwind_Resume` to continue unwinding.
- Per-function metadata lives in the **LSDA**
  (`__TEXT,__gcc_except_table`): encoding header, type-table (`ttype`)
  base, a call-site table mapping PC ranges to landing-pad offsets and
  action records, and an action table (chains of catch-type filter /
  cleanup entries). The LSDA is pointed to by the function's unwind
  info (§1.4), not looked up by name.
- The function names a **personality routine** in its unwind info:
  `__objc_personality_v0` (libobjc) for functions containing ObjC
  `@try`, `__gxx_personality_v0` (libc++abi) for C++ functions.
  `__objc_personality_v0` is a dispatcher: it forwards C++ exceptions
  to the C++ personality behaviour and handles ObjC exceptions itself,
  which is why a C++ `throw` can be caught by `@catch(...)` and an
  ObjC `@throw` can be caught by a C++ `catch (...)` **if all frames
  are guest frames** (§3.5).

Landing-pad entry convention on AArch64 (the convention clang-generated
pads consume; TL's unwinder must reproduce it, and the test fixtures
in §9 pin it against real clang output for the deployment targets in
the corpus): on transfer to the pad, `x0` carries the exception
pointer and `x1` the selector/filter, with `sp`/callee-saved registers
restored to the frame state at the call site. The pad's first actions
typically call the imported `objc_begin_catch` (ObjC) or
`__cxa_begin_catch` (C++), which extract the thrown object from the
exception record and push it on the per-thread exception state (§3.4).

### 1.3 Things that are *not* ObjC exceptions

- Guest SIGSEGV/SIGBUS from interpreted instructions: handled by the
  fault path (`agents/10-exceptions.md`), **not** delivered to
  `@catch`. `@catch` does not catch hardware faults on Darwin arm64.
- Messaging `nil`, out-of-bounds `NSArray` access, etc.: these throw
  `-NSException` *from library code* (guest or host), not from
  hardware. Which library performs the throw determines which side of
  §5 applies.
- Swift `throw`: uses the C++ machinery with Swift error types
  (`swift_throwError` → `__cxa_throw`). It is not an ObjC exception
  and `@catch(NSException *)` does not catch it as one. TL seeing a
  `__cxa_throw` whose type-info is Swift must fail loudly (§7), not
  misdeliver it to an ObjC catch.

### 1.4 The three unwind tables (guest Mach-O)

All three are ordinary sections in the guest image, already mapped
into guest memory by the loader. TL parses them **from guest memory**
through bounds-checked guest reads; none of them may be handed to host
libunwind as host addresses — this is spelled out in §4.

| Table | Section | Used for | Present when |
|---|---|---|---|
| Compact unwind (`__unwind_info`) | `__TEXT,__unwind_info` | Frame shape (CFA, saved callee-saved registers) for *every* function; also carries personality + LSDA offsets for EH functions. Two-level index for binary search. | arm64 Mach-O, essentially always |
| DWARF EH frames (`__eh_frame`) | `__TEXT,__eh_frame` | CIE/FDE frame shape + personality/LSDA augmentation, for libunwind's DWARF fallback and tools (backtraces, profilers). | EH enabled (`-fexceptions`, C++/ObjC++ code) |
| LSDA (`__gcc_except_table`) | `__TEXT,__gcc_except_table` | Call-site → landing-pad/action mapping and the type table used for catch matching. | Only functions needing EH |

---

## 2. Current code facts this design builds on

- `src/tl.c:host_call_dispatch(name, fn)` already special-cases imports
  (`pthread_create/join/detach/self/equal/exit`, `dlsym`, FP math,
  `printf` family) before the generic blind call. Exception entry
  points join that list (§3.1) — same pattern, different return
  contract (redirect `pc`, never write a normal `x0` result).
- `run_interp()` classifies `cpu.pc` before every fetch
  (`import_name_for_pc`), dispatches, then `continue`s. Setting
  `cpu.pc` to a guest landing pad inside the exception dispatch and
  returning to that loop is therefore the natural resume mechanism —
  no new resumption path is needed for the pure-guest case.
- Host calls go through `tl_host_call`/`tl_host_call_fp`
  (`src/host_call.s`): hand-written assembly with **no `.cfi`
  directives and no `__eh_frame`**. This matters in §5.2: a host
  exception unwinding *through* the gate currently cannot even restore
  `r12/r13` correctly.
- `TlCpu` (per the trampoline header design) holds `x[0..30]`, `sp`,
  `pc`; the submitted `tl.c` today uses a single global `cpu`. All
  exception state in §3.4 is therefore specified **per guest thread**,
  keyed the same way guest threads are being added
  (`ThreadCtx`/`g_threads` pattern in `tl.c`), not as a global.
- The loader already records section headers (`g_sections[]` in
  `tl.c`, `tl_macho_find_section` in `src/macho.h`), which is where
  `__unwind_info`/`__eh_frame`/`__gcc_except_table` ranges for the
  guest unwinder come from. Segments are mapped verbatim into guest
  memory, so all table parsing is guest-memory reads with slide
  correction (§4.2).

---

## 3. Pure-guest exceptions: interception + TL guest unwinder

### 3.1 Interceptions at the trampoline (guest → TL)

Symbol matching uses the codebase's existing normalization (Mach-O
leading `_` stripped for `dlsym`; `import_name_for_pc` names). These
are matched in `host_call_dispatch` **before** generic dispatch:

| Import (guest ABI name) | TL handling |
|---|---|
| `objc_exception_throw` | **Throw.** Run the guest unwinder (§3.3) with `guest_obj = x0`. Never calls host libobjc. Never resumes at LR. |
| `objc_begin_catch` | Extract the in-flight guest object for the current landing pad, push it on the per-thread exception stack, return it in `x0` (guest pointer, unchanged). Does not touch host libobjc state. |
| `objc_end_catch` | Pop the per-thread exception stack; discard the in-flight record iff the finally/catch completed without a replacement throw (§3.4). Resume at LR normally. |
| `_Unwind_Resume` | Continue unwinding the in-flight exception from the current frame (§3.3, cleanup phase). This is how a `@finally`/`cleanup` pad that matches no catch passes the exception upward. |
| `_Unwind_RaiseException` (rare; guest personality/libunwind-adjacent code) | Treat like `objc_exception_throw` but `guest_obj` is read out of the guest `_Unwind_Exception` record (`private_2`). Unsupported `exception_class` ⇒ loud fatal. |
| `__cxa_throw` (guest C++) | Same unwinder, C++ personality semantics (§3.5). |
| `__cxa_begin_catch` / `__cxa_end_catch` / `__cxa_rethrow` | Mirror the ObjC begin/end handling for the C++ path; `__cxa_rethrow` re-enters the unwinder with the saved object. |
| `__objc_personality_v0`, `__gxx_personality_v0` seen as *called* imports | **Fatal diagnostic.** Personalities are unwinder callbacks, never directly called by guest code. Their appearance as a call target means a guest image is executing guest libobjc/libc++abi code that TL's interception model (§3.6) does not host. |
| `objc_setExceptionState`-family helpers, if linked | Service from the same per-thread stack; if a variant is unrecognized, fail loudly naming the symbol rather than forwarding to the host. |

### 3.2 State

```c
typedef struct TlGuestExcFrame {     /* one record per landing-pad entry */
    uint64_t unwind_exc;             /* TL-owned guest scratch record, §3.3 */
    uint64_t guest_obj;              /* thrown id (guest pointer) */
    uint64_t filter;                 /* selector given to current pad */
    uint64_t handler_cfa;            /* CFA of the frame owning the pad */
    uint64_t landing_pad_pc;         /* guest VA of the pad */
    int      is_objc;                /* exception_class is ObjC, not C++ */
} TlGuestExcFrame;

typedef struct TlThreadExcState {    /* per guest thread, §2 */
    TlGuestExcFrame *stack;          /* objc_begin_catch pushes; end_catch pops */
    TlGuestExcFrame inflight;        /* actively unwinding (search→cleanup→handler) */
    int              inflight_valid;
    uint64_t         scratch_exc;    /* guest-memory _Unwind_Exception record */
} TlThreadExcState;
```

The scratch `_Unwind_Exception` record is allocated by TL in a
per-thread guest scratch page (never in guest heap, whose allocator
semantics belong to the guest). Layout follows the public libunwind
record the landing pads were compiled against — `exception_class`
(8 bytes; `"ObjC\0\0\0\0"` style class id for ObjC, the C++ class id
for C++), cleanup/destructor fields, `private_1` = filter selector,
`private_2` = `guest_obj`. The record exists so that landing-pad code
and guest `_Unwind_Resume` see exactly the fields native code would
maintain; TL updates them as the search proceeds. If a future guest
profile shows a different padding/class-id in fixtures, that profile
is rejected loudly instead of guessed (§9).

### 3.3 The guest unwinder (TL-implemented, guest-memory based)

Two-phase, mirroring libunwind/`__cxa` semantics, but every step reads
guest memory and guest tables:

```
throw(guest_obj, is_objc):
    ctx = current guest context           # pc = return addr in x30,
                                          # sp/fp/callee-saved = guest state
                                          # at the bl _objc_exception_throw
    record inflight{guest_obj, is_objc, scratch_exc}
    phase = SEARCH
    loop:
        frame = lookup_frame(ctx)         # §4: image + FDE/compact entry
                                          # for ctx.pc-1 (call-site PC)
        if frame == NONE: goto uncaught   # §7
        (fd, cfa, saved) = frame_shape(frame, ctx)   # §4.3
        lsda = frame.lsda; pers = frame.personality
        if lsda == NONE:                  # frame has no EH: pure pass-through
            ctx = restore(ctx, saved, cfa); continue
        site = lsda_call_site(lsda, ctx.pc-1)   # PC range → pad + action
        if phase == SEARCH:
            filter = personality_search(pers, lsda, site, guest_obj, is_objc)
            if filter == NO_HANDLER:      # cleanup-only or no action:
                ctx = restore(ctx, saved, cfa); continue   # still searching,
                                          # frame's cleanup must run in phase 2
            phase = CLEANUP; pending_handler = (frame, site, filter)
            ctx = restore(ctx, saved, cfa); continue
        else:  # CLEANUP
            if frame != pending_handler.frame:
                if site has cleanup action:
                    deliver_to_pad(frame, site, filter=0, ctx-pv)  # §3.3 pad delivery
                    return RESUME_GUEST   # pad runs as guest code; it will
                                          # call _Unwind_Resume (or throw anew)
                else:
                    ctx = restore(ctx, saved, cfa); continue
            else:
                deliver_to_pad(frame, site, filter, ctx)           # handler pad
                return RESUME_GUEST
```

Notes that are easy to get wrong:

- **Call-site PC is `return_address - 1`** for LSDA lookup — the
  libunwind convention. The return address points just past the
  4-byte `bl`; subtracting 1 lands the lookup in the call-site range
  that includes that `bl`. Using the raw return address can select
  the *next* call-site record.
- **Phase 1 runs no guest code.** Cleanups execute only in phase 2,
  in frame order, each as ordinary interpreted guest code. A cleanup
  pad may call host imports (`NSLog`, `objc_sync_exit`, ARC releases
  routed to the guest runtime): the in-flight record in `ThreadExcState`
  must survive those nested trampoline calls untouched, and a throw
  *from* a cleanup pad replaces the in-flight exception (the old one
  is discarded exactly as `objc_end_catch` semantics dictate —
  the `@finally`-that-throws case).
- **`deliver_to_pad`** sets guest state to the pad's frame: `sp` =
  CFA-derived pad stack pointer, callee-saved `x19–x28`, `x29`, `x30`
  restored from the stack slots *that frame's* prologue saved (not
  the handler's — each intermediate cleanup pad gets its own frame's
  restore), `x0` = exception pointer, `x1` = filter (`0` for
  cleanup), all other caller-saved registers zeroed for determinism
  (their native values are undefined at a landing pad; zeroing can
  only turn an uninitialized read into a deterministic one). Then
  `cpu.pc = landing_pad_pc` and control returns to `run_interp`'s
  loop; from there the pad is plain guest code.
- `_Unwind_Resume` interception re-enters the loop above in CLEANUP
  phase continuing from the pad's frame with the *same* in-flight
  record. It is not a fresh throw: `guest_obj` and `is_objc` are
  unchanged, and already-run cleanups are not re-run (track the
  current frame in `inflight`, updated on each pad delivery).
- **Boundary:** the walk stops at the guest thread-entry sentinel
  (`pc == 0` / thread-exit sentinel established by the thread
  trampoline) or at a reverse-trampoline boundary frame (§5.3). It
  never steps "into" the host stack — there is nothing there to step
  into; host frames are not guest frames.

### 3.4 `objc_begin_catch` / `objc_end_catch` semantics TL must replicate

These are small but load-bearing; getting them wrong breaks rethrow
and nested-failure handling even when the unwinder is right:

- `objc_begin_catch(obj)`: pushes the in-flight frame's object onto
  the per-thread exception stack and returns *the same guest object
  pointer* in `x0`. This stack is what `@throw;` (rethrow) and the
  catch-variable initialization read. It is **not** the host libobjc
  exception state — host TLS is never involved.
- Nested `@catch` inside `@catch`: pushes a second entry;
  `@throw;` refers to the innermost. `objc_end_catch` pops exactly one.
- `@finally` completing normally after a caught exception: the pad
  calls `objc_end_catch` (discard) then falls through. `@finally`
  reached via cleanup: the pad runs the finally body, then calls
  `_Unwind_Resume` — no `end_catch`, the exception stays in flight.
- `@finally` that throws a *new* exception: new throw replaces
  in-flight; the old object is abandoned (its ARC release, if any,
  is the finally code's own business, as natively).

### 3.5 Personality semantics TL implements (not calls)

TL dispatches personality work by the personality pointer recorded in
the frame's unwind info, resolved to a symbol identity by the loader's
image/symbol tables (guest VA in the guest libobjc/libc++abi image,
or the synthetic identity TL assigns when it hosts the import). Two
personalities are supported; anything else is a loud fatal naming the
frame, image and personality address.

- **`__objc_personality_v0` subset.** For an ObjC exception
  (`is_objc`): walk the LSDA action chain for the call site.
  Catch matching, in priority order as encoded: `catch(id)` /
  `catch(...)`-equivalent entries match any ObjC exception;
  `catch(NSException *)` and `catch(Some*Exception)` match only if
  the thrown object's guest class is that class or a subclass —
  resolved through the **guest** runtime's class tables (§6), never
  by reading the object as a host `id`. The matching ttype index is
  the filter. A `cleanup`-only action yields filter `0` (handler
  frame for cleanup purposes in phase 2). For a C++ exception the
  behaviour delegates to the C++ rules below, preserving the
  documented interop (§1.2).
- **`__gxx_personality_v0` subset.** Standard LSDA walk: positive
  ttype index whose type-info matches the thrown C++ type (via
  `__cxa_type_match`-equivalent logic over **guest** type-info
  objects — pointer equality, then derived-to-base via guest RTTI as
  the corpus requires), `0` for cleanup, `terminate` action ⇒
  `std::terminate` path (§7). ObjC exceptions arriving here match
  only `catch(...)` (ttype entry NULL) or a cleanup; they never match
  a typed C++ catch, mirroring native behaviour.

Both are **search-phase** evaluations over the LSDA action table.
TL never calls the guest personality *code* (which would itself call
guest `_Unwind_GetIPContext` etc. expecting a live libunwind context),
and never calls the host personality with a synthetic context — the
host personality's `_Unwind_Context` is a private libunwind x86_64
structure describing host registers on a host stack, which does not
exist for interpreted frames. Reimplementing the LSDA walk is a few
hundred lines over well-specified tables; faking the context is a
compatibility trap that breaks silently on the first libunwind update.

### 3.6 Assumption: who owns libobjc?

This design assumes the companion direction already chosen for this
project: **the guest ObjC runtime is emulated by TL in guest memory**,
and libobjc imports (`_objc_exception_throw`, `objc_msgSend` family,
`objc_begin_catch`, …) are TL interceptions — the same posture as
`pthread_create` interception in today's `host_call_dispatch`. The
alternative (interpreting the guest's own libobjc/libSystem/libunwind
dylib code) would put TL in the position of emulating Mach thread
state and the guest `_Unwind_Context` layout for guest libunwind —
private, version-fragile structures — and is rejected here. If that
assumption changes, this document must be revisited; §3.1's
"personality called as a function ⇒ fatal" row is the tripwire.

---

## 4. DWARF / compact unwind info in interpreted guest code

### 4.1 Why host libunwind cannot be reused

Host libunwind (x86_64) unwinds by walking *host* stack memory using
*host* register contexts, resolving PCs against *host* Mach-O images
registered with dyld. For interpreted code every input is wrong:

- PCs are guest VAs in TL's slid reservation, not host code addresses
  in any host image; FDE `initial_location` values are guest-image
  offsets that mean nothing to the host parser.
- The "stack" is guest memory; callee-saved values for the current
  frame live in `TlCpu`, and for deeper frames in guest stack slots
  that the host unwinder would read as host stack garbage.
- `sp`/`fp` are guest values; a host context built from them points
  libunwind at arbitrary host memory — a crash primitive, not a
  fallback.

Synthesizing fake host contexts/images to fool host libunwind into
using guest tables is rejected for the same reason faking a
personality context is (§3.5): it depends on private host structures.

### 4.2 Table location and slide handling

At load, the loader records per-image (main executable + each guest
dylib): preferred `__TEXT` base, loaded base, and the
`__unwind_info`, `__eh_frame`, `__gcc_except_table` section ranges.
All offsets in these tables are **image-relative** (compact-index
function offsets are from the image text base; DWARF FDE
`initial_location` and CIE augmentation pointers use their encoded
form — `DW_EH_PE_pcrel`/`sdata4` against the FDE's own location in
the loaded image). TL converts every table pointer through
`loaded_base + (offset - preferred_base)` semantics identical to how
segments were mapped, and reads through the same bounds-checked
guest-memory path as instruction fetch. A table range that falls
outside the image's mapped segments is a loader error at load time,
not a runtime surprise.

Guest `dlopen` at runtime (if/when supported) must register the new
image's tables before any of its code can throw; code with **no**
registered unwind info (runtime-JITted guest code, hand-written asm
without `.cfi`) stops the walk with the §7 diagnostic — TL does not
guess a frame size.

### 4.3 Frame shape: compact first, DWARF second

Lookup by call-site PC (`return_address - 1`, §3.3) in the containing
image:

1. **`__unwind_info` (preferred).** Two-level index: the header gives
   an index-entry count; index entries `(functionOffset,
   secondLevelOffset, compactIndexMask)` binary-search to a
   second-level page (`REGULAR`: array of `(functionOffset,
   encoding)`; `COMPRESSED`: keys packed, locating the page's
   personality/LSDA offset tables when the encoding's personality
   mask is set). The chosen entry is the greatest one with
   `functionOffset ≤ pc_offset`; its encoding yields frame size,
   fp/lr presence, saved-register groups (`x19–x28` pairs, `x29/x30`,
   `d8–d15` — each an offset from the CFA), and the personality/LSDA
   offsets for EH functions. This answers "restore how, CFA = ?" for
   the frame *containing* the PC.
2. **`__eh_frame` (fallback / cross-check).** CIE parses augmentation
   (`eh`, data encoding, personality pointer, LSDA encoding); FDE
   binary search by `initial_location`; then a small DWARF CFA
   interpreter over the FDE instruction stream up to the PC
   (`DW_CFA_def_cfa_offset/register`, `DW_CFA_offset[x29/x30/x19…]`,
   `DW_CFA_restore`, `DW_CFA_GNU_args_size`, `DW_CFA_advance_loc*`).
   Expressions (`DW_CFA_expression`, `val_expression`) are **not**
   supported in v1: hitting one is a loud fatal naming the function,
   not a best-effort subset — a wrong restore is worse than none.
3. If both exist they must agree on frame shape for corpus binaries;
   TL uses compact for shape and either source for the personality/
   LSDA pointers (they are the same tables), and its test fixtures
   assert agreement on the reference corpus (§9). Disagreement in the
   wild is reported, not silently resolved in DWARF's favour.

`restore(ctx, saved, cfa)` then: previous `sp` = CFA (arm64:
CFA is the caller's `sp` at the call, i.e. `sp` before this frame's
prologue adjustments — exactly what the encoding's frame size
describes); each saved register is loaded from its CFA-relative guest
stack slot into `ctx`; `pc` = restored `x30` (the return address).
PAC: saved LR/return addresses may carry arm64e authentication bits;
TL's existing `strip_pac` policy applies before table lookup and
before interpreting the restored `pc` (see `agents/15-arm64e.md` —
the interpreter strips on branch entry, so unwinding is consistent
with the rest of the interpreter; re-authenticating is out of scope
and guest pointer-capability checks on restored values are a known,
documented divergence of strip mode).

### 4.4 Backtraces are the same walk, minus EH

Guest code calling `backtrace()`/`backtrace_symbols()`, or
`[NSException callStackReturnAddresses]`, or a TL crash dump wanting
a guest stack trace, needs frame shape only: run §4.3's walk from the
current context collecting return addresses, with **no** personality,
no LSDA, no cleanup execution. TL provides this as a service behind
stubbed `backtrace` imports (companion runtime docs) and uses it for
its own uncaught-exception diagnostic (§7). This is also the
cheapest useful first milestone: a correct frame walker with no EH
already fixes guest crash reports, which today show only the
faulting PC.

---

## 5. Exceptions crossing trampolines

There are three crossings. They have different correct behaviours and
must not share one mechanism.

```
guest frame A ──bl──▶ [guest→host trampoline] ──▶ host AppKit code
guest frame B ◀─host callback─ [host→guest trampoline] ◀─ host AppKit
```

### 5.1 Guest throws *at* the trampoline (guest → TL, no host frame)

`@throw` itself is imported, so the throw always *arrives* as a
trampoline hit — but interception happens before any host call (§3.1),
so no host frame ever exists for it. The unwinder walks guest frames
only, including frames below the trampoline call site in the guest
call chain. This is the normal §3 path; nothing special beyond "the
dispatch matched `objc_exception_throw` first".

### 5.2 Host code throws while inside a trampoline call (host → TL gate)

Scenario: guest calls a host function (host x86_64 AppKit/Foundation
via `dlsym`, or a TL-native stub that itself calls host Cocoa). The
host function raises an `NSException` (host object, host runtime,
host autorelease pool) or throws a C++ exception.

**What happens natively on the host stack:** the host unwinder walks
host frames — AppKit internals (their own `@try` may catch it; most
throws are meant to propagate), then `tl_host_call` →
`host_call_dispatch` → `run_interp`. Guest landing pads are nowhere
on this stack. If nothing catches it, libobjc's uncaught handler
prints and aborts the process: the guest `@catch(NSException *)`
around the original call never executes, and the user gets a bare
host abort with no guest context. Simply "letting it unwind" is
additionally broken today: `tl_host_call`/`tl_host_call_fp` in
`src/host_call.s` have no CFI, so the host unwinder cannot reliably
restore `r12–r15`/`rbp` across the gate even to reach a handler
above it.

**Required design:**

1. **Every host call that can throw gets a host-side catch.** This
   is a thin ObjC++ wrapper (new `.mm` compilation unit, compiled
   `-fobjc-exceptions`) around the gate call:

   ```objc
   // schematic — the wrapper never throws past host_call_dispatch
   @try { r = tl_host_call(fn, ...); }
   @catch (NSException *e) { return TL_HOST_EXC_OBJC(e); }   // retain e
   @catch (...)               { return TL_HOST_EXC_CXX(); }
   ```

   `tl_host_call` itself must also gain proper unwind info (`.cfi`
   directives for `rbp/r12–r15` and the outgoing-stack adjustment) so
   the host unwinder can traverse the gate frame to reach the
   wrapper's personality. Without that, the wrapper's catch is
   unreachable in practice — libunwind terminates at the frameless
   gate. (Verify on the target macOS that assembler-emitted
   `__eh_frame` for the gate is honoured by host libunwind; §9.)
   The interpreter proper (`tl.c`, the dispatch loop) stays compiled
   without ObjC/C++ EH assumptions and the wrapper guarantees no
   exception ever unwinds into it: _all_ host calls funnel through
   `host_call_dispatch`, which is the single audit point.
2. **Default policy (v1): stop, diagnose, abort.** On
   `TL_HOST_EXC_*`, TL (while the host runtime is still alive) extracts
   `name`/`reason` strings for the diagnostic, logs
   `guest-pc`, import name, and the host exception summary, then
   terminates the process via `SIGABRT` re-raise (§7). It must not:
   resume the guest at LR as if the call returned; deliver the host
   object to a guest landing pad; or swallow the exception and
   fabricate a return value. Any of those silently corrupts one or
   both runtimes.
3. **Future policy (option B, only with guest-runtime proxies):**
   translate the host exception into a *new guest* `NSException`
   (guest-runtime object; name/reason copied as guest strings;
   `userInfo` values copied where they are primitives/strings, and
   replaced by logged `nil`/proxy placeholders where they are host
   objects), then re-enter the §3 unwinder as if guest code had
   thrown that object at the trampoline call site (`pc =
   return_address`, guest `sp`/callee-saved as at the call). Only
   then may a guest `@catch(NSException *)` catch it — it catches a
   translated copy, with identity loss documented in the log line.
   This is **not** v1: it needs the emulated guest runtime's
   `NSException` class, guest string/dictionary construction, and a
   proxy/exception-translation table, and is gated on those landing.

The same table applies to host C++ exceptions, with one difference:
there is no plausible v1 translation to a guest C++ exception
(guest type-info identity cannot be fabricated), so option B for
C++ remains future work even after ObjC translation exists.

### 5.3 Guest exception escaping into a host callback (reverse trampoline)

Scenario: host AppKit calls a guest delegate/IMP through a reverse
trampoline; guest code throws; no guest catch handles it inside the
callback invocation.

- The §3 unwinder returns up the *inner* guest stack to the synthetic
  boundary frame whose return address is the reverse-trampoline
  sentinel. There is no frame above it in that invocation: unwinding
  **stops**.
- v1 behaviour: the reverse-trampoline host wrapper catches the
  converted boundary-crossing (TL detects the sentinel hit and raises
  a dedicated internal status, not a guest object), logs inner guest
  context + backtrace, and terminates the process (§7). It does not
  rethrow a host `NSException` into AppKit by default, and it does
  **not** resume unwinding in the *outer* guest invocation that
  originally called AppKit — that invocation is suspended inside the
  interpreter, invisible to the host unwinder, and its `@catch`
  blocks must not be fired with a twice-translated object by
  accident. (A future proxy design may do the two-stage dance —
  guest→host translation at the inner boundary, host's own `@catch`
  gets first chance, then host→guest translation at the outer
  trampoline and §3 unwinding resumes — but each translation is
  lossy and the double-guest-catch semantics need explicit tests;
  §10.)
- Conversely, a host exception thrown by host code *above* the
  reverse trampoline (AppKit raising while not inside the guest
  callback) never reaches guest code at all: it is §5.2 with the
  trampoline roles swapped, handled by the outer guest→host
  wrapper.

### 5.4 Signals are not exceptions, in either direction

A host SIGSEGV inside a host call (e.g. host `printf` given a bad
guest pointer forwarded blindly) follows the existing fault path,
classified by the faulting host PC (gate/library vs. guest), per
`agents/10-exceptions.md` — it is **not** converted into a guest
`NSException`, and a guest `@catch` must never observe it. The
wrapper in §5.2 catches ObjC/C++ exceptions only; signals keep their
own handler. (Relatedly, the wrapper's `@catch(...)` must not be
allowed to swallow `SIGABRT` raised by `abort()` inside host code —
signals bypass `@catch` entirely, which is the correct behaviour.)

---

## 6. Object identity: why host objects cannot be delivered to guest catches

This is the constraint behind §5's "never in v1", stated once:

- A guest `id` is meaningful only to the emulated guest runtime:
  `isa` → guest Class → guest method lists, guest refcount words,
  guest autorelease pools. A host `NSException *` has a host `isa` in
  the host runtime's tables. There is no bit pattern valid in both.
- Catch matching itself (`catch(NSException *)`) reads the thrown
  object's class. Reading a host object through guest class tables
  (or vice versa) yields garbage matches or crashes deep inside the
  marshaling code, far from the actual boundary bug.
- Lifetime: host objects are retired by host pools/`objc_release`;
  guest objects by the emulated runtime. A delivered-across object
  would be released by the wrong side, double-freed or leaked
  depending on direction.
- Exceptions, though, are *values* crossing a boundary where a copy
  is usually acceptable: name/reason/userInfo-as-data survive
  translation; identity, class-object graphs, and `self` do not.
  Hence option B (§5.2) is a translation of *content*, never a
  forwarding of *pointer*.

TL-native stubs (framework stubs implemented by TL itself rather than
by calling host frameworks) are a fourth case: a stub that "throws"
never creates a host exception at all. It returns a status to
`host_call_dispatch`, which constructs a guest exception object via
the guest runtime and enters §3 unwinding directly. Stubs must use
this path — a stub that raises a real host `NSException` through the
§5.2 wrapper will be treated as a host-framework throw (fatal in
v1), which is at least fail-loud, but it is not the intended design.

---

## 7. Termination and diagnostics

| Situation | Behaviour |
|---|---|
| Guest exception, no handler found before the thread sentinel | Print uncaught diagnostic (below), re-raise `SIGABRT` on the host process so `waitpid` reports signal death, matching native uncaught-`NSException` behaviour. |
| Guest exception thrown on a non-main guest thread, uncaught | Same: uncaught exceptions are process-fatal natively; TL must not convert it to a thread exit. |
| No unwind info for a frame in the walk | Fatal TL diagnostic: guest PC, image name/base, "no unwind info", guest backtrace prefix collected so far. Exit per the reserved TL-fatal range (not a guest signal — this is a TL coverage gap, §10 of `agents/10`). |
| Unknown personality pointer / unsupported DWARF expression / unsupported LSDA encoding | Same fatal shape, naming the function and encoding. Never guess. |
| Host exception crossing a trampoline (§5.2) | Diagnostic with host name/reason + guest PC + import name; `SIGABRT`. |
| Guest exception escaping a reverse trampoline (§5.3) | Diagnostic with inner guest backtrace; `SIGABRT`. |
| C++ `terminate` action in LSDA, or uncaught guest C++ exception | `std::terminate`-equivalent: diagnostic + `SIGABRT`. |
| Swift-typed `__cxa_throw` (§1.3) | Fatal: "Swift exceptions unsupported in this build", naming the type-info string if readable. |

Uncaught-guest diagnostic format (stderr, one header line plus the
bounded backtrace from §4.4 — function names resolved from guest
symbol info when available, raw guest return addresses otherwise):

```
tl-run: uncaught guest NSException 0x<guest-ptr> class=<name?>
        reason=<if safely readable via guest runtime, else <unavailable>>
        thrown-at pc=0x… import=objc_exception_throw
        backtrace: <frame0> <- <frame1> <- ...
```

Extracting `reason` by *interpreting guest code* (messaging the
object) from inside the unwinder is reentrancy-hostile and unsafe
before the guest runtime is proven; v1 prints pointer + class name if
class-name lookup is a pure guest-memory read, and `<unavailable>`
otherwise. Name/reason extraction becomes available only via the
guest-runtime service layer, and then only after unwinding has
stopped at a safe point.

---

## 8. Implementation checklist (for the follow-up code owner)

1. Loader: retain per-image `__unwind_info` / `__eh_frame` /
   `__gcc_except_table` ranges + loaded/preferred bases in the image
   registry (§4.2); register guest `dlopen` images the same way.
2. New `src/guest_unwind.c/.h`: compact-index lookup, DWARF FDE
   search + CFA interpreter subset, `restore()` over guest memory,
   frame-walk-only mode for backtraces (§4.4). Pure guest-memory
   reads; no host libunwind symbols.
3. New `src/objc_exception.c`: §3.1 interceptions, per-thread
   `TlThreadExcState`, LSDA parser (call-site table, action table,
   ttype), the two personality subsets (§3.5), pad delivery, uncaught
   handling (§7). Hooked into `host_call_dispatch` ahead of the
   generic path, mirroring the `pthread_create` interception.
4. `src/host_call.s`: add `.cfi` unwind info to `tl_host_call` and
   `tl_host_call_fp`; verify host libunwind traverses it (§9, T8).
5. New ObjC++ wrapper unit around the gate for §5.2 (host catch →
   status enum → `host_call_dispatch`; exceptions never propagate
   into the interpreter loop). Audit: *every* host-call site funnels
   through `host_call_dispatch`. TL-native convenience callers
   (`pthread_create` etc.) that call host APIs directly must be
   audited too — pthread/libc C APIs do not throw ObjC exceptions,
   but the audit is the deliverable.
6. Guest-runtime dependency: class-hierarchy lookup for catch
   matching (§3.5) and guest `NSException` construction for stubs
   (§6) come from the guest libobjc emulation work; this document's
   unwinder consumes them through a narrow interface
   (`tl_guest_class_is_subclass(obj, class_name)`,
   `tl_guest_exception_new(name, reason, userInfo)`), defined so the
   unwinder can be tested against a minimal fake runtime (§9).

---

## 9. Tests

Guest fixtures are arm64 Mach-O programs built with clang
(`-fobjc-exceptions` where relevant); expected behaviour is the
native arm64 run (recorded golden output on an Apple Silicon
reference, since the build host is Intel). Interpreter-specific
assertions (exit status origin, diagnostic lines) follow
`agents/10-exceptions.md` conventions.

| ID | Fixture | Must observe |
|---|---|---|
| T1 | `@throw [NSException exceptionWithName:...]` caught by `@catch(NSException *)` in the same function; print name/reason | Caught; correct name/reason; normal exit 0. No host abort. |
| T2 | Throw through 3 nested guest functions (mixed frame shapes: fp/no-fp, leaf, varargs callee), caught at depth 1; then a variant where an intermediate frame has `@finally` only | `@finally` body runs exactly once, in order, before the catch; callee-saved registers and `sp` correct after the catch (sentinel values intact). |
| T3 | `@finally` that throws a replacement; `@catch` that `@throw;`s (rethrow); nested `@try` inside `@catch` | Replacement wins; rethrow reaches the outer catch with the *original* object; inner catch state does not leak (`objc_begin_catch` stack balanced — assert via a following clean begin/end pair). |
| T4 | `@throw` of a non-`NSException` guest object (custom class instance); `@catch(id)` vs `@catch(NSException *)` variants | `catch(id)` catches; `catch(NSException *)` does not (propagates to uncaught path, §7, when nothing else catches). |
| T5 | `@synchronized(obj) { @throw ...; }` with a following `@catch` | Lock released by the cleanup pad before the catch body runs (a second `@synchronized` on the same object inside the catch does not deadlock). |
| T6 | Uncaught throw from a secondary guest thread (`pthread_create` start routine) | Process-fatal diagnostic with that thread's guest backtrace; `SIGABRT` death; main thread's state not reported as the throw site. |
| T7 | C++ fixture: guest C++ `throw` caught by guest C++ `catch`, and thrown through an ObjC `@catch(...)` frame; ObjC `@throw` caught by C++ `catch(...)` | Interop per §3.5; typed C++ catch does *not* catch an ObjC exception. |
| T8 | Host-throw fixture: guest calls a host import implemented (in the test harness only) by a function that raises a host `NSException`; and one that throws a C++ exception | §5.2 path: wrapper catches, diagnostic names host exception + guest PC + import, `SIGABRT`; guest `@catch` around the call does **not** run; process does not die inside libunwind (proves gate CFI, §8.4). |
| T9 | Reverse-trampoline fixture (once callbacks exist): host calls guest delegate which throws uncaught | §5.3 path: inner backtrace in the diagnostic; outer guest `@catch` does not spuriously fire in v1. |
| T10 | `backtrace()`/`[NSException callStackReturnAddresses]` inside a catch | §4.4 walk: return addresses match native recording, including a frame with no `x29` chain. |
| T11 | Throw from a function object with only `__eh_frame` (compact stripped in the fixture via linker flags), and vice versa | Both lookup paths (§4.3) find the handler; disagreement diagnostics do not fire spuriously on the reference corpus. |
| T12 | `@throw nil;` | Matches native golden behaviour pinned at fixture-authoring time (§1.1); no null deref in TL. |

Negative/robustness fixtures: guest image whose LSDA uses an
unsupported encoding bit, a DWARF `DW_CFA_expression` frame on the
unwind path, an unknown personality pointer, and a throw from
runtime-generated code with no unwind info — each must produce its
§7 diagnostic, not a host crash or a guessed restore.

---

## 10. Risks and open questions

- **Apple-internal drift.** The class-id bytes in the scratch record,
  `objc_begin_catch` side effects (autorelease-pool interaction),
  and landing-pad register conventions are pinned by fixtures per
  deployment target (§9), not by copying one macOS version's libobjc
  internals. A guest built for a newer OS than the corpus must fail
  its fixtures loudly, prompting a corpus extension — the design
  tolerates this because interception is at the guest-visible ABI.
- **Catch matching needs the guest runtime.** `catch(NSException *)`
  against subclass exceptions is only as correct as the emulated
  class hierarchy. Until the guest runtime exists, TL can support
  `catch(id)`/`catch(...)` and exact-class `NSException` matching
  only; anything requiring `isKindOfClass:` over a real hierarchy is
  gated on that work (§8.6). This ordering — unwinder first with a
  fake runtime, matching rules filled in as the runtime lands — is
  deliberate.
- **Cleanup pads that never return.** A `@finally` calling host
  `exit`/`longjmp`-family imports, or a cleanup that throws while a
  replacement throw is already in flight, exercises the
  replace-in-flight rule (§3.4). `exit` from a cleanup is process
  death and needs no unwinder cooperation; `longjmp` across a
  cleanup pad (guest `setjmp` established before the `@try`) is the
  nasty case: native behaviour abandons the exception, and TL's
  `longjmp` emulation must clear `inflight` when it jumps out of a
  pad. Flagged here; the longjmp owner must coordinate (§8.3 of
  `agents/09-threads-signals.md` provides the emulation point).
- **Double translation (§5.3 future).** Guest→host→guest exception
  translation at nested trampolines loses identity twice and can
  resurrect a catch in the outer guest invocation that native
  execution would also have reached — but with a *different object*.
  Whether that is "compatible enough" is a product decision for the
  proxy-runtime milestone, not something to enable by accident.
- **Swift.** Swift errors ride `__cxa_throw` (§1.3). The day Swift
  guests matter, `__cxa_throw` interception grows a Swift-type branch
  that fabricates guest Swift error values via the Swift runtime
  shim — a separate document. Until then: loud fatal.
- **Performance.** The unwinder is cold-path only; the §5.2 wrapper
  is on every host call but is a single `@try` frame in an ObjC++
  unit — measurable, expected to be noise against interpreter
  overhead (~10–50× today). If profiling disagrees, restrict the
  wrapper to imports known to be framework-backed, and document the
  residual risk (a libc import that starts throwing via a future
  OS update) rather than removing the safety net silently.

---

## Appendix — symbol inventory

| Symbol / section | Owner in TL | § |
|---|---|---|
| `_objc_exception_throw` (`objc_exception_throw`) | TL interception → guest unwinder | 3.1 |
| `objc_begin_catch`, `objc_end_catch` | TL interception, per-thread stack | 3.1, 3.4 |
| `_Unwind_Resume`, `_Unwind_RaiseException` | TL interception → unwinder loop | 3.1, 3.3 |
| `__cxa_throw`, `__cxa_begin_catch`, `__cxa_end_catch`, `__cxa_rethrow` | TL interception, C++ path | 3.1, 3.5 |
| `__objc_personality_v0`, `__gxx_personality_v0` (as unwinder callbacks) | Reimplemented semantics in TL; direct calls fatal | 3.5 |
| `__TEXT,__unwind_info`, `__TEXT,__eh_frame` | Parsed by TL guest unwinder from guest memory | 4 |
| `__TEXT,__gcc_except_table` (LSDA) | Parsed by TL personality subsets | 3.3, 3.5 |
| Host `NSException`/C++ exceptions inside `tl_host_call` | Caught by ObjC++ wrapper; fatal in v1, translated only with proxies | 5.2 |
| Gate CFI in `tl_host_call`/`tl_host_call_fp` | Required so host unwinding can reach the wrapper | 5.2, 8 |
