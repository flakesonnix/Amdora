# 13 — Constant strings: `___CFConstantStringClassReference`, `__NSConstantString`, and guest `@"..."` literals

| | |
|---|---|
| Agent | 13/50 (agents-app) — constant strings |
| Owns | What the loader must write into guest `__cfstring` slots (and legacy `__objc_stringobj` slots) so a guest `@"..."` literal is a valid host `NSString`/`CFStringRef`, and the rules for host-created strings crossing back into guest code |
| Inputs | Guest Mach-O sections/fixups (chained or classic); host process with CoreFoundation + Foundation available to `dlopen` |
| Output | Load-time resolution rule for the two data symbols below; boundary rules for both directions. No runtime conversion of literals |

**Decision in one paragraph:** A guest `@"..."` literal needs **no copying, no
conversion, and no per-call patching**. Its 32-byte struct already lives in
guest memory that is real host memory (this translator maps guest segments
into the host address space), and the arm64-guest and x86_64-host layouts are
byte-identical (LP64, little-endian). The loader only has to make the two
fixups the Mach-O already describes correct: rebase the `str` field to the
slid host address of the body, and bind the `isa` field to the **host**
`__NSCFConstantString` class address obtained from CoreFoundation's exported
`__CFConstantStringClassReference` symbol. That single value is the whole
trick — and the whole trap: `[NSString class]`, the *contents* of the symbol,
a translator stub, and `0` are all catastrophic in ways that surface deep
inside CoreFoundation, far from the load. Host-created strings going the
other way are passed by pointer verbatim; only the dispatch/ownership layer
(agents-app objc docs, cf. `agents/17-frameworks-gui.md` §6) needs to know
they exist.

Facts marked "verified" were checked on macOS 15.8.5 (x86_64 host, Apple
clang 17) with a hand-built `CFConstantString`-shaped struct driven through
host Foundation/CF APIs, plus a cross-compiled arm64 guest executable
inspected with `otool -dyld_info` / `llvm-objdump`.

---

## 1. What the guest binary actually contains

### 1.1 Sections (modern, default `-fconstant-cfstrings`)

For every distinct `@"..."` literal the linker emits one 32-byte entry in the
`__cfstring` section (`__DATA_CONST,__cfstring` in modern binaries,
`__DATA,__cfstring` in older ones), and points it at a body in
`__TEXT,__cstring` (8-bit) or `__TEXT,__ustring` (UTF-16LE; chosen as soon as
the literal is not all-ASCII). Verified on a linked arm64 guest:

```text
__TEXT,__cstring     bodies for flags=0x7c8 entries
__TEXT,__ustring     bodies for flags=0x7d0 entries
__DATA_CONST,__cfstring  3 entries × 32 bytes, e.g.
  +0x000 bind  ___CFConstantStringClassReference   (CoreFoundation)
  +0x010 rebase -> __cstring body
  +0x020 flags/len are plain immediates in the file — not fixups at all
```

i.e. per entry there are exactly **two fixups**: a *bind* at `+0x00` (the
`isa` field) and a *rebase* at `+0x10` (the `str` field). `flags` (with its
padding word) and `length` are file immediates the loader must copy verbatim
and never recompute (§4).

### 1.2 Symbols, and the underscore counting

Mach-O symbol text is shown with the Mach-O leading `_` already included.
The three names that matter, confusingly similar:

| Mach-O text in guest | C name | Kind | Host meaning |
|---|---|---|---|
| `___CFConstantStringClassReference` | `__CFConstantStringClassReference` | **data** import (bind, addend 0) | Address of CF's exported variable; numerically the `__NSCFConstantString` Class object (§3) |
| `_OBJC_CLASS_$_NSConstantString` | `OBJC_CLASS_$_NSConstantString` | data import (bind) | Legacy `-fno-constant-cfstrings` only: the `NSConstantString` Class (§7) |
| `__NSConstantString` | `__NSConstantString` | **not a link symbol on modern macOS** | clang's predefined builtin *type* name for the §2 struct; `dlsym` for it returns NULL in CF, Foundation, and `RTLD_DEFAULT` (verified). Do not invent a lookup for it |

`__NSConstantStringClassReference` / `_NSConstantStringClassReference`
(fragile-ABI spellings of the legacy symbol) belong to the same legacy family
as row 2.

## 2. `CFConstantString` layout (64-bit)

```c
struct CFConstantString {          /* __NSConstantStringImpl in CF sources */
    void    *isa;                  /* +0x00  bind: ___CFConstantStringClassReference */
    uint32_t flags;                /* +0x08  .long immediate, see below */
    uint32_t pad;                  /* +0x0c  must be 0 */
    const void *str;               /* +0x10  rebase: __cstring / __ustring body */
    uint64_t length;               /* +0x18  CFIndex, UTF-16 code units */
};                                 /* sizeof = 32, alignment 8 */
```

| Field | Rule |
|---|---|
| `flags` | Exactly two values are ever emitted by clang and accepted by host CF: `0x07c8` = 8-bit body in `__cstring` (all-ASCII literals), `0x07d0` = UTF-16LE body in `__ustring` (any non-ASCII). The bits pack CFString's internal info (default allocator, not inline, contents not freed, immutable; encoding bit differs) — treat as opaque: copy verbatim, never synthesize other values, never "fix" a literal to the other arm |
| `pad` (`+0x0c`, high half of the `flags` word) | `0` in every emitted entry (verified); host code ignores it, but do not write garbage there |
| `str` | Host (slid) address after rebase. NUL-terminated in its encoding (1-byte or 2-byte NUL). The linker may suffix-share bodies (one literal's body is the tail of another's) — valid, do not normalize |
| `length` | **UTF-16 code units, not bytes, not UTF-8 bytes.** `@"😀"` → 2, `@"héllo"` → 5 (verified). For the `0x7c8` arm, units == bytes == characters. Embedded NULs are preserved by length (`@"a\0b"` has length 3 in a `__cstring` body containing the NUL) — which is why recomputing with `strlen` anywhere in the loader is a bug |
| empty string | `length = 0`, `str` points at a lone NUL, `flags = 0x7c8` (verified) |

Confusingly old documentation describes a 16-byte `{isa, bytes, numBytes}`
struct — that is the *legacy* `NSConstantString` layout of §7 (also the
32-bit layout), not this one. Applying 32-bit reasoning to a 64-bit guest
misreads `flags` as a pointer and `str` as a length.

## 3. The `isa` value host code expects (the load-bearing detail)

### 3.1 The correct address

ObjC messaging and CF both want, in word `+0x00` of every guest literal:

```c
isa == dlsym(corefoundation_handle, "__CFConstantStringClassReference")
    == (void *)objc_getClass("__NSCFConstantString")     /* verified equal */
```

That address *is* the host `__NSCFConstantString` Class object (subclass of
`__NSCFString`, subclass of `NSString`) — the symbol's storage is the class
object itself, which is why `.quad ___CFConstantStringClassReference` in
clang's assembly emission binds the *address of the symbol*, and why the
value to store is the `dlsym` result itself, **not** `*dlsym(...)`.

In one verified host process (values slide per launch, dyld-cache based):

```text
dlsym(CF, "__CFConstantStringClassReference") = 0x7ff844005828
objc_getClass("__NSCFConstantString")         = 0x7ff844005828   (same)
*(void **)dlsym(...)  (metaclass)             = 0x7ff8440057d8   (wrong value!)
[NSString class]                              = 0x7ff84400cd38   (wrong value!)
objc_getClass("NSConstantString")             = 0x7ff84400c158   (wrong, §7)
literal.isa                                   = 0x7ff844005828   (correct)
```

### 3.2 What each wrong value does (all verified with a hand-built struct)

| `isa` stored | `length` / `CFStringGetLength` result |
|---|---|
| `__NSCFConstantString` class (correct) | Works: `length`, `UTF8String`, `CFStringGetLength`, `CFStringGetCString`, `isKindOfClass:[NSString class]`, `isEqualToString:` all correct; `retain` returns self, `release` is a no-op and the object stays alive |
| `[NSString class]` | `NSInvalidArgumentException: *** -length cannot be sent to an abstract object of class NSString` — `NSString` is an abstract cluster class; its primitive methods refuse. Substituting the "obvious" public class is the single most likely implementation mistake |
| `NSConstantString` class (legacy, §7) | Silently wrong: `CFStringGetLength` returned garbage (186224481 for an 8-char string — it read the wrong ivar), `UTF8String` segfaulted. Different class, different ivar offsets |
| `*(symbol)` (the metaclass) | Dispatch goes to the metaclass: class methods on an instance pointer; breaks the same way `NSString` does, less diagnosably |
| `0` / translator `host_stub` address | Null/`isa` dereference crash on first message or CF call; `host_stub` additionally makes the "class" be translator code, so cache/class lookups read function bytes as a method list |

### 3.3 How the translator must obtain it

Two verified traps for the generic resolver path (`resolve_symbol` in
`src/tl.c`, which tries `libSystem.B.dylib` then `RTLD_DEFAULT` then a stub):

1. **A bare translator process cannot find it.** In a minimal C program,
   `dlsym(libSystem, "__CFConstantStringClassReference")` and
   `dlsym(RTLD_DEFAULT, ...)` both returned NULL (verified); only after
   explicitly `dlopen`-ing CoreFoundation did the symbol appear. (In a full
   `tl` run it happened to resolve, because other global loads pulled CF in —
   incidental, order-dependent, not a contract.)
2. **CF alone is not enough for messaging.** The class object lives in CF,
   but the `NSString`/`__NSCFString` method implementations that answer
   `-length`, `-UTF8String`, … are registered by **Foundation**. Loading an
   ObjC guest that messages its literals before Foundation is loaded yields
   `-[__NSCFConstantString length]: unrecognized selector` (observed).
   Load Foundation first; it pulls in CF.

Therefore, special-case this symbol **inside the resolver**, before the
generic fallback, for every fixup path (chained imports, classic bind
streams, indirect-symbol fallback all funnel through one resolver):

```c
/* canonicalize first: strip at most one leading '_' from the Mach-O name,
   so both "___CFConstantStringClassReference" (Mach-O/chained text) and
   "__CFConstantStringClassReference" match. */
if (strcmp(canon, "__CFConstantStringClassReference") == 0) {
    static void *g_cf_const_string_class;   /* process-wide, resolved once */
    if (!g_cf_const_string_class) {
        void *found = dlopen("/System/Library/Frameworks/Foundation.framework/Foundation",
                             RTLD_NOW | RTLD_GLOBAL);   /* pulls in CF */
        void *cf = dlopen("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation",
                          RTLD_NOW | RTLD_GLOBAL);
        void *sym = (cf ? dlsym(cf, "__CFConstantStringClassReference") : NULL);
        if (!sym && found) sym = dlsym(found, "__CFConstantStringClassReference");
        if (!sym) { /* fatal load error naming the symbol; see below */ }
        g_cf_const_string_class = sym;
    }
    return g_cf_const_string_class;         /* the address itself, NOT *it */
}
```

Rules that follow from §3.2, all non-negotiable:

- **Data, not callable.** Tag the import as data so it never enters the
  "guest branched to host address → host_call_dispatch" path; if guest code
  ever branches to it, that is a translator bug to report, not a call to make.
- **Never weak-zero, never stub.** A missing value must fail the load loudly
  with the symbol name (`agents/06-relocations-dyld.md` §5 weakness rules do
  not apply here — this symbol is never a weak import). Writing `0` or a stub
  address defers the crash into CF at first use of *any* literal.
- **Addend must be 0.** The bind writes `resolved + addend`; apply §3.1's
  address only. (No known emitter sets an addend here; treat non-zero as a
  malformed-image warning, not something to honour silently.)
- **Process-wide constant.** Resolve once, cache; every image's `__cfstring`
  entries share the identical value, exactly as on a native launch. The
  library ordinal dyld records for the bind (CoreFoundation) is ignored by
  the flat resolver anyway (agent 06 §8) — harmless here.
- arm64e/PAC: if the guest slot is an authenticated chained bind, the value
  written must be the *unauthenticated* host class address (the translator
  already strips PAC per agent 15 / `strip_pac`); never sign or preserve a
  guest-context PAC on it. Authenticated entries themselves remain a hard
  load error in MVP (agent 06 §7.5) — that's a loader limitation, not a
  constant-string special case.

## 4. Guest `@"..."` → host APIs: no conversion

Once §3 and the `str` rebase are applied, the guest literal **is** a host
constant string. Nothing else is needed, and anything else is harmful:

- **Same address space.** Guest segments are mmap'd in the host process and
  guest pointers are host pointers to them (current `tl.c` model). The
  `__cstring`/`__ustring` bodies and the `__cfstring` structs are directly
  readable by host CF/Foundation code. (If a future VM-window design with a
  guest↔host VA bias is adopted instead — `agents/05-vm-memory.md` — the
  `str` field rebase and every boundary crossing must go through that
  translation; the `isa` bind is unaffected. In the current model there is
  no bias to apply.)
- **Identity is preserved for free.** The pointer a guest passes *is* the
  `__cfstring` entry's address. Linker dedup means two spellings of
  `@"hello"` in one image are one pointer (verified: `s == @"hello-13"`
  across two literals); host code that caches by pointer (CF's constant-string
  fast paths, `NSDictionary` keying during the call) sees the same identity
  guest code sees. Copying literals into host heap objects at the boundary
  would break guest-side pointer comparisons against literals the guest code
  loaded from its own globals — and the translator cannot intercept those
  loads anyway. **Never substitute the pointer.**
- **Lifetime is free.** Flags `0x7c8`/`0x7d0` mark the object immutable,
  not-freed, default-allocator (verified: `retain`/`release`/`autorelease`
  are no-ops returning self). Host calls may retain/release guest literals
  arbitrarily; guest ARC may do the same. The translator must not refcount,
  pool, or free `__cfstring` entries, ever.
- **Toll-free bridging is identity.** A `CFStringRef` parameter receives the
  same pointer as an `NSString *`; `CFStringGetLength`,
  `CFStringGetCString` (UTF-8/UTF-16), `CFRetain`/`CFRelease` all work
  through the flags/length/`str` fields without messaging through a wrong
  class — *provided* `isa` is §3.1's value so the ObjC side of the bridge
  also dispatches (verified: with `NSString` as `isa`, even
  `CFStringGetLength` threw the abstract-class exception, because CF routes
  through `-length`).
- **Immutability is enforced by the host, as native.** `__cfstring` pages
  become read-only after fixups (`__DATA_CONST`); host attempts to mutate a
  constant string throw `NSInvalidArgumentException` exactly as they would
  for a natively-compiled literal. Guest code that casts a literal to
  `NSMutableString` must fail the same way. Do not "help" by making the
  section writable at runtime.
- Ordering constraint for the loader: fixup writes to `__cfstring` must
  happen while the pages are writable (segments start RW during the fixup
  phase, agent 06 §9); do not re-protect `__DATA_CONST` before chained
  binds are applied.

What this does **not** solve (owned by the dispatch layer, noted so the
constant-string fix isn't blamed for it): guest `SEL`s are guest
`__objc_methname` string pointers, not host-interned selectors, and
`objc_msgSend$<name>` optimized entries depend on stub-side selector setup.
A correctly-bound literal still needs the objc-msgSend marshaling agent to
dispatch `length`/`UTF8String` to the host runtime properly (§3.3 trap 2 is
part of this: Foundation must be loaded before any such dispatch).

## 5. Host-created strings → guest code (vice versa)

Host APIs return three kinds of string objects; the boundary rule differs
per kind, but in all cases: **pass the pointer verbatim, never rewrite its
`isa`, never reinterpret its fields in translator code except through host
APIs** (`CFStringGetLength`, `CFStringGetCString`, …).

| Host object | `isa` / layout | Guest boundary rule |
|---|---|---|
| Host constant (host-compiled `@"..."`, incl. strings host code returns that alias a guest literal it was handed) | §3.1 class, §2 layout | Verbatim. Register the address as a known constant-string sentinel for the guest-dispatch layer (§6). Retain/release by guest code is a no-op — correct |
| Dynamic immutable (`__NSCFString` from `stringWithUTF8String:`, `CFStringCreateWithCString`, format results, …) | `__NSCFString` class; CFRuntimeBase + capacity/encoding/length fields; **not** the 32-byte constant layout | Verbatim pointer for any pass-back to host APIs. Guest code must not message it through a guest-only runtime without the dispatch intercept (§6), and must not read its fields directly (offsets differ from §2; the word at `+0x08` is `cfinfo`, not constant-string flags) |
| Mutable (`__NSCFMutableString`) | `__NSCFMutableString` class, dynamic layout | Same as above. Guest mutation must go through host methods (it will throw for immutables, succeed here, as native) |

Two subtleties:

- **Pointer identity across the boundary is not guaranteed by the host.**
  If guest code passes literal *A* to a host API that returns a *copy* or a
  host-side constant with equal content, the returned pointer ≠ *A*, and
  guest pointer-equality checks (`==` on literals — already UB-adjacent in
  ObjC, clang warns) will miss. This matches native semantics closely
  enough; the translator cannot force host interning. The one place it
  *can* control identity is strings the translator itself synthesizes (§5.1).
- **Autorelease pools are host-side.** A host-created string returned
  autoreleased lives in the host pool. If the guest runtime (emulated libobjc)
  also ARC-manages what it receives, the translator must own exactly one
  bridge retain on crossing host→guest and release it when the guest side
  releases its proxy — never on the raw pointer. Constants skip this
  entirely (retain is a no-op; wrapping one in a guest proxy would only
  break identity). This pairing belongs to the proxy design in
  `agents/17-frameworks-gui.md` §6.2; constant strings are the exemption.

### 5.1 Strings the translator itself must create for the guest

(Argument/env bridging, synthesized error text, selector-name strings fed to
guest code, stub-class returns.) Prefer, in order:

1. **A real host dynamic string** via `CFStringCreateWithCString` /
   `[NSString stringWithUTF8String:]` — normal lifetime rules apply;
   intern it in a translator registry if the same synthetic string must
   compare pointer-equal across calls.
2. Only if a *constant* is required (guest will retain/release freely and
   compare by identity, or host code will treat it as a literal): hand-build
   the §2 layout exactly — `isa` = §3.1 value, `flags = 0x7c8`, `pad = 0`,
   `str` = leaked, never-freed, NUL-terminated copy of the bytes,
   `length` = byte count — in leaked translator memory. Never build one in
   guest heap (guest code could free it; host code expects translator-owned
   immortality), and never build the UTF-16 arm by hand unless the content
   actually needs it.

## 6. Guest literal → guest code under an emulated guest runtime

If/when guest ObjC runs under a translator-emulated guest libobjc
(`agents/17-frameworks-gui.md` §6.2), the emulated runtime follows `isa`
into its own class tables — and finds the *host* `__NSCFConstantString`
address stored there, which is not a guest class. Resolution, without
touching the stored field:

- The guest runtime keeps a sentinel table: `{ hostConstStringClass →
  guest __NSCFConstantString/NSString stub class }` (and generally
  host-Class → guest-proxy-class mappings for every host class). At dispatch
  lookup, an `isa` hit in the sentinel table is translated before the guest
  class walk; the bytes at `+0x00` never change.
- Stub methods for the constant-string class (`length`, `UTF8String`,
  `stringByReplacing…`, `isEqualToString:`, hashing, …) read fields at the
  §2 offsets — `flags` picks 8-bit vs UTF-16LE decoding, `length` is
  UTF-16 units — never `strlen(str)`.
- Rewriting guest literals' `isa` to a fake guest class at load is wrong:
  host APIs then receive a struct whose class they cannot dispatch (mirror
  image of §3.2), and `__DATA_CONST` is read-only by then anyway.

In the current host-import model (guest imports resolve to host functions)
this section is dormant: guest messaging of its own literals goes through
the host-call marshaling layer, and §4 alone applies.

## 7. Legacy `__NSConstantString` path (`-fno-constant-cfstrings`)

Some guests (old toolchains, `-fno-constant-cfstrings`, fragile ABI) use
`NSString` literals that are **not** CF constant strings. Recognize them by
section and symbol, never by guessing from content:

| | Legacy | Modern (§2) |
|---|---|---|
| Section | `__DATA,__objc_stringobj` (fragile: `__cstring_object`) | `__DATA_CONST,__cfstring` |
| Entry size / layout | 24 bytes: `{isa @+0x00, bytes @+0x08, numBytes u32 @+0x10, pad}` (verified in a cross-compiled object: bind at `+0x00`, rebase at `+0x08`, length word at `+0x10`) | 32 bytes: `{isa, flags+pad, str, length}` |
| Bind symbol | `_OBJC_CLASS_$_NSConstantString` | `___CFConstantStringClassReference` |
| Host `isa` expected | `objc_getClass("NSConstantString")` — subclass of `NSSimpleCString`, whose ivars are exactly `{char *bytes; unsigned int numBytes;}` after `isa` | §3.1's CF address |
| Host lookup | `objc_getClass` — `dlsym("_OBJC_CLASS_$_NSConstantString")` returned NULL on modern macOS (verified; the class exists, the dynamic symbol doesn't, in all of CF/Foundation/RTLD) | `dlsym(CF, "__CFConstantStringClassReference")` |

The layout and fixups are already correct in the file; the loader's only job
is resolving that bind to the legacy class address (same "data symbol, never
stub/zero, fatal if missing" discipline as §3.3). **Crossing the two
families is fatal** (verified): a §2 struct carrying the legacy `isa` reads
its `flags` word as the `bytes` pointer; a legacy struct carrying §3.1's
`isa` reads a pointer as `flags`. If a guest mixes both families in
different images, resolve each symbol to its own host class — do not unify.

Note the naming trap in the other direction: clang's `-rewrite-objc` output
and its AST use `struct __NSConstantStringImpl` / type `__NSConstantString`
for the **§2 CF layout**. The string `__NSConstantString` appearing in
*type* contexts means §2; appearing as a Mach-O *undefined symbol* it does
not occur in modern binaries (row 2 of §1.2 is what actually shows up).

## 8. Failure-mode table (for the debugging agent who will meet these)

| Symptom | Root cause (verified) | Fix |
|---|---|---|
| `*** -length cannot be sent to an abstract object of class NSString` | `isa` set to `[NSString class]` / `_OBJC_CLASS_$_NSString` | §3.1 address |
| Garbage huge `length`, segfault in `UTF8String` | `isa` set to `NSConstantString` (legacy) class on a §2 struct | §3.1 address; legacy is §7 only |
| `-[__NSCFConstantString length]: unrecognized selector` | CF loaded but Foundation not yet → NSString methods unregistered | `dlopen` Foundation before guest entry (§3.3) |
| Crash at first use of *any* literal, load "succeeded" | Symbol miss fell through to `host_stub` or weak-zero `isa = 0` | §3.3 special case: fatal at load, named symbol |
| Correct ASCII, corrupt non-ASCII / wrong lengths | Translator recomputed `length` via `strlen`, or re-encoded a `__ustring` body as UTF-8 | Copy `flags`/`length`/`str` verbatim (§2, §4) |
| Host call works, guest `==` against its own literal fails, intermittently | Host returned a distinct-but-equal string (§5 identity caveat) | Expected; only translator-synthesized strings get interning (§5.1) |

## 9. Implementation checklist (loader/resolver)

1. In `resolve_symbol` (single funnel for chained, classic, and indirect
   paths): canonicalize (strip ≤1 leading `_`), special-case
   `__CFConstantStringClassReference` per §3.3 and
   `OBJC_CLASS_$_NSConstantString` per §7, before the libSystem/RTLD/stub
   fallback. Mark both as **data** imports.
2. `dlopen` Foundation (then CF) explicitly and early — before fixups of an
   image that references either symbol, and in any case before first entry
   into guest ObjC. Cache the CF class address process-wide.
3. Missing/unresolvable either symbol → load failure naming the symbol and
   the fixup location. Never write `0`, never `host_stub`.
4. Apply fixups while `__DATA_CONST` is writable; copy `flags`/`pad`/
   `length` bytes untouched; rebase `str` per the normal stream rules.
5. Trace line per resolution (like existing `TL_TRACE_IMPORTS`):
   `conststring class ___CFConstantStringClassReference -> host <addr>`,
   once per process.
6. Optional debug validation after fixups: walk each image's `__cfstring`
   section (entries are dense 32-byte records from section start to its
   `size`) and
   assert for each: word0 == cached host class, low32(word1) ∈
   {0x7c8, 0x7d0}, high32(word1) == 0, word2 inside a `__cstring`/`__ustring`
   body range of the same image. (Do **not** spot-call
   `CFStringGetLength` in production load path — with a bad `isa` it throws
   an ObjC exception across the loader; field asserts catch misbinds without
   dispatching. Test fixtures may call it, §10.)

## 10. Verification fixtures

Build arm64 guests (cross-compiled, linked against Foundation) and run under
the translator once host-call marshaling for `objc_msgSend` family exists:

1. **ASCII basics:** `@"hello"` → host `NSLog(@"%@", …)`, `[lit length]`,
   `[lit UTF8String]`, `CFStringGetLength((CFStringRef)lit)` all agree;
   `TL_TRACE_IMPORTS` shows the §3.1 address (compare against a host-native
   run's `dlsym` result in the same launch configuration — addresses slide,
   equality is within-process).
2. **Identity & dedup:** two `@"hello-13"` literals in one image are
   pointer-equal; `isEqualToString:` true; used as `NSDictionary` keys
   across a host call round-trip.
3. **Encodings:** `@"héllo→"` (UTF-16 arm, `flags=0x7d0`) length 6;
   `@"😀"` length 2 (surrogate pair); `CFStringGetCString(UTF8)` round-trips.
4. **Empty & embedded NUL:** `@""` length 0; `@"a\0b"` length 3 via
   `CFStringGetLength` even though `UTF8String` stops at the NUL.
5. **Lifetime:** guest `[lit retain]`/`release` ×100 and host
   `CFRelease(lit)` — no crash, literal still readable (no-op semantics).
6. **Negative:** stub the resolver to skip the §3.3 special case →
   load must fail with the symbol named, not crash inside CF later.
7. **Vice versa:** host returns `[NSString stringWithFormat:@"…"]` to guest
   code; guest passes it back to host (`length`, dictionary key) and, under
   the emulated-runtime model, messages it through the §6 sentinel dispatch.
8. **Legacy:** a `-fno-constant-cfstrings` guest (§7) — `length`/`UTF8String`
   correct via `NSConstantString`, and a mixed guest (one modern dylib + one
   legacy dylib) where both families coexist without cross-talk.
9. Cross-check every fixture's fixups against `otool -dyld_info` /
   `llvm-objdump --macho --dyld-info`: `+0x00` bind to
   `___CFConstantStringClassReference` (CoreFoundation), `+0x10` rebase into
   `__cstring`/`__ustring`, nothing else in `__cfstring`.

**One-line summary for the loader agent:** *bind `__cfstring+0x00` to
`dlsym(CoreFoundation, "__CFConstantStringClassReference")` (loaded via
Foundation, fatal if absent, never a stub), rebase `+0x10`, copy the rest
verbatim — and the guest literal is already a host `NSString`.*
