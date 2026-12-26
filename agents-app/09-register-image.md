# 09 — Registering a manually-loaded guest image with host libobjc

| | |
|---|---|
| Agent | 09/50 — Image registration (apps) |
| Owns | Making host `libobjc` aware of a guest Mach-O that TL mapped and fixed up itself, bypassing dyld; classref/superref/selref handling; category and protocol loading; the "never register" failure analysis |
| Inputs (from loader agent) | Guest image mapped at `load_base` with header page + load commands intact; fixups applied **exactly once** (agent 06); `slide = load_base − preferred_base`; segment map (TL `macho.h`: `tl_macho_find_section()`, section tables in `LC_SEGMENT` order) |
| Inputs (from library agent) | Host class symbols already bound into fixup slots (`_OBJC_CLASS_$_X`, `_OBJC_METACLASS_$_X` → host `Class*` via flat `dlsym`, agent 06 §8) |
| Output | Guest classes/categories/protocols realized in host runtime tables and findable by name; selectors uniqued; `+load` semantics decided explicitly. No dyld-list entry is created (see §1 — that cannot be done) |

**Decision in one paragraph:** there is **no public API to add an image to
dyld's list**, and `_dyld_register_func_for_add_image` does not register
anything — it only *observes* dyld-loaded images. The only way to make host
libobjc know a manually mapped image is to call, in-process and on the host
architecture, the same private entry points dyld itself calls:
**`_objc_map_images(count, headers, slides)`** (bulk map/register) and its
single-image load counterpart **`_objc_load_image`**. That works only when
host arch == guest arch, because after registration the host runtime will
jump to guest IMPs natively. On TranslationLayer's current arm64-guest /
x86_64-host interpreter, calling the host (x86_64) runtime on guest metadata
is a category error — §7 gives the correct alternatives. Everything below
separates *binding* (dyld's job, already done by our fixup pass: classref
slots filled with host `Class*`) from *mapping* (libobjc's job: building
runtime tables). Binding alone makes host-class messaging work; mapping is
what makes guest classes, categories, protocols, uniqued selectors, and
`+load` exist.

Symbols and signatures below were verified against the host system on
macOS 15.8.5 (x86_64h cache) with `dyld_info -exports/-imports/
-disassemble /usr/lib/libobjc.A.dylib` and on a clang-built arm64 sample
with `dyld_info -fixups/-objc`. The libobjc entry points are **private:
exported but undeclared in SDK headers** — resolve them with `dlsym` and
re-verify the prototype per target OS (§10, §12).

---

## 1. Two registrations, only one of which we can perform

| Registry | Owner | Public "add image" API? | Effect of registering |
|---|---|---|---|
| dyld image list (`_dyld_image_count()`, `dladdr`, backtraces, `_dyld_get_image_name()`) | dyld | **None.** `_dyld_register_func_for_add_image()` / `_dyld_register_for_image_loads()` are *notification* registration (you register a callback with dyld), never image registration with dyld | Image becomes visible to `dladdr`, exception/backtrace symbolication, `dyld_image_path_containing_address`, `@executable_path` resolution, Swift reflection image enumeration |
| libobjc header/class tables (`objc_getClass`, `objc_copyImageNames` backing store, `_objc_copyClassNamesForImageHeader`) | libobjc | None public; private bulk/single entry points in §3 | Guest classes realized and name-findable; categories attached; protocols registered; selectors uniqued; superrefs patched |

Consequences to state plainly in code reviews:

- Calling `_objc_map_images` does **not** put the guest in dyld's list.
  `dladdr()` on a guest IMP, crash backtraces, and `objc_copyImageNames()`
  will still not mention it. If a component needs dyld visibility, it must
  keep its own image list — libobjc registration is not a substitute.
- Conversely, observing via `_dyld_register_func_for_add_image` will never
  fire for our manual image (the callback is replayed only for images dyld
  loaded). TL must notify its own listeners when it registers an image.
- How the real thing works, so we can imitate it: libobjc self-registers
  with dyld3 via the private `_dyld_objc_register_callbacks` (imported by
  `libobjc.A.dylib` from libSystem; verified in its import list). dyld owns
  the image list and, at bulk-load time, invokes libobjc's map callback
  with **all** pending images at once, then its load callback per image at
  initializer time. A manual loader simply replaces dyld as the caller of
  those same two callbacks — same arguments, same locking, same order
  (§4), minus dyld's list bookkeeping.

## 2. What the runtime does with an image (`map_images` phase)

libobjc locates everything from the headers/load commands of the `mh`
pointer we hand it (via dyld's section helpers internally), so the mapped
header page must be a faithful copy of the file's header + load commands —
not a synthesized stub. It reads `__objc_imageinfo` first: one
`{uint32_t version; uint32_t flags}` word pair (8 bytes, in `__DATA_CONST`
on modern images). Non-zero/unknown `version` or an image with no
`__objc_imageinfo` section is skipped/warned — this is why the bulk call
is safe to make over a mixed closure of ObjC and pure-C guest dylibs.

| Section (segment) | Contents | What mapping does with it |
|---|---|---|
| `__DATA_CONST,__objc_imageinfo` | version + flags word | Gate/validate; flags describe GC/RO-optimization-era properties (interpret per-OS; do not synthesize) |
| `__DATA_CONST,__objc_classlist` | `Class*` array → local class structs | Realize each class: build `class_rw_t`, attach metaclass, insert into the global by-name class hash, fix method lists. This is the moment `objc_getClass("Greeter")` starts working |
| `__DATA_CONST,__objc_catlist` | `category*` array | Attach each category's instance/class methods + protocols to its target class (host or guest), uniquing selectors, flushing method caches of that class and subclasses |
| `__DATA_CONST,__objc_protolist` | `Protocol*` array | Register protocols in the protocol table; `conformsToProtocol:` against guest protocols starts working |
| `__DATA_CONST,__objc_nlclslist` | `Class*` array (non-lazy classes) | Realize eagerly in the load phase rather than on first use (classes needing `+load`/`+initialize` side effects early) |
| `__DATA,__objc_selrefs` | `SEL*` slots, initially **rebases to `__objc_methname` strings** | Replace each slot's string pointer with the process-wide uniqued `SEL` (`sel_registerName` result). After this, SEL *pointer equality* holds — an invariant guest code and the host fast dispatch cache both rely on |
| `__DATA,__objc_classrefs` (arm64) / `__DATA_CONST,__got` (x86_64) | Indirect `Class*` slots **bound by fixups** to `_OBJC_CLASS_$_X` | Runtime does not rebind them (agent 06 already wrote the host `Class*`). Mapping only *consumes* the result; a 0 slot (weak/missing class) stays 0 — see §5 |
| `__DATA,__objc_superrefs` | Pointers to `objc_super` structs whose `super_class` field points at the (guest) superclass struct | Patch `super_class` to the *realized* superclass so `objc_msgSendSuper*` slow path finds a valid `class_rw_t` |
| `__objc_data` class/metaclass structs (fields already bound: `isa`←`_OBJC_METACLASS_$_Super`, `superclass`←`_OBJC_CLASS_$_Super`, `cache`←`__objc_empty_cache`) | Pointers are structurally complete after fixups alone | Realization rewrites `data` from the RO template to a heap `class_rw_t`, copies/fixes method lists (incl. relative method lists), and sets cache masks. **Binding ≠ realization** (§6) |

Verified examples (arm64 sample, `dyld_info -fixups`): a local subclass's
`__objc_data` slots bind `isa`/`superclass` to
`libobjc/_OBJC_METACLASS_$_NSObject` / `_OBJC_CLASS_$_NSObject` and its
classlist entry is a rebase to the class struct; its `__objc_selrefs`
slots are rebases to `__objc_methname` strings; its `__objc_classrefs`
slot binds to `Foundation/_OBJC_CLASS_$_NSString`. After our fixup pass
all of those slots already contain correct pointers — the runtime-visible
parts (tables, `rw`, uniquing) are exactly what registration adds.

Writable-memory note: selref uniquing writes `__DATA`; realization writes
into class structs in `__DATA` (and allocates `rw` on the heap). Call
mapping while those segments are still writable, i.e. **inside the same
window as fixup application, before final re-protection** — or re-protect
RW around the call and restore after.

## 3. The entry points

Resolved at runtime (never link directly; these are undeclared):

```c
#include <mach-o/dyld.h>   /* _dyld_get_image_* (observation only) */
#include <dlfcn.h>

/* Private libobjc image-map entry (exported, undeclared).
 * Modern (dyld3-era, verified on macOS 15.8.5 x86_64h libobjc by
 * disassembling the exported wrapper: edi=count, rsi=headers, rdx=slides,
 * then a runtime-lock + call to map_images_nolock(count, headers, slides, &changed)): */
typedef void (*tl_objc_map_images_fn)(int32_t count,
                                      const struct mach_header *const *headers,
                                      const intptr_t *slides);
/* Single-image load counterpart exported alongside it (dyld's per-image
 * initializer-time callback; runs the load phase incl. +load for one image).
 * Its exact prototype is private and has drifted across releases —
 * confirm against the target OS's dyld/libobjc before calling (§12). */
```

Name resolution follows agent 06's candidate policy: try
`"_objc_map_images"` as-is, then without the leading underscore
(`"objc_map_images"` is *not* the same symbol — the C name itself begins
with `_`, so the Mach-O spelling has two leading underscores; dlsym
candidates must cover both spellings and the failure must be loud). If
`_objc_map_images` is absent, the image cannot be registered: fail the
load with a named diagnostic, do not silently continue unregistered
(§6 explains why "silently" is the worst option).

Legacy warning: pre-dyld3 libobjc exposed same-named functions with
different arity. Hard-coding one typedef across OS versions is how manual
loaders corrupt the runtime heap. Resolve, then sanity-check the target
OS in the verification matrix (§11).

Public dyld observation APIs (for TL's *own* bookkeeping and tests; they
register nothing):

```c
uint32_t          _dyld_image_count(void);
const mach_header *_dyld_get_image_header(uint32_t i);
intptr_t          _dyld_get_image_vmaddr_slide(uint32_t i);
const char       *_dyld_get_image_name(uint32_t i);
void _dyld_register_func_for_add_image(
    void (*func)(const mach_header *mh, intptr_t slide));
```

## 4. Procedure

Same-arch host process only (§7 gate). One bulk map for the whole guest
closure, in dependency order, before any guest entry point, initializer,
or `+load` runs:

```text
for each guest image (executable last, dependencies first):
    verify cputype/cpusubtype == host process arch   (§7)
    verify header page intact at load_base, load commands describe sections
    apply fixups exactly once (agent 06)             // classrefs bound HERE
    slide[i] = (intptr_t)load_base - preferred_base // first segment vmaddr basis
    headers[i] = (mach_header *)load_base
    (segments still RW — §2 writable note)

// one lock, one call: the runtime itself serializes cross-image refs
_rtl_lock();  // conceptual: _objc_map_images takes the runtime lock internally;
              // call on a quiesced/main thread with no guest threads running
objc_map_images(count, headers, slides);
_rtl_unlock();

// load phase: +load for non-lazy classes and categories, in map order.
// Via dyld this is a separate per-image callback (_objc_load_image) fired
// during initializer execution; replicate that ordering: map ALL images,
// then run initializers image-by-image (C++ ctors / __mod_init_func are
// the loader's job; +load is libobjc's load callback). Never interleave
// "run guest entry" between map and load for any image in the closure.
```

Rules that matter:

1. **Bulk, dependency-ordered.** A guest subclass in image B whose
   superclass is a guest class in image A, and a category in B on a guest
   class in A, both resolve if A is mapped first *within the same bulk
   call* (the runtime records all headers, then realizes in order).
   Mapping B alone first produces "class not found"/unrealized-superclass
   warnings or fatals. Host framework classes need no ordering help: they
   are already realized, and classrefs to them were bound by fixups.
2. **Fixups strictly before mapping.** Mapping reads class structs whose
   `isa`/`superclass`/`cache` fields must already contain slid/bound
   values. Mapping an un-fixed-up image makes the runtime dereference
   preferred-base pointers — crash inside libobjc, far from the bug.
3. **Exactly once per image.** Guard with TL's own per-image
   `registered` flag. Re-mapping a header is undefined (duplicate class
   warnings at best; heap corruption at worst). There is no unregister
   counterpart to undo a mistake — see §6 for the unload story.
4. **Quiescence.** No guest threads executing, no host threads messaging
   guest classes concurrently. The runtime lock makes the call internally
   atomic; it does not protect guest code already in flight.
5. **`+load` is not free and not optional-by-accident.** If we map but
   never run the load phase, classes exist but their `+load` side effects
   (registrations, singletons, category `+load`) silently never happen —
   the classic "links, starts, misbehaves" failure. Decide explicitly per
   image and log it.

## 5. Classref handling (`OBJC_CLASS_$_` imports → host classes)

Three distinct mechanisms, often conflated:

| Reference kind | Where the pointer lives | Who fills it | Registration's role |
|---|---|---|---|
| Indirect classref for `[NSString ...]`-style code (arm64) | `__DATA,__objc_classrefs` slot, bound to `_OBJC_CLASS_$_NSString` | **Fixups** (agent 06 flat `dlsym` → host `Class*`) | None — consumed as-is |
| Same on x86_64 | `__DATA_CONST,__got` slot bound to `_OBJC_CLASS_$_NSString` | Fixups | None |
| Local class's superclass / metaclass `isa` | `__objc_data` struct fields bound to `_OBJC_CLASS_$_Super` / `_OBJC_METACLASS_$_Super` (host or — via rebase — guest superclass struct) | Fixups | Realization (§2): valid only once the superclass is realized; guest superclasses are why bulk order matters |

Rules:

- **A correctly bound classref needs no registration to work.** Guest code
  (native, same-arch) loads the host `Class*` from the slot and calls host
  `objc_msgSend` — fully functional before any mapping. This asymmetry is
  the root of most debugging confusion: "host classes work, guest classes
  don't" usually means fixups ran and mapping didn't.
- **Registration never resurrects a missed bind.** A weak classref whose
  symbol missed resolves to slot = 0 and stays 0 through mapping.
  Messaging `nil` is a safe no-op; *dereferencing* the class (e.g. reading
  its method list from guest code) crashes. The bridge layer may recover
  by name (`objc_lookUpClass("NSString")`) when the class appears later —
  that is a lookup, not a rebind.
- **Guest-class classrefs** (a classref slot whose bind target is a
  guest-defined class exported as `_OBJC_CLASS_$_Greeter` in another guest
  image) are filled by the fixup resolver with the *guest* `Class*`
  address (self/own-export path, agent 06 §8). Until that image is mapped,
  messaging through it hits an unrealized class (§6). Order: bind all →
  map all → run any guest code.
- **Superrefs** are the fourth case: `objc_msgSendSuper*` receives a
  pointer to an `objc_super` struct. Its `super_class` field is bound/
  rebased by fixups, but if it points at a guest class, only mapping's
  superref fixup makes it a realized class. Symptom of skipping: super
  calls into guest superclasses crash or dispatch to the RO template.

## 6. What happens if we never register

Assume fixups ran (all slots bound/rebased correctly) and we simply never
call `_objc_map_images`. Failure is partial and therefore insidious —
the binary often *starts*:

| Capability | Never registered | Why |
|---|---|---|
| Message a **host** class via classref (`[NSString string…]` from native guest code) | ✅ works | Slot bound to host `Class*`; host runtime handles everything |
| `objc_getClass("GuestClass")` / `NSClassFromString` from any code | ❌ nil | Guest class never entered the by-name hash |
| Message a **guest-defined** object via host `objc_msgSend` | ❌ crash/garbage | Class `data` still points at the RO template (`class_ro_t`); no `class_rw_t` was ever built/attached, caches/masks are template values. Slow-path lookup assumes a realized class |
| Guest-emulated dispatch that walks RO method lists itself | ✅ possible | This is the guest-runtime route (§7); it does not need host tables — but then host `objc_msgSend` must never touch those objects |
| Selector pointer equality (`sel1 == sel2`, `selIsEqual` fast path) | ❌ broken | `__objc_selrefs` slots still hold guest `__objc_methname` string pointers, not uniqued SELs. Host slow path string-compares (so messaging mostly *works*), but identity comparisons fail and the fast cache (keyed by SEL pointer) never hits — degraded and subtly wrong |
| Categories on **host** classes (e.g. a guest category adding methods to `NSString`) | ❌ silently missing | Never attached; calls end in "unrecognized selector" — behavior divergence with no load-time error. The worst row in this table |
| Categories on guest classes | ❌ missing | Same, plus the target class itself is unrealized |
| `conformsToProtocol:` for guest protocols | ❌ false | Protocol table never populated from `__objc_protolist` |
| `+load` methods (guest classes + categories) | ❌ never run | Load phase is registration's job; C++ ctors/`__mod_init_func` still run (loader's job) — so constructors run, `+load` doesn't: half-initialized statics |
| `isKindOfClass:` / `respondsToSelector:` host-side checks on guest objects | ❌ wrong answers/crash | Both consult realized class data |
| Host callbacks into guest delegates/data-sources (blocks, `IMP` trampolines) | ❌ typically crash | Host runtime jumps to the IMP with an unrealized `isa` in hand (§2); even same-arch this needs realized classes *and* trampolines (agent 07) |
| `dladdr`/backtraces/`objc_copyImageNames` for the guest image | ❌ blind | Registration wouldn't fix this either — dyld never hears about the image (§1). Maintain TL's own list |
| Swift `@objc` classes / ObjC-bridged Swift | ❌ invisible | Swift metadata (`__swift5_*`) is a separate registration problem (sibling agent); ObjC mapping is necessary but not sufficient |

And the converse hazard: registering is **one-way**. There is no
`_objc_unmap_images` contract TL can rely on for a still-live image;
categories attached to host classes and mutated method caches survive
after the guest segments are unmapped, leaving dangling IMP pointers in
host class method lists. Treat "register" as "commit for process
lifetime": load the guest closure once, never unload it, and fail the
process (not just the load) if a registered image must be torn down.

## 7. The cross-arch gate (TL today) — do not register into the wrong runtime

TranslationLayer-as-built interprets **arm64 guest code on an x86_64
host** (README). In that configuration the procedure in §4 must **not**
be run against the x86_64 host `libobjc`:

- Host IMPs are x86_64 machine code; guest IMPs are AArch64 instructions
  (or interpreter entries). Registering guest classes with the host
  runtime makes host `objc_msgSend` jump into guest bytes as if they were
  x86_64 — immediate crash, now inside libobjc with a misleading stack.
- Conversely the fixup bind for `_OBJC_CLASS_$_NSString` writes a genuine
  host (x86_64) `Class*` into the guest slot. That is *correct and useful*
  for the bridge: interpreted guest code loads the classref, the
  trampoline layer (agent 07) marshals the message to host `objc_msgSend`,
  the receiver is a real host object. **Binding host classes across the
  arch boundary works; mapping guest classes into the host runtime does
  not.** Do not blur the two.

The three legitimate configurations:

| Config | Guest classes live in | Registration action |
|---|---|---|
| Same-arch manual load (arm64 host + arm64 image bypassing dyld, or x86_64 host + x86_64 image) | Host libobjc tables | §4 procedure; IMPs native, or trampolines to the interpreter where guest code is emulated |
| Cross-arch interpreter (TL today) | Nowhere — ObjC unsupported (README; agents/17 §1.2: loud reject by default) | **Bind classrefs to host classes only; never map.** Reject images whose behavior depends on guest-runtime tables (§6 rows 2–8) |
| Cross-arch with guest runtime emulation (agents/17 §6.2 v2) | A guest-memory runtime implemented by TL | Run the *same algorithm* (§2) against guest tables: unique selrefs into a guest SEL table, build guest `rw` equivalents, attach guest categories, run guest `+load` dispatch. Host libobjc is never called with guest headers |

Portable-arch caveat for the same-arch case: an arm64e guest on an
arm64e-capable host also hits class-RO signing (`ptrauth`-signed RO
metadata). macOS 15 libobjc's map path checks whether the executable
carries class-RO signing and fatals on mismatch ("class_rx signing
mismatch" observed in the mapped-image code path). If TL strips PAC
(agent 15), a same-arch arm64e registration attempt will fail fatally
until signing is replicated — test on the target, do not assume.

## 8. Category loading, in detail

When `__objc_catlist` is present, mapping attaches each `category`
struct `{name, cls, instanceMethods, classMethods, protocols, …}`:

1. Resolve `cls` (a pointer to the target class struct — host class if the
   category targets a framework class, guest class otherwise). Guest
   target ⇒ the bulk-order rule (§4) is load-bearing: target image must
   precede category image in the same map call. A category whose class is
   "missing from an installed root" is a fatal-log path in modern libobjc
   — a wrong-order manual map can abort the host process, not just warn.
2. Merge method lists into the target's realized class/metaclass,
   uniquing every selector (instance and class lists both).
3. Flush method caches for the class and all subclasses; duplicate
   category (same name+class loaded twice) is last-loaded-wins with a
   runtime warning — another reason mapping exactly-once (§4) matters.
4. Category `+load`, if any, runs in the load phase for that category,
   after the target class is realized.

Note: modern clang may fold a same-translation-unit category's methods
into the class's own method list (observed: no `__objc_catlist` in a
one-file sample with a local category, yet `dyld_info -objc` shows the
category methods). Absence of the section then means "nothing to attach"
— registration correctly does nothing. Do not synthesize catlist entries
from parsed method lists; the runtime trusts section contents only.

Protocols (`__objc_protolist`) follow the same pattern without the
cache-flush subtlety: register by name, uniquing protocol method
selectors. Guest conformance declarations in class RO data reference
protocol structs by pointer — those pointers are fixup rebases and are
correct pre-registration; only table membership is missing (§6).

## 9. Worked sequence (same-arch)

```text
loader:  map guest.dylib (dep) + guestapp (main), fixups both (agent 06)
         classrefs: NSString -> host Class*          [binding ✓]
         selrefs:   -> guest methname strings        [binding ✓]
         superclass fields -> host/guest Class*      [binding ✓]
register: _objc_map_images(2, {dep, main}, {slide_dep, slide_main})
         -> Greeter realized, by-name hash entry, rw built
         -> selref slots rewritten to uniqued SELs
         -> category (Greeter) category attached, host caches flushed
         -> superrefs patched to realized superclasses
load:     +load methods run (dep, then main)          [explicit decision]
run:      entry point; [Greeter new] via classlist pointer or
          objc_getClass("Greeter") — both find the same realized class
```

Diagnostics to log at registration (TL stderr, `TL_TRACE_IMPORTS=1`
style): image path/install name, slide, section presence
(`classlist`/`catlist`/`protolist` counts), symbol resolution result,
and any image skipped for missing `__objc_imageinfo`. A registration
with zero guest classes found in an image that *imports* `libobjc`
symbols is suspicious — log it; it usually means the header page handed
to the runtime does not match the mapped sections.

## 10. Failure catalogue

| Symptom | Likely cause |
|---|---|
| Crash inside libobjc during map | Wrong slide (passed `mh` ≠ mapped header, or slide basis ≠ first-segment preferred vmaddr); fixups not yet applied; header page synthesized without real load commands |
| `class_rx signing mismatch` fatal (arm64e) | Guest RO metadata not signed as the host executable's policy requires (§7) — expected with PAC-stripped guests |
| "Class of category … missing from an installed root" fatal | Category image mapped before its target class's image (§8) — bulk order bug in TL, not in the guest |
| Duplicate class warnings | Image mapped twice (missing exactly-once guard), or two guest images define the same class (flat-namespace collision — real dyld two-level would have scoped this; our resolver cannot unhappen it) |
| Registration call resolves to null `dlsym` | OS/libobjc vintage mismatch (§3 legacy warning) — fail load loudly |
| Classes found by `objc_getClass` but `+load` never ran | Mapped, load phase skipped (§4 rule 5) |
| Host-class messages work, guest classes nil | Fixups ran, mapping didn't (§6) — check the code path didn't early-return between fixup and register steps |

## 11. Verification

Same-arch harness (arm64 host + arm64 guest, or x86_64 both — build the
fixture for the host arch, manual-map it in a test host process):

1. Fixture: class + subclass (guest superclass), category on the guest
   class, category on a host class (`NSString`), protocol, `+load`
   setting a global flag, string-compare and pointer-compare selector use.
2. After registration assert: `objc_getClass("Greeter") != nil`;
   category selectors answer on both guest and host instances;
   `selref_slot == sel_registerName("hi")` (pointer equality);
   `+load` flag set exactly once; `_objc_copyClassNamesForImageHeader(mh)`
   lists the guest classes; `_dyld_image_count()` does **not** grow
   (documents §1 rather than failing the test).
3. Never-register control (child process): host-class messaging works,
   `objc_getClass` nil, category-on-host-class selector missing —
   confirming the §6 table on the target OS before relying on it.
4. Negative tests in child processes (registration fatals kill the
   process): wrong slide; category-before-class order; double map.
5. Cross-arch TL test: guest importing `_OBJC_CLASS_$_NSString` binds and
   messages via the trampoline bridge; guest-class lookup returns nil and
   the image is rejected per agents/17 §1.2 unless the guest-runtime
   route (agents/17 §6.2) is active.

Acceptance: fixture passes on each target OS/arch in the matrix; no
registration path exists that swallows a null `dlsym`, a skipped
`__objc_imageinfo`, or a skipped load phase without a named diagnostic.

## 12. Interfaces assumed & open risks

Assumed from sibling agents: loader preserves the header page and exact
slide (agent 01/05); fixups applied exactly once before registration,
classrefs bound flat against host symbols (agent 06); callable IMPs are
either native same-arch or interpreter trampolines (agent 07);
PAC/RO-signing policy for arm64e (agent 15); ObjC guest-runtime scope
decision (agents/17).

Open risks, to close against the target corpus/OS before freezing:

1. **Private prototype drift.** `_objc_map_images` arity changed with
   dyld3 (older: header-array+count forms). The bulk signature in §3 is
   verified for macOS 15.8.5 x86_64h; re-derive it (export list +
   wrapper disassembly, as done here) for every target OS/arch. The
   single-image `_objc_load_image` prototype likewise — confirm its
   `+load` semantics empirically (fixture §11.2) rather than trusting
   the name.
2. **arm64e class-RO signing** may make same-arch registration of
   PAC-stripped guests fatal (§7). If the corpus is arm64e system
   binaries, this becomes a prerequisite project, not a footnote.
3. **Swift-bridged classes** register through libobjc's Swift-realization
   hooks during mapping; whether a manually mapped image's Swift classes
   realize correctly depends on runtime version and is out of scope here
   (Swift agent owns it) — but a guest image mixing Swift + ObjC must be
   tested end-to-end, not assumed.
4. **Interposition/duplicates:** flat binding (agent 06) means two guest
   images exporting the same class collide in fixups *before*
   registration sees them. Registration cannot repair a wrong bind.
