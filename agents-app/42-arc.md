# 42 — ARC Runtime Calls Across the Guest/Host Boundary

**Verdict up front:**

- **ARC mostly works, unchanged, when the object is a host object and the
  guest merely holds its pointer.** `objc_retain`, `objc_release`,
  `objc_autorelease`, `objc_storeStrong`, and the weak-reference family
  (`objc_storeWeak`, `objc_loadWeak`, `_objc_initWeak`, `_objc_destroyWeak`,
  …) are all operations on an opaque pointer plus host-side bookkeeping.
  If every call is forwarded to the host `libobjc` with the host pointer,
  and the guest never dereferences the object itself, the guest/host
  split is invisible: retain counts, side tables, weak tables, and
  autorelease pools all live entirely in host memory under host `libobjc`.
- **It breaks when the object storage is guest memory** — i.e. a guest
  `class_createInstance` shimmed to `malloc` in the guest heap. Host
  `libobjc` will happily key side-table entries by that pointer, but at
  count zero `object_dispose` calls the host `free()` on a guest heap
  chunk, dispatches `-dealloc` through host `objc_msgSend` into guest
  code, and reads an `isa` that points at a guest class struct laid out
  for guest offsets. Heap corruption, not a clean error.
- **The rule that follows:** objects the host runtime will retain,
  release, weak-zero, or dispose must be allocated by the host allocator
  from host classes (`class_createInstance` on the host). Guest-allocated
  objects require a shadow refcount system and must never reach host
  `objc_release` to zero. Pointer provenance — host range vs. guest
  range — is the dispatch key for every ARC shim.

This document assumes the model from the sibling app documents: the
translator interprets guest x86_64 code and services guest imports from
host code; Framework objects (Foundation/AppKit classes) are host
objects created by host `libobjc`/host frameworks and handed to guest
code as pointers. It covers only the ARC runtime surface, not class
translation itself (see the class/metaclass documents) — but the two
split-brain problems are the same problem seen from opposite ends.

---

## 1. What ARC actually is at runtime

ARC is a compiler convention, not a garbage collector. Clang-compiled
guest code inserts calls at assignments, scope exits, message sends,
and returns. The runtime surface the guest binary imports is small:

| Call | Meaning |
|---|---|
| `objc_retain(id)` | increment refcount, return same pointer |
| `objc_release(id)` | decrement; at zero, send `-dealloc` and dispose |
| `objc_autorelease(id)` | append to current thread's autorelease pool |
| `objc_storeStrong(id *slot, id value)` | retain `value`, store to `*slot`, release old value |
| `objc_storeWeak(id *slot, id value)` | store weakly; slot auto-nilled at dealloc |
| `objc_loadWeak(id *slot)` / `objc_loadWeakRetained` | load weak slot, optionally retaining |
| `_objc_initWeak`, `_objc_destroyWeak`, `_objc_copyWeak`, `_objc_moveWeak` | weak-slot lifecycle (the `_objc_weak*` family) |
| `objc_retainAutoreleaseReturnValue`, `objc_retainAutoreleasedReturnValue`, `objc_retainBlock`, `objc_retainReturnValue` | fast-path variants avoiding retain/release pairs on returns and blocks |

Two facts about real `libobjc` (Apple's and libobjc2) matter here and
are often misstated:

1. **The refcount is not in the object header the guest can see.** An
   `objc_object` is just an `isa` pointer. Refcounts live in a host-side
   side table (a hash map keyed by object pointer, with inline
   "fast" counts for recently seen objects in some implementations),
   weak references in a second host side table mapping object → list of
   weak slots. Whether a given implementation keeps an inline count or
   a side-table entry, **all of it is host memory the guest never
   touches**. For this design the distinction is irrelevant; what
   matters is that no refcount state is ever stored in guest-addressable
   memory.
2. **Every ARC call returns the identical pointer** (or `nil` for `nil`
   input). Identity is the whole contract. Guest code compares,
   hashes, stores, and passes pointers around without ever computing
   anything from the pointee.

## 2. Why host objects + guest vars mostly work

In this model a guest strong variable is an 8-byte slot in guest
registers, on the guest stack, in a guest heap struct, or in an ivar
of a guest-allocated object. Its *contents* are a host heap pointer.
Walk each call:

### 2.1 `objc_retain` / `objc_release`

Forwarded through the import trampoline to host `libobjc` with the
pointer unchanged. Host `libobjc` finds/creates the side-table entry,
bumps the count, returns the same pointer. The guest receives back
exactly the value it passed in — identity preserved, nothing learned,
nothing to translate. `objc_release` to zero runs the host `-dealloc`
chain and the host `free()` on host memory, which is correct by
construction. The guest slot now dangles, exactly as it would natively;
ARC-compiled guest code nulls slots via `objc_storeStrong(slot, nil)`
before releasing, so no guest code should touch it.

### 2.2 `objc_storeStrong(slot, value)`

This is the one "write to guest memory" operation, and it works
because it is a plain 8-byte pointer store: retain new value first
(self-assignment safe), write through `slot`, then release the old
value. The translator must ensure the `slot` address the host runtime
dereferences is a host-accessible address whose write lands in the
guest's view of memory (§3.1). Given that, ordering and semantics are
entirely host-side and correct regardless of where the slot lives.

### 2.3 `objc_autorelease` and pools

`objc_autorelease` appends the pointer to a per-thread host pool stack.
Guest `@autoreleasepool` blocks compile to
`objc_autoreleasePoolPush`/`Pop` calls, which the trampoline forwards
to the host, so push/pop balance in guest execution order. This works
**provided each guest thread is pinned to one host thread for its whole
lifetime** — pools are TLS. Guest thread migration between host threads
would autorelease onto one thread's pool and drain on another's,
leaking or over-releasing. `longjmp`/exception paths that skip a
`Pop` leak the pool natively too; the translator must not "help" by
draining pools on guest thread exit except as the guest runtime would.

The return-value fast paths (`objc_retainAutoreleasedReturnValue` and
friends) carry hidden per-thread state ("the last autoreleased/retained
return value") in host TLS. They work iff producer and consumer calls
execute on the same host thread with no intervening host-runtime calls
that would disturb that state — i.e. iff the trampoline does not do
extra retains/releases between the paired guest calls. Forward them
verbatim; do not route them through a generic retain/release path.

### 2.4 Weak references (`_objc_weak` family)

`objc_storeWeak(slot, value)` registers `slot` in the host weak table
under `value`. On dealloc, host `libobjc` walks the list and writes
`nil` into every registered slot. `objc_loadWeakRetained` reads the
slot and retains — synchronised against concurrent dealloc by host
`libobjc`'s locks, which is precisely why this must not be
reimplemented in the translator. `_objc_destroyWeak(slot)` at scope
exit unregisters the slot.

For the guest, a weak var is again just 8 opaque bytes. The host owns
the table, the locking, and the zeroing. Two conditions, both about
slot *addresses* rather than values:

- The address passed to `objc_storeWeak` must be the canonical
  host-accessible address of the guest slot (§3.1), and must be stable
  for the slot's lifetime. If the guest slot's translated address
  changes (memory compaction, shadow-buffer relocation), the weak
  table entry points at freed guest memory and the eventual nil-write
  corrupts whatever reuses that address.
- Guest code must only ever load weak slots via `objc_loadWeak*`, never
  by plain-reading the slot. A plain read can race dealloc (use-after-
  free) and, in the translator, can read a stale shadow copy if the
  host nil-write landed in the canonical mapping but the guest read
  went through a non-coherent shadow (§3.1).

### 2.5 Why the pointer values themselves are fine

Guest code will see host heap addresses in its variables. That leaks
host ASLR, which is a security footnote, not a correctness issue,
provided guest code never (a) truncates pointers to 32 bits, (b) does
arithmetic on them expecting adjacency of separately allocated objects,
or (c) assumes they fall in a guest range for tagging. All three are
already forbidden by the pointer-provenance rule in §4: guest code
holding a host pointer must treat it as opaque identity, which is what
ARC-compiled code does anyway.

## 3. Where it breaks

### 3.1 Guest memory is not host memory (the slot-write problem)

`objc_storeStrong` and weak zeroing both write through a slot pointer
supplied by guest code. This only works if guest virtual addresses are
host-accessible and coherent — i.e. the translator identity-maps guest
memory (or maintains a canonical alias) so a host write to guest VA is
the same byte the guest later reads. If guest memory is a shadow
buffer at a different host address, every `storeStrong` writes to a
wrong or unmapped host address: crash, or silent divergence where the
guest keeps the old pointer while the host released it (premature free
+ dangling guest var), and weak slots that are never nilled (stale
non-nil weak → use-after-free in guest code that trusts ARC).

This is the single most likely implementation bug in this area, and it
is invisible in retain/release-only tests because those never touch
`slot`. Test `objc_storeStrong` self-assignment and weak nil-on-dealloc
explicitly, through the real guest-memory path.

### 3.2 Guest-allocated objects via `class_createInstance`

The fatal case. Suppose a guest class is not (yet) translated to a host
class, so the `class_createInstance` shim allocates from the guest heap:
guest `malloc(instanceSize)`, writes guest `isa`, zeroes ivars. Now:

- **Disposal frees the wrong heap.** `objc_release` forwarded to host
  `libobjc` creates a side-table entry keyed by the guest pointer —
  retain/release counting appears to work. At zero, `object_dispose`
  sends `-dealloc` via host `objc_msgSend` (dereferencing the guest
  `isa`, a guest class struct read with host struct offsets — garbage
  method lists, §3.3) and then calls host `free()` on a guest heap
  chunk. Host heap corruption that may not crash until much later.
- **Layout mismatch.** Guest `instanceSize` and ivar offsets describe
  the guest class layout. Host `libobjc` knows nothing of it; `isa`
  swizzling (`object_setClass`), KVO isa-swizzling, and
  `class_getInstanceSize` all assume host layout. Guest code writing
  ivars at guest offsets into an object the host runtime touches at
  host offsets corrupts both views.
- **No refcount home.** With host allocation the side table is keyed by
  a host pointer the host allocator owns. With guest allocation the
  translator must invent its own counting (§4) — the host side table
  entry is a liability, not an asset, because disposal is the one path
  that *acts* on the pointer rather than just counting it.
- **Special classes.** `class_createInstance` on host classes with
  custom storage (cluster classes, tagged-pointer singletons, constant
  strings whose storage lives in guest `__TEXT`/`__cstring`) returns
  objects that are not ordinary heap chunks. A guest shims' uniform
  `malloc` gets these wrong in both directions.

The same applies, mutatis mutandis, to blocks: `objc_retainBlock` /
`_Block_copy` expect host-malloc block layout with a host descriptor.
A guest block copied by the host runtime corrupts the guest heap; the
descriptor's invoke/copy/dispose helpers are guest function pointers
the host would call directly.

### 3.3 Guest subclasses of host classes (the `-dealloc` trap)

Even with host allocation, a guest-defined subclass has its `-dealloc`
in guest code. Host `objc_release` reaching zero sends `-dealloc` via
host `objc_msgSend`, which must trap into the interpreter, run the
guest dealloc (which itself calls `objc_storeStrong(nil, …)` on every
strong ivar, `[super dealloc]`, possibly autorelease-pool operations),
and return. Failure modes: reentrancy while host `libobjc` holds its
refcount locks (guest `-dealloc` allocating/releasing more objects of
the same class can deadlock or corrupt side-table iteration), guest
exceptions/`longjmp` unwinding through host frames, and guest dealloc
running on a host thread whose pool state doesn't match the guest
thread's. Host-allocated objects of purely host classes never hit this;
the moment a guest subclass exists, dealloc is a cross-world call and
must be budgeted as one (see the class-translation document for the
synthesised-host-class approach that makes `isa` host-valid).

### 3.4 Plain dereferences and `CF` bridging

ARC discipline assumes the guest only touches the object through
runtime calls and message sends. Raw guest code that dereferences the
pointer — reading `isa` directly, `memcpy` of the object, casting to a
struct and reading ivars at guest offsets, `CFRetain`/`CFRelease` on a
bridged pointer (CoreFoundation uses its own refcount word at a fixed
offset *before* the object, in memory the guest may not even have
allocated) — breaks silently because the pointee is host memory laid
out for host classes. Every such site is a translator bug to find and
route through a shim, not a guest bug.

### 3.5 Cross-thread and escape hatches

- Guest objects released from a different guest thread than they were
  retained on: fine natively, fine here *iff* guest↔host thread mapping
  is 1:1 and pools are per-thread (§2.3). Weak zeroing from a dealloc on
  thread B writing a slot owned by thread A requires the §3.1 coherent
  mapping; with shadow memory this is a data race on top of a mapping
  bug.
- Host callbacks into guest code (blocks, delegates) that return ARC
  objects: the return-value fast-path state is per-host-thread and is
  disturbed by the cross-world call. Route returns through the
  non-fast-path `objc_retain`/`objc_autorelease` at the boundary.
- `objc_retain` on `nil`, on tagged pointers, and on constant strings
  in guest read-only memory: `nil` is fine; tagged/constant pointers
  must be recognised by the host runtime as-is — do not "normalise"
  guest pointers before forwarding, or identity checks in host
  frameworks (`==` on singletons) break.

## 4. Design rule: provenance dispatch

Every ARC entry point in the trampoline (`objc_retain`, `objc_release`,
`objc_autorelease`, `objc_storeStrong`, `objc_storeWeak`, block
retain/copy, `class_createInstance`) first classifies the pointer:

| Provenance | Handling |
|---|---|
| Host object (host-allocated, host or synthesised-host class) | Forward verbatim to host `libobjc`. Single source of truth for counts, weak table, pools. |
| Guest object (guest `malloc` storage) | **Never** reaches host dispose. Translator maintains a shadow refcount table keyed by guest pointer; at zero it runs guest `-dealloc` in the interpreter, then guest `free`. Weak slots for guest objects are nilled by the translator, not host `libobjc`. |
| `nil` / tagged / constant | Forward verbatim (host runtime special-cases); do not allocate shadow entries. |

Corollaries:

1. **`class_createInstance` shim allocates on the host** for any class
   that has a host or synthesised-host counterpart. Guest-heap
   allocation is reserved for objects that will live and die entirely
   in the shadow system, and the shim must know which before allocating.
2. **One counter per object, ever.** Mixing host counting with shadow
   counting for the same pointer (e.g. forwarding a guest object's
   retain to the host "just for counting") guarantees the §3.2 disposal
   crash. The provenance check is the enforcement point; log and fail
   loudly on a guest-range pointer reaching host `object_dispose`.
3. **Slot coherence (§3.1) is a precondition, not a feature.** Without
   identity-mapped/coherent guest memory, `objc_storeStrong` and weak
   zeroing must be intercepted and emulated against the shadow view —
   at which point the translator is half-reimplementing `libobjc`, and
   that cost should be counted honestly against the alternative
   (map guest memory coherently) before choosing it.
4. **Dealloc of synthesised classes** (§3.3) needs a reentrancy audit:
   no guest code runs while host refcount locks are held in a way that
   can re-enter the same side-table bucket. If that cannot be
   guaranteed, guest-subclass instances belong in the shadow system
   with translator-driven dealloc, and host frameworks must be told
   (via the synthesised class's `dealloc` trampoline) only through
   mediated calls.

## 5. What to build, in order

1. Trampolines forwarding the full ARC family (§1) verbatim, with the
   provenance check (§4) and a hard failure on guest-range pointers in
   host paths. Identity-map or alias guest memory so slot writes are
   coherent (§3.1).
2. Host-side `class_createInstance` in the shim; guest-heap allocation
   only behind the shadow system, introduced only when a class exists
   that has no host/synthesised counterpart.
3. Synthesised host classes for guest subclasses (per the class
   document), with mediated `-dealloc`/block invoke trampolines and the
   reentrancy audit of §3.3. Until then, guest subclasses of host
   classes are an explicit unsupported diagnostic, not a silent stub.
4. Tests that would actually catch §3: `storeStrong` self-assignment
   and nil-assignment through guest slots; weak nil-on-dealloc and
   `loadWeakRetained` racing a release on another thread; pool
   push/autorelease/pop across a guest thread boundary; release-to-zero
   of a host object held only in a guest ivar; and a negative test that
   a guest-allocated object never reaches host `free()`.

**Bottom line:** ARC is the easy part of the ObjC split-brain problem —
it is pointer bookkeeping, and bookkeeping can live entirely on the
host while the guest holds identities. It stops being easy exactly
where bookkeeping turns into action: disposal, dealloc dispatch, and
slot writes into guest memory. Keep allocation host-side, keep counts
single-sourced per object by provenance, and keep guest memory coherent
for slot writes, and the whole ARC surface forwards unchanged.
