# 38 (agents-app) — Categories on host classes: guest `__objc_catlist` → host libobjc

Guest `__objc_catlist` categories whose target class is a **host** class
(e.g. `@interface NSString (GuestAdditions)`) cannot be registered by
writing guest metadata and hoping host libobjc finds it: host libobjc only
scans images *dyld* loads, and TL maps guest images itself. This document
fixes (a) the exact on-disk guest format to parse, (b) the public-API
grafting of those methods onto the real host class, (c) why neither
`_objc_addClass` nor a fabricated `__objc_load_image` call is usable, and
(d) the `+load` order TL must reproduce.

> **Verdict:** parse guest categories post-fixup; for host targets, graft
> each method onto the host class (`class_addMethod` /
> `class_replaceMethod`) with an agent-08 IMP trampoline. There is no
> exported host "add category" entry point to collide with — the collision
> surface is selector/class-name resolution, handled in §5–§6.

Formats below were verified two ways on this host (macOS 15.8.5,
libobjc 228): against clang-built test binaries (`NSString (GuestAdditions)`
with `+load`, a no-load category, and a `-fobjc-relative-method-lists`
build, dumped with `otool`/`dyld_info -fixups`/`nm`), and against the
public objc4 headers (`objc-runtime-new.h`). Host-bridging is the default
mode of agent 11 §7; cross-refs: IMP trampolines = `08-imp-trampoline.md`,
SEL canonicalisation = `11-selectors.md`, pools = `12-autoreleasepool.md`,
fixups/slide = `agents/06-relocations-dyld.md`.

## 1. Sections: `__objc_catlist` vs `__objc_nlcatlist`

| Section (usually `__DATA_CONST`, older `__DATA`) | Contents |
|---|---|
| `__objc_catlist` | **All** categories in the image: an array of `category_t *`, in compiler emission order. This is the attachment list. |
| `__objc_nlcatlist` | **Subset**: only categories that implement `+load` ("nl" = *non-lazy*, not "no-load" — the opposite reading is a common error). These are the categories whose `+load` must be eagerly scheduled. |
| `__objc_classlist` / `__objc_nlclasslist` | Same split for classes: all classes / classes implementing `+load`. Used in §7 for guest-class `+load` scheduling only. |

Verified empirically: in a binary with `NSString(WithLoad)` and
`NSString(NoLoad)`, `__objc_catlist` rebases to *both* `category_t`s and
`__objc_nlcatlist` rebases to the `WithLoad` one only. Consequences:

- Attach/graft from `__objc_catlist`; schedule category `+load` from
  `__objc_nlcatlist` membership (native `prepare_load_methods` works
  exactly this way). De-duplicate by `category_t` address — never attach
  a category twice because it appears in both lists.
- If `__objc_nlcatlist` is absent (old binaries), fall back to scanning
  `classMethods` for a `load` selector (objc4's `_category_getLoadMethod`
  does this scan). If the two disagree, trust `nlcatlist`, warn once.

All pointers in these sections are only meaningful **after** TL has
applied the image's chained fixups/binds (agents/06): category pointers,
`cls`, method-list pointers and absolute method fields are rebased/bound
guest VAs. Relative method lists (§2.3) are slide-invariant, but the
selref slots they point into still need their chained fixup applied
before the selector *name string* can be read. TL order is therefore:
map → fixup → ObjC scan (§4), never scan raw file bytes.

## 2. On-disk formats

### 2.1 `category_t` (48 bytes, LP64)

```c
struct category_t {                 // objc4 objc-runtime-new.h
    const char        *name;        // +0x00  "__objc_classname" cstring, e.g. "GuestAdditions"
    classref_t         cls;         // +0x08  unremapped class_t* (see §3)
    struct method_list_t *instanceMethods;  // +0x10  instance methods, or NULL
    struct method_list_t *classMethods;     // +0x18  class (+) methods, or NULL
    struct protocol_list_t *protocols;      // +0x20  adopted protocols, or NULL
    struct property_list_t *instanceProperties; // +0x28, or NULL
};                                  // sizeof = 48; do not read past +0x28
```

`classref_t` is `struct classref *`, documented in objc4 as "unremapped
`class_t*`" — it points directly at the target class's storage (guest VA
pre-slide), it is **not** an index and normally not a
`__objc_classrefs` slot (defensive deref rule in §3). Modern objc4 has no
`size`/`flags` fields in `category_t`; whatever bytes follow in emission
order belong to the next struct — a parser must use the field offsets
above, never a stride assumption. `classMethods` of a category is where
its `+load` lives (selector `load`, types typically `v16@0:8`, attached
to the *metaclass* conceptually).

### 2.2 `protocol_list_t` / `property_list_t` (skim only)

```c
struct protocol_list_t {           // +0x00
    uintptr_t count;               // 64-bit by accident in objc4's definition
    protocol_ref_t list[];         // protocol_t* each (unremapped, post-fixup guest VA)
};
struct property_list_t {           // entsize_list header, entsize == 16
    uint32_t entsize; uint32_t count;
    struct { const char *name; const char *attributes; } props[];
};
```

Categories cannot add ivars — there is intentionally no ivar field.
Protocol/property handling on graft is §4.3.

### 2.3 `method_list_t`: two encodings, both must parse

Header (8 bytes), then `count` entries inline:

```c
struct method_list_t {
    uint32_t entsizeAndFlags;      // see flag table
    uint32_t count;
    uint8_t  entries[];
};
```

Decoding `entsizeAndFlags` (objc4 `method_list_t`, verified on disk):

| Bits | Meaning |
|---|---|
| `0x0000fffc` (after masking) | `entsize` of one entry: **24** (big) or **12** (small). Low 2 bits are runtime fixup markers — mask them off (`& 0xfffc`). |
| `0x80000000` | **small/relative** list (`smallMethodListFlag`). |
| `0x40000000` | direct-SEL (shared-cache optimisation: name offset points straight at the methname cstring instead of a selref). Rare outside the dyld cache; supported trivially, see below. |
| `0x20000000` | relative-types (newer shared-cache only; types offset base is not the field address). **Fail loud** if seen in a guest image — TL has no cache base to resolve it against. |
| low bits `0x3` | fixup markers set by the *host* runtime on its own copies; in a fresh guest image they are 0. Ignore. |

**Big (absolute) entry, `entsize == 24`** — the historical format, and
what the linker still emits for older targets / big lists:

```c
struct method_t { SEL name; const char *types; IMP imp; };  // 3 × u64
// name  -> "__objc_methname" cstring directly (NOT via selref)
// types -> "__objc_methtype" cstring, e.g. "@16@0:8", "Q16@0:8"
// imp   -> guest VA of the body (PAC-strip on arm64e before use, agents/15)
```

**Small (relative) entry, `entsize == 12`** — what current arm64 clang/ld
emit by default (lists then live in `__TEXT,__objc_methlist`, read-only):

```c
struct method_rel_t { int32_t name; int32_t types; int32_t imp; };
// each field: target = (guest VA of that field) + offset   (±2 GiB)
// name  -> address of a "__objc_selrefs" slot; the slot's (post-fixup)
//          contents are the methname cstring pointer. With the
//          0x40000000 direct flag, name target IS the cstring.
// types -> methtype cstring
// imp   -> guest VA of the body; slide-invariant by construction
```

Verified values from a `-fobjc-relative-method-lists` build:
`entsizeAndFlags = 0x8000000c, count = 2`, entry
`(5648, 108, -344)` → selref `0x1000020f0` → `"tl_reversed"`,
types `"@16@0:8"`, imp `0x100000990`. The same category built without
the flag: `entsizeAndFlags = 0x18`, 24-byte entries pointing directly
at the same strings/IMP. A guest arm64 binary may contain **both**
kinds in one image (e.g. big lists inherited from an older-minos dylib
next to small lists) — decode per-list, never per-image.

Parser rules (all violations: loud diagnostic with image path, section,
list address — TL exit 126 style, cf. agent 11 §9):

```c
decode_methods(ml):                       // ml = post-fixup guest VA, may be 0
  if ml == 0: return []
  raw = u32(ml); entsize = raw & 0xfffc
  small = raw & 0x80000000; direct = raw & 0x40000000
  if raw & 0x20000000: FAIL "relative-types method list unsupported"
  if entsize != (small ? 12 : 24): FAIL "bad entsize"
  count = u32(ml+4);  if 8 + count*entsize > bytes remaining in section: FAIL
  for i in count:
    e = ml + 8 + i*entsize
    if small:
      namePtr = e + i32(e+0);  selName = direct ? cstr(namePtr)
                                              : cstr(guest_ptr(namePtr))   // via selref slot
      types   = cstr(e + 4 + i32(e+4))
      imp     = e + 8 + i32(e+8)
    else:
      selName = cstr(u64(e+0)); types = cstr(u64(e+8)); imp = strip_pac(u64(e+16))
    validate: selName/types bounded cstrings inside guest mappings;
              imp inside a guest executable segment (or 0 only if count==0)
```

Note the asymmetry that bites naive parsers: in big lists `name` is a
cstring pointer; in small lists it is a *pointer to a pointer*
(selref). And `imp` in a small list needs no fixup at all, which is
exactly why the format exists — but the selref *contents* do.

## 3. Resolving the target class (`cat->cls`)

After fixups, `cls` can be, in descending order of reliability:

1. **Fixup provenance (primary).** TL's loader knows what each bind in
   the image resolved to. Record, per slot, the bind symbol
   (`_OBJC_CLASS_$_NSString`) or the rebase target. A category whose
   `cls` slot bound to `_OBJC_CLASS_$_X` targets class `X` — full stop,
   this is unambiguous even if two classes share a name.
2. **Guest class.** Value equals a `class_t` from this image's
   `__objc_classlist` (mapped, post-slide guest VA) → guest-defined
   target. Handle per §8, not by grafting.
3. **Host class pointer.** Value equals the result of
   `objc_getClass(name)` for the provenance/name candidate (the bridged
   bind policy may already have written the host `Class` into the slot;
   guest and host share one address space, so this is a plain pointer
   comparison against a TL-side set of known host classes).
4. **`__objc_classrefs` indirection (defensive).** If `cls` points into
   a `__objc_classrefs` section, dereference once and re-run rules 2–3
   on the contents. (Normal clang output does not do this for
   categories; some newer-cache layouts do.)

Classification outcomes:

| Outcome | Meaning | Action |
|---|---|---|
| HOST | target is a real host class | graft, §4 |
| GUEST | target in image's classlist / guest-registered | guest attach, §8 |
| MISSING | provenance bind unresolved/weak → `cls == 0`, or `objc_getClass(name) == nil` | skip category entirely + warn once. Native semantics: objc4 *disavows* categories whose target class is missing (weak-linked) — it does not queue their `+load` either. |
| UNKNOWN | none of the above matches | **fail loud** with image, category name, raw `cls`, provenance. Guessing by name alone is how a guest category lands on the wrong same-named host class. |

Name-only resolution (`objc_getClass` from the category's class name,
extracted from the bind symbol or, failing that, logged) is acceptable
only as a fallback when provenance is absent, and must be logged under
`TL_TRACE_CATEGORIES=1` — it is the one genuinely collision-prone path
(§6.2).

## 4. Grafting onto a host class (the host-target path)

For each category classified HOST, with host `Class target`:

```
meta = object_getClass(target)
for (name, types, guestImp) in decode_methods(cat->instanceMethods):
    graft(target, name, types, guestImp, isMeta=false)
for (name, types, guestImp) in decode_methods(cat->classMethods):
    graft(meta,   name, types, guestImp, isMeta=true)
```

`graft(cls, name, types, guestImp)`:

1. `sel = sel_registerName(name)` — the canonical host SEL (agent 11;
   never hand host libobjc a guest methname pointer as a SEL).
2. **Trampoline first:** register the guest IMP with agent 08's registry
   (`tl_imp_register`, owned types-string copy, signature parsed from
   `types`) and obtain the x86_64 stub address. The stub — never the
   guest VA — is the IMP given to host libobjc. Registry record keyed by
   `(cls, sel, isMeta)`, storing category name/image, guest IMP, and the
   pre-graft host IMP if any (for §6.1 logging and swizzle recovery).
3. **Own-method test:** `class_copyMethodList(cls)` scan for `sel`
   (hierarchy search via `class_getInstanceMethod` also matches
   *inherited* methods, which must not count — `class_addMethod` only
   refuses own-class duplicates, and category semantics override
   inherited ones by construction since the category list is searched
   before the superclass chain).
   - Not own → `class_addMethod(cls, sel, stub, types)`; must return
     `YES`, else fail loud (something raced us — §6.4).
   - Own exists (host framework method, or an earlier guest category) →
     `class_replaceMethod(cls, sel, stub, types)` (returns the old IMP,
     saved per step 2). This *is* native category semantics: category
     methods override the class's own, and among duplicate categories
     the last attached wins (§6.1).
4. `+load` method: graft it like any other (it will appear in
   `class_copyMethodList(meta)`, matching native introspection), but TL
   invokes the guest category `+load` through the registry entry
   directly (§7), never via `objc_msgSend` on the host class — the host
   class's own `+load` state is already `RW_LOADED` (it was loaded by
   host dyld long before TL started), and dispatch could equally find a
   *different* category's `load`. Grafting is for visibility; scheduling
   is TL's own queue.

### 4.1 Why `NSString` needs no special case — and its limit

Grafting onto the abstract `NSString` class object gives exactly native
category behaviour for *new* selectors: dispatch walks
receiver-class → … → `NSString`, finds the grafted method, and
`respondsToSelector:`/`class_copyMethodList` see it (verified on host:
`class_addMethod([NSString class], "tl_reversed", …)` → `YES`, callable
on a literal, listed by `class_copyMethodList`). The limit is equally
native: overriding a selector that a *concrete cluster subclass*
implements (`__NSCFString`, tagged-pointer strings) has no effect on
those receivers, because their own method wins before `NSString`'s
category method is reached — verified on host (`class_replaceMethod`
of `-[NSString length]` did not change `[@"abcd" length]`). TL must not
"fix" this by grafting onto every concrete subclass: native guest apps
have the same behaviour, and per-subclass grafting would diverge.

### 4.2 What grafting does not reproduce

- **Method-list grouping.** Host introspection sees grafted methods as
  ordinary methods of the class, not as a named category list. Code
  that enumerates `class_copyMethodList` is fine; code that expects
  category provenance (debuggers, `class_getMethodImplementation`
  identity tricks) sees TL's trampoline IMPs. This matches agent 08's
  invariant (no guest IMP ever visible in host metadata) and is
  accepted.
- **`method_getImplementation` returns the stub.** Guest code that
  captured it and calls it back as a guest IMP is handled by agent 08
  §2.4 (stub-range check in the interpreter). Guest swizzles
  (`method_exchangeImplementations`) operate on host `Method`s obtained
  through TL's runtime hooks (agent 08 §2.3) and must update the §4
  registry records accordingly — one registry, updated by the hooks,
  never a second category-side copy list for host classes.

### 4.3 Protocols and properties in the category

- `protocols`: for each name, `objc_getProtocol(name)`; if found,
  `class_addProtocol(target, proto)` (adoption is about introspection —
  the *methods* are already grafted if the category defines them).
  If the protocol is guest-only (nil), log and skip adoption for v1;
  do not `objc_allocateProtocol` a same-named host protocol (duplicate
  registration warnings / wrong method descriptions).
- `instanceProperties`: accessor *methods* are in the method lists and
  graft normally, so behaviour works. The property *metadata* cannot be
  fabricated through public API (there is no constructor for an
  `objc_property_t` from name/attributes strings), so
  `class_copyPropertyList` on the host class will not show guest
  category properties in v1. Documented limitation; the guest-runtime
  path (§8) keeps the list intact for guest-mode images.

## 5. Why not `_objc_addClass` / `__objc_load_image`?

The question assumes host category registration might be reachable
through `_objc_addClass`. It is not, on either of two independent
grounds:

1. **Not exported.** On the reference host (macOS 15.8.5, libobjc 228):
   the SDK `libobjc.A.tbd` export list and
   `dyld_info -exports /usr/lib/libobjc.A.dylib` contain
   `__objc_load_image` but **no** `_objc_addClass`, `_objc_add_category`,
   `_objc_register_category`, or any other category-registration symbol
   (`dlsym` for them returns NULL). `_objc_addClass` exists in objc4
   source as an internal function used by the image loader; it is not
   part of the linkable surface and resolving it by shared-cache offset
   would be per-OS-version brittle even if it were the right tool.
2. **Wrong semantics anyway.** `_objc_addClass` registers a *class*
   (name map + class list). Categories are registered by a separate
   internal path — `load_images` discovers them from the image's
   `__objc_catlist`, records them unattached
   (`addUnattachedCategoryForClass`), and remethodizes the target class
   (`_resolve_categories_for_class` → `_objc_add_category`) — entered
   only from `__objc_load_image` scanning a dyld-loaded image header's
   sections. A TL guest image is never a dyld image, so host libobjc
   never scans it, regardless of what fixups TL applied.

**Fabricating a fake image** (synthesize a `mach_header` + section
array in host memory pointing at host-format copies of the guest
categories, call the exported `__objc_load_image`) is rejected for v1:
the entry point's signature and expectations (header-info records,
preoptimized-cache interplay, image-state batching) are private and
version-dependent; a mistake corrupts global runtime state in ways that
surface inside Foundation, not at the call site; and it would make host
libobjc schedule the category `+load`s itself, double-running them
against TL's queue (§7). Revisit only behind a spike with per-OS
versioning — the public-API graft in §4 achieves the same dispatch
result with documented semantics.

## 6. Collisions

With no host category registry in play, the real collision surfaces are:

### 6.1 Selector collisions (the common case)

| Situation | Native behaviour | TL graft behaviour |
|---|---|---|
| Category defines selector the host class itself implements (e.g. overriding `-[NSString length]`, or a swizzle category) | Category method wins (category lists are searched before the class's own list); subclass implementations still win over the category | `class_replaceMethod`, warn-once `category override: +[NSString(GuestAdditions) length] overrides host IMP …`, save old IMP in registry |
| Two guest categories (same or different images) define the same selector on the same class | Both attach; **last loaded wins** (order across images is formally unspecified; apps must not rely on it) | Second graft sees own-method present → replace. Deterministic in TL: image load order (dependencies first, §7), then `catlist` order. Log both records |
| Category selector only inherited (superclass implements it) | Category wins over the inherited method for this class's subtree | Own-test is negative → `class_addMethod` succeeds; no warning (this is normal, not an override of the class itself) |
| Guest category `+load` swizzles (`method_exchangeImplementations`) | Swaps the two IMPs in the (single) runtime method lists | Works via agent-08 §2.3 hooks: the exchanged host `Method`s' registry records follow the swap; TL's category record must not keep a stale "current IMP" |

Undefinition risk to call out in diagnostics: a selector that exists
*only* because of an earlier guest graft looks, to the own-test, exactly
like a host framework method. The registry (§4 step 2) distinguishes
them (`grafted-from-image` vs `host-original`), and the
override warning fires only for the latter.

### 6.2 Class-name collisions

Target resolution is by bind provenance first (§3); name-only fallback
is the risk. Two host classes can share a name (a private framework
class vs Foundation's), and `objc_getClass` returns whichever the host
runtime registered first. Rules:

- If provenance gives a bind symbol, compare the resolved pointer
  against `objc_getClass(name)`: equal → HOST (confident); unequal →
  still HOST if the pointer is in TL's known-host-class set, else
  UNKNOWN → fail loud. Never graft by name onto a class whose pointer
  contradicts provenance.
- A *guest-defined* class must never be registered with the host runtime
  under a name a host class already owns (that decision belongs to the
  class-registration design; `objc_allocateClassPair` on an existing
  name returns the existing host class, which would silently merge
  guest and host classes — and then this document's HOST path would
  graft the guest class's own categories onto the host class). TL's
  guard: before grafting, assert the target pointer is not the proxy
  class of a guest-defined class with the same name; if it is, the
  category belongs to §8.

### 6.3 Duplicate categories

The same `(class, categoryName)` from two images is *not* an error
natively (no uniqueness registry for categories) — both attach,
per-selector last-wins. TL: do not de-duplicate by `(class,name)`;
de-duplicate only the exact same `category_t` address seen twice
(which happens by construction between `catlist`/`nlcatlist`, §1).
Log duplicates under `TL_TRACE_CATEGORIES=1`.

### 6.4 Threading / timing collisions

Grafting happens in the loader phase, before any guest thread exists
and before guest code runs; host threads of TL itself are not yet
dispatching messages to the target class. `class_addMethod`/
`class_replaceMethod` are internally locked regardless. Two rules keep
it race-free:

- Complete *all* grafts for an image before running any of its
  `+load`s (§7) — a `+load` that messages the target class must find
  the full category already attached (native guarantees this; §7
  verifies it).
- Never hold TL registry locks across a guest `+load` call: guest code
  re-enters host APIs, which may dispatch back into grafted trampolines
  for other selectors (agent 08 reentrancy). Registry lookups are
  lock-then-release; entries are immutable once published.

## 7. `+load` order

Native order (objc4 `load_images` → `prepare_load_methods` →
`call_load_methods`, and verified on a host test binary):

1. Images are processed in **dyld dependency order** (dependencies
   before dependants).
2. Per image, classes are realized and **all categories are attached
   first** (discovery is deliberately the last step of image loading,
   so no thread can dispatch into a half-attached image). Category
   methods are therefore callable from *inside* any `+load` of that
   image — verified: `+[A load]` calling a method defined only in
   `A(CatLoad)`/`A(CatNoLoad)` returned the category implementations.
3. `+load`s are then called: **classes first**, superclass-before-
   subclass (recursive scheduling), in `nlclasslist` order among
   unrelated classes; **then categories**, in `nlcatlist` order, each
   only after its parent class's `+load`. Verified sequence for
   classes `A`, `B<A`, categories `A(CatLoad)`, `NSString(MyCat)`:
   `A`, `B`, `A(CatLoad)`, `NSString(MyCat)`.
4. If a `+load` loads a new image (`dlopen`), scheduling loops until
   no new classes/categories are pending. Category `+load`s are run in
   one pass per round so "parent class first" can never be inverted by
   a category that loads its own parent class.

TL reproduces this per guest image, in the loader's topological image
order:

```
for image in load_order:                        // dependencies first
    fixups(image)                               // agents/06
    register_guest_classes(image)               // class agent; §8 targets
    for cat in catlist(image):  attach(cat)     // HOST: graft (§4); GUEST: §8
    queue_class_loads(image)                    // nlclasslist, super-first
    queue_category_loads(image)                 // nlcatlist ∩ HOST/GUEST
    run_loads():                                // guest interpreter now live
        push host autorelease pool              // agent 12
        while pending:
            drain class +loads (super-first)   // guest-defined classes only
            drain category +loads (queued order, via registry entry §4.4)
            // a +load that dlopens a guest image re-enters this loop
            // with that image's grafts queued; cap rounds defensively
        pop pool
```

Notes:

- **Host classes' own `+load` is never called by TL** — host dyld ran
  it before TL's `main`. Only *guest-defined* classes appear in
  `queue_class_loads`; a guest category on a host class contributes
  only its category `+load` to the category queue.
- TL must have the interpreter, guest main-thread stack/TLS, canonical
  selrefs (agent 11) and IMP trampolines (agent 08) operational
  *before* the first guest `+load` — exactly as native dyld runs ObjC
  `+load` before `main` with libobjc fully live. A guest `+load` may
  call Foundation through the normal host-import path.
- `+initialize` is untouched by this design: grafting does not
  initialize the host class (nor must TL force it), and category
  methods are visible to `+initialize` if/when host dispatch triggers
  it later.
- Guest `dlopen` during `+load` that brings a *new* category onto an
  already-loaded host class: graft then, queue its `+load` into the
  current round (§6.4 rules still apply; the image's other categories
  attach before its `+load` runs).

## 8. Guest-defined targets (not this document's graft path)

A category whose target is a guest-defined class (classification
GUEST, §3) is **not** grafted onto any host class by this pass:

- In host-bridging mode (default): the category attaches in TL's
  guest-runtime view of that class, and — if the class has a host
  proxy via `objc_allocateClassPair` — its method IMPs are rewritten
  to agent-08 stubs by the §2.2 scan of that document, which already
  covers `__objc_catlist` lists of guest classes. The relative→absolute
  list conversion agent 08 describes happens there, in guest metadata;
  do not also parse the same list here into host grafts (one owner per
  list, agent 11 §7's rule applied to method lists).
- In pure guest-emulation images (agent 11 §7 opt-out): the emulated
  runtime attaches the category in guest tables; this document's
  parser may be reused read-only to *decode* the lists, but must not
  touch host runtime state.
- Its `+load` is queued by the same §7 rules and invoked through
  guest dispatch / the agent-08 stub path for that class.

The HOST/GUEST boundary is the §3 classification, made once per
category and recorded in the registry — a category never straddles.

## 9. Diagnostics and failure modes

`TL_TRACE_CATEGORIES=1` logs, per category: image, `Class(Category)`
names, target classification + provenance basis, per-method
add/replace decision and (for replaces) whether the displaced IMP was
host-original or an earlier graft, `+load` queue/run events.
Default: silent except the warn-once lines below (stderr, `tl-run:`
style, exit 126 for hard failures):

| Condition | Behaviour |
|---|---|
| Malformed list (bad entsize, count overruns section, non-cstring name/types, IMP outside guest text) | Hard fail: image + section + list address |
| Relative-types flag (`0x20000000`) in a guest list | Hard fail (unsupported, §2.3) |
| Target UNKNOWN (§3) | Hard fail — never guess-graft by name |
| Target MISSING (weak/unresolved) | Skip category + its `+load`, warn once (native disavowal) |
| Graft overrides a host-original IMP | Warn once per `(class, sel)`; proceed (native behaviour, §6.1) |
| `class_addMethod` returns `NO` for a not-own selector | Hard fail (registry/runtime disagreement) |
| Category `+load` faults / unsupported instruction | Same loud abort path as agent 08 §9, naming `+[Class(Category) load]` |
| Guest protocol adopted by category not found on host | Skip adoption, log; methods still grafted (§4.3) |

## 10. Implementation checklist and fixtures

In `tl.c` terms (single-file loader today; cf. agent 08's proposed
`imp_trampoline.c` split — this pass lands wherever the ObjC scan
lives):

1. Section walker: find `__objc_catlist`/`__objc_nlcatlist` by
   segment+section name in each mapped guest image (section may live
   in `__DATA_CONST` or `__DATA` depending on minos). Record the
   loader's bind-provenance map for §3 while fixups run.
2. `category_t` + `method_list_t` decoders (§2) with bounds checks;
   unit-test both encodings against the §7-style fixtures below
   (generated with and without `-fobjc-relative-method-lists`).
3. Target classifier (§3) + graft (§4) using
   `objc_getClass`/`object_getClass`/`class_addMethod`/
   `class_replaceMethod`/`class_addProtocol`; TL links `-lobjc`
   (agent 11 §10 already requires it) and resolves Foundation classes
   on demand at graft time.
4. Registry records per §4/§6.1, shared with agent 08 §3.2 entries
   (the graft creates the entry; the entry *is* the category record).
5. Per-image load queue (§7) integrated with guest `dlopen`.

Fixtures (host-verifiable, mirroring §1/§7 experiments):

- `NSString(GuestAdditions)` with instance method, class method,
  `@property`, and `+load` that calls its own instance method —
  assert from guest `main` and from a host-side probe
  (`objc_getClass("NSString")` + `performSelector:`) that both see it.
- No-load category +load-bearing category on the same class:
  assert `catlist` attachment of both, `+load` of exactly one (§1).
- Duplicate selector across two categories and category-over-class
  override: assert last-wins and warn-once (§6.1).
- Category on a missing/weak class: assert skip + no `+load` (§3).
- Relative-list binary (`-fobjc-relative-method-lists`): assert
  identical graft results to the big-list build (§2.3).
- Load-order fixture (§7): classes `A`, `B<A`, categories on `A` and
  on `NSString`, printing from each `+load`; expect
  `A, B, A(cat), NSString(cat)` and category methods callable inside
  `A`'s `+load`.
...[truncated 11065 chars]