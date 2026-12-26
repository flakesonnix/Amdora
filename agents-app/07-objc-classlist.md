# 07 — Objective-C metadata in arm64 Mach-O (`__objc_classlist` / `__objc_catlist` / `__objc_protolist`, class structs, chained-fixup pointers, host-libobjc interpretation)

| | |
|---|---|
| Agent | 07/50 — ObjC classlist / Mach-O sections |
| Owns | Where ObjC metadata lives in an arm64 Mach-O, the byte layouts of `objc_class` / `class_ro_t` / method, ivar, property, protocol and category lists, how chained fixups encode every pointer in them, and what x86_64 host libobjc would do if handed the identity-mapped guest structs |
| Inputs | Parsed image (`src/macho.h`, agent 01); fixups applied exactly once by `apply_chained()` / classic streams (`src/tl.c`, agent 06) — **all walks in this doc are post-fixup** |
| Output | Loader/emulator contract: walk guest classlists in guest memory, never hand guest `Class`/`SEL`/`IMP` triples to host libobjc for dispatch (§7) |
| Scope | Plain arm64 and unauth/auth arm64e *userland* images as emitted by current clang/ld64. Non-chained (classic `LC_DYLD_INFO`) images reach the same final layout (§6.3). Swift reflection metadata is out of scope except for the tagging hazard in §3.3 |

**Decision in one paragraph:** the metadata is ordinary LP64 little-endian
data whose layouts are identical on arm64 and x86_64 (same libobjc source),
and after fixup application every internal pointer is a slid, host-valid
address because the loader identity-maps the guest reservation. That makes
guest classes *readable* by structure-walking code, but **not dispatchable
by host libobjc**: guest IMPs are arm64 code, guest SELs are uncanonicalised
strings, and guest classes are absent from the host class table (§7, each
verified experimentally). MVP therefore emulates the runtime lookup in
guest memory (interpreter intercepts `_objc_msgSend` and friends, walks
ro/rw-equivalent structures itself, and *interprets* the winning IMP),
bridging to host libobjc only when an object's isa is a host class.

All layouts below were verified against fixtures built for this doc:
`clang -target arm64-apple-macosx13.0` and `-target arm64e-apple-macosx13.0`
a two-class/one-category/one-protocol Foundation program, a classic-bind
variant (`-Wl,-no_fixup_chains`), a separate-TU external-class category,
plus a *host* x86_64 experiment (`objc_allocateClassPair`, cache fills,
fake-SEL dispatch). Addresses quoted are preferred vmaddrs
(image base `0x100000000`); runtime addresses are `preferred + slide`.

---

## 1. Section map

ObjC sections are split by mutability under dyld: lists that must be
read before any ObjC runtime runs sit in `__DATA_CONST` (made RO after
fixups), per-class structs that the runtime mutates sit in `__DATA`.

| Section | Segment | Contents | Pointer kind (pre-fixup) |
|---|---|---|---|
| `__objc_classlist` | `__DATA_CONST` | `Class[]` — one entry per **class defined in this image** (metaclasses are *not* listed; reach them via `class->isa`) | chained rebase (fmt 6/12), or classic rebase |
| `__objc_catlist` | `__DATA_CONST` | `category_t*[]` — see §1.1 for when this exists at all | chained rebase |
| `__objc_protolist` | `__DATA_CONST` | `protocol_t*[]` — protocols *defined or referenced* in this image (clang emits a local copy of even imported protocols, e.g. an `NSObject` protocol struct) | chained rebase |
| `__objc_imageinfo` | `__DATA_CONST` | 8 bytes: `uint32 version` (0), `uint32 flags` (observed `0x40` in every modern clang fixture, exec and dylib, arm64 and x86_64; treat as opaque — libobjc keys GC/image-shape decisions off it) | none |
| `__objc_data` | `__DATA` | `objc_class` structs, 40 B each, emitted as (metaclass, class) pairs consecutively: fixture order `meta(Base)@0x8540, Base@0x8568, meta(Child)@0x8590, Child@0x85b8` (symbols `_OBJC_METACLASS_$_X`, `_OBJC_CLASS_$_X`). Order in the section is not the classlist order contract — follow the classlist | mixed rebase/bind per field (§6) |
| `__objc_const` | `__DATA` (older images: `__DATA_CONST`) | `class_ro_t` (instance + meta), ivar lists, property lists, protocol lists, protocol `methodTypes` arrays, `category_t` structs (§1.1) | chained rebase |
| `__objc_selrefs` | `__DATA`, type `S_LITERAL_POINTERS (5)` | `SEL[]` slots; each slot is rebased to a string in `__objc_methname`. Small-method `nameOff` fields point *at these slots* (§4) | chained rebase |
| `__objc_classrefs` | `__DATA` | `Class[]` scratch slots for `_OBJC_CLASS_$_X` references: rebase if the class is local, bind if imported (`_OBJC_CLASS_$_NSObject`, `___CFConstantStringClassReference`) | rebase/bind |
| `__objc_ivar` | `__DATA` | `int32` ivar-offset storage, one slot per ivar, packed two per qword, no pointers | none (written by runtime at realize) |
| `__objc_methlist` | `__TEXT` | all `method_list_t`s (small format, §4). RO, and in fixtures the `__TEXT` segment has **no chained-fixup starts at all** — entries are pure relative offsets, so the lists are position-independent | none (relative) |
| `__objc_classname`, `__objc_methname`, `__objc_methtype` | `__TEXT`, `S_CSTRING_LITERALS` | NUL-terminated class names, selector strings, method type strings | none |
| `__objc_stubs` | `__TEXT` | arm64 direct-dispatch stubs (`_objc_msgSend$selName`): load the GOT slot for `_objc_msgSend`, call it. Executed by the interpreter like any guest code (§7.4) | via `__got` binds |
| `__got` | `__DATA_CONST` | bind slots for imported functions **and** imported ObjC symbols (`_OBJC_CLASS_$_NSObject`, `__objc_empty_cache`, `_objc_msgSend`, …) | chained/classic bind |

Loader notes:

- Find sections with the parser's by-name lookup (`tl_macho_find_section`);
  any of classlist/catlist/protolist may be absent (pure-C image, or a
  dylib that defines no classes). Absence ≠ error.
- Walk only **after** fixups: pre-fixup, every slot above is packed
  chain bits, not a pointer (§6). `tl.c` applies fixups before entry,
  so by the time guest code runs the memory layout is the plain one
  in §2–§5. A metadata pre-scan at load time must either run after
  `apply_chained()` or decode the chains itself.
- `__DATA_CONST` ends up RO; `__objc_data`/`__objc_const` stay RW
  because a real libobjc realize writes `bits`, cache and ivar offsets
  there. A guest-memory emulator must likewise keep them writable or
  keep its rw-equivalent state translator-side (§7.4).

### 1.1 The catlist that usually isn't there

Modern ld64 **merges a category into its class's method list at link
time when the class is also defined in the same image** (verified: a
same-image `@interface Base07 (Cat07)` produces no `category_t` and no
`__objc_catlist`; `catMethod` appears as entry 0 of Base07's own instance
method list). `__objc_catlist` + `category_t` (§5.4) are emitted only
for categories on classes defined in *other* images (verified with a
category on `NSString`: catlist present, one `category_t`
`__OBJC_$_CATEGORY_NSString_$_Cat07Ext`). System-framework images are
full of the latter. Emulator rule: if the section exists, process it;
never synthesise categories for same-image methods — they are already
in the ro lists. (Older toolchains emitted catlists unconditionally;
the walk must handle both.)

---

## 2. `struct objc_class` (40 bytes, both arches)

| Off | Field | In-file value | After a real realize |
|---:|---|---|---|
| `0x00` | `Class isa` | metaclass pointer (rebase), or bind to `_OBJC_METACLASS_$_<superclass>` for a metaclass whose superclass is imported | unchanged |
| `0x08` | `Class superclass` | superclass pointer (rebase), or bind to `_OBJC_CLASS_$_<superclass>` if imported; `NULL` for the root class | unchanged |
| `0x10` | `cache_t` word 0: `bucket_t *_buckets` | **bind to `__objc_empty_cache`** in libobjc (all-zero bucket array) | heap bucket array allocated by libobjc on first cache fill |
| `0x18` | `cache_t` word 1: `_mask` (low32) ‖ occupied/flags (high32) | `0` — never a fixup slot (§6.2) | mask/occupied packed here; exact packing is libobjc-internal (host experiment: after first fill `mask=3`, occupied increments in the high word's low bits) |
| `0x20` | `class_data_bits_t bits` | plain pointer to this class's `class_ro_t` (§3) | tagged rw pointer (§3.3) |

`bucket_t` is `{ SEL _cmd; IMP _imp; }` (16 B) — confirmed on the host:
after one dispatch the first bucket pair is `{canonical SEL, IMP}`.

Field notes:

- **Metaclass pairing is data, not layout.** `meta->isa == meta` only for
  the root metaclass chain terminus; generally `class->isa` is its
  metaclass, `metaclass(superclass)` is the superclass's metaclass, and
  the root class's metaclass has `superclass` = the class object itself
  (then root class `superclass = NULL`). Walk `isa`/`superclass` fields;
  do not assume the 40-byte stride pairing in `__objc_data`, although
  clang currently emits pairs (`meta,class,meta,class…`).
- The `+0x18` word is called `cache_ptr2`/`vtable` in some old headers.
  In the current runtime it is the second word of the embedded
  `cache_t`: it is zero in every file we built, carries no fixup, and
  on the host changes exactly when the cache fills. Treat it as opaque
  cache state — an emulator should not parse it (§7.3).
- `objc_object` (an instance) is just `{ Class isa; }` at `+0x00`:
  instance layout starts with the isa slot, which is why
  `class_ro_t.instanceStart` is 8 for ordinary classes (§3).

Worked example (fixture, post-fixup, plain arm64; preferred addrs):

```
_OBJC_CLASS_$_Base07      @0x100008568
  +0x00 isa        = 0x100008540   _OBJC_METACLASS_$_Base07
  +0x08 superclass = <bind>        _OBJC_CLASS_$_NSObject (host, dyld cache)
  +0x10 buckets    = <bind>        __objc_empty_cache (host libobjc)
  +0x18 mask/occ   = 0
  +0x20 bits       = 0x100008138   __OBJC_CLASS_RO_$_Base07
_OBJC_METACLASS_$_Base07 @0x100008540
  +0x00 isa        = <bind>        _OBJC_METACLASS_$_NSObject
  +0x08 superclass = <bind>        _OBJC_METACLASS_$_NSObject
  +0x10 buckets    = <bind>        __objc_empty_cache
  +0x18 mask/occ   = 0
  +0x20 bits       = 0x100008000   __OBJC_METACLASS_RO_$_Base07
```

---

## 3. `class_ro_t` (72 bytes, `__objc_const`)

| Off | Type | Field | Fixture values |
|---:|---|---|---|
| `0x00` | `uint32` | `flags` | `0` instance; `0x1` (`RO_META`) for every metaclass ro |
| `0x04` | `uint32` | `instanceStart` | first ivar offset: 8 (after isa), 56 for Child07 (inherited size), **40 for metaclasses** (= `sizeof(objc_class)`) |
| `0x08` | `uint32` | `instanceSize` | 56 Base07, 72 Child07, 40 metaclasses |
| `0x0c` | `uint32` | `reserved` | 0 |
| `0x10` | `const char*` | `ivarLayout` | NULL, or a layout bitmap *string* (one char per 8-byte slot) when the class has ARC/weak ivars |
| `0x18` | `const char*` | `name` | `"Base07"` — points into `__objc_classname` |
| `0x20` | `const method_list_t*` | `baseMethodList` | §4; NULL if no methods |
| `0x28` | `const protocol_list_t*` | `baseProtocols` | §5.3; NULL or list |
| `0x30` | `const ivar_list_t*` | `ivarList` | §5.1; NULL for metaclasses |
| `0x38` | `const char*` | `weakIvarLayout` | NULL or bitmap string |
| `0x40` | `const property_list_t*` | `baseProperties` | §5.2; NULL for metaclasses |

Selected `flags` bits (libobjc `class_ro_t` enum; only `RO_META`
fixture-verified): `RO_META 0x1`, `RO_HAS_CXX_CTOR`, `RO_HAS_CXX_DTOR`,
`RO_ROOT`, `RO_HAS_LOAD_METHOD` (+load IMP must run at realize), and the
Swift-class bits (`RO_IS_SWIFT*`) that mark classes whose `bits` field
is not a plain ro pointer (§3.3).

Metaclass ro differs systematically: `flags & RO_META`,
`instanceStart == instanceSize == 40`, `ivarList == NULL`,
`baseProperties == NULL`, and its `baseMethodList` holds the **class
methods** (the methods messages to the class object dispatch to).
Name string is shared with the instance ro.

### 3.1 Instance layout arithmetic

`instanceSize` is the allocation size; each ivar's offset slot (§5.1)
already contains its final offset in compiler-emitted images
(fixture Base07: slots hold `8,16,24,32,40,48` for
`_baseIvar,_name,_d,_priv,_count,_title`, matching
`instanceStart=8 … instanceSize=56`). A real libobjc *recomputes* these
at realize (superclass size + alignment walk) and rewrites the slots —
same values here because LP64 alignment rules agree across arches
(§7.5 caveat for SIMD/long-double ivars).

### 3.2 What is *not* in ro

Category methods/properties (same-image: merged in, §1.1; external:
`category_t`, §5.4), runtime-added methods, the method cache, and the
rw copy below. ro is immutable image data; everything mutable belongs
to the runtime's per-class rw struct.

### 3.3 `bits` decode (file state vs runtime state)

In the file, `bits` is a plain ro pointer: low bits clear, bit63 clear.
libobjc's `class_data_bits_t` decode, as observed on the host:

```c
uintptr_t b = cls->bits;
Class data = (Class)(b & 0x7ffffffffff8ULL);   // drop flag bits (top + low3)
bool is_rw = b >> 63;                          // realized: rw heap struct
// file state: is_rw == 0, data == ro
```

Post-realize host values look like `0x8000600000c78024`: bit63 set,
data = heap rw struct, low flag bits added (bit2 `0x4` appears after
initialisation in the host experiment). Two consequences:

1. A guest-memory walker must implement this decode rather than assume
   `bits` is always ro — after host libobjc (or a guest emulator)
   realizes a class, `bits` points at a heap rw struct whose layout is
   runtime-private. **Emulator rule: snapshot/parse ro at load, before
   anything realizes the class, or keep your own rw-equivalent copy**
   and never let host libobjc write a tagged `bits` into guest memory
   you parse (§7.4).
2. Swift classes tag `bits` differently (low-bit swift-pointer
   encoding, `RO_IS_SWIFT`): the masked value is not a `class_ro_t*`.
   Identity-mapped Swift class structs handed to x86_64 libobjc take
   the Swift branch into x86_64 reflection data that does not describe
   arm64 metadata. Defer/reject Swift-tagged classes in the emulator;
   do not decode them as ObjC ro.

---

## 4. Method lists

Header (8 B), then `count` entries:

```c
struct method_list_t {
    uint32_t entsize_and_flag; // low bits: entry size; 0x80000000 = SMALL
    uint32_t count;
};
```

### 4.1 Small lists (all modern clang output: `entsize_and_flag = 0x8000000c`)

Entries are 12 bytes of **int32 offsets, each relative to its own
field's address**:

```c
struct method_t_small {
    int32_t nameOff;   // -> SEL* slot in __objc_selrefs; SEL = *(char**)(entry+0+nameOff)
    int32_t typesOff;  // -> char* at entry+4+typesOff   (__objc_methtype)
    int32_t impOff;    // -> IMP   at entry+8+impOff     (guest __text)
};
```

The selref indirection is the point: `__TEXT` needs no fixups, selector
strings are shared through `__objc_selrefs`, and the runtime uniquifies
SELs at realize by *dereferencing the slot and registering the string*
(§7.2). Verified decode (fixture Base07 instance list, count 7):

| # | SEL (via slot deref) | types | IMP |
|---|---|---|---|
| 0 | `catMethod` | `v16@0:8` | `0x100000c94` |
| 1 | `act:n:` | `v28@0:8@16i24` | `0x100000a98` |
| 2 | `val` | `i16@0:8` | `0x100000b04` |
| 3,4 | `title`, `setTitle:` (synthesised accessors) | `@16@0:8`, `v24@0:8@16` | … |

Type strings encode return type then argument types **with byte
offsets** (`@` = id/object, `#` = Class, `:` = SEL, `v` = void,
`i/q/d/f/B…`); an emulator that must marshal host↔guest calls needs
them, a pure guest-memory dispatch does not.

### 4.2 Large lists (`entsize_and_flag` without `0x80000000`, entry size 24)

```c
struct method_t { SEL name; const char *types; IMP imp; };  // absolute pointers
```

Found in older images and in runtime-built (rw) lists — libobjc expands
small ro lists into large method arrays when it realizes a class. A
walker must handle both (entry size is `entsize_and_flag & 0x3fffffff`
after masking flag bits; never hard-code 12).

Lists are **not** contiguous in `__objc_methlist`: each ro/category/
protocol field points at its own list, lists may be separated by
alignment padding, and scanning the section linearly derails after the
first list (observed). Always enter lists through their owning struct.

---

## 5. Ivar, property, protocol and category lists

### 5.1 Ivar list

Header `{ uint32 entsize (32), uint32 count }`, then `ivar_t` (32 B):

| Off | Field | Notes |
|---:|---|---|
| `0x00` | `int32_t *offset` | points at this ivar's slot in `__objc_ivar` (§3.1); guest code compiled with ivar *direct access* dereferences it at runtime, so the slot value must be correct in guest memory even under emulation |
| `0x08` | `const char *name` | `"_name"` |
| `0x10` | `const char *type` | ObjC type encoding: `i`, `q`, `d`, `f`, `@"NSString"` |
| `0x18` | `uint32 alignment_log2` | 2 = 4-byte, 3 = 8-byte |
| `0x1c` | `uint32 size` | bytes |

### 5.2 Property list

Header `{ uint32 entsize (16), uint32 count }`, then
`property_t { const char *name; const char *attributes; }` (16 B).
Attributes are a comma string, e.g. `T@"NSString",&,N,V_title`
(retain, nonatomic, backing ivar `_title`), `Ti,N,V_count`,
`TQ,R` (readonly inherited NSObject properties appear in subclass
ro lists too — fixture Child07 lists `hash/superclass/description`
from NSObject).

### 5.3 Protocol list and `protocol_t`

`protocol_list_t { uint64 count; protocol_t *list[]; }` (count first —
verified: Child07's list is `{1, &P07}`).

`protocol_t` is 96 B (`0x60`, the value also stored in its own size
field at `+0x40`):

| Off | Field | Notes |
|---:|---|---|
| `0x00` | `void *isa` | `NULL` in file |
| `0x08` | `const char *name` | `"P07"`, `"NSObject"` |
| `0x10` | `protocol_list_t *protocols` | inherited protocols (P07 → NSObject) |
| `0x18` | `method_list_t *instanceMethods` | required |
| `0x20` | `method_list_t *classMethods` | required |
| `0x28` | `method_list_t *optionalInstanceMethods` | |
| `0x30` | `method_list_t *optionalClassMethods` | |
| `0x38` | `property_list_t *instanceProperties` | |
| `0x40` | `uint32 size` ‖ `uint32 flags` | one qword: `0x60` observed |
| `0x48` | `const char **methodTypes` | parallel array of type strings for *all* methods above (fixture: NSObject 19 required + 1 optional = 20 entries; P07 = 2) — lets `protocol_copyMethodDescriptionList` answer without walking lists |
| `0x50,0x58` | reserved | zero in fixtures |

### 5.4 `category_t` (48 B, only when §1.1 applies)

| Off | Field | Fixture (NSString category) |
|---:|---|---|
| `0x00` | `const char *name` | `"Cat07Ext"` (category name, not class name) |
| `0x08` | `Class cls` | bind to `_OBJC_CLASS_$_NSString` |
| `0x10` | `method_list_t *instanceMethods` | small list, §4 |
| `0x18` | `method_list_t *classMethods` | |
| `0x20` | `protocol_list_t *protocols` | |
| `0x28` | `property_list_t *instanceProperties` | |

Attach semantics in a real runtime: look `cls` up **by name** in the
host class table, prepend methods (category wins over the class's own),
flush caches. For an emulator: same-image categories need no attach
(§1.1); external categories attach to whatever class the name resolves
to in *guest-emulated* space — attaching a guest category to a host
class through host libobjc mutates the host process's NSString for
everyone and still dispatches to arm64 IMPs (§7.5). Defer external
categories on host classes; apply external categories on guest classes
in the emulator's own tables.

---

## 6. Chained-fixup pointers inside ObjC metadata

### 6.1 Which slots are fixups

Every pointer field in §2/§3/§5.1–5.4, every `__objc_classlist` /
`__objc_catlist` / `__objc_protolist` entry, and every selref/classref
slot is a chained-fixup slot. Exceptions, all deliberate:

- `objc_class+0x18` (cache word 1) — zero, no slot;
- small method entries — relative offsets, no slots (§4.1);
- ivar offset storage values — plain integers;
- `__objc_imageinfo` — plain integers.

### 6.2 Formats in the wild (per segment, from the starts table)

| Image | `pointer_format` | Stride | Encoding of the slots above |
|---|---|---|---|
| plain arm64 (+ x86_64 host images) | 6 `DYLD_CHAINED_PTR_64_OFFSET` | 4 | rebase: `target:36` = image offset, `high8:8`, `next:12`, `bind=0`; bind: `ordinal:24`, `addend:8`, `next:12`, `bind=1` |
| arm64e userland | 12 `DYLD_CHAINED_PTR_ARM64E_USERLAND24` | **8** | unauth rebase: `target:43`, `high8:8`(43–50), `next:11`, `bind=0`, `auth=0`; unauth bind: `ordinal:24`, `addend:19(signed)`, `next:11`, `bind=1`, `auth=0`; auth forms add `diversity:16, addrDiv:1, key:2` in bits 32–50 |

Two fixture-verified points worth stating plainly because docs disagree:

1. **Bind ordinal is the 0-based index into the imports table** for
   these formats (and that is what `tl.c:apply_chained()` uses:
   `import_vals[ord]`). In the arm64 fixture, Base07's metaclass isa
   slot carries ordinal 22 = `imports[22] = _OBJC_METACLASS_$_NSObject`
   and its superclass slot (Base07 class) ordinal 19 =
   `_OBJC_CLASS_$_NSObject`. The 1-based convention belongs to classic
   bind streams, not chained entries.
2. **Arm64e `next` stride is 8 for formats 9/12.** Fixture chain in
   `__DATA` page: isa(`next=1`) → superclass(`next=1`) → cache
   unauth-bind(`next=2`, skipping the unchained `+0x18` word) → bits.
   `tl.c` currently multiplies arm64e `next` by 4 — for fmt 9/12 that
   lands mid-struct; treat as a bug to fix/verify against agent 06
   before trusting arm64e ObjC images (plain-arm64 fmt 6 stride 4 is
   correct as-is).

Auth entries are the norm for arm64e class pointers, not the exception.
Fixture Base07 class slot-for-slot (raw file qwords, fmt 12):

```
+0x00 isa        0x800d6ae100008540  auth-rebase: target=0x8540 (runtime offset),
                                      diversity=0x6ae1, addrDiv=1, key=2 (DA), next=1
+0x08 superclass 0xc00db5ab00000013  auth-bind: ordinal=19 (_OBJC_CLASS_$_NSObject),
                                      diversity=0xb5ab, addrDiv=1, key=2, next=1
+0x10 buckets    0x4010000000000015  unauth-bind: ordinal=21 (__objc_empty_cache), next=2
+0x18 mask/occ   0x0000000000000000  (no fixup)
+0x20 bits       0x800d61f800008138 auth-rebase: target=0x8138 (its class_ro_t),
                                      diversity=0x61f8, addrDiv=1, key=2, next=1
```

An identity-mapped guest interpreter that strips PAC (agent 15) needs
these slots *canonicalised* to plain pointers — `tl.c` already does:
auth-rebase → `image_base + target32`, auth-bind → `resolved + 0`
(diversity/addend dropped). That is correct for guest consumption
because the guest will never authenticate them back; it is one more
reason the same memory is *not* suitable for arm64e-native libobjc,
which would expect to re-sign or at least read the auth form.

Chain-walk rule (agent 06 §7.4, restated for metadata): decode the
whole chain into a fixup list **before** writing any slot — applying a
fixup overwrites `next` bits. Class structs are the worst case because
a mis-walk silently corrupts `isa`/`superclass`/`bits` interpretation
rather than faulting.

### 6.3 Classic (`LC_DYLD_INFO`) images

Same final memory, different file encoding (verified with
`-Wl,-no_fixup_chains`): rebase slots hold plain preferred vmaddrs,
bind slots hold 0, and `otool -dyld_info` shows the expected binds
(`_OBJC_CLASS_$_NSObject`, `_OBJC_METACLASS_$_NSObject`,
`__objc_empty_cache`, `_objc_msgSend`, …) at exactly the §2 offsets.
Post-fixup layouts in §2–§5 are identical; the emulator cannot tell
which encoding the loader consumed, and must not need to.

---

## 7. How host (x86_64) libobjc would interpret identity-mapped guest structs

Setup under analysis: `tl.c` `map_guest()` reserves one host region and
maps each segment at `guest_vmaddr + slide`, so **guest VA == host VA**
for every guest byte; `apply_chained()`/classic binds then rewrite
slots in place: internal rebases → slid guest addresses, imports →
host symbol addresses (`_OBJC_CLASS_$_NSObject` → dyld-cache NSObject,
`__objc_empty_cache` → host libobjc's, `_objc_msgSend` in GOT → host
function). Every pointer in §2–§5 is therefore directly dereferenceable
host-side, and the *static* layouts are arch-identical. The hazards are
all in the *runtime* fields and tables host libobjc maintains around
the structs. Each hazard below is stated with its evidence.

### 7.1 What works unchanged

- Reading ro data (`name`, lists, type strings), superclass chains that
  cross guest→host (`Base07 → NSObject` via bind), ivar offset slots,
  protocol `methodTypes`. All are plain pointers/strings/integers.
- The initial cache state (`buckets = __objc_empty_cache`, word1 = 0)
  is exactly a fresh host class's state (host experiment: a freshly
  allocated class pair has the same pair of values) — no guest cache
  state ever needs converting, because files never contain a filled
  cache.

### 7.2 SELs: guest strings are not host selectors (fatal for naive host dispatch)

Host libobjc SELs are **canonicalised**: `sel_registerName` uniquifies
a string once and every dispatch compares SEL *pointers* (cache buckets
store the pointer; list lookup compares pointer equality after
realize-time uniquification). Guest SELs are char\* into guest
`__objc_methname`, reached via `__objc_selrefs` slots.

Host experiment (x86_64, this machine): register `dynAct` on a dynamic
class, then `objc_msgSend` with a malloc-duplicated `"dynAct"` string
as SEL — same text, different pointer. Result: forwarding abort,
*"selector … does not match selector known to Objective C runtime"*,
unrecognised-selector exception. The method exists; the SEL pointer is
simply not canonical.

Applied to identity-mapped guest classes, both directions fail:
host realize would uniquify method names into *host* canonical SELs
(copying guest strings into libobjc's table), while guest dispatch
sites pass *guest* SEL pointers from selrefs — cache miss, list
pointer-compare miss, forwarding. Conversely a guest-emulated lookup
that compares guest SEL pointers against host-canonicalised rw lists
fails the same way. **Any bridge must canonicalise by string text**
(host: `sel_getUid(guest_sel_string)` before calling host msgSend;
emulator: compare strings, or keep a guest-side canonicalisation table
keyed by text). Identity mapping makes the guest string host-readable,
which is what makes canonicalisation-by-text possible at all.

### 7.3 IMPs: guest methods are arm64 code (fatal for host dispatch)

Every IMP in a guest method list — instance, class, category, protocol
default implementations, `+load` — is an arm64 `__text` address.
Host realize copies IMP pointers verbatim into its rw method arrays;
host `_objc_msgSend` would call them as x86_64 functions and execute
arm64 bytes. There is no arch-neutral IMP representation to convert:
the entry points, prologues and calling convention are guest code.
Options are exactly two: rewrite IMPs to translator trampolines that
marshal a host→guest call (reverse of the existing guest→host import
trampolines, with AAPCS↔SysV register/stack translation), or never let
host msgSend dispatch a guest IMP — i.e. emulate lookup and *interpret*
the IMP (§7.4). The same applies to `__objc_stubs` direct-dispatch
arm64 code: fine under the interpreter, meaningless natively.

### 7.4 Cache and `bits` mutation are one-way doors

If host libobjc ever realizes a guest class it will: allocate a heap
rw struct and store the tagged pointer (`bit63` set, §3.3) into guest
`class+0x20`; expand small methlists to large arrays with canonicalised
SELs (§7.2) and guest IMPs (§7.3); fill the guest class's cache buckets
with host SEL/IMP pairs in a host-malloc'd bucket array (the `+0x10`
pointer would stop being `__objc_empty_cache`); rewrite ivar offset
slots; and run `+load` (arm64 IMP, §7.3). After that, guest memory no
longer matches the file-format layouts in §2–§4, and a guest-side
walker that assumes `bits == ro` reads garbage. The cache *packing*
(`+0x18` word) is additionally libobjc-internal: host experiment shows
mask/occupied/flag bits packed there in a form no guest code should
parse. **Rule: whoever realizes a class owns its cache/`bits`
encoding. The translator must pick one owner per class** — recommended:
the emulator owns guest classes (snapshot ro at load, translator-side
rw/cache, guest `bits` left pointing at ro or at an emulator-defined
rw in guest `__DATA`), host libobjc owns host classes, and the two
never write each other's class structs.

### 7.5 Registration, name lookup, categories, protocols, Swift

- **Class table.** Host libobjc's name→class table is populated by dyld
  registering *host* images' classlists. Guest classes were never
  registered: `objc_getClass("Base07")`, `NSClassFromString`,
  `objc_lookUpClass` return nil host-side, and guest `_objc_opt_class`
  binds resolve to the host function, which answers only for host
  classes (correct for imported ones like `NSString`, wrong for
  guest-defined ones). Name-based APIs in guest code therefore need
  emulator interception (`_objc_opt_class`, `objc_getClass`,
  `NSClassFromString` via Foundation) backed by a guest class-name
  table built from the classlists — or explicit registration of guest
  classes into host libobjc, which has no supported entry point
  (image registration `_objc_init` takes a dyld header walk over a
  *host* image) and would trigger §7.2–7.4 wholesale. Don't.
- **Categories on host classes** (§5.4) applied through host libobjc
  would prepend arm64 IMPs to process-global host classes (Foundation
  behaviour changes for the host process itself, cache flushes, §7.3
  dispatch crashes on first use). Defer; apply only in emulator tables.
- **Protocols** are the most benign: name-keyed host protocol table
  misses guest protocols (`@protocol(P07)` uniquification by pointer
  would create a host-side duplicate), but conformance by walking
  guest `protocol_list_t`s (pointer identity within guest memory)
  works in an emulator. `methodTypes` (§5.3) is pure strings — safe to
  read host-side.
- **Instances/ivars.** Object allocation sizing from ro
  `instanceSize` is arch-identical; ivar offsets recomputed by host
  realize match guest ro for ordinary ivars but may diverge for
  arm64-only alignments (NEON vector ivars, `long double`) — another
  reason guest classes should not be host-realized. Instances created
  by guest alloc IMPs are just guest-memory blobs `{isa, ivars…}` and
  are fine under emulation.
- **Swift-tagged classes** (§3.3): reject/defer in the emulator rather
  than mis-decode as ObjC ro; host libobjc's Swift branch expects
  x86_64 reflection data.

### 7.6 Recommended split (emulator contract for the ObjC work)

1. **Guest classes** (isa inside the guest reservation): translator
   intercepts guest branches to `_objc_msgSend`, `_objc_msgSendSuper`,
   `_objc_opt_class`, `objc_getClass`, `class_get*`/`sel_getUid` family
   (existing GOT/stub intercept machinery — the guest's `__objc_stubs`
   and GOT already funnel here). Lookup walks identity-mapped ro
   structures: start at `object->isa` (`+0x0`), follow `superclass`
   (`+0x08`), decode small/large method lists (§4), compare SELs by
   **string text** (or guest-canonicalised pointer via a translator
   table — never host SELs, §7.2), then *interpret* the winning IMP as
   guest code with LR set for return. Translator-side cache keyed by
   (class, sel-text); guest cache words are ignored, so host-filled
   buckets or the empty-cache template are irrelevant.
2. **Host classes** (isa outside the reservation — dyld cache / host
   heap, e.g. an `NSString` handed to guest code, or a guest class's
   imported superclass reached by walking past the guest classes):
   canonicalise the guest SEL string through host `sel_getUid`, call
   host `_objc_msgSend` through the SysV gate with the guest IMP
   trampoline contract reversed if a callback lands in guest code.
   Superclass walks cross the boundary by isa residency check at each
   step — this is what makes `Base07(guest) → NSObject(host)` work.
3. **Never** pass a guest `Class` to a host runtime function that
   realizes, registers, categories or caches on it (`objc_registerClassPair`
   with a synthesized pair is the only host-safe "create a class" path,
   and it creates a *host* class unrelated to the guest struct).
   Passing guest class pointers to host functions as opaque `Class`
   arguments (e.g. storing in an `NSArray`) is safe.
4. `+load` (`RO_HAS_LOAD_METHOD`): run by interpreting the IMP at
   emulator realise time, in classlist order, image by image — never
   via host libobjc.
5. Categories: same-image already merged (§1.1); guest-class external
   categories attached in emulator tables; host-class categories
   deferred with a diagnostic (§7.5).

What already works today with no ObjC support: binds that merely fetch
host class pointers (`_OBJC_CLASS_$_NSObject` in classrefs/GOT,
`___CFConstantStringClassReference`) resolve to real host classes, so
guest code that passes them to host functions behaves. The first guest
instruction that *sends a message to a guest-defined class*, dereferences
a guest class struct, or looks a guest class up by name is where the
emulator above becomes load-bearing.

---

## 8. Loader checklist (metadata-specific)

1. After fixups, walk `__objc_classlist` (§1): validate each entry is
   inside the guest reservation, 8-aligned, `bits` (masked per §3.3)
   points at a plausible ro (name string readable, `instanceSize`
   sane) — malformed images fail here, not mid-dispatch.
2. Build the guest name table now (class name → class ptr, protocol
   name → protocol ptr) for `_objc_opt_class`/`objc_getClass`
   interception; do not consult host libobjc's table for guest names.
3. Handle absent catlist as the common case (§1.1); if present, apply
   categories per §7.6.5. Handle absent protolist/ro protocol lists as
   NULL.
4. Arm64e: confirm the loader canonicalised auth slots (§6.2) and that
   the arm64e chain stride is 8 — otherwise class structs are corrupt
   before the walker ever runs. Plain-arm64 fmt 6 / classic images
   need no such check.
5. Keep `__objc_data`/`__objc_const` guest pages writable for the
   emulator's runtime writes (ivar slots are already correct from the
   linker, but `+load`/cache-equivalent state must not fault), or
   snapshot ro into translator memory at load and treat guest ro pages
   as read-only thereafter. Pick one; document it next to `map_guest()`.

## 9. Verification

Fixtures (all built ad hoc for this doc; rebuild to re-verify):

```sh
clang -target arm64-apple-macosx13.0  -fno-objc-arc -framework Foundation probe.m -o probe_arm64
clang -target arm64e-apple-macosx13.0 -fno-objc-arc -framework Foundation probe.m -o probe_arm64e
clang -target arm64-apple-macosx13.0  -fno-objc-arc -framework Foundation probe.m \
      -Wl,-no_fixup_chains -o probe_classic
otool -v -s __DATA_CONST __objc_classlist probe_arm64
otool -v -s __DATA __objc_data probe_arm64
nm probe_arm64 | grep OBJC_        # _OBJC_CLASS_$_ / _OBJC_METACLASS_$_ / __OBJC_CLASS_RO_$_
```

- Layouts in §2–§5 read back from the fixtures post-fixup (class/ro/
  methlist/ivar/prop/protocol/category field values quoted inline);
  host-side cache/`bits` behaviour and the fake-SEL abort from the
  x86_64 `objc_allocateClassPair` experiment (§7.2–7.4).
- Acceptance for the future emulator: superclass walk guest→host
  terminates at NSObject; `respondsToSelector`/dispatch finds
  `act:n:`, synthesised accessors and class methods via meta ro;
  category-on-guest-class methods dispatch; a category on a host class
  is deferred loudly, not half-applied; guest code sending a message
  with a selref SEL dispatches by text even though no host SEL was
  ever created for it (§7.2); no guest IMP is ever called natively
  (§7.3 — assert in the SysV gate during bring-up).
