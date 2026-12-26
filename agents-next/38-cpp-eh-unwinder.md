# 38 — Guest-Native C++ Exception Unwinding in the Interpreter

Status: **Design. Not implemented.** Today `TranslationLayer/src/tl.c`
has guest EH of no kind: there is no `__cxa_throw`, `__gxx_personality_v0`,
`_Unwind_Resume`, or LSDA handling anywhere in `src/` (verified by grep),
and `run_interp()` installs only SIGSEGV/SIGBUS fault handlers. A guest
`throw` today resolves `___cxa_throw` through `resolve_symbol()` to the
*host* libc++abi function in host libSystem, marshals three guest pointers
to it via `tl_host_call`, and the host runtime throws on the host stack —
where the host unwinder sees `tl_host_call` → `host_call_dispatch` →
interpreter loop, finds no guest landing pads, and the process aborts
(per `agents-app/40-cpp-initializers.md` §6.3/§11, "a throwing static
init is fatal in practice"). This document specifies the fix for C++:
intercept `__cxa_throw` at the trampoline and run a TL-implemented
unwinder over guest memory — parsing the guest image's own compact
unwind / `__eh_frame` and `__gcc_except_table` (LSDA), reimplementing
`__gxx_personality_v0` semantics natively in host code against guest
tables and guest RTTI objects. It is the C++ sibling of
`agents-app/41-objc-exceptions.md`, and the two share one guest
unwinder, one LSDA parser, and one trampoline-crossing policy; this
document owns the C++ exception record, C++ type matching, and the
`__cxa_*` surface, and defers to 41 for ObjC record semantics (§3.2 of
41) and for the mixed C++/ObjC frame rules (§3.5 of 41).

Context (matches `README.md`): the **guest is an arm64 Mach-O** (Apple
Silicon binary, possibly fat with the arm64 slice selected), the
**host is an Intel x86_64 Mac**, and guest code is **interpreted
instruction by instruction** by `tl-run`'s C loop (`run_interp` in
`src/tl.c`). There are no host stack frames per guest call: a guest
`bl`/`blr` retires as an interpreted instruction, `pc` lands on a
trampoline/import slot, the interpreter calls the host function on the
host stack via `tl_host_call`, writes the result to guest `x0`, and
resumes interpretation at guest `x30` (LR). `cpu` is `_Thread_local`,
guest threads are real host threads with per-guest stacks
(`ThreadCtx`/`g_threads`), and `host_call_dispatch()` already
intercepts `__cxa_atexit`/`atexit`/`__cxa_finalize`/`exit` and the
`pthread_*` family before its generic forwarding tail — exception
entry points join that list, with a different return contract (§3.1).

## 0. Verdicts up front

| Question | Answer |
|---|---|
| `throw`/`try`/`catch` entirely inside guest code | **Implementable in TL**, by intercepting `__cxa_allocate_exception` + `__cxa_throw` at the trampoline and running a TL-implemented two-phase guest unwinder (search, then cleanup) over the simulated guest stack. Never by forwarding to host libc++abi. |
| `__cxa_throw` forwarded to host libc++abi (current behaviour) | **Broken by construction.** Host throw unwinds the host stack; guest landing pads are not on it; the frameless `tl_host_call` gate cannot even be traversed reliably; process aborts with no guest context. |
| Guest `__eh_frame`/`__gcc_except_table` handed to host libunwind | **No.** Host libunwind expects host Mach-O images, host PCs, host register contexts. TL parses the tables itself from guest memory (§5). |
| Guest `__gxx_personality_v0` called as a host function, or host personality called with a fabricated `_Unwind_Context` | **No.** TL reimplements the personality *semantics* (LSDA call-site/action walk + type matching) natively against guest tables and guest RTTI data (§4). It never calls either personality implementation — neither describes interpreted frames. |
| Where does personality/LSDA info come from on arm64 Mach-O? | **Compact unwind (`__TEXT,__unwind_info`) is primary** — it is what clang/ld emit for arm64 Mach-O (object files carry `__compact_unwind`; a default linked arm64 Mach-O may contain no `__eh_frame` at all). `__TEXT,__eh_frame` (DWARF CIE/FDE), when present, is fallback/cross-check. `__TEXT,__gcc_except_table` (LSDA) is reached from either source. TL must not require `__eh_frame` (§1.3, §5.3). |
| Catch matching against guest RTTI | Pure guest-*data* walk: identity (normalized VA, §4.5 Tier 2), then `__do_catch`-equivalent base-class navigation over guest `type_info` objects read as data — never by calling guest or host `type_info` virtual functions. Unsupported forms (virtual-base adjustment, pointer-to-member catch) are a loud fatal, never a guessed no-match (§4.5). |
| Host C++ exception thrown inside a trampoline call (e.g. host `operator new` → `std::bad_alloc`) caught by guest `catch`? | **Never in v1** (§6.2). Caught deliberately by a thin host-side wrapper around the gate, diagnosed, `SIGABRT`. Future translation only for types TL can name and construct in guest memory (e.g. `bad_alloc`), as a new guest throw at the call site. |
| Guest exception escaping into a host callback (reverse trampoline / nested interpreter invocation) | Stops at the synthetic boundary frame; diagnosed and fatal in v1. Does not resume unwinding in a suspended outer guest invocation (§6.3). |
| Swift-typed `__cxa_throw` | Loud fatal in v1 (§7), per 41 §1.3. TL must not misdeliver it to a C++ or ObjC catch. |

---

## 1. How C++ exceptions are compiled on Darwin arm64

Three artifacts. Confusing them is the root of most bad designs here.

### 1.1 `throw` → `__cxa_allocate_exception` + construct + `__cxa_throw`

```c
void *__cxa_allocate_exception(size_t size);                       // libc++abi
void  __cxa_throw(void *thrown, std::type_info *tinfo,
                  void (*dest)(void *)) __attribute__((noreturn));
void *__cxa_begin_catch(void *ex);                                 // landing pads
void  __cxa_end_catch();
void  __cxa_rethrow() __attribute__((noreturn));                   // throw;
```

`throw expr;` compiles to: call `__cxa_allocate_exception(sizeof(T))`,
run `T`'s copy/move constructor into the returned storage, then call
the imported, noreturn `___cxa_throw(storage, &__ZTI…, ~T-dtor-or-NULL)`
(`x0`=storage, `x1`=guest `type_info*` for the thrown type, `x2`=guest
destructor address — the complete-object destructor when the type has
one, else NULL). Properties TL relies on, and must preserve:

- **`__cxa_throw` never returns.** There is no `x0`-result / resume-at-LR
  path. A trampoline dispatch that treats it like `printf` is wrong even
  if the host call "worked" (and it does not — §0).
- The thrown object is in **guest-addressed storage** (either TL's
  allocation arena, §3.3, or guest/host heap handed to guest code).
  TL must never read it as a host C++ object, call its methods, or pass
  its address to host libc++abi. TL reads it only as bytes where the
  matching rules require a pointer value (§4.5 Tier 3).
- Codegen after the call is unreachable. If the object's constructor
  itself throws *before* `__cxa_throw` is reached, the throwing
  function's own cleanup pad runs the destructor on the partially
  constructed storage and resumes the *constructor's* exception
  (§3.4, fixture T3) — a different record from anything `__cxa_throw`
  will later see. TL's allocation intercept must therefore be able to
  abandon/reclaim storage that is never thrown (§3.3).
- `throw;` (rethrow) inside a catch compiles to `__cxa_rethrow()` —
  no arguments, noreturn. It operates on the exception on top of the
  per-thread caught stack (§3.5), not on anything in registers.
- `throw` escaping a `noexcept` function does **not** use a special
  throw helper: the LSDA contains a *terminate* action (§1.2) whose
  landing pad is `___clang_call_terminate`, which calls
  `__cxa_begin_catch(x0)` then the imported `__ZSt9terminatev`
  (`std::terminate`). Verified in clang arm64 output for the fixture
  shape in §9 (relocations `___clang_call_terminate → ___cxa_begin_catch,
  __ZSt9terminatev`; the pad never reads `x1`).
- Dynamic exception specifications (`throw(T)`) are obsolete and
  essentially never emitted by modern clang for Darwin arm64; they
  would arrive as `__cxa_call_unexpected`. Fatal-loud in v1 (§3.1).

### 1.2 `try`/`catch`/cleanups → landing pads + LSDA, not setjmp

Modern clang uses DWARF zero-cost EH:

- The `try` body is ordinary straight-line guest code.
- Each `catch` clause, each scope-cleanup (RAII destructor, local
  static guard release, `__cxa_guard_abort` on failed static init),
  and each `noexcept` boundary become **landing pads**: basic blocks
  in the *same function*, reached only by the unwinder, never by
  fall-through. LLVM's `landingpad { ptr, i32 }` receives the exception
  pointer and a selector. The pad's prologue stores both, then
  branches on the selector: **`>0`** = the `catch` whose LSDA type-table
  entry has that index; **`0`** = cleanup only; fall-through mismatch
  (no clause matched — reached when this pad was delivered in the
  cleanup phase for a handler found further out, or for a pad-internal
  call site) runs the pad's cleanup (`__cxa_end_catch`/`__cxa_end_cleanup`
  for an enclosing catch, scope destructors) and calls the imported
  `_Unwind_Resume(saved_ex)` to continue unwinding (§3.4). Pads for
  exceptions thrown *inside* a catch handler are distinct blocks that
  ignore the selector, end the enclosing catch, and resume the new
  exception — the mechanism that makes stateless resume correct (§4.4).
- Per-function metadata is the **LSDA** (`__TEXT,__gcc_except_table`):
  an encoding header, a call-site table (PC ranges → landing-pad offset
  + action-record offset), an action table (chains of
  `sleb128` type-filter / `sleb128` next-offset records; filter `>0`
  catch index, `0` cleanup, `-1` terminate), and a type table
  (`ttype` entries, indexed backwards from `ttbase`; entry `0`/NULL =
  `catch(...)`). The LSDA is pointed to by the function's unwind info
  (§1.3), never looked up by name.
- The function names a **personality routine** in its unwind info:
  `__gxx_personality_v0` (libc++abi) for C++ functions,
  `__objc_personality_v0` (libobjc) for ObjC/ObjC++ functions. The
  latter dispatches C++ exceptions to the C++ rules (41 §3.5), which
  is why a C++ `throw` can be caught by `@catch(...)` and vice versa
  when all frames are guest frames.

Landing-pad entry convention on AArch64 (what TL's unwinder must
reproduce; pinned against real clang output by the §9 fixtures): on
transfer to the pad, `x0` carries the exception-record pointer (an
opaque handle to TL — §3.2), `x1` the selector, `sp` and callee-saved
registers restored to the frame state at the call site. The pad then
calls `__cxa_begin_catch(x0)` (catch and terminate pads) or
`__cxa_begin_cleanup(x0)` (some cleanup pads), which is where the
thrown object (pointer-adjusted for the catch type) emerges.

Concrete shape (clang `-target arm64-apple-macosx13.0 -O0`, fixture
`try{mf();}catch(const Base&){…throw;}catch(...){…}` compiled during
the writing of this spec): `main`'s LSDA has call-site encoding
`uleb128`, ttype encoding `indirect pcrel sdata4` (155), `lpStart`
omitted (= function start); call site 1 covers the `mf()` call →
pad, action record 2; action record 2 = {ttype 2, next → record 1},
record 1 = {ttype 1, end}; ttype 2 = `__ZTI4Base@GOT` (indirect),
ttype 1 = NULL. So `catch(const Base&)` is selector **2** and
`catch(...)` is selector **1** — ttype indices count backwards from
`ttbase`, and the last-laid-out entry (NULL) is index 1. The pad
compares the selector against 2 first. Call sites inside the catch
bodies have their own pads (end-catch-then-resume) — §4.4 relies on
exactly this layout.

### 1.3 The three unwind tables (guest Mach-O)

All are ordinary sections in the guest image, already mapped into
guest memory by the loader. TL parses them **from guest memory**
through bounds-checked guest reads; none may be handed to host
libunwind as host addresses (§5.1).

| Table | Section (linked) | Used for | Present when |
|---|---|---|---|
| Compact unwind | `__TEXT,__unwind_info` | Frame shape (CFA, saved callee-saved/FP regs) for *every* function, **plus** personality + LSDA offsets for EH functions (second-level tables). Two-level index. | arm64 Mach-O, essentially always — this is the canonical Darwin arm64 source |
| DWARF EH frames | `__TEXT,__eh_frame` | CIE/FDE frame shape + personality/LSDA augmentation. No `__eh_frame_hdr` on Mach-O (that is an ELF artifact); FDE search is over the section's CIE chain. | Only if the toolchain emitted DWARF EH (non-default for clang→Mach-O; present in some GCC/foreign-produced or hand-assembled images). **May be entirely absent.** |
| LSDA | `__TEXT,__gcc_except_table` | Call-site → landing-pad/action mapping; type table for catch matching. (In relocatable `.o` files clang names these `__compact_unwind` / `__gcc_except_tab`; the loader only ever sees linked names.) | Only functions needing EH (`-fexceptions`, C++/ObjC++) |

### 1.4 Guest RTTI (`type_info`) objects

Catch matching reads guest `type_info` objects **as data**. The
Itanium object layout on 64-bit (offsets to be fixture-pinned against
the corpus, §4.5.2 — do not guess a deployment target's deviation):

| Offset | Field |
|---|---|
| +0 | vtable pointer — identifies the dynamic kind (`__class_type_info`, `__si_class_type_info`, `__vmi_class_type_info`, `__pbase_type_info`, `__pointer_to_member_type_info`, `__fundamental_type_info`, `__array_type_info`, `__enum_type_info`, `__function_type_info`) |
| +8 | name: `const char*` to the mangled type name (e.g. `"3Der"`, `"St9exception"`) in guest (or host, for imported tis) memory |
| +16… | kind-specific: `__si`: base `type_info*`; `__vmi`: flags, base count, then `{base_ti*, offset_flags}` records (`offset = offset_flags >> 8`, flags low byte: virtual/public); `__pbase`: cv flags, pointee `type_info*`; `__pointer_to_member`: member ti, pointee ti |

Where these objects live matters for identity (§4.5 Tier 2): same-image tis
are guest VAs in `__DATA_CONST`/`__const` (vptr fixup-bound to the
*host* libc++abi vtable VA when TL resolves vtables flat, name/base
bounds to guest VAs); weak/vague-linkage tis are coalesced by `ld` to
one VA per image; primitive/standard-library tis (`__ZTIi`,
`__ZTISt9exception`, …) often arrive as whole-object imports bound to
host VAs. Both forms must match (§4.5 Tier 2).

---

## 2. Current code facts this design builds on

- `host_call_dispatch(name, fn)` (`src/tl.c:838`) special-cases imports
  (`pthread_create/join/detach/self/equal/exit`, `dlsym`, `__cxa_atexit`,
  `__cxa_finalize`, `atexit`, `exit`, FP math, `printf` family, …)
  before the generic blind call at the tail. Exception entry points
  join that list (§3.1) — same pattern, different return contract
  (redirect `pc` to a landing pad or never return; never write a
  normal `x0` result for noreturn helpers).
- `run_interp()` classifies `cpu.pc` before every fetch
  (`import_name_for_pc`), dispatches, then `continue`s. Setting
  `cpu.pc` to a guest landing pad inside the exception dispatch and
  returning to that loop is the natural resume mechanism.
- `resolve_symbol()` resolves guest imports **flat against host
  libraries** (`dlopen`/`dlsym` on the x86_64 slices). Consequences
  §4.5 Tier 2 and §6.2 must handle: imported `type_info` objects and
  `type_info` vtables are host VAs inside guest objects; whole
  standard-library functions the guest calls are host code and can
  throw host exceptions across the gate (§6.2).
- Guest-memory access today is `rd_mem`/`wr_mem`, which on fault print
  and `exit(139)` via the SIGSEGV/SIGBUS `siglongjmp` path. **The
  unwinder must not use them**: a corrupt/insane guest table must
  produce a TL diagnostic (§7), not a process exit from deep inside
  table parsing. §5.2 specifies a checked reader returning a status.
- `Cpu cpu` is `_Thread_local` (`x[0..30]`, `sp`, `pc`, NZCV, `v[]`);
  `strip_pac()` is applied on every branch entry. All exception state
  in §3.2 is per guest thread, keyed the same way (`_Thread_local`
  state beside `cpu`, mirroring the `tls_qsort_compar` precedent),
  never a process global.
- Nested guest invocation already exists and is the model for running
  guest destructors/terminate handlers reentrantly:
  `run_guest_fn2(fn, a0, a1)` saves the whole `Cpu`, installs a fresh
  handler stack with `x30 = 0` sentinel, runs `run_interp()`, restores
  `Cpu` (used by the atexit drain, `pthread_once`, qsort/bsearch
  thunks). §3.5/§6.3 build the exception-state save/restore around it.
- The loader records section headers (`g_sections[]`, single main
  image; `g_slide`, `g_image_pref_base`, `g_image_actual`) — the
  source for the per-image table ranges in §5.2. Segments are mapped
  verbatim into guest memory and fixups applied, so all table parsing
  is guest-memory reads with slide correction.
- Host calls go through `tl_host_call`/`tl_host_call_fp`
  (`src/host_call.s`): hand-written assembly with **no `.cfi`
  directives and no `__eh_frame`** (verified by reading the file).
  §6.2 requires fixing that before any host-side catch can work.
- Build is one line (`Makefile`: `$(CC) … src/tl.c src/host_call.s`).
  New units (§8) must be added there; the §6.2 wrapper is the first
  `.mm` unit and needs `clang++ -fobjc-exceptions` for that file only.

---

## 3. Pure-guest C++ exceptions: interception + TL unwinder

### 3.1 Interceptions at the trampoline (guest → TL)

Symbol matching uses the codebase's existing normalization (Mach-O
leading `_` stripped for `dlsym`; `import_name_for_pc` names). Matched
in `host_call_dispatch` **before** generic dispatch. Guest ABI
registers are `x0…` on entry (Darwin AAPCS64), exactly as the
interpreter sees them in `cpu.x[]`.

| Import | Args (guest) | TL handling |
|---|---|---|
| `__cxa_allocate_exception` | `x0`=size | **Allocate.** Return TL-arena storage in `x0`, resume at LR (§3.3). Never forwards to host libc++abi (host pool headers would corrupt TL bookkeeping and vice versa). |
| `__cxa_throw` | `x0`=thrown storage, `x1`=`type_info*`, `x2`=dtor-or-NULL | **Throw.** Create/find the exception record (§3.2), run the guest unwinder (§3.4). Never calls host libc++abi. Never resumes at LR. |
| `__cxa_begin_catch` | `x0`=record handle from pad | Push record on the per-thread caught stack, mark caught, return the *adjusted* object pointer computed at match time (§3.5, §4.5) in `x0`, resume at LR. |
| `__cxa_end_catch` | — (identity from top of caught stack) | Pop one caught record; if its handler count reaches zero and it is not being rethrown/resumed, run its guest destructor and free its storage (§3.5). Resume at LR. Empty-stack `end_catch` (the rethrow-pad case, §1.2) is a traced no-op, not an error. |
| `__cxa_rethrow` | — | **Rethrow.** Promote top-of-caught-stack to in-flight, then resume unwinding from the current frame exactly like `_Unwind_Resume` (§3.4, §3.5). Never resumes at LR. |
| `_Unwind_Resume` | `x0`=record handle saved by pad | Continue unwinding the in-flight record in the cleanup phase, starting from the call site given by the return address into the pad (§3.4). Stateless w.r.t. TL bookkeeping: the LSDA lookup at the resume PC decides what (if anything) that frame still owes. |
| `_Unwind_RaiseException` | `x0`=`_Unwind_Exception*` built by guest runtime code | Treat as a throw of the record found by scratch VA; unsupported `exception_class` ⇒ loud fatal. (Guest application code almost never calls this; it exists for guest libunwind-adjacent code, which §1/41 assume TL hosts rather than interprets — if it fires, the fixture tripwire names it.) |
| `__cxa_begin_cleanup` | `x0`=record handle | Return `x0` unchanged; mark record in-cleanup for `__cxa_end_cleanup` balancing. No caught-stack push. |
| `__cxa_end_cleanup` | — | No-op (clear in-cleanup mark if set). Resume at LR. |
| `__cxa_call_terminate` | `x0`=record handle | Terminate procedure (§3.6) with that record as context. |
| `__cxa_current_exception_type` | — | Return top-of-caught-stack's `type_info` VA (as passed to `__cxa_throw`, un-normalized guest/host VA preserved) in `x0`, or 0 if none. |
| `__cxa_current_primary_exception` | — | Return top-of-caught (or in-flight primary) record handle as an `exception_ptr` value (`x0` = the single pointer member). TL is both ends of `exception_ptr` (§3.1 below). |
| `__cxa_rethrow_primary_exception` | `x0`=`exception_ptr` | Rethrow the record named by the handle (§3.5). Never resumes at LR. |
| `std::rethrow_exception` (`_ZSt15rethrow_exceptionSt13exception_ptr`) | `x0`=`exception_ptr` | Same as `__cxa_rethrow_primary_exception`. |
| `std::current_exception` (`_ZSt18current_exceptionv`) | — | Same result as `__cxa_current_primary_exception`. (Guest code reaches it as an import; the host libc++ implementation is never used.) |
| `__cxa_increment_exception_refcount` / `__cxa_decrement_exception_refcount` | `x0`=record handle | Adjust the record's refcount. Decrement reaching 0 while handler-count is 0 runs the destructor and frees (§3.5). Unknown handle ⇒ fatal naming the VA. |
| `__cxa_free_exception` | `x0`=record handle | Release TL bookkeeping/storage for a record with handler-count 0. Does **not** run the destructor (that is `end_catch`/decrement's job). Foreign (non-arena) storage is never freed (§3.3). |
| `__cxa_get_exception_ptr` | `x0`=record handle | Return the record's primary thrown-object pointer. (Used by nested-exception machinery in guest libc++abi code; TL hosts the function, so TL-record semantics suffice — pin against fixtures if a corpus binary exercises it differently.) |
| `__cxa_get_globals` / `__cxa_get_globals_fast` | — | Return pointer to the per-thread TL-fabricated `__cxa_eh_globals` guest struct (§3.2), kept in sync by begin/end-catch. |
| `set_terminate` (`_ZSt15set_terminatePFvvE`), `__cxa_set_terminate_handler` (if imported) | `x0`=guest handler VA or 0 | Store prev guest terminate-handler VA per thread (? — terminate handlers are process-global in the ABI; store in a process-global TL slot guarded by a mutex, guest VA 0 = default), return previous in `x0`. The handler is **never** registered with the host runtime. |
| `std::terminate` (`_ZSt9terminatev`) | — | Terminate procedure (§3.6). Never forwards to host `std::terminate`. |
| `__cxa_pure_virtual` | — | Diagnostic (`pure virtual function called`) + terminate procedure. (This is a guest-vtable abort path, not an exception.) |
| `__cxa_call_unexpected` | `x0`=record handle | **Fatal-loud v1** (§1.1, dynamic exception specs). Naming the symbol is the tripwire; implementing spec-list matching is future work only if a fixture needs it. |
| `__cxa_throw_bad_array_new_length` | — | **Fatal-loud v1.** Fabricating a guest `bad_array_new_length` throw needs the guest ti + a guest-constructed object; deferred (§10). |
| `__gxx_personality_v0` seen as a *called* import | — | **Fatal diagnostic.** Personalities are unwinder callbacks, never directly called by guest code. Appearance as a call target means guest libc++abi code is being interpreted, which the hosting model (§3.2) does not support. |
| `_Unwind_Backtrace`, `_Unwind_GetIPFromContext`, `_Unwind_GetIP`, `_Unwind_GetRegionStart`, `_Unwind_GetTextRelBase`, `_Unwind_GetDataRelBase` | various | **Fatal-loud v1** if called by guest application code (a deferred implementation would fabricate per-frame context records in the scratch page and invoke the guest callback nested, §6.3-style; TL's own diagnostics use the internal walker directly, §5.5, and never route through these). |
| `__cxa_guard_acquire/release/abort`, `__cxa_atexit`, `__cxa_finalize`, `__cxa_thread_atexit` | existing | **Unchanged** (40 §7): guards forward to host (they store no code pointers — but `__cxa_guard_abort` must be *reached* via a cleanup pad TL delivers); atexit family already TL-owned. No new handling here; listed so the audit in §8 item 4 covers them. |

`exception_ptr` note: on AAPCS64 `std::exception_ptr` is a single-pointer
class returned/passed in `x0`. Guest code copies and compares it
opaquely and hands it back to `rethrow_exception`. TL therefore uses
its own record handle (the scratch VA, §3.2) as the `exception_ptr`
value end-to-end. Guest code that dereferences the handle as a real
libc++abi `__cxa_exception*` does not exist outside libc++abi itself,
which TL hosts rather than interprets (§3.2).

### 3.2 State

```c
typedef struct TlCxxException {          /* host-side record, TL-private */
    uint64_t scratch_exc;   /* guest VA of the _Unwind_Exception record;
                               the handle delivered in x0 to pads       */
    uint64_t thrown;        /* guest storage pointer (x0 of __cxa_throw) */
    uint64_t typeinfo;      /* x1 of __cxa_throw, as passed (guest or host VA) */
    uint64_t destructor;    /* x2 of __cxa_throw, strip_pac'd, or 0       */
    uint64_t adjusted;      /* object ptr for the current matching catch */
    int32_t  pending_filter;/* selector of the delivered/current catch   */
    int      refcount;      /* __cxa_*_exception_refcount model           */
    int      handler_count; /* begin_catch/end_catch depth on this record */
    int      from_arena;    /* storage owned by §3.3 (freeable) vs foreign */
    int      orphaned;      /* abandoned by a replacing throw (§3.5)      */
    struct TlCxxException *next;
} TlCxxException;

typedef struct TlThreadCxxState {        /* per guest thread, beside cpu */
    TlCxxException *all;                 /* every live record (lookup by scratch VA / thrown) */
    TlCxxException *caught[64];          /* begin_catch stack; depth = caught_depth */
    int             caught_depth;
    TlCxxException *inflight;            /* record currently unwinding, or NULL */
    uint64_t        scratch_page;        /* guest VA, §3.2 below */
    uint64_t        cursor_off;            /* bump offset inside scratch_page */
    TlCxxException *primary;             /* for current_primary/… bookkeeping */
} TlThreadCxxState;
```

Two guest-memory objects are fabricated per thread; everything else
is host-side TL state:

1. **Scratch `_Unwind_Exception` records** (the `x0` handle). Layout
   follows the *public* libunwind record landing pads were compiled
   against: `exception_class` (8 bytes; for C++ the class id bytes
   `'C','+','+',0,0,0,0,0` — TL sets it, TL intercepts read it, guest
   pads treat the record as opaque), cleanup-function field (0),
   `private_1` = current selector, `private_2` = `thrown`. One record
   per live exception, allocated from the per-thread guest scratch
   page (mmap + `add_region`, never guest heap — guest allocator
   semantics belong to the guest). Records are recycled when their
   exception is freed; a record VA must never be reused while any
   guest pad could still hold it, which the refcount/handler rules
   (§3.5) guarantee.
2. **`__cxa_eh_globals`** (for `__cxa_get_globals`): a small guest
   struct in the same scratch page whose caught/unmatched/primary
   fields TL keeps pointing at the current records' scratch VAs.
   Field offsets are TL-private unless a fixture shows guest code
   dereferencing them — guest *application* code does not; only
   guest libc++abi code (not interpreted, §1) would. If a fixture
   proves otherwise, pin offsets from that deployment target's
   libc++abi header and fail loudly until then. Do not guess them.

This design assumes the project's established direction (41 §3.6,
40 §3): **guest libobjc/libc++abi/libunwind code is not interpreted**;
the guest runtime's import surface is TL-hosted. The alternative —
interpreting guest libc++abi and emulating its private
`__cxa_exception`/`_Unwind_Context` layouts — is rejected: private,
version-fragile structures, for zero observable benefit since every
guest-visible entry point is already an interceptable import. If that
assumption changes, this document must be revisited; the
"`__gxx_personality_v0` called as a function ⇒ fatal" row and the
`_Unwind_RaiseException` row are the tripwires.

### 3.3 `__cxa_allocate_exception`: TL arena

```c
x0 = size;
p = tl_cxx_arena_alloc(max(size,16) rounded to 16);   // host malloc VA
cpu.x[0] = (uint64_t)(uintptr_t)p;  cpu.pc = strip_pac(cpu.x[30]); return;
```

- Intercepted (table above), never forwarded. The returned pointer is
  a host-process VA (like every `malloc` result TL already hands to
  guest code); the guest constructor writes the object there through
  the interpreter's normal memory path — this already works today for
  forwarded `malloc`.
- TL keeps a host-side side table `{ptr, size, record*}` (the
  `from_arena` flag + `size`), *not* a header in guest-writable
  memory in front of the object: guest code must never be able to
  corrupt TL bookkeeping, and a header would shift the object pointer
  the constructor expects at offset 0 from the allocation base.
- `__cxa_throw` with a pointer found in the side table ⇒ arena record
  (freeable at end-of-life). With any other pointer ⇒ *foreign*
  record: TL references the storage, calls its destructor at
  end-of-life, but never frees the memory. (Foreign happens for
  hand-written guests calling `__cxa_throw` on their own storage, and
  must not crash — fixture T1 includes one.)
- Storage whose construction throws before `__cxa_throw` (§1.1) is
  reclaimed by the cleanup pad's destructor path, not by TL guessing:
  the pad calls the destructor on the storage and then
  `__cxa_end_cleanup`/`_Unwind_Resume` for the *constructor's*
  exception; TL frees the arena block when the pad's `end_catch`/
  cleanup bookkeeping for that block completes. Simplest correct v1:
  arena blocks are freed only by the §3.5 end-of-life path keyed on
  the record; a never-thrown block (ctor threw, pad destroyed it) is
  reclaimed when its cleanup pad calls `__cxa_end_catch`/
  `__cxa_decrement_exception_refcount` equivalents — and if a corpus
  path leaks (ctor-throw loop, fixture T13), the leak is bounded by
  arena size and diagnosed, then fixed against the fixture, not
  papered over. Arena growth is by `malloc` chunks, never `add_region`
  per block (`g_regions` caps at 256 — one region per arena chunk,
  registered once, is the only permitted use).
- Reuse safety: a freed block's VA is not recycled into a new
  allocation while any record referencing it is live (side-table
  liveness is the record list in §3.2).

### 3.4 The guest unwinder

Two-phase, mirroring libunwind/`__cxa` semantics, over guest memory
only. TL-internal verdicts replace libunwind reason codes (TL never
calls a real personality, so no `_URC_*` values are guest-visible):

```
throw_cxx(thrown, typeinfo, dtor):              # __cxa_throw intercept
    rec = record_for(thrown); rec.typeinfo = typeinfo; rec.destructor = dtor
    ctx = current guest context     # x0..x30, sp as at the bl __cxa_throw;
                                    # pc for lookup = x30 (return into thrower)
    state.inflight = rec
    verdict = SEARCH(ctx, rec)      # §4.3; walks frames outward
    if verdict == NONE:             goto uncaught        # §3.6 — no cleanups run
    phase2_walk(ctx, rec, verdict)                       # §4.4
```

`phase2_walk` delivers at most one pad, then returns control to
`run_interp` (pad runs as guest code; its `_Unwind_Resume` /
`__cxa_rethrow` re-enters here with the resume PC):

```
phase2(ctx, rec):                    # ctx.pc = call-site PC to evaluate first
    loop:
        frame = lookup_frame(ctx)         # §5.3/5.4: image + shape for ctx.pc
        if frame == NONE: goto boundary   # §6.3/§7 diagnostics
        (fd, cfa, sp_at_pc, saved) = frame_shape(frame, ctx)
        if fd.lsda == NONE:
            ctx = pop(ctx, saved, cfa); continue          # pass-through frame
        v = personality_phase2(fd, ctx.pc-1, rec)          # §4.4
        switch v:
          CONTINUE:   ctx = pop(ctx, saved, cfa); continue
          CLEANUP:    deliver_pad(frame, fd, ctx, sp_at_pc, saved, selector=0,
                                  rec); return RESUME_GUEST
          HANDLER(f): deliver_pad(frame, fd, ctx, sp_at_pc, saved, selector=f,
                                  rec); return RESUME_GUEST
          TERMINATE:  deliver_pad(frame, fd, ctx, sp_at_pc, saved, selector=0,
                                  rec); return RESUME_GUEST   # pad = clang_call_terminate
```

`_Unwind_Resume(rec)` and `__cxa_rethrow` both re-enter `phase2` with
`ctx` = the pad's own frame and `ctx.pc` = return address after the
resume/rethrow call (`x30` at intercept, lookup PC = `x30 - 1`). This
is deliberately stateless: TL keeps **no** "already ran this cleanup"
set. The compiler's pad-internal call sites (§1.2, §4.4) make the
resume PC land in a call-site range whose LSDA entry expresses exactly
what remains — e.g. a finally-pad's resume lands in a range with no
landing pad, so its frame is popped; a catch-internal resume lands
past the end-catch pad with a clean range. Deviating from stateless
resume (e.g. memoizing delivered pads) breaks chained deliveries
(finally-then-catch in one function travels through pad-internal
call sites, §4.4) and is forbidden.

Notes that are easy to get wrong:

- **Call-site PC is `return_address - 1`** for LSDA lookup — the
  libunwind convention (the return address points just past the
  4-byte `bl`; subtracting 1 lands in the range containing that `bl`).
  Frame-shape lookup uses the same `pc - 1` (for the throw intercept,
  `x30` in the thrower; for ordinary frames, the restored return
  address). Using the raw return address can select the next
  call-site record / next function.
- **Search runs no guest code and decides everything**: the first
  frame (walking outward from the thrower) whose personality verdict
  is HANDLER(f) or TERMINATE is the decisive frame; cleanups in
  frames before it run only in phase 2, in frame order, each as
  ordinary interpreted guest code. If search exhausts the stack with
  no decisive frame, **no cleanup runs** — the uncaught path (§3.6)
  is entered directly. (This matches native behaviour: uncaught →
  terminate handler, scope destructors do *not* run. The TERMINATE
  verdict differs: it *is* decisive, so cleanups before the `noexcept`
  boundary do run — fixture T11 pins this ordering.)
- **`deliver_pad`** sets guest state to the pad's frame: callee-saved
  `x19–x28`, `x29`, `x30` restored from the slots *that frame's*
  prologue saved; `sp = sp_at_pc` of that frame (the `sp` value the
  frame had at the call site — §5.4; **not** the CFA, or every
  `sp`-relative folded spill in the pad is off by the frame size);
  `x0 = rec.scratch_exc`, `x1 = selector` (`f` for handler, `0` for
  cleanup and for terminate — the terminate pad ignores `x1`, §1.1;
  fixture-pinned); all other caller-saved registers zeroed for
  determinism (undefined at a pad natively; zeroing can only turn an
  uninitialized read into a deterministic one); `x2…x18`, `v0…v31`
  zeroed. Then `cpu.pc = landing_pad_pc` (from LSDA, §4.2) and control
  returns to `run_interp`.
- **A throw from inside a cleanup pad** (finally-throws) is a fresh
  `__cxa_throw` intercept: it starts a new search from the pad frame.
  The old in-flight record becomes `orphaned` (§3.5): TL does not run
  its destructor and does not resume it. (Native behaviour likewise
  abandons the original exception object — storage leaks in libc++abi
  too. Fixture T3 pins that the original destructor is *not* called.)
  A throw inside a *catch* body is different: the compiler placed a
  pad-internal call site around it whose pad ends the enclosing catch
  (`__cxa_end_catch`, running the caught object's destructor) before
  resuming the new exception (§4.4) — that sequencing is the pad's
  code, not TL's replacement rule, and it works because search for
  the new exception ignores the cleanup verdict at that call site and
  finds the pad in phase 2.
- **Boundary:** the walk stops at the guest thread-entry sentinel
  (`pc == 0`, established by the thread trampoline and by
  `run_guest_fn2`), at a frame with no registered unwind info, or at
  a reverse-trampoline boundary (§6.3). It never steps "into" the
  host stack — there is nothing there to step into.

### 3.5 `__cxa_begin_catch` / `end_catch` / rethrow / destructor semantics

Small, load-bearing, and easy to get subtly wrong:

- `__cxa_begin_catch(handle)`: look up the record by scratch VA;
  push it on the thread's caught stack; `handler_count++`;
  `state.primary = rec`; return `rec.adjusted` (computed during the
  search-phase match for this handler, §4.5) in `x0`. For catch-by-
  value/reference the adjusted pointer is the (possibly base-adjusted)
  subobject; for `catch(...)` it is `thrown`. Terminate pads also call
  begin_catch (§1.1) — returning `adjusted` (identity for terminate,
  computed as `thrown`) is correct there too; the pad ignores it.
- Nested catches push nested entries; `__cxa_current_exception_type`
  and `__cxa_rethrow` refer to the innermost.
- `__cxa_end_catch()`: pop exactly one entry; `handler_count--`. If
  `handler_count == 0` **and** `refcount == 0` **and** the record is
  not the in-flight record of a resume in progress: run the guest
  destructor (if any) on `thrown`, then free (§3.3). Ordering with
  the caught stack is observable: pop *before* running the destructor
  (the destructor is guest code run reentrantly via
  `run_guest_fn2`; if it inspects `__cxa_current_exception_type` it
  must see the enclosing catch, not the dying one — fixture T4 pins
  the destructor-visible state if the corpus can observe it at all;
  otherwise pop-then-destruct is simply the safe order and matches
  libc++abi's remove-from-globals-then-destroy sequence).
  Running the guest destructor: save `Cpu` + exception-state pointer
  fields that the nested invocation must not clobber (`inflight`,
  caught depth snapshot), invoke via the `run_guest_fn2` mechanism
  (`x0 = thrown`, fresh stack, `x30 = 0`), restore. If the destructor
  itself throws, the nested unwinder hits the boundary sentinel —
  §6.3 applies (diagnosed terminate), it does not silently destroy
  the outer unwinding. (A throwing destructor during normal scope
  exit is `noexcept`-terminate natively; during unwinding it
  *replaces* — that path arrives via a cleanup pad's own `__cxa_throw`
  from guest code, §3.4, not via TL calling the dtor from end_catch.
  The distinction is: TL-invoked dtors from end_catch are the
  *caught object's* destructor at clean handler exit, where throwing
  is terminate; pad-invoked dtors are guest code in the unwinder's
  flow, where throwing replaces. Both fixtures exist, T3/T4.)
- `__cxa_rethrow()`: take top of caught stack (**without** popping
  via end_catch — the pad-internal cleanup that later calls
  `__cxa_end_catch` on an empty/decremented stack is tolerated per
  the table), set `handler_count = 0` on the record, make it
  in-flight, and re-enter `phase2` from the current frame at the
  rethrow call site (`x30 - 1` in the catch pad). Search is *not*
  re-run from scratch at the throw point (there is no throw point);
  the resume PC's LSDA range governs, exactly as `_Unwind_Resume`.
  `adjusted` is discarded (the next handler recomputes it).
- Replacement rule (finally-throws, §3.4): new `__cxa_throw` while
  `inflight != NULL` ⇒ old record `orphaned = 1`, removed from
  in-flight, kept in `all` until thread exit (its scratch record is
  not recycled while a pad might still reference it — in practice the
  finally pad passes the *new* handle after the replacement throw;
  the old handle is unreachable, but TL does not prove that, so it
  leaks the record deliberately and bounds it: orphan records are
  freed at guest-thread exit, §8 item 5).
- `__cxa_end_catch` with empty stack, or `begin_catch` with a handle
  not in `all`: the first is the tolerated rethrow-pad case (trace
  once under `TL_TRACE_IMPORTS`); the second is a TL-fatal diagnostic
  (guest pad/corrupt handle — never fabricate a record).

### 3.6 Terminate and uncaught

One procedure, entered from: uncaught search exhaustion, a TERMINATE
pad's `std::terminate`/`__cxa_call_terminate`, direct guest
`std::terminate` import, and `__cxa_pure_virtual`.

```
tl_cxx_terminate(rec):
    if guest_terminate_handler registered (§3.1 set_terminate):
        save cpu + exc-state snapshot
        run handler via run_guest_fn2 mechanism (x30=0 sentinel)
        # handler threw  -> §6.3 boundary handling inside nested run
        # handler returned -> fall through to abort (native requires noreturn)
    print diagnostic (§7)
    reset SIGABRT disposition to default; raise(SIGABRT)
```

- The guest handler runs as guest code (it may `printf`, log, dump —
  host calls from inside it go through the normal dispatch). It is
  invoked *instead of* any host terminate handler, always. Forwarding
  to host `std::terminate` is forbidden: the host handler would print
  a host backtrace, could lock host runtime state, and would hide the
  guest context that is the entire point of the diagnostic.
- If the handler returns, TL aborts anyway (native contract: terminate
  handlers must not return). If it throws, the nested invocation's
  boundary path (§6.3) diagnoses and aborts from there.
- `abort()` (guest import) is **not** this path: it forwards to host
  `abort` as today (40 §7.3 — guest `abort` must not run atexit
  handlers; host registry holds no guest pointers). `SIGABRT` from
  `abort()` bypasses `@catch`/C++ catch entirely, which is correct
  (§6.4).

---

## 4. Personality reimplementation

TL dispatches personality work by the personality pointer recorded in
the frame's unwind info, resolved to a semantic enum — two supported
(`GXX`, `OBJC` delegated per 41 §3.5), everything else loud-fatal
naming frame, image, and personality address. TL never calls the
guest personality code (it would expect a live libunwind
`_Unwind_Context` describing its own ABI) and never calls the host
personality with a fabricated context (a private x86_64 libunwind
structure describing host registers on a host stack, which does not
exist for interpreted frames).

### 4.1 Personality identity resolution

This is subtler on Mach-O than a pointer comparison, because the two
sources encode the personality differently:

- **DWARF source** (CIE augmentation, `DW_EH_PE_indirect`): the
  personality pointer lives behind a GOT slot *in guest memory*, which
  TL's loader has already fixup-bound to the host `__gxx_personality_v0`
  VA (flat resolution, §2). Identity = VA equality against
  `dlsym(RTLD_DEFAULT, "__gxx_personality_v0")` (and the libobjc
  equivalent for `OBJC`), with `strip_pac` applied. Straightforward.
- **Compact source** (`__unwind_info` second-level personality table):
  the entry is a 32-bit **offset from the containing image's preferred
  `__TEXT` base** to the personality routine's *preferred* VA in its
  home image (shared-cache libc++abi/libobjc on any modern macOS).
  TL's slid loaded base therefore does **not** turn it into the host
  VA by addition, and VA equality fails. Resolution algorithm (loader
  time, per image, per distinct personality offset):
  1. `pers_pref = image_pref_text_base + (int32_t)personality_offset`
     (sign-extend: shared-cache routines sit at VAs both above the
     exe's base; the offset is computed modulo 2³² by `ld`).
  2. For each candidate host personality symbol (`__gxx_personality_v0`,
     `__objc_personality_v0`, looked up via `dlsym`): compute its
     offset within its home image, `sym_off = host_VA(sym) −
     host_image_pref_base`, where `host_image_pref_base` is the
     preferred `__TEXT` vmaddr read from the host library's own Mach-O
     header (via `dladdr` → path → parse the x86_64 slice header;
     shared-cache symbols report the cache dylib path —
     `/usr/lib/system/libsystem_c++.dylib` /
     `/usr/lib/libobjc.A.dylib` on disk carry the same preferred
     bases). Candidate matches iff `pers_pref − sym_off` equals that
     home image's preferred base.
  3. Else, if `pers_pref` lies inside *this guest image's* preferred
     range: identity by guest symbol name at `pers_pref` via the
     image's dynsym (reverse index, §5.2) — covers a personality
     defined in a guest dylib, should guest dylibs ever be mapped.
  4. Else `UNKNOWN`: recorded in the image registry; first EH use of a
     frame with that personality is the §7 fatal. (Load must not
     fail: a cold function may carry an exotic personality the corpus
     never unwinds through.)
  The resolved `offset → enum` map is stored per image
  (`TlGuestImage.personalities[]`, §5.2); the unwinder never
  recomputes preferred-VA arithmetic at throw time.

`__gcc_personality_v0`, `__gxx_personality_seh`, Rust/other-language
personalities, and any other result of the above ⇒ `UNKNOWN` ⇒ fatal
on use. In particular a *guest-defined* personality in the main image
(a hand-written `.cfi_personality` fixture, T14) resolves by step 3
to its symbol name and is fatal unless the name is a supported one —
TL reimplements semantics, it does not execute foreign personalities.

### 4.2 LSDA parser

Parsed from guest memory via the checked reader (§5.2), bounds =
`[lsda_start, section_end)` from the image registry. Format (Itanium
LSDA, as emitted by clang for Mach-O arm64):

```
header:
  u8  lpStartEncoding          0xff = omit (lpStart := function start)
  enc lpStart                  (present iff encoding != omit)
  u8  ttypeEncoding            0xff = omit (no type table)
  uleb128 ttbaseOffset         ttbase = &ttbaseOffsetField + value
  u8  callSiteEncoding
  uleb128 callSiteTableOffset  table = &callSiteTableOffsetField + value
call-site entry (sorted by start):
  enc start, enc length, enc landingPadOffset   (encoding = callSiteEncoding)
  uleb128 actionOffset         0 = no action record
action record:
  sleb128 typeFilter           >0 catch ttype index, 0 cleanup, -1 terminate, <-1 fatal
  sleb128 nextOffset           next record = (end of this record) + nextOffset; 0 = end
type table:
  entry i (>0) at ttbase - i*entrySize, decoded per ttypeEncoding; NULL = catch(...)
```

Supported encodings in v1 (anything else ⇒ §7 fatal naming the field
and encoding byte — never guess): `omit (0xff)`, `DW_EH_PE_uleb128
(0x01)`, `udata2 (0x02)`, `udata4 (0x03)`, `udata8 (0x04)` for call-site
fields; `pcrel|sdata4 (0x1b)`, `pcrel|udata4 (0x1a)`, `indirect|pcrel|
sdata4 (0x9b)` (the clang Mach-O emission, §1.2), `absptr/udata8` for
ttype fields; `lpStart`: omit or `pcrel|sdata4`. Application-base
accounting: `pcrel` encodes against the *loaded* address of the field
itself (slide-free by construction); absolute encodings carry
preferred VAs and convert through the image's slide (§5.2); every
decoded pointer passes `strip_pac`. Indirect (`0x80` bit) ⇒ one extra
checked guest read through the GOT slot.

Landing pad address = `lpStart + landingPadOffset` (0 ⇒ no pad).
`lpStart` omit ⇒ function start from the frame's unwind info (compact
`functionOffset` / FDE `initial_location`, slide-converted).

Call-site scan: linear from `callSiteTable`, entries bounds-checked
against `ttbase`/section end, sanity-capped (1<<20 entries). Stop
conditions: matching entry (`start ≤ ip_off < start+length`, where
`ip_off = lookup_pc − func_start`); an entry whose `start > ip_off`
(sorted table ⇒ no match ⇒ no-action verdict); running out of bounded
bytes (⇒ no-action, but only after verifying the scan consumed at
least to `ttbase` — clang emits a final entry covering the epilogue,
so `ip_off` beyond the last entry is a malformed-LSDA fatal, not a
silent no-match: a wrong no-match silently skips a handler, which is
the worst failure mode available). Action chain walk: bounds-checked,
cycle-capped (chain length ≤ 4096, and `nextOffset` landing outside
`[action_table_start, ttbase)` ⇒ fatal).

Note the action-table start is *not* stored in the header: it is the
address just past the last call-site entry, recovered during the scan
(each entry's `actionOffset` is relative to it). TL's scan therefore
records `action_table_start` as it goes (the address immediately
after the matched/skipped entry) — the same recovery native
personalities use. §9 fixtures include a parser unit test against
bytes extracted from a clang-produced LSDA (§1.2 shape) so this
recovery is pinned independently of the interpreter.

### 4.3 Search-phase evaluation

```
personality_search(fd, ip, rec):          # rec.typeinfo, rec.thrown (CXX kind)
    site = lsda_call_site(fd.lsda, ip-1)  # §4.2; NONE ⇒ NO_HANDLER
    if site == NONE or site.actionOffset == 0:  return NO_HANDLER
    for a in site.action_chain:
        if a.filter == 0:  continue                  # cleanup: keep searching
        if a.filter < 0:   return TERMINATE          # -1 only; <-1 fatal
        ti = ttype_entry(fd.lsda, a.filter)          # NULL = catch(...)
        if ti == NULL:     return HANDLER(a.filter, adjusted=rec.thrown)
        m = type_match(ti, rec.typeinfo, rec.thrown) # §4.5; may fatal
        if m.matched:    return HANDLER(a.filter, adjusted=m.adjusted)
    return NO_HANDLER
```

Search is pure guest-*data* evaluation: no guest code runs, no record
state mutates except storing the winning `adjusted`/`pending_filter`
on the record at delivery time. Type matching reads the thrown object
only where §4.5 Tier 3 requires a pointer value.

### 4.4 Cleanup-phase evaluation

Per frame, given the frame's call-site chain (the *resume* call site
when re-entered from a pad, §3.4):

```
personality_phase2(fd, ip, rec):
    site = lsda_call_site(...)
    if site == NONE: return CONTINUE
    if site.actionOffset == 0:
        return CLEANUP if site.landingPad != 0 else CONTINUE
    for a in site.action_chain:
        if a.filter == 0:  return CLEANUP            # selector 0
        if a.filter < 0:   return TERMINATE          # -1 only
        if a.filter > 0:
            ti = ttype_entry(a.filter)
            if ti == NULL or type_match(ti, rec.typeinfo, rec.thrown):
                rec.adjusted = <match adjustment>; return HANDLER(a.filter)
            # else keep walking the chain
    return CONTINUE
```

Why this composes (and why no TL-side phase state is needed): chains
are priority-ordered per call site. A frame between thrower and
handler whose chain is `[catch(no-match), cleanup]` delivers its
cleanup pad (selector 0); that pad's finally/resume code calls
`_Unwind_Resume` from a pad-internal call site whose own chain is
`[cleanup]`-or-empty, so the frame is then popped — TL's stateless
re-entry sees exactly that. A frame that *is* the handler but whose
chain is `[cleanup, catch(match)]` (inner finally inside the outer
try) delivers the cleanup pad first with selector 0; the pad runs the
finally, then calls `_Unwind_Resume` from a pad-internal call site
whose chain is `[catch(match)]`, delivering the *same function's*
catch pad with the positive selector. Both behaviours fall out of
per-call-site chain order + stateless resume; any TL memoization of
"frames already cleaned" would break the second. The one piece of
state phase 2 needs beyond the chain is `rec.adjusted`, recomputed by
`type_match` at the moment a HANDLER verdict is produced (matching is
a pure function of ti pair + thrown pointer value, so recomputation
in phase 2 agrees with search).

ObjC frames (§4.1 `OBJC`): if the exception is C++ (this document),
the ObjC personality's C++ delegation means the same §4.3/§4.4 walk
applies (41 §3.5) — TL uses one `personality_search`/`phase2`
implementation parameterized by exception kind, with the ObjC-kind
branch owned by 41. A C++ `catch(T)` never matches an ObjC exception
except via `catch(...)` (ttype NULL) or cleanup; a typed C++ catch in
an ObjC-personality frame matching a C++ throw works normally.

### 4.5 Type matching (`catch` vs. thrown type)

Implements the `__cxa_type_match` / `type_info::__do_catch` contract
as a pure data walk. Inputs: catch ti VA, thrown ti VA (both possibly
guest or host VAs, §1.4), thrown object storage pointer. Output:
matched? + adjusted pointer. The tiers run in order; the first
decisive tier wins:

**Tier 1 — NULL and raw equality.** Catch ti NULL (`catch(...)`) ⇒
match, adjusted = thrown. `strip_pac(catch) == strip_pac(thrown)` ⇒
match, adjusted = thrown. (No reads of either object needed — safe
even if one VA is exotic.)

**Tier 2 — canonical identity.** `tl_ti_identity(va)` (§5.2):
guest-image VA ⇒ `(image_id, va)`, plus secondary key = name string
read (bounded 256 B) from `+8`; host-import VA ⇒ symbol name from the
data-import reverse map (§5.2) (name string read host-side as
secondary). Match if primary keys equal, or — cross-image / guest-vs-
host only — both names readable, equal, and dynamic kinds equal
(§4.5.1). Name equality is *not* used between two tis in the same
guest image at different VAs: within one image `ld` coalesces weak
tis to a single VA, so distinct VAs are distinct types (and
internal-linkage mangled names can collide across TUs). This tier
covers weak copies across images, imported standard tis vs. guest
copies of the same standard type, and primitives bound flat.

**Tier 3 — structural `__do_catch`.** Dispatch on the *catch* ti's
dynamic kind (§4.5.1), mirroring libc++abi's `typeinfo.cpp`:

```c
match(catch_ti, thrown_ti, obj /*storage ptr*/, &adjusted):
  switch kind(catch_ti):
    fundamental/enum/array/function:  matched iff Tier1/2 (already failed) → no-match
    class (__class/__si/__vmi):
        if kind(thrown_ti) not class-kind: no-match
        walk_base_chain(thrown_ti, target=catch_ti, base_offset=0):
            # returns offset of catch_ti subobject within thrown, or NONE
            if thrown_ti == catch_ti (Tier1/2): return base_offset
            for each direct base B of thrown_ti (si: the one base;
                vmi: each non-virtual base recurred with its offset;
                virtual base → §unsupported):
                if walk(B.ti, target, base_offset + B.offset) hits: return it
        if hit: adjusted = obj + offset; match
        else: no-match
    pbase (pointer/reference-to-pointer catch types, e.g. catch(Base*)):
        if kind(thrown_ti) != pbase: no-match
        if catch cv-flags drop qualifiers thrown has (throw const X*,
            catch X*): no-match        # adding const is allowed, dropping is not;
                                        # flag bits fixture-pinned (§4.5.2)
        pointee_obj = checked_read_ptr(obj)   # the pointer value being thrown;
                                              # obj is storage holding that pointer
        if match(pointee(catch_ti), pointee(thrown_ti), pointee_obj, &adj_sub):
            adjusted = adj_sub   # adj_sub already includes base offset added
                                 # to the pointee value, not to storage
            match
        else no-match
    pointer_to_member: identity only → no-match (see unsupported rules)
```

Reference catches (`catch(Base&)`, `catch(const Base&)`,
`catch(int&)`) carry the *referenced* type's ti as a class/fundamental
ti (the `&` is not a pbase) — Tier 3 class walk with `obj` = thrown
storage gives the base-subobject address the pad copies from (§1.2
fixture). Pointer catches (`catch(Base*)`, and throwing a pointer
`throw new Der`) carry pbase tis on both sides; the thrown storage
holds a pointer *value*, and adjustment applies to that value —
getting this backwards (adjusting storage) is the classic bug here,
hence the explicit `pointee_obj` step.

**Unsupported vs. no-match — the load-bearing distinction.** A
supported-kind evaluation that concludes no-match lets the chain walk
continue outward (correct: native would also skip this catch). The
following are **fatal-loud (§7), never no-match**, because silently
skipping a handler native would fire corrupts program semantics far
from the cause:

- virtual-base match required (Tier 3 reaches a virtual vmi base whose
  ti is the catch target, or the path to the target goes through one):
  adjustment needs the dynamic vtable's virtual-base offset — deferred
  milestone (§10), not guessed.
- catch ti kind is pointer_to_member, or thrown ti kind is a kind TL
  cannot classify (§4.5.1 `UNKNOWN`).
- any checked read along the RTTI walk faults / is out of the image's
  mapped RTTI ranges / hits a vmi base count sanity cap (e.g. >4096)
  or an offset making `obj+offset` wrap.

Single-inheritance and multiple *non-virtual* inheritance (si + vmi
offsets) are fully supported including adjustment — that covers the
overwhelming corpus (std::exception hierarchies are single-inheritance;
multiple-inheritance mixins are non-virtual). Reference/pointer
cv-addition rules are the only flag subtlety and are fixture-pinned.

#### 4.5.1 Dynamic-kind classification

Kind of a ti object = identity of its vtable pointer (word +0),
resolved like §4.1: host VA ⇒ compare against `dlsym`results for
`__ZTVN10__cxxabiv1…` vtable symbols (17 names); guest VA ⇒ symbol
name at that VA via the image reverse index (§5.2). Neither ⇒
`UNKNOWN` ⇒ fatal if Tier 3 needs it. (Tier 1/2 matches never need
the kind — an exotic-kind type caught by exact identity still works.
Good: rare catch types degrade to identity-only instead of fatal,
unless the throws actually exercise Tier 3.)

#### 4.5.2 Layout pinning

Every offset in §1.4/§4.5 (ti fields, vmi record stride/flags, pbase
cv bits, pointer-to-member order) is fixture-pinned before the code
is trusted: a §9 fixture dumps a clang-produced multi-inheritance +
pointer-type corpus object's `__const` tis and asserts TL's decoded
fields against `objdump`/relocations. A mismatch is a corpus-extension
event (loud), prompting doc revision — the pattern 41 §10 mandates
for Apple-internal drift, applied here to libc++abi RTTI layout.

---

## 5. Frame shape: `__unwind_info` / `__eh_frame`

### 5.1 Why host libunwind cannot be reused

(41 §4.1, restated for C++ readers.) Host libunwind walks *host* stack
memory with *host* register contexts against *host* Mach-O images.
For interpreted code every input is wrong: PCs are guest VAs in TL's
slid reservation (FDE/compact offsets are guest-image-relative);
current-frame callee-saved values live in `Cpu`, deeper frames' in
guest stack slots the host unwinder would read as host garbage;
`sp`/`fp` are guest values that would point libunwind at arbitrary
host memory — a crash primitive, not a fallback. Synthesizing fake
host contexts/images to borrow guest tables is rejected (§4 preamble).

### 5.2 Image registry, slide, checked reads

Loader changes (single-image today; registry is forward-compatible
with guest `dlopen`):

```c
typedef struct TlGuestImage {
    uint64_t pref_text_base, loaded_text_base;   /* slide = loaded - pref */
    char    *path;
    struct { uint64_t lo, hi; } unwind_info;     /* loaded VAs */
    struct { uint64_t lo, hi; } eh_frame;
    struct { uint64_t lo, hi; } except_table;
    /* personality offset -> TlPersKind map (§4.1), built at load */
    /* addr -> symbol name reverse index for this image (§4.5.1)  */
} TlGuestImage;
```

Built at load from `g_sections` (name compares via
`tl_macho_name_equals` from `src/macho.h` — 16-byte non-terminated
names make `strcmp` unsafe; the one existing `strcmp(sectname,
"__text")` use should be fixed in passing). All table offsets convert
by `loaded = pref + slide` per image, identically to segment mapping.
A guest `dlopen` image registers the same way before any of its code
can throw; code with **no** registered info (JITted guest code,
hand asm without `.cfi`) stops the walk with the §7 diagnostic.

Two loader by-products the unwinder needs:

- **Reverse symbol index** per image: VA (preferred) → name, from the
  dynsym/symtab TL already parses (`g_guest_syms` today is
  name→addr only, first-match). Personality step 3 (§4.1), kind
  classification (§4.5.1), and diagnostics (§7) consume it.
- **Data-import reverse map**: host VA → symbol name for imported
  *objects* (tis, vtables), recorded when `resolve_symbol`/bind
  resolution binds a data symbol to a host address. `tl_ti_identity`
  and kind classification (§4.5) consume it. (Code imports already
  reverse-lookup via `import_name_for_pc`; data needs the parallel
  table.)

**Checked guest reader** (new, used for *all* table/RTTI/record reads
in the unwinder and matcher):

```c
int tl_guest_read_checked(uint64_t addr, void *buf, size_t n); /* 0 ok, -1 fault */
int tl_guest_read_ptr(uint64_t addr, uint64_t *out);
```

Semantics: if `addr` is in a registered guest region, `memcpy` under
the existing SIGSEGV/SIGBUS `sigsetjmp` guard and return -1 on fault
instead of `exit(139)`; if `addr` is a known host data-import VA or a
TL arena pointer with a host-side record, `memcpy` host-side; else
attempt the guarded `memcpy` (TL's trust model already dereferences
guest pointers in-process — `rd_mem` does exactly this — but the
unwinder converts the fault into a status). Overflow (`addr+n` wraps)
⇒ -1 without touching memory. String reads (ti names) are bounded
(256 B) and fault-tolerant per-byte via this reader.

### 5.3 Frame lookup: compact first, DWARF second

Lookup PC = call-site PC (`return_address − 1`, §3.4), stripped of PAC
(`strip_pac`, consistent with the interpreter's strip mode — 15-arm64e
scope; re-authentication is out of scope and restored-value capability
checks are a documented strip-mode divergence, per 41 §4.3). Image =
registry entry whose loaded `__TEXT` range contains the PC; none ⇒
`NONE` (boundary, §6.3/§7).

1. **`__unwind_info` (preferred).** Header gives index count; index
   entries `(functionOffset, secondLevelOffset, compactIndexMask)`
   binary-search (greatest `functionOffset ≤ pc_offset`, offsets from
   text base) to a second-level page: `REGULAR` (array of
   `(functionOffset, encoding)`) or `COMPRESSED` (packed keys; the
   page tail carries the personality/LSDA offset tables when the
   encoding's masks set them — symbolic constants from the SDK's
   unwind-info header at implementation time, fixture-pinned).
   Encoding yields: frame size (hence `sp_at_pc`), CFA form
   (sp-relative vs fp-relative), saved-register groups (`x19–x28`
   pairs, `x29/x30`, `d8–d15` — each an offset from the CFA), and
   personality/LSDA presence + indices → offsets → loaded VAs
   (§4.1/§4.2). Leaf encodings (frame size 0, no saved regs) are
   first-class: popped `pc` = current `x30`.
2. **`__eh_frame` (fallback).** CIE walk (length-prefixed chain):
   augmentation string (`"eh"`, `z`-augmented forms), code/data
   alignment, return register, augmentation data (L = LSDA encoding,
   P = personality encoding + pointer, R = FDE encoding). FDE search
   by `initial_location` (linear scan over CIE children is
   acceptable — cold path; binary search requires an index Mach-O
   doesn't provide). Then a CFA-program interpreter over the FDE
   instruction stream up to the PC: `DW_CFA_def_cfa`, `def_cfa_offset`,
   `def_cfa_register`, `def_cfa_sf`, `offset`/`offset_extended`/
   `offset_extended_sf`, `restore`, `advance_loc*`, `nop`,
   `DW_CFA_GNU_args_size` (ignored), `remember_state`/`restore_state`.
   `DW_CFA_expression`/`val_expression` and any other opcode ⇒ loud
   fatal naming the function (§7) — a wrong restore is worse than none.
3. If both exist they must agree on frame shape for corpus binaries;
   TL uses compact for shape, either source for personality/LSDA
   (same tables), and fixtures assert agreement (T12). Disagreement
   in the wild is reported, not silently resolved.

Signal-frame encodings (`UNWIND_CFI_SIGNAL` / DWARF `S` augmentation)
⇒ fatal on use: unwinding *through* a guest signal handler frame for
EH purposes is never valid corpus behaviour, and guessing its layout
is worse than diagnosing.

### 5.4 Restore and the `sp_at_pc` rule

Frame evaluation at lookup PC against cursor `ctx` produces:
`cfa`, `sp_at_pc` (ctx.sp value the frame had at that PC), and the
saved-register list `(reg, cfa_offset)`. Compact: `sp_at_pc = cfa −
frame_size` (fp-relative CFAs included). DWARF: `cfa = sp_at_pc +
cfa_offset_at_pc`, so `sp_at_pc = cfa − cfa_offset_at_pc` (when CFA is
register-based (`def_cfa_register x29`), `sp_at_pc` is still tracked
from the cursor: the cursor's `sp` *is* `sp_at_pc` for the innermost
frame and the CFA of the popped frame for outer ones — the walk
maintains this invariant, §3.4).

- **Pop** (pass-through / CONTINUE): each saved reg ← checked read at
  `cfa + offset`; `ctx.sp = cfa`; `ctx.pc = strip_pac(restored x30)`
  (or unchanged `x30` for leaf/no-LR-saved frames). Unlisted regs
  carry over (callee-saved unlisted ⇒ the frame never modified them).
- **Deliver pad**: same restores, but `sp = sp_at_pc` (§3.4). The pad
  is *in* this frame; its `sp`-relative spills were compiled against
  `sp_at_pc`. Delivering `sp = cfa` corrupts every such spill by the
  frame size — pin this with fixture T2's sentinel locals.
- FP regs `d8–d15` restore as 16-byte slots into `cpu.v[n]`
  (both qwords; compact pair encodings store full 128-bit slots).
- Any checked-read failure during restore ⇒ §7 fatal (never a partial
  restore silently continued).

### 5.5 Backtraces are the same walk, minus EH

Guest `backtrace()`/`std::stacktrace`/TL's own uncaught diagnostic:
run §5.3/§5.4's walk collecting return addresses, no personality, no
LSDA, no cleanups. This is also milestone (a) in §8: a correct frame
walker with no EH already fixes guest crash reports, which today show
only the faulting PC. Frame lookup must never fault the process: the
checked reader (§5.2) arms its own recovery and degrades to a §7
diagnostic, and a guest `dlopen` image's registry entry must be
published (under the regions lock) before any of its code can run on
any thread — a throw racing registration stops with the diagnostic,
it does not read half-registered tables.

---

## 6. Exceptions crossing trampolines

Three crossings (41 §5), C++ specifics here.

### 6.1 Guest throws *at* the trampoline (guest → TL, no host frame)

`__cxa_throw` is itself imported, so every guest throw *arrives* as a
trampoline hit — interception happens before any host call (§3.1), so
no host frame ever exists for it. Normal §3 path.

### 6.2 Host code throws inside a trampoline call (host → TL gate)

Scenario: guest calls a host function (host libc++ stdlib via flat
resolution — common, §2 — host `operator new`, a host framework
function, or a TL-native stub that itself calls host C++). The host
function throws a host C++ exception (`bad_alloc`, `length_error`, …)
or an `NSException`.

Native host behaviour: host unwinder walks host frames, then
`tl_host_call` → `host_call_dispatch` → `run_interp`. Guest pads are
nowhere on this stack; uncaught host throw aborts the process with no
guest context. Worse, today it cannot even *reach* a deliberate handler:
`tl_host_call`/`tl_host_call_fp` (`src/host_call.s`, read for this
spec) push `rbp/r12–r15` and adjust `rsp` dynamically with **zero
`.cfi` directives**, so host libunwind cannot reliably restore the
gate frame's saved registers.

Required design (mirrors 41 §5.2, C++ deltas noted):

1. **Gate CFI first.** Add `.cfi_startproc`/`.cfi_def_cfa_offset`/
   `.cfi_offset` (for `rbp`, `r12–r15`) / `.cfi_restore` to both gate
   functions, covering the dynamic `rsp` adjustment (the `subq %rax,
   %rsp` block). Verify host libunwind traverses it (fixture T8 /
   §9's gate test: deliberate host throw must arrive at the wrapper).
2. **Host-side catch wrapper.** A new ObjC++ unit (`src/host_gate.mm`,
   `-fobjc-exceptions`) wrapping the gate call; every host call funnels
   through it via `host_call_dispatch` (single audit point, §8 item 4 —
   including TL-native callers that call host APIs directly:
   `try_msgsend`'s host method invocations, `objc_rt_init`
   edges, `pthread_create` glue; C APIs that cannot throw are still
   listed in the audit deliverable). The wrapper catches `NSException`
   and `...` (C++) separately and returns a status enum; **no host
   exception ever propagates into the interpreter loop**, which stays
   compiled without EH assumptions.
3. **v1 policy: stop, diagnose, abort.** Log host exception summary
   (for C++: `__cxa_current_exception_type` name via host
   `abi::__cxa_demangle` on the host ti — host-side, safe, display
   only), guest PC, import name; `SIGABRT` (§7). Never resume guest
   at LR, never deliver the host object to a guest pad, never swallow.
4. **Future translation (option B), narrowly:** only for host types
   TL can faithfully *recreate* as guest throws at the trampoline call
   site (`pc−1` = return address into the caller): `std::bad_alloc`
   (empty object, ti = imported `__ZTISt9bad_alloc` identity-resolvable
   in guest terms, destructor = the imported/known guest-visible one)
   is the exemplar. TL would allocate via §3.3, zero the storage
   (bad_alloc has no members — representation pinned by fixture), and
   enter §3.4 as if guest code threw it. Every other host type stays
   fatal until a per-type fixture exists. Identity is never preserved;
   the log line says so.

TL-native stubs that "throw" (framework stubs implemented by TL)
must **not** raise host exceptions: they return a status to
`host_call_dispatch`, which fabricates a guest throw (§3.3 + §3.4)
directly. A stub raising a real host exception lands in the §6.2
fatal path — fail-loud, but not the design.

### 6.3 Guest exception escaping a nested invocation (reverse trampoline)

Scenario: host code calls guest code through a nested interpreter
invocation (qsort/bsearch comparators, `pthread_once` init,
`__cxa_atexit` drain, guest IMPs/delegates via `run_guest_fn2`-style
re-entry) and the guest code throws uncaught *within that invocation*.

- The §3.4 walk runs on the inner guest stack and stops at its
  sentinel frame (`pc == 0` / fresh handler stack, x30=0). Unwinding
  **stops**. It does not continue into the suspended outer invocation
  on the same host thread — that invocation's frames are invisible to
  the inner walk (different `Cpu` snapshot), and firing its catches
  with an exception from inside a comparator/destructor callback is
  wrong in v1.
- v1: the nested-invocation wrapper (the `run_guest_fn2` call site)
  observes the boundary status, the TL thread state is restored from
  the snapshot taken on entry (`inflight`, caught depth — asserted
  balanced: a callback that returns with its caught stack deeper
  than on entry is a guest/TL bug ⇒ §7 fatal), diagnostic with the
  inner backtrace is printed, process aborts (§7). It does not rethrow
  a host exception into e.g. host `qsort`.
- State discipline on entry to *any* nested invocation: snapshot
  `{inflight, caught_depth, primary}` into the C stack frame beside
  the saved `Cpu`; restore on exit. The caught *stack contents* below
  the snapshot depth are shared (same guest thread, e.g. a comparator
  legally inside a catch handler that throws-and-catches internally)
  — internal begin/end pairs balance before the callback returns.

### 6.4 Signals are not exceptions, in either direction

Guest SIGSEGV/SIGBUS from interpreted instructions: fault path
(`agents/10-exceptions.md`), never delivered to `catch`. Host signal
inside a host call: classified by host PC per `agents/10`, never
converted to a guest throw. The §6.2 wrapper catches C++/ObjC++
exceptions only; `abort()`'s SIGABRT and fatal signals bypass it
(correct). Guest `setjmp`/`longjmp` crossing a catch handler:
`longjmp` emulation (wherever it lands, threads/signals docs) must
reset the caught-stack depth to its `setjmp`-time snapshot when it
jumps out of a pad — flagged cross-reference, same as 41 §10; v1 TL
has no guest `longjmp` emulation, so this is a coordination note, not
code here.

---

## 7. Termination and diagnostics

| Situation | Behaviour |
|---|---|
| Guest C++ exception, no handler/terminate found before sentinel | §3.6 terminate procedure. Diagnostic (below) + guest terminate handler if registered, then `SIGABRT` re-raise so `waitpid` reports signal death, matching native uncaught behaviour. |
| Guest exception uncaught on a non-main guest thread | Same: process-fatal natively; never converted to thread exit. Diagnostic names that thread's backtrace. |
| No unwind info / no registered image for a frame in the walk | TL-fatal diagnostic: guest PC, image name/base, "no unwind info for frame", partial backtrace. Exit via TL's fatal convention (today's `126` unsupported path; agents/10's reserved range when that lands — do not invent a third). |
| Unknown personality, unsupported LSDA/DWARF encoding, unsupported `__do_catch` form (§4.5), DWARF expression op | Same fatal shape, naming function/encoding/catch type. Never guess a restore or a match. |
| Host exception crossing the gate (§6.2) | Diagnostic: host demangled type + guest PC + import name; `SIGABRT`. |
| Guest exception escaping a nested invocation (§6.3) | Diagnostic with inner backtrace; `SIGABRT`. Inner `catch` in the *outer* invocation does not fire in v1. |
| Swift-typed `__cxa_throw`, `__cxa_call_unexpected`, `__cxa_throw_bad_array_new_length`, `_Unwind_Backtrace`-family | TL-fatal diagnostic naming the symbol/type if safely readable; exit per TL-fatal convention. |
| Stack exhausted *inside* search with frames remaining but walk made no progress (same CFA/PC twice) | TL-fatal "unwind loop" diagnostic — corrupt tables must not spin the interpreter forever. (Also enforce a hard frame bound, e.g. 100k, in every walk.) |

Uncaught diagnostic format (stderr, header + bounded backtrace from
§5.5 — names from the reverse symbol index when available, raw guest
return addresses otherwise):

```
tl-run: uncaught guest C++ exception type=<demangled-name?> thrown=0x<guest-ptr> at pc=0x… import=__cxa_throw
        backtrace: <frame0> <- <frame1> <- ...
```

Demangling reads the ti name (bounded checked read, §5.2) and calls
host `abi::__cxa_demangle` on the *copy* — display only, never for
matching (matching is §4.5 on raw identity). Extracting `what()` by
*interpreting guest code* from inside the unwinder is
reentrancy-hostile; v1 prints type name only, `<unavailable>` when
the ti is unreadable. Name/what extraction post-unwind belongs to a
guest-runtime service layer, if ever.

---

## 8. Implementation checklist (for the follow-up code owner)

1. **Loader** (`src/tl.c` load path + `src/macho.h` helpers): build
   §5.2's `TlGuestImage` registry (per-image `__unwind_info`/
   `__eh_frame`/`__gcc_except_table` loaded ranges, pref/loaded text
   bases); build the VA→name reverse index and the data-import
   reverse map; resolve compact personality offsets to §4.1 identities
   at load (preferred-VA arithmetic against host home images) and
   store the map. Fix the `strcmp(sectname,…)` 16-byte hazard in
   passing. Register any future guest `dlopen` image identically.
2. **Checked reader + frame walker** (new `src/guest_unwind.c/.h`):
   `tl_guest_read_checked` (§5.2), compact lookup + encoding decode
   (§5.3.1), DWARF CIE/FDE search + CFA subset (§5.3.2), `pop`/`sp_at_pc`
   restore (§5.4), walk-only backtrace mode (§5.5), walk progress/
   bound guards (§7). Pure guest-memory reads; no host libunwind.
   Per-thread scratch pages (§3.2) live here or in `cxx_eh.c` — one
   owner, documented in the header.
3. **`src/cxx_eh.c/.h`**: arena + side table (§3.3), records/caught
   stack/globals sync (§3.2, §3.5), LSDA parser (§4.2, shared with
   41's ObjC path — export the parser, keep personality-kind branches
   separate), search/phase2 evaluation (§4.3/§4.4), type matching
   (§4.5: identity, kind classification, base walk, pbase), terminate
   procedure (§3.6), §3.1 intercept handlers (one function per row,
   table-driven where possible). Hooked into `host_call_dispatch`
   ahead of the generic path, mirroring `pthread_create`.
4. **`src/host_call.s`**: `.cfi` directives for `tl_host_call` and
   `tl_host_call_fp` (§6.2.1); new `src/host_gate.mm` ObjC++ wrapper
   (§6.2.2) returning a status enum into `host_call_dispatch`.
   Audit deliverable: every host-call site funnels through the
   wrapper — list them (generic tail, `try_msgsend` host invocations,
   FP/variadic helpers, TL-native intercepts calling host APIs).
5. **Nested-invocation state discipline** (§6.3): snapshot/restore in
   `run_guest_fn2` and its callers (atexit drain, `pthread_once`
   handler, future IMP trampolines); free per-thread scratch +
   orphan records at guest-thread exit (hook the `pthread_exit`
   intercept and `guest_thread_entry` return path).
6. **Makefile**: add `src/guest_unwind.c src/cxx_eh.c` to the `tl`
   rule; compile `src/host_gate.mm` with `clang++`/ObjC++ flags for
   that file only; link `-lc++` (host) for the wrapper/demangle use.
7. **Tracing**: `TL_TRACE_IMPORTS=1` lines for throw/search verdict/
   delivery/begin/end/terminate (grep-able single prefix, e.g.
   `tl-run: cxx-eh …`); one line per arena alloc/free under the same
   flag. No tracing on the non-EH path.

Milestone order (each shippable): (a) checked reader + compact walker
+ backtrace diagnostics (fixes guest crash reports even before EH);
(b) LSDA parser unit-pinned (§9) + search/phase2 + `__cxa_throw`/
begin/end/rethrow for identity-only matching (Tier 1/2 + si chains);
(c) Tier 3 vmi/pbase matching with adjustment; (d) gate CFI + wrapper
(host-throw fatal path); (e) terminate-handler invocation, thread-exit
cleanup, orphan reaping. Virtual-base adjustment and §6.2 option-B
translation are explicitly later milestones (§10).

---

## 9. Tests

Guest fixtures are arm64 Mach-O C++ programs in `tests-src/`
(cross-compiled with `clang++ -target arm64-apple-macosx13.0
-isysroot $(SDK)`, following the Makefile's existing guest-test
pattern; add `*.cpp` to `guest-tests`). Expected behaviour =
documented C++ semantics + golden stdout recorded from a native
Apple Silicon run (the Intel build host cannot execute arm64 guests
natively); interpreter-specific assertions (exit origin, diagnostic
lines) follow `agents/10-exceptions.md` conventions. Each fixture
prints *distinct tags* — identical strings make ordering unverifiable.
Parser-level tests feed extracted LSDA/RTTI bytes (from the fixture
`.o`s, via `objdump -s`/`-r`) to a host-side unit harness so §4.2/
§4.5.2 pinning does not depend on full-program runs.

| ID | Fixture | Must observe |
|---|---|---|
| T1 | `throw int`, `catch(int)` same function; `throw ptr`, `catch(Base*)` from `throw new Der; delete` path in handler; `catch(...)` fallback; foreign-storage throw (hand-written `__cxa_allocate_exception`-free `__cxa_throw` on a stack object, asm-callable helper in fixture) | Exact catches fire; correct values; normal exit 0; destructor counts balance; no host abort anywhere. |
| T2 | Throw through 3 nested functions (mixed fp/no-fp frames, leaf, varargs callee) with RAII locals holding sentinels; caught as `const Base&` where thrown is `Der` (single inheritance); separate multiple-nonvirtual-inheritance fixture (`struct M : A, B` thrown, caught as `B&`, handler reads `B` member through adjusted pointer) | Destructors run once each, innermost-first, before catch; adjusted base pointer reads correct members (offset, not just identity); `sp`/callee-saved sentinels intact after catch; §5.4 `sp_at_pc` proven by locals accessed via `sp`-relative spills in the pad. |
| T3 | Constructor throws mid-construction (partial-object cleanup in thrower); scope-guard destructor throws during unwinding (replacement wins, original dtor *not* called — §3.5 orphan rule); `finally`-equivalent (guard) throws replacement | Replacement reaches outer catch with correct type; original exception's destructor demonstrably not called; partially-constructed object's member dtors run exactly once. |
| T4 | `catch(E){ throw; }` rethrow to outer `catch(E)`; nested `try` inside catch; catch-then-throw-new-type (enclosing catch `end_catch` via pad-internal site runs E's destructor before outer catch sees new type); begin/end balance probe (`__cxa_current_exception_type` null between handlers) | Rethrown identity/type preserved; E destructor ordering vs. outer handler pinned; caught stack depths correct at every probe. |
| T5 | Function-local static whose initializer throws (caught inside the function on retry path); `__cxa_guard_abort` reached via cleanup pad; second call re-attempts initialization | Guard aborted (not stuck "initializing"); retry re-runs initializer; no host guard-state corruption. |
| T6 | Cross-TU header-defined type thrown in TU-A, caught in TU-B (weak ti coalescing); guest `struct Mine : std::exception` thrown, caught as `Mine&`, as `std::exception&`, not as unrelated in-between type listed first | Tier 1 (same-image coalesced VA) and Tier 2 (guest-derived vs host-imported `std::exception` ti) both match; wrong-type clause skipped in order. |
| T7 | Uncaught throw (diagnostic + SIGABRT, no destructors run — print tags prove it); uncaught with custom `std::set_terminate` guest handler (prints tag, TL still aborts after); throwing `main` | §3.6/§7 exactly; handler runs as guest code; exit is signal death, status-origin=guest-signal. |
| T8 | Host-throw fixtures (test-harness imports only): host fn throwing C++ `std::bad_alloc`; host fn raising `NSException` | §6.2: wrapper catches, diagnostic names host type + guest PC + import, `SIGABRT`; guest catch around the call does **not** run; proves gate CFI (process dies by TL raise, not inside libunwind). |
| T9 | `noexcept` function: throw inside it, with RAII locals *inside* the noexcept function and in its caller | Inner RAII dtors run (terminate is decisive, §4.3), then `___clang_call_terminate` path → guest terminate handler tag → `SIGABRT`. Ordering pinned vs. native golden. |
| T10 | Throw/catch on a secondary guest thread (two threads throwing concurrently, distinct tags); uncaught throw on secondary thread | Per-thread state isolation (no cross-thread record/catch leakage); uncaught-on-thread is process-fatal with that thread's backtrace (§7). |
| T11 | Nested-invocation escape: guest qsort comparator (called via TL's thunk) throws uncaught; atexit handler throws | §6.3 boundary: inner diagnostic, `SIGABRT`, outer invocation's catches do not fire; caught-depth snapshot restored/asserted. |
| T12 | Same EH program linked/assembled three ways: default (compact only), with a hand-added `__eh_frame` DWARF section (asm `.cfi` + `.section __TEXT,__eh_frame` fixture), compact-stripped variant if linker flags permit | All frame-shape paths deliver the handler; compact-vs-DWARF disagreement diagnostic does not fire spuriously on the reference corpus (41 §4.3(3) twin assertion). |
| T13 | Throw/catch loop 100k iterations (same type, by value); `std::current_exception` + `rethrow_exception` round-trip; `__cxa_current_exception_type` in handler | Arena/records fully reclaimed (no growth — assert via allocation counter in trace or bounded RSS step); exception_ptr round-trip rethrows original; no orphan accumulation. |
| T14 | Negative fixtures: unknown personality (asm `.cfi_personality` → local stub symbol); LSDA with unsupported encoding byte (byte-patched fixture image); DWARF `DW_CFA_expression` frame on the path (asm `.cfi_escape`); throw from `.cfi`-less asm helper; virtual-base catch (Tier 3 → §7 fatal); corrupt LSDA action chain (nextOffset out of range) | Each produces its §7 diagnostic naming the cause; process never dies by host SIGSEGV inside the unwinder, never guesses a restore/match, never hangs. |
| T15 | Uncaught diagnostic content: deep mixed-frame throw, symbols present and stripped variants | Backtrace order/count match the native golden frame list (names via reverse index, else addresses). |
| T16 | ObjC++ interop (shared with 41 T7): C++ throw caught by `@catch(...)`; ObjC `@throw` through C++-only frames (typed C++ catches must not match) | §4.4 ObjC-personality delegation; typed-C++-catch-does-not-catch-ObjC pinned both directions. |

Negative/robustness fixtures are T14 plus the parser unit tests
(§4.2 recovery of action-table start, ttype backwards indexing,
sleb chain termination) run host-side without the interpreter.

---

## 10. Risks and open questions

- **Host-stdlib throws dominate the v1 limitation.** Because guest
  libc++ resolves flat to host code (§2), any throw *originating in*
  host stdlib code (allocation failure inside a host `std::string`
  operation the guest called) is a §6.2 fatal, even though the guest
  `catch` textually surrounds the call. Real C++ corpus binaries hit
  this via `bad_alloc` first — hence option B is scoped to
  `bad_alloc` as the exemplar (§6.2.4), but the general case needs
  the guest-runtime/proxy work and stays fatal. This is the biggest
  known corpus gap in v1, stated plainly rather than smoothed over.
- **Virtual-base adjustment deferred.** Tier 3 handles non-virtual
  bases completely; virtual-base catches fatal (§4.5). Implementing
  dynamic adjustment (reading the thrown object's vtable
  virtual-base offsets) is a defined follow-up needing its own
  fixtures (virtual diamond with polymorphic thrown type). Until
  then such programs fail loudly at the catch, not silently wrong.
- **RTTI layout drift.** §4.5.2's pinning mitigates libc++abi layout
  assumptions (ti field offsets, vmi record layout, pbase cv bits,
  name-pointer encoding). A guest built against a different ABI
  vintage must fail its fixtures loudly. The design tolerates this
  because interception is at the guest-visible ABI, not at private
  layouts — except the RTTI walk itself, which is the one place
  private layout becomes load-bearing; hence the pinning discipline.
- **Personality identity via preferred VAs (§4.1)** depends on host
  home-image preferred bases staying readable from the on-disk host
  dylibs. A future macOS that hides those headers (or a guest built
  against a cache layout TL has never seen) degrades to `UNKNOWN` ⇒
  loud fatal on first cross-cache EH frame — annoying but correct.
  The DWARF/GOT path (§4.1) has no such dependency.
- **Ctor-throw arena reclamation** (§3.3) is the least certain
  lifetime path: which intercept call reclaims a never-thrown block
  depends on pad code shapes across clang versions. T13/T3 pin the
  corpus shapes; a leak is bounded and diagnosed, growth beyond the
  arena cap is fatal-loud rather than unbounded `malloc`.
- **Longjmp/setjmp interplay** (§6.4): a guest `longjmp` out of a
  catch handler, once `longjmp` emulation exists, must reset
  caught-stack depth. Until both land, a corpus binary doing this
  breaks in the `longjmp` implementation, not here — flagged so the
  owners coordinate.
- **Swift** rides `__cxa_throw` with Swift tis (41 §1.3). TL detects
  the ti identity (Tier 2 name `…Swift…` patterns are *not* relied
  on; identity failure + kind `UNKNOWN` on a C++ throw path is the
  tripwire) and fatals (§7). A Swift-aware branch is a separate
  document.
- **Performance.** Search/cleanup/type-matching are cold-path;
  LSDA linear scans and RTTI walks are per-throw. The §6.2 wrapper
  adds one `@try` frame per host call — expected noise against
  10–50× interpreter overhead (41 §10 measurement caveat applies).
  Optional later optimization: cache parsed call-site/action chains
  per (image, LSDA) and Tier-3 results per (thrown_ti, catch_ti) —
  only with fixtures proving cache invalidation unnecessary
  (guest images are immutable once mapped; `dlopen` adds entries,
  never mutates — state that invariant if caching lands).
- **Double translation futures** (§6.2 option B composed with §6.3):
  guest→host→guest at nested trampolines loses identity twice and
  can resurrect an outer catch with a different object. Product
  decision for the proxy-runtime milestone; nothing in v1 may enable
  it by accident.

---

## Appendix — symbol inventory

| Symbol / section | Owner in TL | § |
|---|---|---|
| `__cxa_allocate_exception` | TL intercept → arena (§3.3) | 3.1 |
| `__cxa_throw` | TL intercept → guest unwinder | 3.1, 3.4 |
| `__cxa_begin_catch` / `__cxa_end_catch` / `__cxa_rethrow` | TL intercepts, §3.5 semantics | 3.1, 3.5 |
| `__cxa_begin_cleanup` / `__cxa_end_cleanup` | TL intercepts (pass-through/no-op) | 3.1 |
| `_Unwind_Resume`, `_Unwind_RaiseException` | TL intercepts → phase 2 | 3.1, 3.4 |
| `__cxa_current_exception_type`, `__cxa_current_primary_exception`, `__cxa_rethrow_primary_exception`, `std::current_exception`, `std::rethrow_exception` | TL intercepts over caught stack | 3.1 |
| `__cxa_{increment,decrement}_exception_refcount`, `__cxa_free_exception`, `__cxa_get_exception_ptr`, `__cxa_get_globals(_fast)` | TL intercepts over TL records | 3.1, 3.2 |
| `__cxa_call_terminate`, `std::terminate`, `set_terminate`/`__cxa_set_terminate_handler` | TL terminate procedure (§3.6); handler stored, never host-registered | 3.1, 3.6 |
| `__cxa_pure_virtual` | TL intercept → terminate procedure | 3.1, 3.6 |
| `__cxa_call_unexpected`, `__cxa_throw_bad_array_new_length` | TL fatal-loud v1 | 3.1 |
| `__gxx_personality_v0` (as unwinder callback) | Semantics reimplemented (§4); as called import ⇒ fatal | 4, 3.1 |
| `__objc_personality_v0` frames under C++ exceptions | §4 walk delegated per 41 §3.5 | 4.4 |
| `__TEXT,__unwind_info` (compact) | Primary frame source, parsed by TL (§5.3.1); personality offsets resolved §4.1 | 5.3 |
| `__TEXT,__eh_frame` (DWARF CIE/FDE) | Fallback frame source when present (§5.3.2); may be absent | 5.3 |
| `__TEXT,__gcc_except_table` (LSDA) | Parsed by TL (§4.2–4.4) | 4 |
| Guest `type_info` objects / vtables | Read as data for §4.5; identity via registry + data-import map | 1.4, 4.5, 5.2 |
| Host C++ exceptions inside `tl_host_call` | Caught by gate wrapper; fatal v1 (§6.2) | 6.2 |
| Gate CFI in `tl_host_call`/`tl_host_call_fp` | Required so host unwinding reaches the wrapper | 6.2, 8 |
| `__cxa_guard_*`, `__cxa_atexit` family | Existing posture unchanged (40 §7) | 3.1 |

Cross-references: `agents-app/41-objc-exceptions.md` (ObjC records,
shared unwinder §3–§4, host-crossing policy §5, diagnostics style §7);
`agents-app/40-cpp-initializers.md` (`__cxa_atexit` ownership,
throwing-init limitation this document removes);
`agents/10-exceptions.md` (hardware faults ≠ exceptions, exit-status
conventions); `agents/09-threads-signals.md` (guest thread model,
longjmp coordination); `agents/15-arm64e.md` (PAC strip mode).
