# 44 — Protocols: `respondsToSelector:` / `conformsToProtocol:` on guest objects

## Verdict

**Introspection queries are the cheap win; dispatch is not.** When the
receiver is a guest object, its class, method lists, and protocol lists are
*data* in guest memory. If guest pointers are identity-mapped into the host
process (guest VA == reachable host VA, loader fixups already rebased), a
read-only walk of the guest `class_ro_t` method/protocol lists can answer
`respondsToSelector:` and `conformsToProtocol:` correctly — the metadata
describes the same class hierarchy on both architectures, and both sides
compare pointers in the *guest* pointer domain (guest SEL vs. guest method
name, guest `protocol_t*` vs. guest protocol-list entry).

That says nothing about *calling* anything. A method-list entry's IMP for a
guest method is arm64 guest code, which host (x86_64) code must never jump
to. `YES` from a query only means "a method entry exists"; turning that into
a call is still the full guest-dispatch problem (§3). Do not let query
support masquerade as messaging support.

Caveat on the premise: TL's current VM (`src/vm.h`) is a *biased* window
(host base + offset from guest base), not identity-mapped. Under a bias, the identical
algorithm works, but every dereference must go through
`tl_vm_guest_to_host()` and comparisons must stay in guest-pointer
coordinates. Feeding raw guest pointers to the host runtime only works if
the window really is identity-mapped for the subtree being walked.

## 1. What the two queries actually ask

Both are ordinary NSObject methods that guest code sends constantly —
usually as capability gates before sending the real message:

```objc
if ([obj respondsToSelector:@selector(setBackgroundColor:)]) { ... }
if ([obj conformsToProtocol:@protocol(NSCopying)]) { ... }
```

- `-respondsToSelector:` — *is there a method* with this SEL on the
  receiver's class (instance methods) or, if the receiver is itself a
  Class, on its metaclass (class methods)? Walks the superclass chain.
- `-conformsToProtocol:` — *did the receiver's class (or any superclass)
  adopt this protocol?* Walks the superclass chain, each class's adopted
  protocol list, and recursively each protocol's own adopted protocols.

Both return `BOOL`, take a single pointer argument (SEL / `Protocol*`),
and consume **no** method body. That shape is exactly why they are
tractable when arbitrary message sends are not: no argument marshaling
beyond the pointer, no struct/FP/varargs signature dispatch, scalar return.

## 2. Why a metadata walk can work for queries

### 2.1 The data is all there, in guest memory

For a guest-defined class, everything needed is static metadata the loader
already mapped and rebased:

- object word 0: `isa` → guest `objc_class` (metaclass for a class receiver)
- `objc_class.superclass`, `.data` (flags-masked) → `class_ro_t`
- `class_ro_t.baseMethodLists` (or legacy `baseMethods`): `method_list_t[]`
  of `method_t { SEL name; const char *types; IMP imp; }` — small/relative
  lists (`method_t_small`, offset-encoded) included
- `class_ro_t.baseProtocols` → `protocol_list_t` of `protocol_t*`;
  `protocol_t.protocols` → protocols this protocol adopts

`name`/`types` are pointers into guest `__objc_methname` / cstring
sections; SEL arguments from guest code are pointers into the same guest
images' selrefs. Walking is pure reads over 64-bit structures whose layout
is architecture-independent (guest arm64 and host x86_64 metadata layouts
match for a given macOS/libobjc format version).

### 2.2 Pointer identity holds *inside* the guest world

The usual SEL objection — "host SELs and guest SELs are different
allocations, pointer equality fails" — does not bite here, because **both
sides of the comparison are guest pointers**: the query SEL came from guest
code, the list entries came from guest metadata. The same applies to
protocol pointers. Identity mapping (or TL translating every field and
comparing in guest coordinates) preserves that equality.

Host-runtime involvement is *not* required for this to work, and §2.4 argues
it is usually harmful. TL's own read-only walker over guest memory gets the
same speedup with none of the mutation.

### 2.3 Where the walk stops working (false negatives to handle)

The raw static lists under-approximate `NSObject` semantics. A TL shim must
cover these, or it will answer `NO` where real NSObject says `YES`:

| Gap | Effect | Handling |
|---|---|---|
| **Superclass is a host class** (guest subclass of `NSObject`/`NSString`/…) | Inherited host methods (`description`, `hash`, `isKindOfClass:`, …) appear in no guest list | At the TL-synthesized host boundary, also consult the host superclass's own method names (compare by *string*, host SEL ≠ guest SEL) or a hard-coded table for the NSObject core selectors TL itself implements |
| **Categories** | Category methods live in separate lists, attached to the class only during runtime realization — not in `baseMethodLists` | Merge category lists TL's guest-runtime emulation processed at load |
| **Runtime-added methods** (`class_addMethod`, `+resolveInstanceMethod:`) | Not in static lists; may exist only in TL's emulated runtime tables | Consult the TL runtime registry, not just guest memory |
| **Forwarding-only selectors** (`forwardingTargetForSelector:` / `forwardInvocation:`) | Object can handle a selector it lists nowhere; `NSObject`'s own answer here is subtle (it reports on real methods, not pure forwarding) | Match `NSObject` behavior for the common cases; document the divergence for forwarding-only classes rather than guessing |
| **Un-uniqued SELs across images** | Same selector string in two guest images may be two different guest string allocations | Fall back to `strcmp` on method-name strings when pointer equality fails |
| **Protocol from host framework** | Guest list holds a TL-synthesized `protocol_t*`; query may hold the host `Protocol*` (or vice versa) | Compare protocol `name` strings as the fallback, like SELs |
| **Metaclass receiver** | Class receiver must search metaclass chain, whose superclass chain terminates in the root instance class (`NSObject`) | Walk metaclasses explicitly; don't reuse the instance walk blindly |
| **Swift-bridged / non-ObjC object** | `isa` points to Swift metadata, not an ObjC class — walking it reads garbage | Validate the class address against TL's registry of known guest classes before walking; unknown → diagnostic/`NO`, never a blind dereference |

Also: `nil` receiver and `nil`/NULL SEL or protocol argument must return
`NO` before any `isa` dereference — messaging `nil` never reaches a method.

### 2.4 Why not just hand the guest object to host libobjc?

Calling host `NSObject`'s `respondsToSelector:` / `conformsToProtocol:` (or
`class_getInstanceMethod` etc.) with a guest `id` is the tempting shortcut,
and the mutation it performs is the problem. Host lookup APIs are not
read-only:

- **Realization**: they realize the class — allocate a host `class_rw_t`,
  store it in the guest `class_t.data` field, fix up method lists
  (rewriting each guest `method_t.name` to a host-uniqued SEL via
  `sel_registerName`, rewriting small-list offsets), set realized flags in
  guest memory.
- **Caching**: they write host cache buckets (host-heap pointers) into the
  guest `class_t.cache`.
- **Registration assumptions**: the class is not in the host runtime's class
  table; superclass chains that cross into host classes mix guest and host
  `Class` pointers mid-walk.

TL's emulated guest runtime (or interpreted guest libobjc code) later reads
those same guest structs expecting guest pointers and guest SELs — the
query has corrupted the class it merely inspected. A TL-native read-only
walker avoids all of this: no writes to guest metadata, no host SEL
rewriting, no cache pollution. (Special case to preserve: the *result* is
still just a `BOOL` written to guest `x0`, so guest-visible semantics are
unaffected.)

## 3. Why dispatch remains the IMP problem

Even with the query answered correctly, *sending* the selector is a
different species of problem:

- **Guest IMPs are arm64 code.** `method_t.imp` points into guest
  `__TEXT`. Host runtime code (or a host caller) jumping to it executes
  arm64 bytes as x86_64 → crash. Guest dispatch must instead enter TL's
  interpreter with synthesized guest CPU state (`x0`=receiver,
  `x1`=SEL, signature-placed args, `x8` for struct return, guest stack,
  sentinel LR), run to the guest return, and harvest results — per
  signature family (`objc_msgSend`, `_stret`, `_fpret`, FP/vector
  returns), driven by the `types` string the query walker ignored.
- **Host IMPs are not safe to call blindly either.** An inherited host
  method (e.g. `NSObject -description` on a guest subclass instance) is
  callable natively, but it reads `isa`, ivar offsets, and refcounts in
  host layout on a guest-layout object, and may message back selectors
  that only TL dispatch can route. Calling it with a raw guest `self`
  trades the arm64-bytes crash for a layout crash.
- **Two caches, two worlds.** Host `objc_msgSend` caches by host
  `Class*`/host SEL; guest dispatch caches by guest equivalents. Mixing
  them either misses or, worse, hits with an IMP from the wrong world.
- **Bootstrap**: `respondsToSelector:` is itself a message send. TL must
  recognize it (and `conformsToProtocol:`) *before* generic dispatch —
  by selector-string match in the `objc_msgSend` interception path — not
  by looking up its IMP in the guest list, since the guest `NSObject`
  stub's IMP for these may be a trampoline to host code.

Practical consequence: correct `YES` answers *unlock* guest code paths
(feature-detection branches are everywhere in framework-facing code) that
then immediately exercise real dispatch. Query support is necessary and
valuable, but it increases — not decreases — the pressure on the dispatch
work. Test fixtures must include the `if (responds) [obj sel]` pattern, not
just bare queries.

## 4. Recommended shape for TL

1. **Intercept by name, early.** In the guest `objc_msgSend` path (and
   `performSelector:` family), string-match `respondsToSelector:` /
   `conformsToProtocol:` before generic lookup. `nil` receiver/argument
   → `NO` immediately.
2. **Walk guest metadata read-only.** Resolve the receiver's class via
   TL's guest-class registry (parsed at load: guest class addr →
   superclass, metaclass, `class_ro_t`, method lists, protocol list, name).
   Registry membership doubles as the safety check — pointers outside it
   are never dereferenced. Follow superclass/metaclass chains in guest
   coordinates; validate every pointer (range, alignment) before reading,
   since guest memory is untrusted input to the *host* process.
3. **Compare generously.** Pointer equality first (fast path, guest-world
   uniqued), then string comparison of SEL / protocol names (cross-image
   and host-boundary cases).
4. **Cover the gaps in §2.3**: categories merged by the guest-runtime
   emulation, runtime-added methods from TL's registry, host-superclass
   boundary table. Log each gap-hit so coverage is measurable.
5. **Never mutate.** No realization, no fixup, no cache writes into guest
   structs. If a future bridge needs host-visible mirror classes
   (`objc_allocateClassPair` + dummy IMPs + `class_addProtocol`), that is
   proxy infrastructure for AppKit visibility — a much larger build, and
   query support must not depend on it.
6. **Keep dispatch separate.** A `YES` must not be treated anywhere as
   "dispatchable"; the send path still needs signature-driven IMP
   routing (guest IMP → interpreter, host IMP → marshaled native call or
   proxy), forwarding, and cross-world exception/ARC handling.

## 5. Fixtures / verification

Minimum guest ObjC fixtures, each checked against native arm64 behavior:

- instance YES/NO, inherited method from guest superclass, class-method
  query on a Class receiver, category method, protocol adopted directly
  and via superclass, protocol inheriting protocol (`conforms` to the
  super-protocol), `nil` receiver, `nil` SEL/protocol, host-inherited
  selector (`description` on a guest `NSObject` subclass), cross-image
  selector.
- the capability-gate pattern: `if ([o respondsToSelector:...]) [o sel];`
  — query `YES` followed by a guest-IMP send (dispatch path) and by a
  host-IMP send (boundary path), both must behave or fail *loudly*, never
  jump into arm64 bytes.
- non-mutation check: checksum guest `class_t`/`class_ro_t`/method-list
  bytes before and after a burst of queries; must be unchanged.

## Open questions

- Which guest metadata format versions must the walker parse (big vs.
  small/relative method lists, `baseMethods` vs. `baseMethodLists`) —
  bounded by the deployment targets TL accepts?
- Does TL's guest-runtime emulation keep authoritative method/category
  tables host-side, or mirror everything into guest memory? The query
  shim must consult whichever is authoritative; two sources of truth
  will eventually disagree.
- For forwarding-only classes, replicate `NSObject`'s exact
  `respondsToSelector:` answer or the documented higher-level behavior
  frameworks expect? Pick one, log divergences.
