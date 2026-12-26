# 39 — ObjC `NSException` Crossing Host/Guest Trampolines: Gate Catch Wrapper + Guest `NSException` Construction

| | |
|---|---|
| Agent | 39/50 — `agents-next` series (implementation spec) |
| Owns | Everything that happens when an exception is **thrown in one runtime and must be observed in the other**: (1) the host-side catch wrapper around the SysV gate (`tl_host_call`/`tl_host_call_fp`), so no host `NSException`/C++ exception ever unwinds into the interpreter; (2) extraction of the host exception's payload (name/reason/userInfo) into a bounded, host-runtime-independent snapshot while the host runtime is still alive; (3) **translation** of that snapshot into a newly constructed `NSException` in the guest-visible domain (`src/exc_translate.c`), and synthetic re-entry into the guest unwinder at the trampoline call site; (4) the reverse-boundary contract for a guest exception escaping a nested invocation. Design and acceptance criteria only; no code in this doc. |
| Primary parent | `agents-app/41-objc-exceptions.md` — the ObjC EH design this spec crosses into: interception table (§3.1), per-thread exception state (§3.2), the guest unwinder (§3.3), begin/end-catch semantics (§3.4), personality subsets (§3.5), trampoline crossings (§5, esp. §5.2 "option B" — this spec is its detailed successor), object-identity rationale (§6), diagnostics (§7), stub-fabricated throws (§6, fourth case). **41 remains authoritative for pure-guest unwinding; this spec does not re-derive it.** |
| Sibling specs | `agents-next/38-cpp-eh-unwinder.md` (C++ guest unwinder; shares the unwinder, LSDA parser, gate CFI and the `src/host_gate.mm` wrapper — §6.2 there, §3 here; one implementation, two consumers, §10); `agents-next/35-guest-objc-runtime.md` (guest-memory runtime emulation: per-image mode flag §3.3, guest name tables §3.2, host crossing §3.7 — construction-target selection in §5.2 keys off 35's mode flag); `agents-app/10-msgsend-bridge.md` (msgSend interception, CPU snapshot §6.5, full-frame gate §6.5 — most host `NSException`s arrive via this path, §1.1); `agents-app/08-imp-trampoline.md` (reverse trampolines, nested `tl_run_guest` §5); `agents-app/12-autoreleasepool.md` / `42-arc.md` / `43-weak-refs.md` (provenance dispatch and lifetime of translated objects, §6.3); `agents-app/13-constant-strings.md` (guest string shapes, §5.4); `agents/10-exceptions.md` (signals ≠ exceptions, exit-status conventions). |
| Baseline note | Working tree at writing has just split the former monolith: dispatch lives in `src/hostcall.c` (`host_call_dispatch`, `try_msgsend`, `run_guest_fn2`), declarations in `src/tl.h`, the gate in `src/host_call.s`, build in `Makefile.am` (`tl_SOURCES = src/memory.c src/loader.c src/interp.c src/hostcall.c src/main.c src/tl.h`, `tl_LDADD = host_call.o`). Line numbers drift daily — this spec cites **names**, re-grep before implementing (the standing agents-next rule). |
| Out of scope | The pure-guest unwinder, LSDA parsing, personality semantics and catch matching (41 §3–§4, shared with 38 §4–§5); C++ translation beyond the wrapper's status discrimination (§8 — 38 §6.2 owns it, `bad_alloc` included); guest `longjmp` emulation (coordination note only, §8); Swift error translation (§8); broker/out-of-process variants (`agents-app/17`, `50` — if AppKit ever leaves the process, the wrapper becomes an IPC boundary and this spec must be rewritten, not patched). |

**Decision in one paragraph:** every host call goes through a thin ObjC++ wrapper
(`src/host_gate.mm`, shared with 38) that turns a host throw into a **returned
status + extracted payload**, never an unwind into `host_call_dispatch`. The
gate assembly first gains `.cfi` unwind info, without which the wrapper's
`@catch` is unreachable (41 §5.2.1, 38 §6.2.1). When the wrapper reports a host
`NSException`, `exc_translate.c` decides — per the image's runtime mode
(35 §3.3) — between two constructions of a **new** `NSException` carrying
copied name/reason/userInfo: a host-domain fresh copy for host-class images
(route C, available first), or a guest-memory synthetic object for
emulated-runtime images (route A). It then re-enters the 41/38 guest unwinder
as if guest code had thrown that object at the trampoline call site
(`lookup PC = x30 − 1` from a pre-call CPU snapshot). The original host object
is **never** forwarded, identity is never preserved, and any failure to
translate (missing construction target, extraction failure, policy kill-switch)
degrades to 41 §5.2's v1 behaviour — diagnose with guest PC + import + host
name/reason, then `SIGABRT`. A guest exception escaping a nested invocation
(reverse direction) stays diagnose-and-abort in v1 (41 §5.3); this spec only
fixes the boundary hook a future guest→host translation would consume (§7.2).

---

## 0. Verdicts up front

| Question | Answer |
|---|---|
| Host `NSException` raised inside a trampoline call — can the guest `@catch` around the call ever run? | **Yes, after translation** (§5–§6): wrapper catches host-side, payload is copied, a new `NSException` is constructed in the guest-visible domain, and the guest unwinder re-enters at the call site. It catches a translated copy — class subclasses and identity are lost, logged (§5.3). |
| Same, host C++ exception? | **No.** Wrapper reports `TL_HOST_EXC_CXX`; diagnose + abort (38 §6.2). No guest C++ construction in this spec. |
| Host pointer forwarded to a guest landing pad? | **Never** (41 §6). Translation copies *content*; the original host exception is retained only long enough to extract, then released. |
| Host exception swallowed / guest resumed at LR with a fabricated `x0`? | **Never.** Either a translated synthetic throw (§6) or process death with a diagnostic (§9). Both silent-resume variants corrupt a runtime. |
| Wrapper on every host call, or only ObjC imports? | **Every gate call** (§3.5). Audit list is normative; "C APIs can't throw" is a conclusion per call site, recorded, not assumed. Cost is one `@try` frame (41 §10 caveat). |
| Gate CFI optional if the wrapper exists? | **No — prerequisite.** Without `.cfi` in `tl_host_call[_fp]` the host unwinder cannot traverse the gate frame to reach the wrapper (41 §5.2.1). Milestone M1 (§10). |
| Guest `NSException` escaping into host code (reverse trampoline)? | Stops at the nested-invocation boundary; diagnose + abort in v1 (41 §5.3, §7.1). Guest→host construction is a specified hook, not v1 behaviour (§7.2). |
| TL-native stub needs to "throw"? | It never raises a host exception. It calls `tl_guest_throw_new()` (§6.5) — same construction + unwinder entry as a translated throw (41 §6). |
| Signals (`SIGSEGV`, `SIGABRT` from host `abort()`) inside a host call? | Not exceptions. Bypass the wrapper, existing fault classification owns them; never converted to a guest `NSException` (41 §5.4, §8). |

---

## 1. Baseline audit: what `tl` does today (verified)

### 1.1 Host-call sites that must funnel through the wrapper

All host calls today go through the assembly gate (`tl_host_call` /
`tl_host_call_fp`, declared in `src/tl.h`, defined in `src/host_call.s`) from
`src/hostcall.c`. The complete site inventory (grep `tl_host_call` in
`src/hostcall.c` at writing):

| Site (by function) | What it calls | Can it throw host ObjC/C++? |
|---|---|---|
| `try_msgsend` — blind/forwarding path | resolved host `objc_msgSend*` with minimal marshaling | **Yes** — `doesNotRecognizeSelector:` and friends are host `NSException`s by design |
| `try_msgsend` — typed path | host IMP via signature marshaling | **Yes** — the common case: any host Foundation/AppKit method may throw |
| `try_printf_fp` | printf-family host fn | No (C stdio) — still routed, for a uniform audit (§3.5) |
| `host_call_dispatch` math-FP branch | libm host fn | No (C) — routed |
| `host_call_dispatch` `mmap` / `readdir` intercepts | host `mmap`/`readdir` via gate | No (C) — routed |
| `host_call_dispatch` generic tail | arbitrary imported host fn (libSystem, frameworks) | **Yes** — flat resolution means a framework function can sit here today |
| all of the above, future | `tl_host_call_full` (agents-app/10 §6.5 full-frame gate) when it lands | **Yes** — wrapper generalizes to it verbatim (§3.2) |

Direct host-API calls that bypass the gate (audit deliverable, §3.5): the
`objc_rt_init` helper function pointers invoked inside `try_msgsend`
(`sel_registerName`, `object_getClass`, `class_getInstanceMethod`,
`method_getTypeEncoding`, `NSGetSizeAndAlignment` — libobjc/CF C APIs; they
abort on misuse rather than throwing, but the classification must be written
down), host `qsort`/`bsearch` hosting guest comparators
(`run_guest_fn2` thunks — the *guest* side can throw, §7), `pthread_create`
glue, and the `dlsym` intercept.

### 1.2 The gate has no unwind info

`src/host_call.s` (read in full): both gates push `rbp`/`r12–r15`, stash
argument registers, dynamically `subq %rax,%rsp` for the outgoing stack area,
`call *%r11`, then restore. **Zero `.cfi` directives.** A host throw inside
any gate call today unwinds into a frameless gate and the process dies inside
libunwind with no guest context (41 §5.2, 38 §6.2). There is also no
`objc_exception_*` handling anywhere in `src/` (grep-verified): a guest
`_objc_exception_throw` import resolves flat to host libobjc and dies the
same death. This spec changes the host-throw half; the guest-throw half is
41 §3.1's interception, which must land for §6 of this spec to have an
unwinder to re-enter.

### 1.3 CPU state and nesting (the snapshot problem)

`cpu` is a single `_Thread_local Cpu` (`src/interp.c`, declared `src/tl.h`).
A host call may re-enter guest code on the same thread (delegate callback,
comparator, `pthread_once` init) via `run_guest_fn2` (`src/hostcall.c`), which
saves the whole `Cpu`, installs a fresh one, runs, and restores. Therefore,
at the moment a host call throws, `cpu` may hold the *inner* invocation's
state, not the suspended caller's. Translation must operate on a **snapshot
taken before the gate call** (§3.4, following agents-app/10 §6.5), which is
also the context the unwinder expects (41 §3.3: "`pc` = return addr in `x30`,
`sp`/callee-saved = guest state at the `bl`").

---

## 2. Crossing taxonomy and the one invariant

```
        (A) guest @throw ──▶ TL intercept            [41 §3 — no host frame, no crossing]
        (B) guest ──bl──▶ gate ──▶ host code ──✂ NSException/C++
                                    │
                          wrapper catches (§3)
                                    ▼
                    payload snapshot (§4) ──▶ translate (§5) ──▶ guest unwinder (§6)
                                    │                                    ▲
                                    └──▶ fallback: diagnose + SIGABRT ───┘ (never)
        (C) host code ──▶ reverse trampoline ──▶ guest IMP ──✂ guest throw escapes
                                    └──▶ boundary status (§7): diagnose + SIGABRT (v1)
        (D) TL stub ──"throw"──▶ tl_guest_throw_new (§6.5)     [no host exception ever raised]
```

| Crossing | Direction | Mechanism | Owner |
|---|---|---|---|
| A | guest → TL | `objc_exception_throw` intercept before any host call | 41 §3.1 |
| B | host → guest | gate wrapper → payload → construction → synthetic guest throw at call site | **this spec** (§3–§6) |
| C | guest → host (escape) | unwinder stops at nested-invocation sentinel; boundary status to the trampoline wrapper | 41 §5.3 policy; §7 here (hook for future translation) |
| D | TL-internal | stub returns a throw request; `exc_translate` constructs + enters unwinder | 41 §6; §6.5 here |

**Invariant (the sentence every review of this code checks):** *no host
exception ever unwinds through `tl_host_call*`, `host_call_dispatch`, or
`run_interp`; no guest exception ever unwinds through a host frame. Every
crossing is a data copy plus a synthetic throw in the receiving runtime, or
process death with a diagnostic.*

Signals are not a crossing (41 §5.4): host `SIGSEGV` inside a host call keeps
the existing fault classification (`agents/10`); guest faults are never
delivered to `@catch`. The wrapper catches ObjC/C++ exceptions only —
`abort()`'s `SIGABRT` correctly bypasses it.

---

## 3. The host catch wrapper (shared with 38)

### 3.1 Gate CFI — milestone M1, prerequisite for everything

Add `.cfi` directives to both gates in `src/host_call.s`, exploiting that
both functions establish `rbp` as frame pointer before the dynamic stack
adjustment, so the CFA is `rbp`-relative and constant regardless of the
`subq %rax,%rsp` block:

- after `push %rbp; mov %rsp,%rbp`: `.cfi_def_cfa_register %rbp, 16`,
  `.cfi_offset %rbp, -16`;
- `tl_host_call`: after `push %r12` / `push %r13`: `.cfi_offset %r12, -24`,
  `.cfi_offset %r13, -32` (slots are `CFA−24`/`CFA−32`);
- `tl_host_call_fp`: additionally `.cfi_offset %r14, -40`, `.cfi_offset %r15, -48`;
- the argument-register stashes below those pushes are caller-saved — no CFI
  needed (the unwinder only needs `rbp`/`r12–r15` restored, which is exactly
  what the epilogues reload);
- `.cfi_restore` for each saved register after its reload in the epilogue
  (for `%rbp`, before the final `pop %rbp`), wrapped in
  `.cfi_startproc` / `.cfi_endproc`.

Acceptance is behavioural, not visual: fixture X1 (§11) throws a deliberate
host `NSException` through each gate and must arrive at the wrapper (process
dies later by TL's own raise, with TL's diagnostic — never inside libunwind).
Verify on the target macOS that assembler-emitted `__eh_frame` for the gate is
honoured by host libunwind (41 §5.2.1 gate). If a future macOS refuses, the
fallback is *not* removing the wrapper: it is a minimal `@try` frame in the
`.mm` unit around a `setjmp`-free re-architecture — flag it as a corpus event
and stop (§12).

### 3.2 API

One new unit, `src/host_gate.mm` (ObjC++, `-fobjc-exceptions` for that file
only), exposing C-linkage guarded variants of the existing gates. Signatures
mirror `src/tl.h` exactly, plus an outcome out-param:

```c
typedef enum { TL_HOST_OK = 0, TL_HOST_EXC_OBJC, TL_HOST_EXC_CXX } TlHostExcKind;

typedef struct TlExcPayload TlExcPayload;   /* opaque, §4 — built in the .mm unit */

typedef struct {
    TlHostExcKind kind;
    TlExcPayload *payload;   /* non-NULL iff kind != TL_HOST_OK; owned by caller,
                                released by tl_host_outcome_dispose()          */
} TlHostOutcome;

long tl_host_call_guarded(void *fn, long a0,long a1,long a2,long a3,long a4,long a5,
                          uint64_t *stack_args, long n_stack, TlHostOutcome *out);
long tl_host_call_fp_guarded(void *fn, long a0,long a1,long a2,long a3,long a4,long a5,
                             unsigned __int128 *fp_bits, long nfp,
                             uint64_t *stack_args, long n_stack,
                             unsigned __int128 *fp_out, TlHostOutcome *out);
void tl_host_outcome_dispose(TlHostOutcome *out);
```

Contract: on `TL_HOST_OK` the return value/`fp_out` are exactly today's gate
results and `out->payload == NULL`. On either exception kind the return value
is a dummy `0` that **must not be used** — every caller site is converted to
check `out->kind` before touching results (§3.4) — and `fp_out` is untouched.
`tl_host_outcome_dispose` releases the retained exception and every retained
leaf (§4), frees the snapshot tree and string copies, and zeroes the struct;
it is the single release path, called on every non-OK exit from dispatch
(including the fallback abort path, before raising — process death makes
leaks moot, but dispose-first keeps diagnostics honest about what was held).

When the agents-app/10 §6.5 full-frame gate (`tl_host_call_full`) lands, it
gets the identical treatment (`tl_host_call_full_guarded` + same outcome
struct) in the same unit — the wrapper is per-gate-function, never per-call-site
ad hoc `@try` blocks scattered through `hostcall.c`. One wrapper, one audit.

### 3.3 Implementation sketch (the `.mm` unit)

```objc
long tl_host_call_guarded(void *fn, ..., TlHostOutcome *out) {
    out->kind = TL_HOST_OK; out->payload = NULL;
    @try {
        return tl_host_call(fn, ...);
    } @catch (NSException *e) {
        out->kind = TL_HOST_EXC_OBJC;
        out->payload = tl_exc_payload_from_ns_exception(e);  // §4; retains e
        return 0;
    } @catch (...) {
        out->kind = TL_HOST_EXC_CXX;
        out->payload = tl_exc_payload_from_cxx();           // typname copy only (§8)
        return 0;
    }
}
```

Clauses in this order, always: `NSException` first, `...` second (a host
`NSException*` thrown as a C++ object is still payload-extractable by the
first clause in ObjC++). The interpreter proper stays compiled without EH
assumptions; **no exception ever propagates into `host_call_dispatch`** —
that file's audit (§3.5) is how the guarantee is maintained. The wrapper
links Foundation (`-framework Foundation` in the build, §10) and libc++
(for demangling, CXX branch only).

Errno/FP hygiene on the `TL_HOST_OK` path is unchanged from today's gate
(neither gate saves host `errno`; guest errno is a bound guest variable).
On the exception path errno is meaningless — dispatch does not consult it.

### 3.4 Caller protocol in `host_call_dispatch` / `try_msgsend`

Every converted site follows the same five steps; a site that skips step 1 or
2 is a review rejection:

1. **Snapshot** the call-site context into a stack `TlCallSite` *before* the
   gate call: full `Cpu` copy, import name, and (msgSend sites) an owned copy
   of the selector text. (Cheap relative to interpretation; mirrors
   agents-app/10 §6.5's pre-call snapshot for the nested-callback hazard.)
2. **Call guarded.** Replace `tl_host_call*` with the `*_guarded` variant at
   every site in §1.1's table. No lock (registry, imports, regions) is held
   across the call — already true today, restated because translation (§5)
   takes runtime locks while the outcome is live.
3. **On `TL_HOST_OK`**: today's write-back (`cpu.x[0]`, `cpu.v[0]`, `pc = x30`)
   unchanged.
4. **On `TL_HOST_EXC_CXX`**: §8 path (diagnose + abort). On
   `TL_HOST_EXC_OBJC`: `tl_exc_handle_host_objc(site, payload)` (§5) — which
   either enters the guest unwinder (dispatch returns; `run_interp` resumes
   at the landing pad) or does not return (fallback abort, §9).
5. **Dispose** the outcome when `tl_exc_handle_host_objc` declines translation
   and returns a "fallback" verdict to the abort path (§9). On successful
   translation, ownership of the *constructed* object transfers to the
   unwinder's in-flight record (§6.3); the outcome (host original + tree) is
   disposed inside the handler after construction.

Translation recursion guard: a per-thread counter `exc_translate_depth`
(beside `cpu`, in the 41 §3.2 thread state). Construction itself calls host
code (mode C, §5.5) or runs guest-runtime code (mode A, §5.4); if that throws,
depth `> 0` forces the abort fallback — translation never recursively
translates its own construction failure. Sequential translations (a cleanup
pad whose host call throws, §6.4) are fine: depth returns to 0 between them.

### 3.5 Audit rule

Deliverable alongside M1: a table in `src/host_gate.mm`'s header (or the
landing commit message) listing **every** host-call site — §1.1's gate sites
plus the direct-API bypasses (`objc_rt_init` helpers, host `qsort`/`bsearch`,
`pthread_create` glue, libSystem calls made directly from TL-native
intercepts) — each marked *guarded*, *C-only cannot throw* (with the reason),
or *boundary* (§7 nested sites). New call sites added without a row are the
regression this audit exists to prevent; the X-fixtures (§11) include a
deliberate throw through the generic tail and through `try_msgsend` blind
forwarding so the two most likely audit misses are pinned.

---

## 4. Payload extraction: the host exception snapshot

Extraction happens **inside the `.mm` unit, while still in the `@catch`
handler**, into a host-runtime-independent tree. Nothing in `exc_translate.c`
ever messages a host object. The retained original exception is kept in the
payload only so mode-C construction (§5.5) can retain-copy host leaves (§5.3)
and so the diagnostic can re-read name/reason after unwinding stops; it is
released by `tl_host_outcome_dispose` and never crosses into guest memory.

```c
typedef enum { TL_EXC_STR, TL_EXC_NUM, TL_EXC_BOOL, TL_EXC_NULL,
               TL_EXC_DICT, TL_EXC_ARRAY, TL_EXC_HOST_OBJ } TlExcValueKind;

typedef struct TlExcValue {
    TlExcValueKind kind;
    char    *str;            /* STR: owned UTF-8 copy            */
    double   num;            /* NUM: as double (exact for |i|<2^53 and all JSON-ish corpus values —
                                pinned by fixture X5; wider integers degrade below) */
    long long inum; int num_is_int;  /* NUM integral fast path   */
    int      boolean;        /* BOOL                           */
    struct TlExcValue **items; size_t nitems;   /* DICT: flattened k,v,k,v (keys are STR) ;
                                                   ARRAY: elements                        */
    void    *host_obj;       /* HOST_OBJ: retained host id     */
    char    *host_class;     /* HOST_OBJ: owned class-name copy*/
} TlExcValue;

struct TlExcPayload {
    TlHostExcKind kind;
    char *name_utf8;         /* NULL if unavailable                          */
    char *reason_utf8;       /* NULL if unavailable; truncated flag below    */
    char *host_class;        /* originating class name (subclass-loss log, §5.3) */
    TlExcValue *userinfo;    /* DICT tree, or NULL (= userInfo was nil)      */
    char *cxx_typename;      /* CXX only: demangled display copy, §8         */
    int truncated;           /* any §4 cap fired (logged at translation)     */
    void *retained_exc;      /* retained NSException* (OBJC)                 */
    /* TL-private host retains for HOST_OBJ leaves live in the leaves. */
};
```

Extraction rules (all inside nested `@try/@catch(...)` in the `.mm` unit — a
secondary throw while messaging the exception, e.g. a custom `NSException`
subclass whose `-reason` throws, degrades that field to `NULL`/`<unavailable>`
and sets a flag; it never escapes the extractor):

| Field | Source | Rule |
|---|---|---|
| `name` | `[e name]` | If `nil`/not an `NSString` → fall back to class name (`NSStringFromClass([e class])` host-side); if that fails → `@"NSException"`. Copy UTF-8, cap 4 KiB (names are short; truncation logged). Never pass a `nil` name onward — host `exceptionWithName:nil …` construction (§5.5) would itself throw. |
| `reason` | `[e reason]` | `nil`/non-string → `NULL` (meaning "no reason", preserved through translation). Copy UTF-8, cap 64 KiB, truncation flagged. |
| `userInfo` | `[e userInfo]` | `nil` → `NULL` (absent — distinct from empty dict, preserved end-to-end). Non-`NSDictionary` → treated as one `HOST_OBJ` leaf under a synthesized dict? **No:** non-dict userInfo is an API-contract violation; degrade whole `userInfo` to `NULL` with the §9 log line (name/reason still translate). Dict → recursive tree walk (below). |
| `host_class` | `[[e class] description]`/`NSStringFromClass` | Display/decision copy only (§5.3 subclass loss). |

UserInfo tree walk (host-side, in the `.mm` unit; the tree is the *only*
thing `exc_translate.c` sees):

- `NSString` → `STR` (UTF-8 copy, cap 64 KiB/leaf); `NSNumber` → `NUM`
  (integral fast path via `longLongValue` when `objCType` is integral,
  else `doubleValue`; `boolValue` NSNumber (`'c'` type from `@YES`/`@NO`)
  → `BOOL` — distinguish by `objCType`, fixture-pinned in X5); `NSNull` →
  `NULL`; `NSDictionary`/`NSArray` → recursive `DICT`/`ARRAY`.
- Anything else → `HOST_OBJ`: retain the leaf (+1, owned by the tree),
  copy its class name. Mode C reuses it in the constructed dict (§5.5);
  mode A proxies-or-placeholders it (§5.4). We never read its ivars.
- Caps (any breach → that subtree degrades to a `HOST_OBJ` leaf if
  retainable, else pruned, `truncated` set, one log line): nesting depth
  8, total nodes 1024, dict entries 256 per dict, string bytes 64 KiB/leaf.
  Cycles (a mutable dict containing itself) terminate via the depth cap —
  no visited-set needed, and §11 X6 pins it.
- Keys: non-`NSString` dict keys → that entry's key becomes the key's
  `description` string copy (still `STR`); documented loss, logged once.

CXX payload (§8): `__cxa_current_exception_type` → `type_info::name()` →
`abi::__cxa_demangle` → owned copy (display only; matching is 38's business
and never happens host-side). All other fields `NULL`.

---

## 5. Translation: constructing the guest-visible `NSException`

### 5.1 Policy and prerequisites

```c
/* returns: 1 = translated and unwinder entered (dispatch must simply return);
            0 = translation declined; caller takes the §9 abort fallback.
   Never returns on the abort path itself — that decision is the caller's. */
int tl_exc_handle_host_objc(const TlCallSite *site, TlExcPayload *payload);
```

Translation proceeds iff **all** hold; each failure is one §9 log line naming
the missing prerequisite (fixtures assert these substrings):

1. `TL_NO_EXC_TRANSLATE` unset (kill-switch, §10 — debugging escape hatch;
   default unset once M2 lands).
2. `exc_translate_depth == 0` (not already translating, §3.4).
3. The 41/38 guest unwinder is linked in (compile-time; before it lands this
   function unconditionally declines → M1's abort behaviour is the interim
   correct state, exactly as 41 §5.2 v1 prescribes).
4. A construction target exists for the call-site image's mode (§5.2). The
   mode is that of the image containing the snapshot's return address
   (`x30`): registered images via the 38 §5.2 registry; an unregistered
   return address (should not happen — `x30` came from a guest `bl`) declines.
5. Payload has a usable name (§4 guarantees one or sets the fallback chain —
   by construction this prerequisite is the extractor's job, kept here as the
   assertion point).

### 5.2 Construction targets, selected by image mode (35 §3.3)

| Image mode | Target | Object constructed | Availability gate |
|---|---|---|---|
| Host-canonical (route C; today's images — host classes only) | **Host-domain fresh copy** (§5.5) | New host `NSException` via `[NSException exceptionWithName:reason:userInfo:]` in the `.mm` unit, retained by TL; guest-visible `id` is the host pointer, registered in the host-object registry so `try_msgsend` classifies it `HOST` (agents-app/10 §4.2) and guest messaging works natively | M2. Needs only the wrapper + unwinder entry. |
| Guest-emulated (route A; 35 landed for the image) | **Guest-memory synthetic** (§5.4) | New zeroed instance in guest memory, `isa` = TL-registered synthetic guest `NSException` class, registered in the guest-object registry; `-name`/`-reason`/`-userInfo` answered by the guest-runtime emulator | M3. Needs 35's synthetic class + string/dict counterparts (§5.4 checklist); any missing piece declines → abort fallback. |

What both targets share (the actual "translation"): a **new** object, name/
reason copied as (domain) strings, userInfo rebuilt from the §4 tree per
§5.3, original released after construction, identity loss logged. Mixing
targets within one crossing is forbidden; switching an image's mode mid-run
is forbidden (35 §3.3 one-owner rule).

### 5.3 Field-by-field translation rules

| Host payload | Translated object |
|---|---|
| `name` (§4, always non-empty) | `exceptionWithName:` / synthetic `_name` ← name string in target domain. |
| `reason` (`NULL` = absent) | `reason:` argument / `_reason` ← reason string; `NULL` → `nil` reason preserved (never an empty string invented). |
| `userInfo` tree | Rebuilt per §4 leaf kinds: `STR` → domain string; `NUM`/`BOOL` → domain number/bool; `NULL` → domain `NSNull`; `DICT`/`ARRAY` → domain dict/array recursively (same caps already applied host-side §4 — construction does not re-walk host objects); `HOST_OBJ` → mode C: the retained leaf itself (+1 more retain for the new dict); mode A: guest proxy if the proxy map (agents-app/43) has one for that host pointer, else `nil` placeholder + one log line per placeholder. |
| `host_class` ≠ `NSException` | **Subclass identity is lost.** The copy is always plain `NSException`. `catch(CustomExc*)` in guest code will *not* match the copy; `catch(NSException *)`/`catch(id)`/`catch(...)` will (§6.2). Log: `host exception class X translated to plain NSException (subclass identity lost)`. Preserving the class by alloc/init-ing the host subclass or a guest subclass is rejected: factory/init semantics for arbitrary subclasses are unspecified and private-ivar-dependent (41 §6) — a future per-class fixture may revisit named corpus classes only. |
| call stack | The host exception's `callStackReturnAddresses` describes **host** frames — meaningless to guest code, never copied. Mode-A synthetic `-callStackReturnAddresses` (§5.4) returns a guest array built from the §6.1 snapshot walk instead. Mode C: the host copy captures its own creation stack (TL frames) — documented divergence, logged under `TL_TRACE_IMPORTS`. |

### 5.4 Guest-memory construction (mode A) — interface contract with 35

This spec *consumes* the following from the guest-runtime emulation
(35 §3.2/§3.6); it does not build a mini-Foundation. If any item is absent,
translation declines (§5.1.4) — no partial objects.

Required from the guest runtime:

1. **Synthetic guest `NSException` class**, registered in the guest name
   table under `"NSException"` at guest-runtime init for emulation images
   (before any guest thread runs, like 35's snapshot pass), superclass chain
   terminating in the runtime's guest `NSObject` (so guest `isKindOfClass:`
   walks via 35 §3.6 work unchanged). Its `instanceSize` is **pinned by
   fixture** to the arm64 reference `NSException` instance size for the
   deployment target(s) in the corpus (measured natively, X9): guest
   subclasses' ro `instanceSize` values were computed against the real
   superclass size, so a synthetic size mismatch corrupts subclass layout.
   A target with no pin → mode-A translation unavailable for that target.
2. **Instance allocation**: `tl_guest_class_create_instance(class)` semantics
   (35 §3.6 allocation hook): zeroed guest-memory instance of `instanceSize`,
   `isa` set, guest refcount word initialized per provenance rules
   (agents-app/43 guest side), inserted in the guest-object registry.
   TL ivars (offsets TL-private — guest code compiled against real
   Foundation never touches `NSException` ivars directly; subclass ivars
   start at `instanceSize`, which is why the pin in (1) suffices):
   `_name` (id), `_reason` (id), `_userInfo` (id — `nil` when absent).
3. **Guest string/dict/array constructors**: `tl_guest_string_new(utf8)`,
   `tl_guest_dict_new()`, `tl_guest_array_new()` returning guest `id`s whose
   common accessors guest code messages actually work on. Minimum accessor
   surface the emulator must answer for synthetic-class instances (checked
   at translation time via the runtime's method tables; missing accessor →
   decline): for strings — `length`, `UTF8String`, `stringWithUTF8String:`
   round-trip equality, `isEqualToString:`; for dicts — `allKeys`,
   `objectForKey:`, `objectForKeyedSubscript:`, `count`; for the exception
   itself — `name`, `reason`, `userInfo`, `description`,
   `callStackReturnAddresses` (built from the snapshot walk, §6.1, capped
   64 frames). Everything beyond this surface is the guest runtime's
   general problem (35), not this spec's.
4. **Release**: `tl_guest_release(id)` per agents-app/43 provenance
   (guest-refcount decrement + proxy teardown if any) — used at §6.3
   end-of-life and to roll back a half-built construction (§5.4 failure
   rule: build deepest-first — strings/leaves before the exception object —
   so a mid-build failure releases only detached pieces; a failure after
   the exception object exists releases it whole; never publish a
   half-translated object to the registry-visible guest heap).

Construction order: userInfo tree → guest dict (leaves per §5.3) → name/
reason guest strings → exception instance → publish (registry insert is
the publication point, after all ivars are set). `isa`-swap hazards
(agents-app/10 §4.4) do not apply: the object is guest-native from birth.

### 5.5 Host-domain construction (mode C)

Implemented in the `.mm` unit (Foundation calls belong with the wrapper):

```objc
id tl_host_exception_clone(const char *name, const char *reason /*NULL=nil*/,
                           TlExcValue *userinfo_tree);   // retained (+1) or NULL
```

- Builds a host `NSDictionary` from the tree (leaves: fresh `NSString`/
  `NSNumber`/`NSNull` equivalents; `HOST_OBJ` leaves → the retained leaf,
  retained again for dict ownership). Tree is §4-bounded already; total
  construction is bounded by the same caps.
- Calls `[NSException exceptionWithName:name reason:reason userInfo:dict]`
  inside its own `@try/@catch(...)` → `NULL` on any throw (caller declines
  translation; depth guard §3.4 already prevents recursion here).
- Immediately `retain`s the result before returning: the factory returns
  autoreleased, and a guest thread's host autorelease pool may not exist or
  may drain at an arbitrary host-call boundary. TL owns this +1 until
  §6.3 end-of-life. Registers the pointer in the host-object registry
  (agents-app/10 §4.2 mint-time rule) so `try_msgsend` domain classification
  and provenance-dispatched ARC release (agents-app/42 §4) treat it as
  `HOST` for its whole guest-visible life.

---

## 6. Re-entry into the guest unwinder

### 6.1 Synthetic throw at the call site

On successful construction, `exc_translate.c` hands off exactly like a guest
`@throw` (41 §3.3), with three crossing-specific inputs:

```c
/* shared entry owned by 41/38's unwinder (objc_exception.c / cxx_eh.c) */
void tl_guest_throw_at(TlCallSite *site, uint64_t guest_obj /*domain VA*/,
                       int is_objc /*1*/, TlExcObjDomain domain);
```

- **Context** = the §3.4 snapshot (not the live `cpu`, which nested callbacks
  may have replaced): `x30` = return address into the guest caller,
  `sp`/callee-saved as at the `bl` to the stub. Lookup PC = `strip_pac(x30) − 1`
  per 41 §3.3 — for `try_msgsend` sites `x30` is the return into the caller of
  the msgSend stub; there is no extra frame to adjust.
- **Record**: `inflight{guest_obj, is_objc=1, domain}` in the per-thread
  `TlThreadExcState` (41 §3.2), `domain ∈ {TL_EXC_DOMAIN_HOST, TL_EXC_DOMAIN_GUEST}`
  recording which construction target produced the object. The scratch
  `_Unwind_Exception` record is built by the unwinder as usual (41 §3.2).
- **Ownership transfer**: `guest_obj`'s TL retain (§5.5 mode C) / guest
  refcount (§5.4 mode A) moves to the in-flight record. The host *original*
  and §4 tree are disposed here (§3.4 step 5).
- Dispatch then returns normally; `run_interp` resumes at whatever the
  unwinder set `pc` to (landing pad, or the uncaught path §9). **No `x0`
  result is written, LR is not resumed** (41 §1.1).

Backtrace capture for §5.3/`callStackReturnAddresses`: run 41 §4.4's walk
(frame shape only) over the snapshot *during* translation, before entering
the unwinder, bounded 64 frames, store the return-address array in the
in-flight record. Cheap, cold-path, and the only moment the snapshot is
guaranteed pristine.

### 6.2 Catch matching of translated objects

Matching itself is 41 §3.5's — this spec only fixes the inputs it must
accept for translated objects:

- The personality subset resolves class identity **canonically by name**
  across domains for Foundation classes: catch-side `NSException` (host VA
  in mode C images, guest/synthetic VA in mode A) vs thrown-side class
  (host `NSException` VA / synthetic guest class) — both canonicalize to
  `"NSException"`, so `catch(NSException *)` matches in both modes (this is
  the one canonicalization the crossing adds; arbitrary class-name equality
  across domains remains 41/35's problem, §12).
- Guest subclass of guest `NSException` as catch type vs plain translated
  copy: **no match** (§5.3 subclass loss) — the walk continues outward,
  exactly as native would for a plain `NSException` against that catch.
- `catch(id)`/`catch(...)`: match, as natively.
- C++ catches see an ObjC exception (41 §3.5 interop rules apply unchanged).

### 6.3 Lifetime / end-of-life of the translated object

One retain, released exactly once, at the same points 41 §3.4/38 §3.5 end a
guest exception's life:

- `objc_begin_catch` (41 §3.4): object identity is the translated `guest_obj`
  (unchanged pointer). The catch variable is that object; guest ARC code may
  `objc_retain`/`objc_release` it — provenance dispatch (agents-app/42 §4)
  routes by domain: mode-C host object → host retain/release (TL's +1 is a
  separate ledger entry, see next); mode-A guest object → guest refcount.
- `objc_end_catch`: after the usual pop, TL releases **its** retain —
  mode C: host `release` of the §5.5 +1 (registry entry removed only when
  the host refcount reaches the registry's weak semantics, agents-app/10
  §4.2 — TL does not force-remove); mode A: `tl_guest_release`.
- Orphaned by a replacing throw (§6.4): retained until guest-thread exit,
  then released in the thread-exit sweep (38 §8.5 pattern), bounded.
- Uncaught: process is dying (§9); release is skipped deliberately — pool
  drains during teardown messaging the dying runtime help nothing.

Ledger assertion for fixtures: a TL counter of live translated objects
per domain, exposed under `TL_TRACE_IMPORTS` at exit; imbalance = test
failure (X8).

### 6.4 Replacement and nesting during unwinding

A cleanup pad (`@finally`) that calls a host import which throws a host
`NSException` is an ordinary crossing B *from inside an in-flight unwind*:
snapshot = the pad's frame context, translation constructs a second object,
`tl_guest_throw_at` replaces `inflight` (old record orphaned per 41 §3.4 —
its translated object joins the §6.3 thread-exit sweep), and the unwinder
searches afresh from the pad frame. The §3.4 depth guard does not block
this (depth is 0 between crossings). Fixture X4 pins: finally-body runs,
replacement reaches the outer catch, original translated object released
exactly once at thread exit (ledger).

### 6.5 TL-stub synthetic throws (crossing D)

TL-native framework stubs that must throw (41 §6) call:

```c
void tl_guest_throw_new(const TlCallSite *site,
                        const char *name, const char *reason /*NULL=nil*/,
                        TlExcValue *userinfo_tree /*may be NULL*/);
```

— §5 construction + §6.1 entry, with the payload authored by TL instead of
extracted. Stubs must use this path; a stub raising a real host
`NSException` lands in §5 as a (correctly translated, but wasteful and
log-noised) crossing B, and code review should treat that as a bug in the
stub. The constructed object's domain follows §5.2's mode selection for the
call-site image, identically.

---

## 7. Reverse crossing: guest exception escaping into host code

### 7.1 v1 behaviour (unchanged from 41 §5.3 / 38 §6.3)

When the guest unwinder, running inside a nested invocation
(`run_guest_fn2` call sites: qsort/bsearch comparators, `pthread_once`,
atexit drain; IMP trampolines per agents-app/08), reaches the invocation
sentinel (`pc == 0`) with the exception still in flight:

- unwinding **stops** — it does not resume in the suspended outer guest
  invocation on the same thread, whose `@catch` blocks must not fire with an
  exception from inside a callback (41 §5.3);
- the nested-invocation wrapper restores the entry snapshot
  (`{inflight, caught depth}` per 38 §6.3 discipline; imbalance = §9 fatal),
  prints the inner guest backtrace, and aborts (§9);
- no host `NSException` is raised into e.g. host `qsort` — ever, in v1.

### 7.2 The hook a future guest→host translation would consume (not v1)

So that Phase C (guest→host construction, the mirror of §5) needs no
re-plumbing when a corpus demands it, the boundary outcome already carries
everything the construction would need, produced **after unwinding has
stopped at the sentinel** (never by interpreting guest code from inside the
unwinder — 41 §7):

```c
typedef enum { TL_BOUNDARY_OK, TL_BOUNDARY_GUEST_EXC } TlBoundaryKind;
typedef struct {
    TlBoundaryKind kind;
    /* valid iff kind == TL_BOUNDARY_GUEST_EXC; filled by §7.1's wrapper
       via the guest-runtime accessor service (35), wrapped in its own try: */
    char *name_utf8, *reason_utf8;   /* bounded copies, §4 caps */
    TlExcValue *userinfo;            /* guest-tree → §4-shaped tree, or NULL */
    uint64_t guest_obj;              /* provenance/diagnostics only          */
} TlBoundaryOutcome;
```

Phase C, when specified separately (its own fixtures, its own
double-translation product decision — 41 §10, 38 §10), would: construct a
host `NSException` via `tl_host_exception_clone` (§5.5), throw it host-side
into the host caller (host `@catch` gets first chance, natively), and — if
it propagates back out through the outer gate — re-enter crossing B at the
outer call site, i.e. a **second translation of an already-translated
object**. Nothing in v1 may do this by accident: the boundary outcome is a
plain C struct, and the only v1 consumer converts it to a diagnostic.

---

## 8. Boundary of scope: C++, Swift, signals, longjmp

- **Host C++ exceptions** arriving at the wrapper (`TL_HOST_EXC_CXX`):
  diagnose (demangled type copy + guest PC + import name) + `SIGABRT` (§9).
  No translation here; 38 §6.2 owns the `bad_alloc`-exemplar future. The
  wrapper's CXX branch exists so a C++ throw *stops cleanly at the gate*
  instead of killing the process inside libunwind — that, plus 38's
  future, is the whole contract.
- **Swift**: a Swift error thrown host-side as a genuine `NSException`
  (bridged) is indistinguishable from any other `NSException` and translates
  per §5 (name/reason preserved — best effort, logged). A Swift throw riding
  `__cxa_throw` lands in the CXX branch → fatal (41 §1.3, 38 §7). Guest-side
  Swift `throw` (`swift_throwError` → guest `__cxa_throw` with Swift
  type-info) is 38's loud fatal; this spec must never misdeliver it to an
  ObjC catch via the §6.2 canonicalization (canonicalization applies to
  `NSException` only).
- **Signals**: host signal inside a gate call → existing fault path
  (41 §5.4); wrapper `@catch(...)` does not and cannot catch signals.
  Guest `abort()` import → host `abort()` (unchanged; 47 owns signal
  semantics) — `SIGABRT` bypasses guest `@catch`, correctly.
- **Guest `longjmp` out of a catch handler**, once longjmp emulation lands:
  its owner must reset caught-stack depth (and release any translated-object
  retain, §6.3) on jump-out — coordination note identical to 41 §10 /
  38 §6.4. This spec's ledger (§6.3) is the thing that would leak; the
  longjmp owner consumes it via the same thread-exit sweep until then.

---

## 9. Termination and diagnostics

Fallback (translation declined, CXX outcome, reverse-boundary escape) is
always: one diagnostic block to stderr, then `SIGABRT` re-raise (default
disposition restored first) so `waitpid` reports signal death — matching
native uncaught behaviour (41 §7). No guest frame is unwound, no guest
cleanup runs on the fallback path beyond what the host runtime already did.

Assertable formats (fixtures grep these):

```
# translated (TL_TRACE_IMPORTS or always-on? — always-on, one line per crossing B;
# crossings are cold-path and user-visible semantics change, so silence is wrong)
tl-run: host NSException name=<name> at pc=0x… import=<name> sel=<sel|-> -> translated <host|guest> NSException 0x<obj> (identity lost[, subclass <host-class> dropped][, userInfo placeholders=<n>][, truncated])

# declined / CXX / reverse escape
tl-run: host NSException name=<name> reason=<reason?> at pc=0x… import=<name> sel=<sel|->: <decline-reason> — aborting
tl-run: host C++ exception type=<demangled> at pc=0x… import=<name>: aborting
tl-run: guest exception escaped nested invocation (<site>) backtrace: <frames> — aborting
```

`<decline-reason>` is one of: `translation disabled (TL_NO_EXC_TRANSLATE)`,
`already translating`, `guest unwinder unavailable`, `no construction target
for image mode`, `host construction failed`. Uncaught *translated* exceptions
(no guest handler found) use 41 §7's uncaught-guest format with the
translated object's pointer, plus `(translated from host NSException
<name>)` appended — the one place the two diagnostics compose.

Counters under `TL_TRACE_IMPORTS=1` at exit: `exc-translated-h/g`, `exc-aborted`,
`exc-placeholders`, `exc-live-translated` (must be 0 at clean exit, §6.3).

---

## 10. Implementation checklist and milestones

Files (all new unless noted; `Makefile.am` is the build source of truth):

| File | Contents | § |
|---|---|---|
| `src/host_call.s` (edit) | `.cfi` directives, both gates | 3.1 |
| `src/host_gate.mm` (**new, shared with 38 §8.4 — single owner, do not duplicate**) | guarded gates, payload extraction, `tl_host_exception_clone`, outcome dispose | 3.2–3.3, 4, 5.5 |
| `src/host_gate.h` (**new**) | `TlHostOutcome`, `TlExcPayload`/`TlExcValue` trees, guarded prototypes | 3.2, 4 |
| `src/exc_translate.c/.h` (**new — this spec's owner file**) | `TlCallSite` snapshot helper, `tl_exc_handle_host_objc` policy, mode-A guest construction, `tl_guest_throw_new`, ledger | 5, 6 |
| `src/hostcall.c` (edit) | convert every §1.1 site to guarded calls + outcome handling; `try_msgsend` snapshot | 3.4 |
| `src/tl.h` (edit) | guarded-gate decls (or via `host_gate.h`), `TlCallSite`, translate prototypes | 3.2, 6.1 |
| `src/objc_exception.c` (41's file; edit) | accept `tl_guest_throw_at` entry + domain flag; §6.3 release hooks in begin/end-catch path | 6.1–6.3 |
| `Makefile.am` (edit) | `tl_SOURCES += src/host_gate.mm src/exc_translate.c`; `host_gate.o` rule (`clang++ -fobjc-exceptions`, mirroring `host_call.o`); `tl_LDADD += host_gate.o -framework Foundation` | — |

Milestone order (each shippable, each green before the next):

- **M1 — stop the bleeding.** Gate CFI + wrapper + site conversions +
  audit table (§3.5). Policy: every non-OK outcome takes the §9 abort
  fallback (41 §5.2 v1 exactly). Fixtures X1, X2(fallback half), X10.
- **M2 — mode-C translation.** Extraction (§4) + host-domain construction
  (§5.5) + unwinder entry (§6.1) + matching canonicalization (§6.2) +
  ledger (§6.3). Fixtures X2–X6, X8, X11.
- **M3 — mode-A construction.** Guest-memory synthetic per §5.4, gated on
  35's interfaces + X9 size/smart-accessor pins. Fixtures X3, X7(mode-A half).
- **M4 — boundary hook.** `TlBoundaryOutcome` plumbing in nested-invocation
  wrappers (§7.2), behaviour still abort. Fixture X12.

`TL_NO_EXC_TRANSLATE=1` (env, read once at startup) forces the M1 fallback
at any milestone — the debugging kill-switch and the bisect lever when a
translated throw misbehaves on a real corpus binary.

---

## 11. Tests

Fixtures are arm64 guest programs (`tests-src/`, clang
`-target arm64-apple-macosx13.0 -fobjc-exceptions`) plus **test-harness-only
host imports** (x86_64 functions linked into a test build of `tl` that raise
chosen host exceptions — the only honest way to manufacture crossing B on
demand; the @try must not exist in production `tl`). Expected behaviour =
native arm64 golden (recorded on Apple Silicon) modulo §5.3's documented
losses, which fixtures assert explicitly rather than tolerate silently.
41's T1–T12 (pure guest) are prerequisites, not re-run here except as noted.

| ID | Fixture | Must observe |
|---|---|---|
| X1 | Harness import raising host `NSException` through (a) generic tail, (b) `try_msgsend` typed path, (c) `try_msgsend` blind forwarding (`doesNotRecognizeSelector:` on a real host object), (d) each gate (`tl_host_call`, `tl_host_call_fp`) | Wrapper reached in all four (proves gate CFI §3.1, audit §3.5): with `TL_NO_EXC_TRANSLATE=1`, §9 diagnostic + `SIGABRT`, guest `@catch` does **not** run, death is by TL raise not libunwind. |
| X2 | Guest `@try { harness_throws(); } @catch (NSException *e) { print name/reason }` — harness raises `NSInvalidArgumentException`-named exception with a reason | Translated copy caught; correct name/reason printed; identity differs from harness-side object (harness prints its pointer pre-throw; guest prints a different one); exit 0; one `translated` line (§9) with `identity lost`. |
| X3 | Same, with `@catch (CustomExc *)` before `@catch (NSException *)`; harness throws a host `CustomExc` subclass instance | Subclass catch does **not** fire (§5.3 loss, asserted); `NSException` catch does, with `subclass … dropped` in the log. Repeat in mode A (synthetic subclass catch — still no match, plain copy). |
| X4 | `@try { @try { harness_throws(); } @finally { harness_throws_other(); } } @catch (NSException *e) {…}` | Finally runs; replacement (second) exception reaches outer catch (§6.4); first translated object released exactly once (ledger §6.3 balanced at exit). |
| X5 | userInfo propagation: harness throws with `userInfo = {k1: @"v", k2: @42, k3: @YES, k4: NSNull, nested: @{a: @[1,2]}}`; guest catch reads each via `objectForKey:` | All values equal natively-computed expectations in both modes (mode A: via §5.4 accessors); `BOOL` vs `@1` distinction survives (§4 objCType rule). |
| X6 | Hostile userInfo: cyclic mutable dict (dict containing itself), 300-entry dict, 100 KiB string value, non-string key, `NSWindow`-valued entry | No hang/crash; caps fire (`truncated` logged); mode-C dict contains window leaf; mode-A contains `nil` placeholder + placeholder log count ≥1 (§5.3/§5.4); name/reason still translate. |
| X7 | Value semantics around translation: guest catch handler stores `[e name]`, compares `[[e name] isEqualToString:…]`, messages `userInfo` after nested host calls and after a nested guest→host→guest callback; handler rethrows (`@throw;` → 41 §3.4) to an outer catch | Stored name still valid/correct after nesting (ownership §6.3); rethrow delivers the *same translated object* (pointer equality asserted in-guest) to the outer catch. |
| X8 | Churn: loop 10k × {harness_throws under @try} across two guest threads concurrently, distinct names per thread | No cross-thread leakage (each catch sees its own name); ledger `exc-live-translated=0` at exit in both domains; no host-pool drain crash on the secondary thread (§5.5 retain rule). |
| X9 | Mode-A prerequisites (native arm64 reference, not a tl run): measure `NSException` `instanceSize`, `@YES`/`@42` objCType codes, factory behaviour for `nil` name/reason/userInfo | Pins recorded in the fixture; mismatch with §4/§5.4 assumptions fails loudly here, prompting corpus extension (41 §10 discipline) — never silently "fixed" in code. |
| X10 | Harness import throwing host C++ `std::runtime_error`; harness import calling host `abort()` | C++: `TL_HOST_EXC_CXX` → diagnostic with demangled type + `SIGABRT`, guest catch does not run (§8). `abort()`: death by host `abort()` signal, wrapper uninvolved (no outcome line). |
| X11 | Construction-failure injection: `TL_NO_EXC_TRANSLATE=1` run of X2; plus harness mode where `exceptionWithName:` itself throws (nil-name path forced by a corrupt payload stub in a unit harness) | X2 under kill-switch: §9 abort fallback, exact decline-reason string. Unit: clone helper returns `NULL`, §5.1 declines, abort — never a recursive translation attempt (§3.4 depth guard). |
| X12 | Reverse boundary (41 T9/38 T11 shape): guest qsort comparator throws uncaught; guest delegate (agents-app/08 trampoline) throws uncaught | §7.1: inner backtrace in diagnostic, `SIGABRT`, outer guest `@catch` does not fire; caught-depth snapshot restored (asserted in-process before abort via trace counter). |

Negative controls: X1 under a CFI-stripped gate build (must fail as
41 §5.2 describes — documents why M1 is first); X6's cyclic dict under a
depth-cap-disabled debug build is *not* run (cap is not optional).

---

## 12. Risks and open questions

- **Mode-A surface area.** §5.4's synthetic `NSException`/`NSString`/
  `NSDictionary` accessor minimum is a real mini-Foundation surface
  (35's problem to build generally; this spec only pins the crossing's
  minimum). If the corpus's guest catches do more than name/reason/
  userInfo reads (e.g. `callStackReturnAddresses` formatting, localized
  description chains through `NSLocalizedDescriptionKey` *values that are
  format strings*), mode A declines or misbehaves per-accessor — each such
  use is a fixture extension, not a reason to widen §5.4 silently.
- **Class canonicalization scope.** §6.2 canonicalizes `NSException` by name
  because the crossing creates the cross-domain pair. The general
  problem (guest catch type = host class bound flat, thrown object =
  synthetic guest subclass-of-that-class, and vice versa) is 41 §3.5 +
  35 §3.7 territory and will need the same treatment per class the corpus
  actually crosses. Do not generalize §6.2 by analogy without fixtures.
- **`NSException` size/ivar drift.** §5.4(1)'s pin is per deployment
  target; a guest built for an unpinned target declines mode-A translation
  (abort fallback). Annoying, correct, and bounded — the alternative
  (guessing a size) corrupts subclass layout silently.
- **Extraction is messaging.** §4 messages the thrown exception inside
  `@catch`. A hostile/buggy subclass can throw from `-name`/`-reason`/
  `-userInfo` or return non-string types; the nested-try + fallback chain
  bounds this, and X6-class fixtures should grow a throwing-accessor
  exception subclass when the corpus produces one.
- **Double translation (Phase C, §7.2).** Guest→host→guest at nested
  trampolines loses identity twice and can resurrect an outer catch with a
  different object than native would deliver. Product decision for the
  proxy-runtime milestone; v1 forbids by construction (boundary outcome is
  data, and its only consumer aborts).
- **Performance.** One `@try` frame + one snapshot copy per host call.
  Expected noise against 10–50× interpretation (41 §10), but the snapshot
  (`Cpu` ≈ 1 KiB) is the larger term — if profiling bites, restrict
  snapshots to sites whose callee can call back / throw (msgSend family +
  generic tail) and document the residual risk for the rest, per-site in
  the §3.5 audit. Never remove the wrapper to save the snapshot.
- **Autorelease-pool lifetime on guest threads.** Mode-C construction
  retains explicitly (§5.5) because host pools on TL-spawned threads are
  the guest-pool design's problem (agents-app/12 §5), not a safe assumption
  here. If 12 lands composite pools, revisit whether the retain can become
  an autorelease — only with X8 still green.

---

## Appendix — symbol inventory

| Symbol / section | Owner in TL | § |
|---|---|---|
| `.cfi` directives in `tl_host_call` / `tl_host_call_fp` (`src/host_call.s`) | gate assembly (edit) | 3.1 |
| `tl_host_call_guarded`, `tl_host_call_fp_guarded`, `tl_host_outcome_dispose` (`src/host_gate.mm`) | wrapper (shared w/ 38) | 3.2–3.3 |
| `TlHostOutcome`, `TlExcPayload`, `TlExcValue` (`src/host_gate.h`) | payload snapshot | 4 |
| `tl_host_exception_clone` (`src/host_gate.mm`) | mode-C construction | 5.5 |
| `TlCallSite`, `tl_exc_handle_host_objc`, translated-object ledger (`src/exc_translate.c`) | translation policy | 3.4, 5, 6.3 |
| `tl_guest_throw_new` (`src/exc_translate.c`) | stub synthetic throws (crossing D) | 6.5 |
| `tl_guest_throw_at` (41/38 unwinder, `src/objc_exception.c` et al.) | synthetic re-entry | 6.1 |
| `TlBoundaryOutcome` (nested-invocation wrappers) | reverse-boundary hook (v1: abort only) | 7 |
| `TL_NO_EXC_TRANSLATE` (env), `TL_TRACE_IMPORTS` lines/counters | policy kill-switch, diagnostics | 5.1, 9 |
| Host `NSException` / C++ exceptions inside the gate | caught by wrapper; translated (ObjC) or fatal (C++) | 3, 5, 8 |

Cross-references: `agents-app/41-objc-exceptions.md` (primary parent —
unwinder §3, crossings §5, identity §6, diagnostics §7, tests T8/T9 this
spec extends as X1/X12); `agents-next/38-cpp-eh-unwinder.md` (shared
unwinder/LSDA/gate-CFI/wrapper §6.2, CXX policy §8 here);
`agents-next/35-guest-objc-runtime.md` (image modes §3.3, guest tables
§3.2, host crossing §3.7); `agents-app/10-msgsend-bridge.md` (snapshot
§6.5, registries §4.2); `agents-app/08-imp-trampoline.md` (nested
invocation §5); `agents-app/12-autoreleasepool.md`, `42-arc.md`,
`43-weak-refs.md` (pools, provenance, guest release);
`agents-app/13-constant-strings.md` (string shapes);
`agents/10-exceptions.md` (signals ≠ exceptions).
