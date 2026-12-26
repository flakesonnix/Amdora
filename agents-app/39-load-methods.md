# 39 — Load methods & pre-main initializers (`LC_ROUTINES_64`, `__mod_init_func` / `__init_offsets`, ObjC `+load`, C++ statics)

| | |
|---|---|
| Agent | 39/50 — Load methods / initializers |
| Owns | Collecting every per-image initializer dyld would run before `main`, and running them **pre-main by interpreting each guest function pointer** through the existing `run_interp()` loop |
| Inputs | `src/macho.h` parser (`tl_macho_image_t`, segments/sections); `src/tl.c` globals already collected today: `g_sections[]`, `g_segs[]`, `g_slide`, `g_image_pref_base`, `g_image_actual`, `g_entry_pref`; fixup phase (`apply_chained` / `apply_bind_stream` / `apply_indirect_fallback`) |
| Outputs | Snapshotted, validated initializer target list per image, executed in dyld order immediately before the `LC_MAIN` entry; `TL_TRACE_INITS` log; a diagnostics path for ObjC `+load` until the guest-runtime emulation (agent 17 §6.2) exists |
| Status | **Not implemented.** `run_mode()` in `src/tl.c` maps, fixes up, builds the guest stack, sets `cpu.pc = g_entry_pref` (`LC_MAIN`) and interprets — no initializer ever runs. Verified 2026-12-26 with a fixture (below) that prints `main gx=0` instead of running its constructors |

**Decision in one paragraph:** support the three dyld initializer sources
exactly as dyld's `MachOAnalyzer::forEachInitializer` enumerates them —
(1) the single `LC_ROUTINES_64` `init_address`, (2) the
`S_MOD_INIT_FUNC_POINTERS` (`__mod_init_func`) pointer array, (3) the
`S_INIT_FUNC_OFFSETS` (`__init_offsets`) offset array — snapshotted
**after fixups are applied** (only then do `__mod_init_func` slots hold
real runtime pointers), validated to land in an executable guest segment
(or a known host import), and executed by re-entering the existing
interpreter loop once per target with the same register/stack setup
`run_mode` already uses for `_main`, and `x30 = 0` as the return sentinel.
C++ static initializers and C `__attribute__((constructor))` functions need
no special handling: clang folds each TU's statics into one wrapper
function whose pointer is a single entry in (2)/(3), and interpreting the
wrapper runs them in TU order. Objective-C `+load` is **not** in those
arrays at all — it is scheduled by libobjc from the non-lazy class/category
lists and called before the C/C++ initializers of the same image; in tl it
must wait for (or be driven by) the future guest-side ObjC runtime
emulation, with a loud diagnostic until then. One companion change is
load-bearing once C++ wrappers run: intercept guest `__cxa_atexit` /
`atexit` registrations in `host_call_dispatch` instead of forwarding them
to the host, because the host would store a *guest* function pointer and
call it natively at host exit.

---

## 1. Terminology: there is no `LC_INIT_FUNCTION`

No load command literally named `LC_INIT_FUNCTION` exists in
`<mach-o/loader.h>` (checked against the macOS SDK on the build host;
commands run `LC_SEGMENT_64 0x19` … `LC_TARGET_TRIPLE 0x39`). The
single-initializer load command the name usually refers to is:

| Command | Value | Struct | Relevant field |
|---|---|---|---|
| `LC_ROUTINES` | `0x11` | `routines_command` (32-bit) | `init_address` (u32) |
| `LC_ROUTINES_64` | `0x1a` | `routines_command_64` (72 B) | `init_address` (u64, **preferred vmaddr**), `init_module`, reserved |

Emitted by `ld -init <symbol>`; the header comment in the SDK says it
"gets called before any module initialization routines (used for C++
static constructors) in the library" — and dyld's
`MachOAnalyzer::forEachInitializer` implements exactly that ("if dylib
linked with -init linker option, that initializer is first"). For arm64
only `LC_ROUTINES_64` matters; treat a stray 32-bit `LC_ROUTINES` as a
load error. (Modern `ld` on this host silently emits no
`LC_ROUTINES_64` even with `-init` for executables/dylibs tested — the
command is legacy-but-live in dyld, so parse it, never synthesise it.)

The other two sources are **sections**, identified by section *type*
(`flags & SECTION_TYPE`), not by name alone:

| Source | Final linked section | Section type | Entry format |
|---|---|---|---|
| `__mod_init_func` | `__DATA_CONST,__mod_init_func` (modern split), `__DATA,__mod_init_func` (older single-`__DATA` images); in a `.o`: `__DATA,__mod_init_func` with relocations | `S_MOD_INIT_FUNC_POINTERS = 0x9` | array of 8-byte **absolute pointers** (preferred at file level; runtime after fixups) |
| `__init_offsets` | `__TEXT,__init_offsets` | `S_INIT_FUNC_OFFSETS = 0x16` | array of 4-byte **offsets from the image preferred base** (mach-header/`__TEXT` vmaddr); slide-invariant, no fixup needed |
| (termination, for completeness) `__mod_term_func` | `__DATA_CONST,__mod_term_func` | `S_MOD_TERM_FUNC_POINTERS = 0xa` | array of pointers; dyld *registers* these with `__cxa_atexit` instead of calling them at load (see §5.6) |

Which form a given binary carries is the linker's choice, not ours.
With the host's current `ld` (ld-1167.5) the *same* C++ source linked for
`arm64-apple-macosx11.0` produced `__DATA_CONST,__mod_init_func` (a
24-byte array of 0x100000xxx pointers) and for `macosx12.0`+ produced
`__TEXT,__init_offsets` (`flags 0x16`, 12 bytes). Apple `ld64` gained an
"inits" pass that rewrites the pointer array into the offset array (it
can live read-only in `__TEXT` and needs no chained-fixup entries);
dyld runs whichever forms are present, in type order (§3), and a binary
never needs both. **Loader rule: support both unconditionally; never
branch on build version.**

## 2. Where each initializer kind lives

### 2.1 C constructors and C++ static initializers — the `__mod_init_func` / `__init_offsets` arrays

`__attribute__((constructor))` functions, and the per-TU C++ wrapper
(below), each contribute **exactly one entry** to the array. The array
itself is the queue; the functions live in `__TEXT,__text` like any code.

Verified fixture (host clang 17, `arm64-apple-macosx13.0`): a TU with
`constructor`, `constructor(101)`, a global `struct S gs;` and a
dynamically-initialised `int gx` linked to **three** `__init_offsets`
entries — `0x564`, `0x548`, `0x6cc` — which resolve to
`__ZL9c_ctor101v`, `__ZL6c_ctorv`, and `__GLOBAL__sub_I_t.cpp`. Note the
ordering facts this one fixture proves:

- **Priority constructors sort first.** `constructor(101)` precedes the
  unprioritised `constructor`, which precedes the C++ wrapper. Clang
  encodes priority at codegen (`_GLOBAL_init_<priority>` wrappers,
  default priority 65535); the linker preserves per-TU order in the
  array. The loader must not re-sort — section order is authoritative.
- **One entry per TU for all its C++ statics.** The wrapper
  `__GLOBAL__sub_I_<file>` (in `__TEXT,__text`; in `.o` files the
  instantiating functions are in `__TEXT,__StaticInit` with one array
  entry in the `.o`'s `__DATA,__mod_init_func`) calls, in declaration
  order, one `__cxx_global_var_init` (or `.2`, `.3`, …) per dynamically
  initialised global, registers each destructor via
  `___cxa_atexit(dtor, &obj, __dso_handle)`, and returns. Our loader
  treats the wrapper as one opaque target — interpreting it executes the
  whole TU's initialisation in the right order. **Do not try to
  decompose `__cxx_global_var_init.*` functions into separate entries.**
- Object-file `__mod_init_func` entries carry ordinary relocations;
  linked-image entries are plain data (pointer array, or offset array
  with no relocations at all).

What is *not* in the array:

- **Function-local statics** (Meyers singletons): initialised lazily on
  first use through `__cxa_guard_acquire`/`__cxa_guard_release` — runs
  whenever guest code first touches them, which the interpreter gets
  for free once the guard variable (ordinary guest memory, operated on
  by the host's libc++abi through the guest pointer — byte-compatible
  because guest segments are mapped into this process) works.
- **Thread-local initialisation**: `S_THREAD_LOCAL_INIT_FUNCTION_POINTERS
  (0x15)` sections run per-thread on first TLS access, not pre-main.
  Out of scope here; tl has no guest TLS yet.
- **`__attribute__((destructor))`**: modern clang does *not* emit
  `__mod_term_func` for it — it wraps registration in the TU wrapper
  (`__GLOBAL_init_65535` calling `__cxa_atexit`) exactly like a C++
  destructor. `__mod_term_func` sections in old images are handled by
  the registration path in §7, not by calling at load.

### 2.2 Objective-C `+load` — not in any init array

`+load` IMPs are ordinary `__TEXT,__text` functions (fixture symbols
`+[Base load]`, `+[Sub load]`, `+[Base(Cat) load]`), referenced from
method lists (`__TEXT,__objc_methlist`, names/types in
`__TEXT,__objc_methname` / `__objc_methtype`). The Mach-O-side data that
drives scheduling is (modern split-segment layout; older images put the
`__objc_data` structures in `__DATA`):

| Section | Contents | Role in `+load` |
|---|---|---|
| `__DATA_CONST,__objc_imageinfo` | image flags word | `hasObjC()` test dyld uses |
| `__DATA_CONST,__objc_classlist` | pointer per class | all classes; libobjc `map_images` registers these |
| `__DATA_CONST,__objc_catlist` | pointer per category | all categories; attached to parent classes |
| `__DATA_CONST,__objc_nlclslist` | pointer per **non-lazy** class | classes libobjc schedules for `+load` at image load |
| `__DATA_CONST,__objc_nlcatlist` | pointer per **non-lazy** category | categories scheduled likewise |
| `__DATA,__objc_data` (+ `__objc_const` class_ro in `__DATA`/`__DATA_CONST`) | class/metaclass structs → `class_ro_t` → method lists | `+load` IMP found in the **metaclass** base method list (last list) for a class, in the category's `classMethods` for a category |

`hasLoadMethods` is literally "`__objc_nlclslist` or `__objc_nlcatlist`
is non-empty". Class structs are *pointers in these lists*, resolved by
fixups like any other data — but the pointers only become meaningful to a
runtime that has realised the classes, which is why §6 gates `+load` on
the guest-runtime emulation rather than on raw section walking here.

## 3. Order — the complete pre-main timeline

### 3.1 Across images (dependencies first)

dyld initialises the image graph **bottom-up**
(`Loader::runInitializersBottomUpPlusUpwardLinks`): depth-first
post-order over `LC_LOAD_*_DYLIB` dependencies, each image visited once
(`beginInitializers` marks it), upward-linked (`LC_LOAD_UPWARD_DYLIB`)
images deferred to a second pass. Every dependency's initializers —
ObjC and C/C++ — complete before any initializer of an image that links
to it. This matches Apple's documented `+load` order ("all initializers
in any framework you link to" first, "frameworks that link to you" last).

tl today loads exactly **one** guest image and binds its imports flat
against the host's x86_64 libSystem, whose own initializers already ran
natively when the host process started. So for v1 the cross-image rule
collapses to "the single guest image, after host libSystem/libobjc are
live" — never interpret a host dylib's `__mod_init_func`. If/when guest
dylibs become guest images, insert the post-order walk here; the
per-image machinery in §3.2 is unchanged.

### 3.2 Within one image (dyld, per image)

```text
for image in bottom-up dependency order:
    dyld: notifyObjCInit(image)          # libobjc: register classes,
                                         # then schedule + call +load (§4)
    dyld: runInitializers(image):        # MachOAnalyzer::forEachInitializer
        1. LC_ROUTINES(_64) init_address     (if present; "-init first")
        2. each S_MOD_INIT_FUNC_POINTERS section, in section order,
           entries in array order
        3. each S_INIT_FUNC_OFFSETS section, in section order,
           entries in array order
        # then, historically: register S_MOD_TERM_FUNC_POINTERS
        # entries via __cxa_atexit (arm64e: skipped entirely)
jump to LC_MAIN entry (_main)            # executables only, after ALL images
```

Two consequences worth stating plainly:

- **ObjC `+load` runs before that image's C/C++ initializers** — dyld's
  comment is explicit: "tell objc to run any +load methods in this image
  (done before C++ initializers)". The popular summary "C++ ctors run
  before `+load`" is wrong for the same image; it is true only across
  images in the sense that a *dependency's* C++ ctors already ran during
  its own turn. Apple docs for `NSObject.load` state the per-image order
  as: linked frameworks' initializers → this image's `+load` → this
  image's C++ statics/constructors → dependents' initializers.
- The three C-side sources run as **separate passes by type**, not
  interleaved by section address. In practice an image carries only one
  of (2)/(3), but preserve the pass order anyway — it is what dyld does,
  and it costs nothing.

### 3.3 Within `__mod_init_func` / `__init_offsets`

Array order, which is link order: input objects in link-command order
(archives in extraction order), each object's entries in the order
clang emitted them (priority constructors first within a TU, §2.1;
C++ wrapper last in the fixture TU). Within a TU, C++ global
initialisation order is definition order (standard-mandated); across
TUs it is unspecified by the language and fixed by link order — binaries
that secretly depend on cross-TU order exist, and following the array is
the only faithful choice (it is also what makes the fixture's
`gx = 42` assignment land before `_main` reads it).

### 3.4 Within ObjC `+load` (§4) and C++ wrappers (§2.1)

Covered in their sections; neither reorders anything from §3.2 — both
are *invoked by* the step that owns them.

## 4. ObjC `+load` scheduling (objc4 semantics, for the runtime-emulation phase)

If a guest-side libobjc emulation exists (agent 17 §6.2), the loader's
job at this point is a single trigger — `runtime_emul_image_loaded(mh)` —
and the runtime does the rest, mirroring `map_images` → `load_images` →
`prepare_load_methods` → `call_load_methods`:

1. **Register** all classes/categories from `__objc_classlist` /
   `__objc_catlist` (attach categories, realise metaclasses).
2. **Schedule**: for each class pointer in `__objc_nlclslist` (section
   order), `schedule_class_load` recurses to the superclass first, marks
   each class `RW_LOADED` once, and appends it to the loadable list
   **iff its metaclass base method list directly defines `load`**
   (`getLoadMethod` searches only the last/base list — categories'
   `+load`s are separate entries, and `+load` is not inherited: a
   subclass without its own `+load` gets none called, but its
   superclass's still runs, first). Then for each category in
   `__objc_nlcatlist`, append iff the category's `classMethods` defines
   `load`. Both lists preserve section order among incomparable classes.
3. **Call**: drain all class `+load`s (superclass-first list order),
   then category `+load`s once (a category's parent class `+load` has
   therefore already run), then loop while new loadable classes or
   untried categories appeared — a `+load` may `dlopen` a new image.
   The outermost call owns the loop; re-entrant calls return immediately.
   Each call is a **direct IMP call**, `(*imp)(cls, @selector(load))` —
   not `objc_msgSend` — inside one autorelease pool pushed for the whole
   drain. For a category, the receiver is the parent class.
4. **`+initialize` is not called here.** It stays lazy: first message to
   the class (alloc, class-method call, …), superclass first, once.
   Confusing the two is the classic bug; nothing in this doc's loader
   path should synthesise `+initialize`.

In tl's interpreter this maps to: `run_guest_call(imp, x0=cls_guest_ptr,
x1=sel_load_guest_ptr)` per scheduled method (§5.3), with the selector
pointer being the uniqued `"load"` string in guest memory
(`__objc_methname`), and the autorelease pool provided by the guest
runtime emulation. The loader itself should **not** parse method lists:
relative vs absolute `method_list_t` encodings, realised class layouts,
and selector uniquing all belong to the runtime emulation that owns
class registration. What the loader *can* do today, without that
emulation, is detect the situation (§5.5).

## 5. Loader design for tl (single-image v1)

### 5.1 Parser additions (`src/macho.h`)

The header is allocation-free and borrow-only; keep it that way:

- Constants: `TL_LC_ROUTINES 0x11`, `TL_LC_ROUTINES_64 0x1a`,
  `TL_S_MOD_INIT_FUNC_POINTERS 0x9`, `TL_S_MOD_TERM_FUNC_POINTERS 0xa`,
  `TL_S_INIT_FUNC_OFFSETS 0x16` (section types already maskable via
  `TL_SECTION_TYPE_MASK`).
- `tl_macho_image_t`: add `has_routines_init` + `init_vmaddr` (preferred),
  parsed from `LC_ROUTINES_64` with the existing singleton rule
  (`E_DUP` on repeat, like `LC_MAIN`); `LC_ROUTINES` (32-bit) in a 64-bit
  arm64 slice → `E_INVAL` rather than ignored.
- Accessors stay as they are: callers walk segments/sections with
  `tl_macho_segment_at` / `tl_macho_section_at` / `tl_macho_find_section`
  and match on **section type**, not name. Validation of entry *targets*
  needs the slide, so it lives in the loader (§5.2), not the parser —
  except the cheap structural checks the parser already does for every
  section (size/alignment ranges in slice).

### 5.2 Collection: snapshot after fixups, before running anything

`src/tl.c` `load_file()` already collects every `section_64*` into
`g_sections[]` in segment/section order and records `g_segs[]`. Add one
collection pass in `run_mode()`, placed **after** the fixup phase
(`apply_chained` / `apply_bind_stream` / `apply_indirect_fallback`) and
**before** the final `mprotect(..., initprot)` restore — or anywhere
after fixups; the point is only that fixups have run:

```c
typedef enum { INIT_ROUTINES, INIT_MOD_FUNC, INIT_OFFSETS } InitKind;
typedef struct { uint64_t target; InitKind kind; uint32_t index; } InitTarget;
#define MAX_INITS 4096
static InitTarget g_inits[MAX_INITS]; static int g_ninits;

/* after fixups, before any guest code runs */
static int collect_initializers(void)
{
    g_ninits = 0;
    /* 1. LC_ROUTINES_64 (-init) — preferred vmaddr + slide */
    if (g_has_routines_init) {
        uint64_t t = g_routines_init_pref + g_slide;
        if (!validate_init_target(g_routines_init_pref, t)) return -1;
        append_init(t, INIT_ROUTINES);
    }
    /* 2. __mod_init_func pointer arrays — slots hold RUNTIME pointers now */
    for (each sec in g_sections, in stored order)
        if ((sec->flags & SECTION_TYPE) == S_MOD_INIT_FUNC_POINTERS) {
            if (sec->size % 8 || sec->addr % 8) return -1;
            for (i = 0; i < sec->size/8; i++) {
                uint64_t slot = sec->addr + g_slide + i*8;
                uint64_t t = strip_pac(rd_mem(slot, 8));   /* post-fixup! */
                if (!validate_init_target(t - g_slide, t)) return -1;
                append_init(t, INIT_MOD_FUNC);
            }
        }
    /* 3. __init_offsets — offsets from preferred image base */
    uint64_t text_pref = vmaddr of __TEXT segment (== g_image_pref_base
                                                    in every normal layout);
    for (each sec in g_sections, in stored order)
        if ((sec->flags & SECTION_TYPE) == S_INIT_FUNC_OFFSETS) {
            if (sec->size % 4 || sec->addr % 4) return -1;
            if (segment of sec is writable) return -1;   /* dyld rule */
            for (i = 0; i < sec->size/4; i++) {
                uint32_t off = (uint32_t)rd_mem(sec->addr + g_slide + i*4, 4);
                uint64_t pref = text_pref + off, t = pref + g_slide;
                if (!validate_init_target(pref, t)) return -1;
                append_init(t, INIT_OFFSETS);
            }
        }
    return 0;
}
```

Non-negotiable details:

- **Never read `__mod_init_func` slots before fixups.** Pre-fixup they
  hold preferred addresses (classic) or *packed chained-fixup bits*
  (`next`/`bind` fields — garbage as a pointer). This is the single
  easiest way to implement this feature wrong.
- **Snapshot into a host array.** Guest initializers could (in old
  writable-`__DATA` layouts) scribble on the slots; tracing and
  validation are also saner against the snapshot. dyld reads them live
  because its segments are already final; a snapshot is observably
  equivalent for well-formed images.
- `validate_init_target(pref, runtime)`: accept iff the runtime target
  lies in a guest segment whose `initprot` has `VM_PROT_EXECUTE` and
  within that segment's `vmsize` (dyld rejects anything else — mirror
  it with a loud 126, don't clamp or skip), **or** the runtime target is
  a registered host import (`import_name_for_pc(t) != NULL`): an
  imported initializer (slot bound to a host symbol, or an
  `__init_offsets` entry naming a `__stubs` thunk) is legitimate in tl's
  flat-binding model, and the interpreter loop already dispatches
  host pointers at its top before the guest-region check. Zero targets
  fail validation (dyld errors; a silent skip would mask corruption —
  except a whole empty section, which simply contributes no entries).
- Range-check `sec->addr + g_slide` arithmetic for overflow like
  everywhere else in the loader; a hostile section header must not wrap
  into host memory.
- Cap `g_ninits`; a binary with more is malformed for our purposes
  (report count, exit 126) rather than overflowing a static array.

### 5.3 Execution: one interpreter entry per target

`run_interp()` already supports exactly the needed shape: it returns
when `cpu.pc` reaches 0 (the `x30 = 0` LR sentinel set today for
`_main`), dispatches host imports transparently, and its `cpu` is
`_Thread_local`. Add a thin wrapper and call it per target:

```c
static int run_guest_call(uint64_t target, uint64_t x0, uint64_t x1,
                          uint64_t x2, uint64_t x3, uint64_t sp);
static int run_all_initializers(uint64_t sp0, uint64_t argc,
                                uint64_t argv, uint64_t envp, uint64_t apple)
{
    for (i = 0; i < g_ninits; i++) {
        if (TL_TRACE_INITS)
            fprintf(stderr, "tl-run: initializer %d/%d kind=%d -> %#llx\n",
                    i, g_ninits, g_inits[i].kind, g_inits[i].target);
        memset(&cpu, 0, sizeof(cpu));            /* thread-local main cpu */
        cpu.sp  = sp0;
        cpu.pc  = strip_pac(g_inits[i].target);
        cpu.x[0]=argc; cpu.x[1]=argv;
        cpu.x[2]=envp; cpu.x[3]=apple; cpu.x[4]=0;
        cpu.x[29]=0; cpu.x[30]=0;                /* RET -> 0 ends this call */
        int rc = run_interp();
        if (interp_fatal(rc)) return rc;         /* see below */
    }
    return 0;
}
```

Arguments: dyld calls each initializer as
`Initializer(argc, argv, envp, apple, &programVars)`
(`Loader::findAndRunAllInitializers`). Guest constructors are compiled
`void f(void)` and ignore all of it; `x4 = 0` (not a host pointer — guest
code must never be handed a host address to dereference; `programVars`
is a dyld-internal struct no guest constructor may rely on) is the safe
superset. Resetting `cpu` and `sp` per call means a constructor that
wrecks its registers or deepens the stack cannot poison the next one,
while its **guest-memory writes persist** — which is the entire point.

Return-value refactor (required, small): today `run_interp()` returns
guest `x0 & 0xFF` on the pc==0 break, but returns literal `126`/`124`
from ~13 fatal sites — and a constructor whose leaked `x0` low byte
happens to be 126 would be misread as fatal, while a real fatal 126
must abort the whole run (dyld would crash the process too). Minimal
fix: introduce a thread-local `tl_interp_fatal` flag cleared on entry
and set at the fatal return sites (max-steps, pc-out-of-region,
unsupported instruction/BRK/HLT, svc failure), or change the fatal
returns to negative codes and map at the `run_mode` boundary
(`guest_thread_entry` already ignores the value). Either is a
mechanical change; the wrapper must not guess from the byte value.
Guest `exit()` inside a constructor keeps today's behaviour (host
`exit()` / svc-exit terminates the process with the guest code) — that
mirrors native semantics and needs no special case. `TL_MAX_STEPS`
stays per-`run_interp()`-call (per initializer, then per `_main`);
document that rather than silently changing its meaning.

Threads: a constructor may `pthread_create` a guest thread; the
existing shim runs it on a real host thread with its own thread-local
`cpu` (`guest_thread_entry` zeroes that thread's copy), so the main
thread's interpreter state is undisturbed. No joining is forced —
native dyld doesn't either.

### 5.4 Placement in `run_mode()`

Current flow: `load_file` → `map_guest` → RW mprotect → fixups → restore
`initprot` → build guest stack (`sp0`, argv/envp/apple blocks) → set
entry registers → `run_interp` at `_main`. New flow inserts, in order:

1. fixups (unchanged);
2. `collect_initializers()` (§5.2) — snapshot + validate, fail 126 on
   any bad target **before running guest code**;
3. restore segment protections (unchanged) — initializers then run with
   final protections, as under dyld (`__DATA_CONST` ctors writing to
   const data fault natively too);
4. build guest stack (unchanged; hoist `sp0`/argv/envp/apple pointers
   into locals passed to the runner);
5. `run_all_initializers(...)` — on fatal, return that code (126/124/…)
   without entering `_main`;
6. (Phase B, §5.5) ObjC `+load` scheduling trigger — placed *before*
   step 5 per image, i.e. between steps 3 and 5 in the single-image
   case, mirroring `notifyObjCInit` before `runInitializers`;
7. reset `cpu`/entry registers exactly as today and `run_interp` at
   `g_entry_pref` (`LC_MAIN`).

`LC_UNIXTHREAD` nostdlib guests take the same path: they have no
initializer sections in practice, `collect` finds none, and `_start`
entry is reached as today. `tl-info` should print the snapshotted count
(and with a verbose flag, kinds/targets) — cheap since collection is
already factored out of execution.

### 5.5 ObjC gating (Phase A now, Phase B with the runtime emulation)

Until a guest-side ObjC runtime exists (agent 17 §6.2), `+load` cannot
be honoured faithfully: scheduling needs realised classes, and `+load`
bodies will message classes through a runtime tl doesn't emulate
(host-libobjc bridging is the split-brain dead end documented there;
today such a guest typically dies inside host `objc_msgSend` with
"Attempt to use unknown class"). Phase A, in `collect_initializers`:
if the image has `__objc_imageinfo` and either non-lazy list is
non-empty, emit one diagnostic naming the counts —

```text
tl-run: ObjC +load present (N non-lazy classes, M non-lazy categories);
        guest ObjC runtime not emulated yet — +load skipped (see agents/17)
```

— and continue (warn-and-continue preserves today's behaviour for
binaries that import libobjc weakly but never message a live object;
failing fast is the alternative, and either is defensible, but silently
skipping is not). Phase B: call the runtime emulation's
image-loaded hook at step 6 of §5.4, which schedules and directly calls
each `+load` IMP via `run_guest_call(imp, cls, sel_load, 0, 0, sp0)`
under its own pool/guard (§4), all before step 5. The loader never
parses method lists itself.

### 5.6 Companion: intercept `__cxa_atexit` / `atexit` registrations

Running `__GLOBAL__sub_I_*` wrappers makes this load-bearing immediately:
every C++ static with a non-trivial destructor registers its destructor
during pre-main init. Forwarding that registration to the host's
`__cxa_atexit` stores a **guest** code pointer in a host list; at host
process exit the x86_64 host would jump to arm64 bytes. (Today this is
latent only because tl never runs wrappers, and returns from its own
`main` without calling host `exit()` on the normal path.)

Add the same style of special case `host_call_dispatch` already uses
for `pthread_create`/`dlsym`:

```c
typedef struct AtexitEnt { uint64_t fn, arg, dso; struct AtexitEnt *next; } AtexitEnt;
/* "__cxa_atexit": fn=x0, arg=x1, dso=x2  -> push, x0=0, pc=LR, return */
/* "atexit":      fn=x0                  -> push {fn,0,0}, x0=0, pc=LR   */
```

Drain LIFO via `run_guest_call(fn, arg, 0, 0, 0, sp0)` at guest exit:
the svc `exit` path (replace bare `exit(code)`), an intercepted guest
`exit` import, and the outermost `_main` return (guard with a call-depth
counter so per-initializer returns don't fire it). Handlers may register
further handlers while draining — loop until empty. `dso` is opaque
(tl never unloads images; wrappers pass the mach-header address), stored
only for a future filter. Optionally, found `S_MOD_TERM_FUNC_POINTERS`
sections register the same way (`fn, arg=0, dso=image base`) — dyld does
exactly this for non-arm64e images; modern clang doesn't emit the
section, so this is a one-line `collect` addition, low priority.
Function-local-static guards (`__cxa_guard_*`) need **no** interception:
they operate in-place on a guest guard word through the host ABI, which
is sound because guest memory is host-process memory.

## 6. Edge cases & explicit non-goals

| Case | Handling |
|---|---|
| Both `__mod_init_func` and `__init_offsets` present | Both run, §3.2 pass order (mod-init pass, then offsets pass). Never interleaved by address. |
| `__init_offsets` in a writable segment | Reject (dyld errors: offsets section "must be in read-only segment"). Our `__TEXT` is RO after restore; check the section's segment `initprot & VM_PROT_WRITE` at collect time. |
| Entry is 0 / outside exec segments / in zerofill | Load error 126 at collect time, naming kind+index+target. No partial execution. |
| `__mod_init_func` slot bound to a host import | Accepted (§5.2): interpreter top-of-loop import dispatch calls it natively. |
| arm64e authenticated slot values | `strip_pac()` at dispatch; note `apply_chained` already writes unauthenticated values for auth rebase entries today. Full PAC support is agent 15's problem, not this one's. |
| Constructor faults / unsupported instruction | Same fatal paths as `_main` today (139 via fault handler, 126 loud trap). dyld would crash the process natively; parity is acceptable. |
| Constructor calls `exit`/`abort`/`_exit` | Process exits with guest code, as today. (With §5.6, `exit` first drains guest atexit handlers, matching libc semantics.) |
| Static / `LC_UNIXTHREAD` nostdlib executables | No init sections expected; collect finds none; entry reached unchanged. If a static image somehow carries `__mod_init_func`, running them follows dyld's dynamic-image behaviour — acceptable, but note kernel-loaded static executables natively skip dyld entirely; tl has no kernel path, so "run what's there" is the consistent choice. |
| `mh.execute` with `LC_MAIN` but initializers that never return | `TL_MAX_STEPS` (per call, §5.3) bounds each; native would hang — a hang is the faithful behaviour, the budget is only a debugging aid. |
| Swift initializers, `+initialize`, TLS init functions, `__mod_term_func` *execution* at unload | Out of scope (see §2.1, §4). Terminators are registration-only (§5.6). |

## 7. Current-state evidence

Fixture (host clang 17 cross-compiling `arm64-apple-macosx13.0`; source:
`constructor` + `constructor(101)` + global `S` + dynamic `int gx`,
`main` printing `gx`): `otool -l` shows
`__TEXT,__init_offsets` (`flags 0x16`, 3 entries `0x564 0x548 0x6cc` =
`c_ctor101`, `c_ctor`, `__GLOBAL__sub_I_t.cpp`); relinking for
`macosx10.9` shows `__DATA_CONST,__mod_init_func` (`flags 0x9`, same
order as absolute pointers). Running the macosx13.0 fixture under tl
**today**:

```text
$ ./tl-run tprog        # (arm64 fixture built as above)
main gx=0
```

— no `c_ctor101`, no `c_ctor`, no `cpp S`, no `gx dyn init`, `gx`
uninitialised. That is the bug this feature fixes, and the fixture
doubles as the acceptance test: correct output is
`c_ctor101 / c_ctor / cpp S / gx dyn init / main gx=42`.
An ObjC fixture (`+[Base load]`, `+[Sub load]`, `+[Base(Cat) load]`,
one C constructor) today reaches `_main` with no `+load` run and dies
inside host messaging ("Attempt to use unknown class …") — Phase A
turns that into the §5.5 diagnostic; Phase B must produce
`+[Base load]`, `+[Sub load]`, `+[Base(Cat) load]`, then the C
constructor, then `main` (superclass before subclass, category after
its class, all `+load`s before this image's C++ ctors).

## 8. Verification plan

- **C++ fixture above, both link flavours** (`macosx13.0` →
  `__init_offsets`; `macosx10.9`/`11.0` → `__mod_init_func`): exact
  stdout order `c_ctor101, c_ctor, cpp S, gx dyn init, main gx=42`.
  Cross-check `TL_TRACE_INITS` count/targets against `otool -l`/
  `otool -s` dumps of the same file (3 targets, kinds in pass order).
- **Destructors**: extend the fixture with a static whose destructor
  prints; at guest exit it must print exactly once, after `main`
  (exercises §5.6 — before the interception this would either never run
  or crash at host exit; test both the normal-return path and a guest
  `exit(3)` path).
- **Negative**: hand-corrupt one `__init_offsets` entry (via a byte
  patch of a copy) to point into `__DATA` → load must fail 126 naming
  index/target, `_main` must not run. Corrupt a `__mod_init_func` slot
  pre-fixup (chained-bits image) — collection must still succeed by
  reading post-fixup values (regression guard for §5.2's main trap).
- **ObjC fixture**: Phase A ⇒ single §5.5 diagnostic, then today's
  behaviour. Phase B ⇒ the §7 order, recorded against the §4 algorithm
  (no Intel-native oracle exists; Rosetta/arm64 golden output recorded
  on an Apple-Silicon machine is the reference when available).
- **Regression**: existing guests (`hello`, `fib`, `args`,
  `malloc_test`, float/neon/thread tests) carry no initializer
  sections — verify with `otool -l | grep -E 'mod_init|init_offsets'`
  (expect empty) and confirm byte-identical stdout/exit codes with and
  without the feature. Note `TL_TRACE=1` golden traces will now start
  at the first initializer for binaries that have any.
- **Acceptance**: fixture stdout matches expected order exactly; every
  corrupted-target case errors by name with no guest code executed;
  `tl-info` reports initializer counts that match `otool` section sizes
  (`size/8`, `size/4`) on all fixtures.

## 9. Assumptions & open risks

- Assumes the single-image loader stays single-image for v1 (§3.1);
  multi-image bottom-up initialisation is a mechanical extension once
  guest dylibs are guest-loaded, and the per-image pass order here is
  designed to slot into it unchanged.
- Assumes `__TEXT` preferred vmaddr == the image preferred base for
  `__init_offsets` resolution (true for every normal arm64 layout; the
  collector should assert it and fail loudly on exotic layouts rather
  than mis-resolve silently).
- Risk: constructors that depend on `crt1`-era state tl doesn't provide
  (real `argv` layout differences, `__programVars` contents via `x4`,
  dyld-installed `atexit` handlers from dependencies). The
  `x4 = 0` choice (§5.3) is the documented bet; if a corpus binary
  dereferences `x4`, it will fault loudly and we revisit with a
  guest-memory `ProgramVars`-shaped block.
- Risk: cross-TU static order dependencies that link order happens to
  satisfy today but a different link (LTO, archive reordering) breaks —
  inherent to the Mach-O/dyld model, not introduced by tl; following
  the array is the only defensible behaviour.
- Open: whether Phase A should warn-and-continue or fail-fast on
  non-empty non-lazy ObjC lists (§5.5) — a policy call for the lead;
  this doc's recommendation is warn-and-continue.
