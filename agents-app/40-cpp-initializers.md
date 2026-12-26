# 40 — C++ static initializers: `__mod_init_func` / `__init_offsets`, `_GLOBAL__sub_I`, `__cxa_atexit`

| | |
|---|---|
| Agent | 40/50 — C++ initializers (app track) |
| Owns | Spec for running a guest image's Mach-O initializer sections in the interpreter before the `LC_MAIN` entry, and for intercepting `__cxa_atexit`/`atexit`/`__cxa_finalize`/`exit` so guest destructor registrations are never handed to the host runtime |
| Inputs | Mapped, slide-adjusted, fixup-applied guest image (loader agent 01/06); section table from the parser (`src/macho.h`); interpreter host-call dispatch (`host_call_dispatch` in `src/tl.c`) |
| Output | Each initializer executed exactly once, in stored order, before `main`; guest `__cxa_atexit` registrations captured in a tl-owned table and drained through the interpreter at guest exit |
| Status | Design only — **nothing here is implemented yet.** `src/tl.c` currently jumps straight from load to the `LC_MAIN` entry and has no atexit handling at all (verified by grep and by running a C++ guest, §5) |

**Decision in one paragraph:** after fixups are applied and protections
restored, tl reads the image's initializer entries from mapped memory —
8-byte function pointers from `__DATA_CONST,__mod_init_func`
(`S_MOD_INIT_FUNC_POINTERS`) or 4-byte image-relative offsets from
`__TEXT,__init_offsets` (`S_INIT_FUNC_OFFSETS`) — and interprets each in
stored order with the existing sentinel-return-address trick
(`cpu.pc = entry; cpu.x[30] = 0; run_interp()`), resetting registers and
stack between entries, then enters `main` exactly as today. In parallel,
`__cxa_atexit`, `atexit`, `__cxa_finalize`, and `exit` are intercepted in
`host_call_dispatch` (same pattern as the existing `pthread_create`
special cases): registrations go into a tl-owned LIFO table keyed by the
guest `__dso_handle` value, and are drained *through the interpreter* at
guest exit. Forwarding `__cxa_atexit` to the host is the one thing that
must never happen: the host would store guest (arm64) code pointers and
call them natively as x86_64 code (§7).

All clang/ld observations below were verified empirically with Apple
clang 17.0.0 (`-target arm64-apple-macos13.0` unless noted) and
`otool`/`llvm-objdump` on small two-TU C++ guests; section-type constants
are from the SDK `<mach-o/loader.h>`.

---

## 1. The two initializer sections

A linked arm64 Mach-O carries its image-initializers in exactly one of
these sections:

| | `__mod_init_func` | `__init_offsets` |
|---|---|---|
| Segment (linked image) | `__DATA_CONST` | `__TEXT` |
| Section type (`flags & 0xff`) | `S_MOD_INIT_FUNC_POINTERS` = `0x9` | `S_INIT_FUNC_OFFSETS` = `0x16` |
| Entry | 8-byte function pointer (`void (*)(void)`) | 4-byte offset from the image base |
| Alignment | 8 (`2^3`) | 4 (`2^2`) |
| Fixups needed | Yes — rebase (classic) or chained-rebase entries point at the init functions | **None** — plain offsets, valid at any slide |
| Emitted by the linker when | Chained fixups are off (old deployment targets, `-Wl,-no_fixup_chains`) | Chained fixups are on (modern default) |

Notes:

- In a **relocatable object** (`.o`) the pointer section lives in
  `__DATA,__mod_init_func` instead of `__DATA_CONST` (no segment split
  has happened yet), with one `VANILLA` relocation per entry. The loader
  therefore matches sections by **sectname + type**, never segname —
  same discipline the parser already uses for `__text`.
- `__init_offsets` entries are offsets from the **image base** (the
  mach header address, i.e. the `__TEXT` segment's preferred `vmaddr`).
  Verified: entries `0x770 0x98c 0x9a4 0xadc` are exactly
  `symbol_addr − 0x100000000` for the four init functions of the test
  guest. In every arm64 executable/dylib layout `__TEXT.vmaddr` *is*
  the image base, so the two anchors coincide in practice (§11).
- The two sections are **mutually exclusive** in linked images: the
  linker rewrites all `__mod_init_func` pointers into `__init_offsets`
  and drops the pointer section (§3). tl policy: if both are non-empty,
  fail the load (exit 126) rather than guess an order or run some
  initializers twice.
- Sibling type `S_MOD_TERM_FUNC_POINTERS` (`0xa`) exists for
  termination functions at unload time. clang's Mach-O backend does
  **not** use it for `__attribute__((destructor))` (§2), and tl never
  unloads images, so tl ignores it in v1 (note its presence in
  `tl-info`-style output later if desired).

## 2. How clang emits them (per translation unit)

Codegen collects everything that must run before `main` for one TU into
`__mod_init_func` entries (in the `.o`), in this priority order
(observed; default priority is 65535, `__attribute__((constructor(P)))`
/ `((destructor(P)))` use `P`; ties keep codegen emission order —
constructor-attribute functions, then the TU's `_GLOBAL__sub_I`, then
destructor registrars):

1. **`__attribute__((constructor(P)))` functions** — the entry points
   **directly at the user function**.
2. **The TU's dynamic globals** — one synthesized function
   `_GLOBAL__sub_I_<tu>` (shown by `nm` as `__GLOBAL__sub_I_a.cpp`: the
   Mach-O leading `_` plus the Itanium-style name) which calls one
   `__cxx_global_var_init[.N]` helper per dynamically-initialized
   global, **in declaration order**. Each helper (in
   `__TEXT,__StaticInit`, *not* `__text` — do not assume the section)
   constructs the object and, if it has a non-trivial destructor,
   registers it:

   ```asm
   ; __cxx_global_var_init for `C g_c;` (from a .o, relocations applied by ld)
   adrp x0, _g_c ; add x0, x0, #off   ; x0 = &g_c
   bl   C::C()                        ; construct
   adrp x0, <GOT slot> ; ldr x0, [x0] ; x0 = &C::~C (via GOT)
   ldr  x1, [sp, #8]                  ; x1 = &g_c (spilled earlier)
   adrp x2, ___dso_handle ; add x2, x2, #off
   bl   __cxa_atexit                  ; __cxa_atexit(~C, &g_c, &__dso_handle)
   ; return value ignored
   ```

   `_GLOBAL__sub_I_<tu>` itself is a trivially small shim
   (`stp x29,x30; mov x29,sp; bl var_init; bl var_init.1; ldp; ret`).
   Globals with constant initializers only (`int g = 7;`) get **no**
   helper and no registration — they are already correct in the file
   image. A TU with no dynamic globals and no constructor attributes
   emits no `_GLOBAL__sub_I` and no section entries at all (a pure-C TU
   linked into a C++ program contributes zero entries).
3. **`__attribute__((destructor(P)))` functions** — clang synthesizes a
   registrar named `__GLOBAL_init_<P>` (default `__GLOBAL_init_65535`,
   shown by `nm` as `___GLOBAL_init_65535`) whose body is
   `__cxa_atexit(user_dtor, NULL, &__dso_handle)`, and puts **the
   registrar** in `__mod_init_func`. The priority in the name is the
   key to the sort: all entries (constructors, destructor registrars,
   `_GLOBAL__sub_I`) are placed sorted by priority, which fixes the
   *registration* order of destructors (and therefore their reverse
   run order at exit). Verified in `prio.o`: declared
   `c300, c100, d200, cdef, G g;`, the `.o` `__mod_init_func` order is
   `c100(100), __GLOBAL_init_200, c300(300), c65535(65535),
   _GLOBAL__sub_I(65535)`.

Two further clang patterns matter because they register destructors
**during main**, not during load:

- **Function-local statics** (`static C local;` inside a function) are
  guarded inline: a guard variable (`__ZGV…`), fast-path load/test,
  slow path calls `__cxa_guard_acquire` → construct →
  `__cxa_atexit(~C, &local, &__dso_handle)` → `__cxa_guard_release`.
  So the atexit table (§7) must live for the whole run, and guard calls
  must work during the main phase too.
- **`thread_local` globals are not initializers at all.** clang emits
  `___tls_init` + a `$tlv$init` guard, invoked lazily on first touch
  through the TLV machinery; the destructor (if any) is registered with
  `__cxa_thread_atexit`. A TU whose only globals are `thread_local`
  has **no** `__mod_init_func` section (verified in `tls.o`). TLS is
  out of scope for tl v1 (see README) — §7.4 notes the required
  behavior for `__cxa_thread_atexit` until then.

## 3. How the linker emits them (linked image)

- `ld64`/ld-prime **concatenates** the per-object `__mod_init_func`
  sections in input (link) order — the de facto cross-TU order is link
  order, not alphabetical and not declaration order across files.
  Verified: linking `a.cpp b.cpp` yields init order
  `early_ctor, _GLOBAL__sub_I_a.cpp, ___GLOBAL_init_65535,
  _GLOBAL__sub_I_b.cpp`.
- With chained fixups enabled (modern default), the linker rewrites
  every entry to a 4-byte image-relative offset in
  `__TEXT,__init_offsets` and **removes** `__mod_init_func`. (Rationale,
  inferred: offsets need no fixups, so `__DATA_CONST` stays free of
  per-image pointer fixups and fully shareable.) With chained fixups
  disabled — `-target …-macos10.9` or `-Wl,-no_fixup_chains` (both
  verified) — the linked image keeps `__DATA_CONST,__mod_init_func`
  with classic rebase pointer entries (preferred vmaddrs in the file;
  the rebase stream adds the slide).
- Dylibs get the same treatment (`__init_offsets` present in a
  `-dynamiclib` test link; offsets relative to the dylib's own base).
  tl v1 does not map guest dylibs at all, so only the main executable's
  sections are ever run by tl (§4).
- `__dso_handle` (undefined `___dso_handle` in `.o`s) is bound by the
  linker to **`&__mh_execute_header`** in an executable — verified in
  linked code: the `x2` argument to `__cxa_atexit` is the image base
  address. It is an **identity token only**: its *value* is never read
  by libc++abi, only compared for equality by `__cxa_finalize`. tl must
  store it opaquely and never dereference the guest's `__dso_handle`.

## 4. What dyld does (the semantics tl must mimic)

On a real system, after an image's fixups are applied and before its
entry point runs, dyld runs the image's initializers. From `man dyld`
(`DYLD_PRINT_INITIALIZERS`): *"Initializers run by dyld include
constructors for C++ statically allocated objects, functions marked
with `__attribute__((constructor))`, and -init functions."* The order
contract:

- **Across images:** dependency order (dependencies first).
- **Within an image:** stored section order, top to bottom.
- **For the main executable:** all of the above completes **before**
  the `LC_MAIN` entry is called. On modern arm64 the `LC_MAIN` entry
  *is* `_main` (verified: `entryoff` == `_main` address; dyld passes
  `argc/argv/envp/apple` in `x0–x3` and on the stack — which is exactly
  the register setup tl's `run_mode` already synthesizes). So for tl,
  "before main" is literal: run the section, then `cpu.pc = g_entry_pref`
  as today.
- **Hosts' own images are not tl's problem:** guest code calls the
  *host's* x86_64 libSystem/libc++abi through tl's import resolution.
  Those libraries' initializers already ran inside the host process
  (when the host dyld loaded them long before tl started). tl must
  never attempt to run guest-dylib initializers — tl v1 does not even
  map guest dylibs — and must not re-run section entries for any other
  reason. An initializer runs **exactly once**, from tl, in `run_mode`
  only — never in `info`/`imports` modes.

## 5. Current tl behavior (baseline, observed)

`src/tl.c` today: `load_file` collects `g_sections[]` but only uses a
`__text` fallback; `run_mode` maps, applies fixups, builds the guest
stack, sets `cpu.pc = g_entry_pref` (`LC_MAIN` entry) with `x30 = 0`,
and calls `run_interp()`. There is no reference to `__mod_init_func`,
`__init_offsets`, `_GLOBAL__sub_I`, or `__cxa_atexit` anywhere in
`tl.c` (grep: no matches).

Observed consequences (running the §2/§3 two-TU guest under the current
`tl-run`):

```
main g_c.v=0 g_plain=7        ← expected 42; no ctor output at all
tl-run: guest memory fault …  ← crash (exit 139) in main, in the
                                function-local-static / atexit sequence
```

A pure-C guest (no initializer sections) runs and exits 0 — the change
below is a no-op for it. Two latent hazards are already visible in
`TL_TRACE_IMPORTS=1` output: `___cxa_atexit` and `_atexit` resolve to
host functions and are forwarded generically, so **guest code pointers
are already being stored in the host's atexit registry** (they would be
called natively as x86_64 code at host exit). §7 fixes that.

## 6. Design: running the initializers in the interpreter

### 6.1 Where it goes in `run_mode` (`src/tl.c`)

After (in order): segments mapped (`map_guest`), **all fixups applied**
(chained + bind streams + indirect fallback), protections restored to
`initprot`, and the guest stack built (initializers need a stack).
Immediately before the final
`memset(&cpu,0,…); cpu.pc = g_entry_pref; …` entry setup. This ordering
is load-bearing:

- *Before fixups* — init entries are packed chained pointers or
  pre-slide vmaddrs, and the GOT stubs the init functions call through
  still point at the lazy binder. Garbage.
- *From the file bytes* — same problem. Entries are **always read from
  mapped memory** with `rd_mem` at the slid section address.
- *Called natively* — init functions are arm64 guest code living in
  guest memory, which is in-process host memory; a native call would
  execute arm64 bytes as x86_64. They must be interpreted, like every
  other guest function.

### 6.2 Collecting entries

In `load_file`, alongside the existing `g_sections[]` collection, record
the (at most one of each) sections whose `flags & SECTION_TYPE` is
`S_MOD_INIT_FUNC_POINTERS` (`__mod_init_func`) or
`S_INIT_FUNC_OFFSETS` (`__init_offsets`) — match on sectname *and*
type, not segname (§1). After `map_guest` the runtime section address
is `sect->addr + g_slide` (same adjustment `apply_indirect_fallback`
already applies per slot). After fixups, decode:

```c
if (both sections non-empty) fatal "both __init_offsets and __mod_init_func";
else if (init_offsets present)
    for (i = 0; i < size/4; i++) {
        uint32_t off = rd_mem(addr + 4*i, 4);
        target = g_image_actual + off;   // slid image base
        validate(target in guest __TEXT region);   // else fatal 126
    }
else if (mod_init_func present)
    for (i = 0; i < size/8; i++) {
        target = strip_pac(rd_mem(addr + 8*i, 8));
        if (target == 0) { trace("skipping null mod_init_func slot"); continue; }
        validate(target in guest __TEXT region);   // else fatal 126
    }
```

`g_image_actual` is tl's slid base of the lowest mapped segment (the
mach header / `__TEXT` base), matching the §1 anchor. Validation
failures name the section, index, and value, and exit 126 — the
project's fail-loudly convention. (Reading `__init_offsets` entries as
8-byte pointers is the classic bug here: offsets are small integers,
so `pc` becomes ~0 and `run_interp` returns immediately as if the
initializer had `ret`'d. The per-section decode above prevents it.)

### 6.3 Executing entries

Reuse the pattern `guest_thread_entry` and the main entry already use —
sentinel return address `x30 = 0` terminates `run_interp` at the
function's `ret`:

```c
for each entry:
    int saved_rc;
    memset(&cpu, 0, sizeof(cpu));        // registers only; guest MEMORY
                                         // (constructed globals) persists
    cpu.sp = sp0;                        // top of the guest stack
    cpu.pc = entry;
    cpu.x[30] = 0;                       // ret → pc=0 → run_interp returns
    if (TL_TRACE_IMPORTS) trace entry + symbol name if resolvable;
    saved_rc = run_interp();
    if (saved_rc == 126 || saved_rc == 139) return saved_rc;  // fatal path
    /* x0 is meaningless: init funcs return void */
```

Then fall through to today's entry setup (`x0=argc, x1=argv, x2=envp,
x3=apple, x29=x30=0, pc=g_entry_pref`) and the real `run_interp()`.

Details:

- **Reset between entries.** Well-behaved init functions balance the
  stack and preserve callee-saved registers, but forcing
  `sp = sp0` (and zeroing) between entries makes a sloppy or
  hand-written init unable to poison the next one or `main`. Guest
  *memory* is never reset — constructed globals are the whole point.
- **Host calls work inside init functions** with no extra machinery:
  `run_interp` checks `import_name_for_pc(cpu.pc)` at the top of every
  iteration, so `_GLOBAL__sub_I` calling `printf` or `__cxa_atexit`
  through GOT stubs dispatches exactly as it will in `main` — except
  that `__cxa_atexit` is intercepted per §7, which is precisely what
  makes the init phase safe.
- **Step budget.** `run_interp`'s step counter is a local, so
  `TL_MAX_STEPS` currently resets per call — with initializers it
  would silently become *per-phase*. Hoist the counter to file scope
  (cumulative across init + main phases) when implementing; one-line
  change, documented here so it isn't forgotten.
- **Faults** inside an init function go through the existing
  `rd_mem`/`wr_mem` SIGSEGV→`exit(139)` path or return 126 — same as
  in `main`. There is no guest `setjmp` target to unwind to yet.
- **An init function that calls `exit()`** ends the process via the
  §7 exit intercept (draining whatever was registered so far) — which
  matches real semantics (dyld/libc run handlers registered up to that
  point) and needs no special case here.
- **Exceptions thrown from a constructor** (`__cxa_throw` forwarded to
  the host) cannot unwind through interpreted frames; tl has no guest
  EH yet (agent 10). Documented limitation: a throwing static init is
  fatal in practice, same as a throwing `main` today.

### 6.4 Entry-point shapes

Running the section unconditionally once, before whatever `LC_MAIN` /
`LC_UNIXTHREAD` resolved to, is dyld-faithful for all three shapes tl
supports: default-linked (`LC_MAIN` → `_main`, register ABI),
nostdlib (`LC_MAIN` → user `_main`/`_start`), and `LC_UNIXTHREAD`
nostdlib guests (dyld ran inits before the thread-state PC too). A
hand-written guest `_start` that *itself* calls its `_GLOBAL__sub_I`
would double-run — but that is nonstandard guest code; dyld never
worked that way either.

## 7. `__cxa_atexit` and friends: the host-interaction hazard

### 7.1 The ABI

Itanium ABI (implemented by libc++abi in host libSystem):

```c
int  __cxa_atexit(void (*func)(void *), void *arg, void *dso_handle); // 0 = ok
void __cxa_finalize(void *dso_handle);   // run+drop all entries for dso (NULL = all)
int  atexit(void (*func)(void));          // C library; same registry on Darwin
void exit(int status);                    // runs handlers, flushes, terminates
```

clang's call sites (§2) pass `func` = guest destructor address,
`arg` = guest object address (or `NULL` for attribute destructors),
`dso_handle` = slid image base (§3). Return value is ignored at those
sites, but `__cxa_atexit` must still return 0 to be ABI-correct for
other callers.

### 7.2 Why forwarding to the host is broken

If tl resolves `___cxa_atexit` to the host function and marshals
`x0..x2` generically (what happens today), three failures follow:

1. The host registry stores a **guest arm64 code pointer**. Because
   guest memory is mapped in-process, the stored pointer is a real
   host-process address pointing at arm64 bytes. At host process exit
   (or a host `__cxa_finalize`, or host `exit()`), the host calls it
   **natively** — decoding arm64 instructions as x86_64. No clean
   fault; garbage execution or a crash in host teardown, with the
   actual bug hidden far from the cause.
2. Guest `exit()` forwarded to host `exit()` runs that same poisoned
   registry mid-program, and never returns to the interpreter.
3. Guest `__cxa_finalize(dso)` forwarded to the host would run guest
   destructors natively on demand — same crash, earlier.

Note the contrast with `__cxa_guard_acquire/release/abort`: those
operate on a guest guard variable passed by pointer,
store **no code pointers**, and their guard-variable layout (one
64-bit word, low byte = initialized) is identical in host libc++abi —
forwarding them is sound in principle (they are how function-local
statics will work; the §5 crash in that path is a separate bug to
diagnose under test, not a reason to intercept guards).

### 7.3 Design: tl-owned registry, drained through the interpreter

Intercept by name in `host_call_dispatch`, before the generic
forwarding tail (exactly like the `pthread_create` cases):

```c
typedef struct { uint64_t fn, arg, dso; } CxaEnt;   // dso==0 ⇔ atexit()
static CxaEnt g_cxa[4096]; static int g_ncxa;       // LIFO stack
static pthread_mutex_t g_cxa_lock = …;              // guest threads may register
```

- **`__cxa_atexit(fn,arg,dso)`**: push `{fn,arg,dso}`; `cpu.x[0]=0`;
  `pc = LR`. Table full → return 1 (and trace once).
- **`atexit(fn)`**: push `{fn, 0, 0}`; return 0. One unified LIFO list
  for both registration kinds preserves their relative order, which is
  what real libSystem does (its `atexit` feeds the same registry) and
  what programs observably depend on.
- **`__cxa_finalize(dso)`**: drain matching entries (all of them if
  `dso==0`, else those with `entry.dso==dso`, preserving the relative
  order of the survivors); return void (`x0=0` harmless).
- **`exit(status)`**: drain **all** entries, then call host
  `exit(status)`. Rationale for the second step: guest `printf` output
  sits in *host* `FILE` buffers (host calls), so the host's normal
  exit path is still wanted to flush them — and it is now safe because
  the host registry contains no guest pointers (only the host's own
  legitimate handlers remain). Handlers run *before* the flush, so a
  destructor that prints still gets its output flushed. A re-entry
  guard (`g_draining`): `exit()` called from inside a draining handler
  must not re-drain — just host-`exit(status)` (real-world behavior
  here is undefined anyway; POSIX leaves exit-during-atexit
  unspecified).
- **`_exit`/`_Exit`/`abort`**: forward to the host **without**
  draining — that is their defining semantics.
- **Normal `main` return:** in `run_mode`, after the final
  `run_interp()` returns, drain all entries, then return the guest
  exit code from host `main` (host C runtime flushes stdio and runs
  host handlers — clean, per above). This replaces the guest crt1
  `exit(main_ret)` step that tl's direct-`_main` entry bypasses.
- **Raw `svc #0x80` SYS_exit** (`svc_emulate`): a raw syscall is
  kernel-level `_exit` semantics (no libc handlers, no flush) — if
  anything, today's call to libc `exit()` there is the anomaly.
  Recommend switching it to host `_exit()` when implementing this
  agent (nostdlib guests using raw `write` are unaffected; check the
  existing svc tests).

**Draining** (`run_guest_cxa(filter)`), one entry at a time:

```c
while ((e = pop_matching_LIFO(filter)) != NULL) {
    Cpu save = cpu;                       // whole ~0.5 KiB thread-local state
    memset(&cpu, 0, sizeof(cpu));
    cpu.pc = strip_pac(e->fn);
    cpu.x[0] = e->arg;                    // the ONLY argument
    cpu.sp = sp0;                         // fresh stack head (saved at run_mode start)
    cpu.x[29] = cpu.x[30] = 0;            // ret → pc=0 → run_interp returns
    run_interp();
    cpu = save;                           // (result x0 discarded)
}
```

Details: entries registered *during* draining (a destructor with its
own function-local static, say) are appended and picked up by the loop
while the table is non-empty. `cpu.sp = sp0` (the initial guest stack
top recorded in `run_mode`) gives every handler a full, clean guest
stack regardless of how deep the `exit()` call site was. Registration
from guest threads is mutex-protected; draining happens only on the
main-thread exit paths above (thread-exit draining of
`__cxa_thread_atexit` entries is deferred with TLS, §7.4).

### 7.4 Deferred, with required interim behavior

- **`__cxa_thread_atexit(fn,arg,dso)`** (thread_local destructors):
  storing these in the host is the §7.2 crash; storing them in the
  table above but never running them is a leak, not a crash. Interim:
  intercept, trace once under `TL_TRACE_IMPORTS`
  (`__cxa_thread_atexit ignored (TLS unsupported)`), return 0, store
  nothing. Replace with per-thread draining when TLS lands.
- **`on_exit(fn,status,arg)`** (BSD libc): the callback signature
  differs (`fn(status, arg)`), so it does not fit the table without a
  kind flag. v1: fail loudly (126, "on_exit unsupported") rather than
  silently storing a wrong-signature pointer anywhere. Rare in
  practice; revisit if a fixture needs it.

## 8. Timeline: real dyld vs tl (after this agent)

| Step | Real arm64 macOS | tl with §6+§7 |
|---|---|---|
| Map image, apply fixups | dyld/kernel | `map_guest` + chained/bind application |
| Run dependency inits | dyld, topo order | host's own (already done in host process); guest dylibs not mapped |
| Run this image's inits | dyld, section order | **`run_mode`: interpret each entry, §6.3** |
| Enter entry | `LC_MAIN` (`_main`, regs+stack) | today’s setup, unchanged |
| `__cxa_atexit` during run | libc++abi registry (guest) | **tl table, §7.3** |
| `main` returns / `exit()` | libc: handlers LIFO, flush, `__cxa_finalize` | **tl drains table via interpreter, then host exit/return** |

## 9. Implementation checklist (`src/tl.c` only)

1. `load_file`: record init-section descriptors (`addr`, `size`, type)
   matching `__mod_init_func`/`S_MOD_INIT_FUNC_POINTERS` and
   `__init_offsets`/`S_INIT_FUNC_OFFSETS`.
2. `run_mode` (after protections restored + stack built, before entry
   setup): decode + validate entries per §6.2 (both-nonempty → 126;
   bad target → 126 with index/value).
3. Execute entries per §6.3 (`memset` CPU, `sp=sp0`, `x30=0`,
   `run_interp()`); propagate 126/139; hoist the step counter to file
   scope so `TL_MAX_STEPS` is cumulative.
4. `host_call_dispatch`: intercept `__cxa_atexit`, `atexit`,
   `__cxa_finalize`, `exit`, `__cxa_thread_atexit` (stub+trace),
   `on_exit` (fatal) per §7.3/§7.4 — before all generic forwarding.
5. `run_mode` epilogue: drain registry before returning the guest exit
   code; record `sp0` for handler stacks. Switch `svc_emulate`
   SYS_exit to `_exit()` (verify svc tests still pass).
6. Tracing: one `TL_TRACE_IMPORTS` line per initializer
   (`init[i] <symname?> @<addr>`; symbol name via symtab value match
   against `target − g_slide` when available) and per registration/drain
   event. Optional nicety: `info` mode prints the init count — the
   section data is already parsed there.

## 10. Tests to add (`tests-src/`, driven by `make test`)

Use guests whose destructors print *distinct tags* (a shared
`printf("C-dtor")` makes LIFO order unverifiable). Expected orders
below were derived from the §2 registration rules and cross-checked
against the reference binaries' section contents:

| Guest | Checks | Expected stdout order |
|---|---|---|
| `cpp_globals.cpp` (two TUs: dynamic global + plain global + `__attribute__((constructor))` + `__attribute__((destructor))` in TU-a; dynamic global in TU-b; function-local static first touched in `main`; `atexit` registered in `main`) | cross-TU order, `v==42` in main, full LIFO drain incl. lambda | `attr-ctor`, TU-a ctors (incl. static), TU-b ctor, `main … v=42`, `main done`, **local-static dtor, atexit lambda, TU-b dtor, attr-dtor, TU-a static dtor, TU-a global dtor** |
| `cpp_prio.cpp` (`constructor(100/300)`, `destructor(200)`, default-priority ctor, one global) | clang priority order; registrar-before-`_GLOBAL__sub_I` | `c100`, `c300`, `cdef`, `G-ctor`, `main`; exit: `G-dtor`, `d200` |
| same guests linked `-Wl,-no_fixup_chains` (or `-target …-macos10.9`) | `__mod_init_func` pointer path (vs `__init_offsets`) | identical output |
| `cpp_exit.cpp` (`printf` then `exit(7)` from `main`, with a registered global dtor) | `exit` intercept: drain + flush | dtor output present, exit code 7, buffered `printf` not lost |
| existing pure-C guests (`hello`, `fib`, `args`, `malloc_test`) | no-section regression | unchanged output/exit codes |
| existing nostdlib svc guest | SYS_exit `_exit` switch | unchanged output/exit codes |

Oracle: on an Apple Silicon dev machine these guests also run
natively — `DYLD_PRINT_INITIALIZERS=1 ./guest` prints dyld's own init
order for diffing (§4). On the x86_64 host, the expected strings above
are the oracle.

## 11. Risks and open questions

- **`__init_offsets` anchor.** Entries are offsets from the image base
  (verified against symbols on exe and dylib links, where
  `__TEXT.vmaddr` == image base). If a pathological image had
  `__TEXT` displaced from the base, tl's `g_image_actual` anchor could
  differ from dyld's. Mitigation is already in §6.2: every computed
  target is validated to lie in guest `__TEXT`; a wrong anchor fails
  loudly instead of jumping into data. Worth one fixture with a
  nonstandard layout if such a binary ever appears in the corpus.
- **Both sections present.** Assumed impossible (the linker emits
  exactly one). tl fails the load (§6.2) rather than guess whether
  dyld would prefer offsets, pointers, or both. If a real-world
  binary ever trips this, check its behavior under
  `DYLD_PRINT_INITIALIZERS` on Apple Silicon and revisit.
- **arm64e authenticated init pointers.** Under chained arm64e
  formats, `__mod_init_func` entries can arrive as authenticated
  pointers; tl's `apply_chained` already writes unauthenticated values
  for those entries (host-side strip), and §6.2 additionally runs
  `strip_pac` on every target. `__init_offsets` entries are plain
  offsets and unaffected. (Full PAC semantics remain agent 15's scope;
  initializers just need the §6.2 in-region check to pass on the
  stripped value.)
- **Priority re-sorting is the guest's business, not tl's.** tl runs
  the linked section verbatim; it must never sort (§2 shows sorting
  already happened in clang's `.o` emission and ld concatenation).
- **Throwing constructors / `std::terminate`** during init: fatal
  under tl until guest EH exists (agent 10). No initializer-specific
  handling is proposed.
- **`__cxa_finalize` called by guest libc++abi code** (if guest
  libc++abi itself is ever interpreted rather than host-substituted):
  the §7.3 intercept already gives it correct guest-local semantics.
