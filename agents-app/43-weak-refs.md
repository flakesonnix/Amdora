# 43 — Weak references across the host/guest runtime boundary

**Status:** design proposal, not implemented. Depends on the guest-runtime
emulation sketched in `agents/17-frameworks-gui.md` §3.2/§6.2 (item 3 there
proposes a guest-only weak table keyed by guest address; this document
extends it to the bridged host case), the VM/memory model
(`agents/05-vm-memory.md`), guest-thread-host-thread mapping
(`agents/09-threads-signals.md`), CPU-state save/restore
(`agents/03-cpu-state.md`, `agents/04-interpreter-core.md`), and PAC
stripping (`agents/15-arm64e.md`).

**Verdict up front:**

- Weak references are a runtime-side-table feature, not a pointer feature.
  There is **no single table that serves both runtimes** — this design runs
  a host shadow table keyed by *host* object pointers, a guest side table
  keyed by *guest* referent addresses, and a bridge identity table joining
  them. Host `libobjc`'s own side table handles host-to-host weak slots
  natively and is never reused for guest slots.
- **Guest weak variables stay in guest memory, containing guest addresses.**
  A `__weak` ivar/stack/global slot in a guest object always holds either a
  guest-object address or the address of a *guest-memory proxy object* for
  a host referent. A host pointer value never appears in guest memory, and
  symmetrically a guest address never appears in host memory. Every
  cross-domain reference is a proxy whose `isa` belongs to the domain that
  holds it.
- **Pool drain is where domain confusion becomes fatal.** Draining a pool
  calls `release` on every entry, and `release`-to-zero dispatches to the
  object's `dealloc` IMP. If a foreign pointer ever enters a pool, drain
  invokes the wrong runtime's release on an address it interprets with the
  wrong `isa`/class layout — the IMP problem (§8), again. The defence is
  enforced at *insertion* time: a pool only ever contains references in its
  own domain, and cross-domain entries are proxies with bridge IMPs.

---

## 1. The libobjc contract we have to match (semantics, not layout)

ARC-compiled guest code does not implement weak references itself; it calls
imported libobjc entry points. We emulate those calls as interpreter hooks
(never by loading an arm64 `libobjc` slice, and never by calling host
`libobjc` with guest addresses). The contract, common to host and emulated
guest runtime:

| Entry point | Semantics |
|---|---|
| `objc_storeWeak(id *slot, id value)` | Store `value` into `*slot` and register `slot` in `value`'s weak entry. Unregisters `slot` from its previous referent, if any. If `value` is deallocating, stores `nil`. Returns the stored value. |
| `objc_initWeak(id *slot, id value)` | `storeWeak` for a not-yet-initialised slot (no previous referent to unregister). |
| `objc_loadWeakRetained(id *slot)` | If referent alive: retain it (atomically w.r.t. its deallocation) and return it. If dead/deallocating: write `nil` to `*slot`, return `nil`. The retain is what makes the common ARC pattern `__weak` load-then-message safe. |
| `objc_loadWeak(id *slot)` | `objc_loadWeakRetained` + autorelease the result into the current pool of the referring domain. |
| `objc_destroyWeak(id *slot)` | Unregister `slot` from its referent's entry (if registered) and zero `*slot`. Emitted by ARC when the weak variable's scope/ivar dies. |
| `objc_copyWeak(id *dest, id *src)` / `objc_moveWeak(id *dest, id *src)` | Transfer registration: `dest` takes over `src`'s registration (copy retains the referent for the new slot; move empties `src`). Used by block capture copy and ivar moves. |
| `objc_storeStrong(id *slot, id value)` | Strong assignment: retain new, store, release old. Interoperates with the above because the old value may be a proxy (§6). |

Underneath, Apple libobjc keeps a **side table**: a hash table striped
across many shards (each with its own lock; shard count and entry layout
are private and vary by OS version — do not depend on them), keyed by the
**referent's object pointer**. Each entry holds the list of *referrer slot
addresses* (`id *` locations — note: locations, not objects) registered
against that referent, plus deallocating state. When a referent's refcount
reaches zero, the runtime marks the entry deallocating, zeroes every
registered slot, and removes the entry. `loadWeakRetained` takes the
referent's shard lock, checks the deallocating flag, and retains under
that lock — that lock pairing is the entire race-freedom argument, and we
replicate it (§9).

Two contract details that matter for bridging:

- The side table is keyed by **pointer identity of the referent in its own
  runtime's address space**. It knows nothing about our guest reservation.
  A guest slot address registered with the *host* table would be a host
  pointer keying collision waiting to happen, and host zeroing would write
  to a guest-mapping address with host semantics. Hence §4.
- Tagged pointers (immediate `id` values: small strings/numbers with a tag
  bit pattern, `NSNull`, class objects in some representations) are not
  heap referents. They must never enter a side table or a bridge record;
  weak operations on them are pass-through (load returns the same tagged
  value, store stores it). Verify against each host libobjc version with a
  fixture before assuming — this is listed as an open question (§14), and
  the code must special-case tags rather than discover it by crash.

---

## 2. Three pointer domains, two proxy kinds

| Domain | Addresses live in | `isa` points at | Refcount lives in | Dealloc IMP executes as |
|---|---|---|---|---|
| Guest object `G` | guest reservation | guest class (guest runtime tables) | guest refcount word in guest memory (emulator-owned, §6) | interpreted guest code |
| Host object `H` | host heap (malloc zones, dyld cache) | host class | host `libobjc` (isa bits / side table) | native host code |
| Guest proxy `Pg` | guest reservation | translator's guest proxy class | guest refcount word in guest memory | translator hook (§7.3) |
| Host proxy `Ph` | host heap | translator's host proxy class | host `libobjc`, native | native bridge function (§7.4) |

`Pg` is a small object allocated in guest memory with the shape guest code
expects (first word `isa` = guest proxy class). It is indistinguishable to
guest ARC code from an ordinary object: retaining, releasing, messaging,
and weak-referencing it all go through the guest hooks, which recognise
the proxy class and route to the bridge. `Ph` is its mirror image: a
genuine host object of a translator-registered host class whose methods
are bridge functions.

**Invariants (the whole design in five lines):**

- **I1.** Guest memory contains only guest addresses: `G` or `Pg`. Host
  memory contains only host addresses: `H` or `Ph`. No exceptions —
  a host value returned to guest code is wrapped in `Pg` *before* the
  interpreter resumes, and vice versa.
- **I2.** Every weak slot is registered in exactly one side table: the
  table of the *slot's* domain, keyed by the *referent value stored in
  the slot* (guest address for guest slots, host pointer for host slots).
- **I3.** A pool contains only references from its own domain. Guest
  pools hold `G`/`Pg`; host pools hold `H`/`Ph`. Foreign objects are
  wrapped at the `autorelease` boundary, not at pool drain (§7).
- **I4.** At most one live `Pg` and one live `Ph` per logical object
  identity; both point at the same bridge record. Proxies are created by
  the translator only, on first crossing.
- **I5.** A referent's death is announced by its own runtime: zeroing of
  guest slots happens in guest-proxy/guest-object teardown; zeroing of
  host slots happens in host teardown. The bridge record is what makes
  the two deaths coincide in the cases that matter (§4.3).

---

## 3. Where the tables live

### 3.1 Host shadow side table, keyed by host object pointer

For each host referent `H` that has been exposed to guest code, the
translator keeps a shadow entry **keyed by the host pointer `H`**:

```c
typedef struct TLHostWeakEntry {
    void        *host_obj;        /* H — the key, untagged heap pointer   */
    uint64_t     generation;      /* bumped per (host_obj) incarnation    */
    TLBridgeRec *bridge;          /* identity record, §3.3                */
    GuestSlotRef *guest_slots;    /* guest VAs of guest weak vars -> Pg  */
    size_t       guest_slot_count;
} TLHostWeakEntry;
```

This table is translator bookkeeping, *in addition to* host libobjc's own
side table. Host weak slots (`__weak` ivars of host objects pointing at
`H`) are handled entirely by host libobjc and never touch this table.
The shadow entry exists so that the translator knows:

1. which guest weak slots exist for this `H` (they must be zeroed when
   `Pg` dies, §4.3), and
2. that `H`'s address must not be recycled into a new bridge identity
   while entries remain (generation check, §9).

**Critical detail:** the translator does *not* register guest slot
addresses with host libobjc via `objc_storeWeak(&host_shadow_slot, H)`.
Tempting as it is, host zeroing of a shadow slot carries no callback — the
translator would have to poll — and it needlessly takes host shard locks
for guest bookkeeping. Death detection for the guest side instead comes
from `Pg`'s teardown, which is synchronous and under translator control
(§4.3). Host shadow slots are used only if a future design needs them for
debugging; the table above is sufficient without them.

### 3.2 Guest side table, keyed by guest referent address

Mirror image, for guest referents (`G` and `Pg`), keyed by guest VA:

```c
typedef struct TLGuestWeakEntry {
    uint64_t     referent_gva;    /* G or Pg, canonical guest VA          */
    uint64_t     generation;
    bool         deallocating;
    GuestSlotRef *slots;          /* guest VAs of weak vars naming it     */
    TLBridgeRec *bridge;          /* non-NULL only for Pg                 */
} TLGuestWeakEntry;
```

`GuestSlotRef` is `{ uint64_t slot_gva; uint64_t referent_generation; }` —
the generation guards against ABA when a slot VA or referent VA is reused
after free (§9). This table is the direct analogue of libobjc's side
table, striped identically (§9), and is consulted by every emulated
`objc_*Weak` hook.

### 3.3 Bridge identity table

One record per logical identity, indexed both by `H` and by guest VA
(`G`/`Pg`), created atomically on first crossing in either direction:

```c
typedef struct TLBridgeRec {
    void        *host_obj;        /* H, or NULL if guest-native           */
    uint64_t     guest_obj_gva;   /* G (or Pg for host-native identity)   */
    uint64_t     proxy_gva;       /* Pg, 0 if none live                   */
    void        *proxy_host;      /* Ph, NULL if none live                */
    uint64_t     generation;
    uint32_t     host_bridge_retains;  /* host retains translator owns    */
    uint32_t     guest_bridge_retains; /* guest retains translator owns   */
} TLBridgeRec;
```

Bridge retain accounting (deliberately boring): creating `Pg` performs
exactly one host `objc_retain(H)`, charged to `host_bridge_retains`;
creating `Ph` performs exactly one guest retain of `G` (an increment of
the emulator-owned guest refcount word under the guest shard lock — *not*
an interpreter entry, §6), charged to `guest_bridge_retains`. Proxy
teardown releases the corresponding retain. Because I4 guarantees at most
one live proxy per side, these counts are 0/1 in practice; the counters
exist to assert that, and to survive a future relaxation.

Guest-native identities (never exposed to host code) have
`host_obj == NULL` and no bridge record at all — the common case for pure
guest ObjC (agent 17 §6.2's v2 headless corpus) touches only the guest
table. A record is allocated lazily on first host crossing.

---

## 4. Guest weak variables in guest memory

### 4.1 Storage

A guest `__weak` variable — ivar at a compiler-computed offset in a guest
object, stack slot, global in `__DATA`, or weak capture in a heap block —
is 8 bytes of guest memory holding a canonical guest VA (PAC bits already
stripped by the loader/interpreter in `strip` mode, agent 15) or zero.
The slot's *address* is its identity for registration purposes; the slot's
*contents* are what ARC code reads after hooks return.

Zeroing a slot is a translator write to mapped guest memory via the VM
API (agent 05) after a bounds/range check — never a raw host dereference
of a guest VA taken on faith, even though the reservation is in-process.

### 4.2 Registration discipline

- `storeWeak(slot, value)`: domain-check `value` (§8). Guest referent →
  guest table: unregister `slot` from its old entry (read current
  `*slot` under lock), append `{slot_gva, gen}` to `value`'s entry, write
  `value` to guest memory. Host referent arriving naked (should not happen
  under I1; defensive path for manual/FFI guests) → wrap in `Pg` first,
  log under `TL_TRACE_IMPORTS`, then proceed as proxy. Tagged →
  pass-through store, no registration. Deallocating referent → store 0,
  register nothing (matches libobjc resurrection refusal).
- `destroyWeak(slot)`: unregister from current referent's entry, zero the
  slot. This is the *only* signal that a slot is dying. ARC correctness
  (every weak variable's destruction emits `destroyWeak`, including
  `.cxx_destruct` ivar teardown) is a precondition — a slot freed without
  `destroyWeak` leaves a dangling registration, and a later zeroing write
  would land in reused memory. The translator cannot detect this in
  general; under `TL_TRACE_WEAK` it validates slot VAs against mapped
  writable guest ranges before writing, and §13 includes a fixture that
  deliberately skips `destroyWeak` to confirm the failure is loud, not
  silent, with tracing on. Documented contract: correct ARC guests only.
- `copyWeak`/`moveWeak`: transfer the registration record, do not copy
  the raw slot. This matters for blocks: a `__weak` capture in a stack
  block becomes a heap-block capture via `_Block_copy`; the emulation of
  the copy helper must `moveWeak` the capture slot into the heap block's
  slot, or the entry will name a stack address that is about to be reused.
- Slot values are **never** compared by the translator for equality with
  referents except under the owning shard lock (§9); guest code may hold
  the slot in registers across calls, and only the hooked operations
  maintain the table.

### 4.3 Zeroing, and why the two deaths coincide

Referent death sequences:

**Guest referent `G` dies** (guest refcount → 0 in the release hook):
translator marks guest entry `deallocating`, snapshots and clears its
slot list, unlocks, zeroes each slot in guest memory, then runs `G`'s
guest `dealloc` IMP interpreted (§8). If `G` has a live `Ph`, host code
keeps messaging a proxy whose referent is dying — the `Ph` dealloc (host
bridge IMP) is what releases the bridge's guest retain, and it cannot run
before `G`'s guest retain from `Ph` creation is dropped... in fact `G`
reaching zero *means* that bridge retain was already dropped, which means
`Ph` already dealloc'd and host weak slots naming `Ph` were already
zeroed by host libobjc. The order is forced by the retain graph; §6 spells
it out.

**Proxy `Pg` dies** (guest refcount of the proxy → 0): same guest-table
zeroing for slots naming `Pg`, then bridge teardown: drop the one host
retain on `H` (native `objc_release(H)` from host code — safe, `H` is a
genuine host object), retire the host shadow entry's guest-slot list,
free `Pg`'s guest memory back to the guest allocator. `H` itself may
survive on host-only retains; a later crossing creates a fresh `Pg`
(possibly reusing the VA, generation distinguishes it).

**Host `H` dies while `Pg` lives: impossible by construction.** The
bridge's host retain is released only in `Pg` teardown, so host refcount
of `H` ≥ 1 whenever `Pg` is live. This is a deliberate, documented
semantic deviation from a single-runtime program: a host object whose
last *host* strong reference is an autorelease-pool entry will outlive
that pool drain while guest code holds it strongly through `Pg` — exactly
as it would if guest code were host code holding a strong ivar. Tests
must assert the bridged semantics, not the unbridged ones (§13).

The symmetric statement for `Ph`/`G` holds with domains swapped.

---

## 5. Retain/release routing (the table every hook consults)

All retain-family hooks (`objc_retain`, `objc_retainAutorelease`,
`objc_retainAutoreleaseReturnValue`, `objc_retainAutoreleasedReturnValue`,
`objc_autorelease`, `objc_release`, `objc_storeStrong`, `objc_loadWeak*`,
retain/release fast-path entry points if the guest imports them) first
classify the operand by **bridge registry lookup and address-range test**
(guest reservation range from the loader vs. host-heap ranges — and,
critically, *lookup before any `isa` dereference*, §8), then route:

| Hook operand | Action |
|---|---|
| `G` (guest ctx) | Increment/decrement emulator-owned guest refcount word (atomic RMW on the mapped guest word, under guest shard lock for decrement-to-zero). Decrement-to-zero → guest dealloc sequence (§4.3, §8). |
| `Pg` (guest ctx) | Same guest refcount word on the proxy object. →0 → proxy teardown (§4.3). No host call until teardown. |
| `H` (host ctx, translator-internal only) | Native host `objc_retain`/`objc_release`. Guest code never legitimately presents `H` (I1); if it does, wrap-or-trap per §8. |
| `Ph` (host ctx) | Native. Guest code never presents `Ph`. |
| Tagged value | Pass-through (retain/release are no-ops; `autorelease` returns the value). |
| Unknown/native value in guest ctx | Trap with diagnostic (§12). Never forward to host libobjc, never dereference `isa`. |

`objc_autorelease(x)` inserts into the *current pool of x's domain*
(§7): guest ctx autoreleasing `Pg` enqueues a proxy entry in the guest
pool, drained by bridge teardown — never into a host pool, because host
drain would call host `objc_release(Pg_gva)` (§7.2).

A note on fast paths: if guest code inlines refcount manipulation on `isa`
bits (optimised ARC for known classes) instead of calling the hooks, the
table above is bypassed and §9's lock pairing breaks. The v2 guest layout
must therefore keep guest refcounts in emulator-owned sidecar/guest words
that only the hooks touch, and §14 requires a disassembly fixture proving
the target corpus actually calls the imported symbols. Host-side fast
paths are host libobjc's own business and are safe because host memory
only ever contains host objects (I1).

---

## 6. Autorelease pools and pool drain

### 6.1 Two pool stacks

- **Host pools** are real: `_objc_autoreleasePoolPush/Pop` on host thread
  stacks, driven by host code (run loops, host callbacks into guest code).
  The translator never inspects their contents.
- **Guest pools** are emulated: per guest thread, a translator stack of
  pools; each pool is a list of entries tagged by kind:
  `{ GuestObj(gva), GuestProxy(gva) }`. The token returned by the emulated
  `_objc_autoreleasePoolPush` to guest code is a small translator
  allocation in guest memory (opaque to guest code, freed on pop), so
  guest `Pop(token)` is unambiguous even with nested/reentrant drains.

Per-thread pairing: guest threads run on host threads (agent 09), so a
host thread executing guest code normally has both a host pool stack and
a guest pool stack. When the translator enters guest code from a host
callback on a thread with no guest context, it creates an ephemeral guest
context and an implicit guest pool drained at callback return — guest ARC
code assumes a pool exists (main/runloop code always pushes one), and
autoreleasing into nothing would leak or, worse, enqueue into a foreign
thread's pool.

### 6.2 Insertion-time domain check (I3)

`objc_autorelease` is a hook in both domains, so insertion is where the
domain is decided:

- Guest hook, operand `G`/`Pg` → guest pool. Operand `H` (defensive
  path) → wrap to `Pg` first, enqueue the proxy.
- Host side, translator handing a guest referent to host code → wrap in
  `Ph`, then host `objc_autorelease(Ph)` if the host API's ownership
  convention says autoreleased. The guest address never enters `objc_autorelease`.
- An operand that fails classification (§8) traps at insertion with the
  call site, *before* any pool state mutates. Failing at drain time would
  mean failing halfway through releasing an unknown number of objects.

### 6.3 Guest pool drain calling release on guest objects

Emulated `Pop` hook, running inside the interpreter at the guest call
site:

```
drain(pool):
  snapshot = swap_out(pool.entries)        # under pool lock; pool now empty
  first_exception = none
  for entry in snapshot (reverse order):
      try:
          if GuestObj(gva):   guest_release(gva)      # may run guest -dealloc
          if GuestProxy(gva): guest_release(gva)      # -> §4.3 proxy teardown
      catch (guest exception/longjmp out of dealloc):
          record first_exception; continue draining    # §6.5
  free token; restore outer pool as current
  if first_exception: re-raise into guest context
```

Swap-out-first is load-bearing: `dealloc` implementations routinely
autorelease new objects. Those must land in the *outer* pool (or the
implicit pool), not in the pool being drained, and must not be released
by this drain. Real libobjc pool pages have analogous re-entrancy rules;
we match the observable contract, not the page layout (which is private
in any case).

`guest_release(gva)` when the count reaches zero runs the dealloc
sequence of §4.3: zero weak slots first, then execute the guest `dealloc`
IMP. Executing it is a nested interpreter invocation (§8) sharing the
same guest thread, guest stack (dealloc frame pushed below the suspended
`Pop` hook's frame — the hook was reached via the import trampoline, so
the stack shape is exactly a nested call), and guest pool stack.

### 6.4 Host pool drain calling release on guest objects — through `Ph`

The prompt case: host code drains its pool; entries include `Ph` objects
whose referents are guest objects. Host drain calls host
`objc_release(Ph)` → count → 0 → host libobjc invokes `Ph`'s `dealloc`,
which is **a translator bridge function executing natively**. That
function:

1. Looks up the bridge record by `Ph` (host pointer key — §3.1 table).
2. Drops the bridge's guest retain: decrements `G`'s guest refcount.
   If that reaches zero, enters the interpreter and runs `G`'s guest
   `dealloc` IMP (§8) — *while still inside host pool drain, on the host
   call stack*. Guest dealloc may message host objects (nested native
   calls via proxy trampolines), may autorelease into the guest pool,
   may callback into further guest code. All of this must work from a
   native frame with a suspended interpreter context (§8).
3. Zeroes guest weak slots naming `G` (guest table, §4.3) — note host
   weak slots naming `Ph` are zeroed by host libobjc itself as part of
   `Ph` deallocation, the one place the two runtimes' zeroing is
   automatically consistent.
4. Retires the bridge record (or the `Ph` half of it), frees `Ph`.

Depth: host→guest→host→guest nesting during drains is unbounded in
hostile/cyclical object graphs. The interpreter entry path imposes a
nesting depth limit with a named diagnostic (§12), consistent with the
translator's fail-loud posture; correct programs (delegate callbacks,
completion handlers) nest a handful deep.

The forbidden version: if a guest address `gva` somehow sat in a host
pool, host drain would call host `objc_release(gva)`; host libobjc would
read an "isa" at `gva` (readable — the reservation is mapped in-process —
so it may not even fault), interpret guest class bits as a host class,
decrement a phantom refcount in guest memory, and on zero jump to a
"dealloc IMP" that is arm64 guest bytes executed as x86_64. Silent
corruption is the likely outcome, not a clean crash. I3 + insertion-time
checks (§6.2) exist precisely so this path is unreachable; §13 includes a
negative fixture that tries to enqueue a guest address into a host pool
through a test-only hook and asserts the trap fires at insertion.

### 6.5 Exceptions during drain

A guest `dealloc` that throws (or `longjmp`s) out of a drain leaves the
remaining entries' ownership ambiguous. Policy: continue draining the
snapshot (releasing everything is always safe memory-wise), remember the
first exception, re-raise after the pool is empty and pool-stack state is
consistent. Never propagate mid-snapshot with entries half-released and
the pool lock held. Host-side, a guest exception escaping `Ph` dealloc
must be translated to a host-visible failure (trap with diagnostic) —
host code has no `@catch` for it, and swallowing it would corrupt the
host pool drain's own invariants.

---

## 7. Lifetime operations are message sends

Sections 5–6 route every lifetime operation to its owning domain, but
routing alone does not say what executes when a count reaches zero. That
last step — choosing and entering the `dealloc` IMP — is where a bridged
pointer can most easily be destroyed by the wrong runtime, and it gets
its own section next because every pool-drain and weak-zeroing path above
bottoms out in it.

## 8. The IMP problem again: release is a message send

`objc_release(o)` is not a decrement; it is `if (--count == 0) [o dealloc]`,
and `[o dealloc]` is looked up through `o`'s `isa` in the *owning*
runtime's class table, yielding an IMP whose machine code is meaningless
in the other domain. Every cross-domain release therefore has to answer
three questions in the receiving runtime, before touching `isa`:

1. **What domain is this pointer in?** Answered by registry/range, never
   by reading `isa` and hoping. Guest VAs fall in the loader's reservation
   range (agent 05); host pointers fall in host heap ranges and, for
   bridged identities, in the §3.3 registry keyed by host pointer or
   guest VA. A value in neither, or a guest VA presented in host context
   (or vice versa), is a trap (§12) — with one defensive exception: a
   naked host `H` presented by guest code that came from a host API return
   the translator forgot to wrap. That path wraps-then-proceeds and logs
   loudly; it must be unreachable in tests, and its log line is a bug
   report against the wrapping site.
2. **Whose IMP runs?** Only proxies have cross-domain IMPs, and only the
   translator's: `Pg`'s guest `dealloc` IMP slot points at a magic
   interpreter-recognised address (fetch trap → proxy teardown hook, not
   executable guest code); `Ph`'s host `dealloc` is a native bridge
   function (§6.4). Real classes never cross: guest `dealloc` IMPs run
   only interpreted, host `dealloc` IMPs only natively, and a proxy's
   *forwarded* messages retain the real class's IMP in its own domain.
3. **How is the foreign IMP entered?** Running a guest `dealloc` from
   native code (host drain, §6.4) or from a suspended guest frame (guest
   drain, §6.3) uses one mechanism: save the current guest context
   (registers/PC/SP per agents 03/04) on a translator stack, materialise a
   fresh guest frame (`x0 = referent_gva`, `x30 = magic-return trap VA`,
   SP = current guest thread stack pushed below the suspended frame),
   set PC to the guest IMP address obtained from the *guest* method list,
   and run the interpreter until PC reaches the magic return. The trap
   address is in a translator-owned guest page the interpreter recognises
   on fetch — the same style as import-stub dispatch — so no guest code
   can forge a return. Nested entries stack contexts; guest TLS (pool
   stack, thread dictionary) is per guest *thread*, shared across nested
   invocations on that thread.

Callback IMPs are the same problem in the other direction and are not
solved by this document: when host code messages a delegate that is a
guest object, it messages `Ph`, whose method IMPs are bridge functions
that enter the interpreter with type-encoded arguments. That machinery
(dispatch, `@encode` parsing) belongs to the messaging/trampoline design;
this document only guarantees that *lifetime* IMPs (`retain`/`release`/
`dealloc`, weak zeroing, pool insertion) present proxies with bridge IMPs
in both directions, so the lifetime path never has to solve dispatch.

---

## 9. Concurrency protocol

Both side tables are striped (hash of referent VA / host pointer →
shard), mirroring libobjc. Rules:

- **Load-retain pairing:** `loadWeakRetained` holds the referent's shard
  lock across check-deallocating + retain of that referent (guest refcount
  increment, or proxy guest refcount increment which transitively keeps
  `H` alive). Dealloc marking takes the same shard. Resurrection is
  therefore impossible by construction, in each domain.
- **Never hold a shard lock across a foreign call.** Zeroing snapshots the
  slot list under lock, clears the entry, unlocks, then writes slots and
  runs `dealloc` IMPs / host releases. Holding the lock across guest
  `dealloc` would deadlock the first time `dealloc` weak-references its
  own object (common: `self.delegate = nil` patterns aside, `dealloc`
  touching any weak slot of the same referent retries the shard).
- **Slot zeroing vs. concurrent store:** `storeWeak` updates table +
  guest memory under the *new* referent's shard (and unregisters under
  the old referent's shard when the slot held a value — two-shard
  acquisition in shard-index order to avoid ABBA deadlock when two
  threads swap two slots' referents). Zeroing writes a slot only if,
  under the dying referent's shard, the slot's current guest-memory
  contents still equal the dying referent (centralised check: a
  concurrent `storeWeak` to the same slot must have taken this shard to
  unregister, so contents cannot have changed to a different referent
  without the lock). The write itself is an aligned 8-byte store to guest
  memory via the VM API.
- **Lock order:** bridge-table shard → guest-table shard → guest pool
  lock; host libobjc's internal shard locks are always last and never
  held while taking any translator lock (translator calls into host
  `objc_retain/release` with no translator lock held; results are
  published into tables afterwards — the insert-if-absent race on first
  crossing is handled by retain-tentatively/release-if-lost, §3.3).
- **ABA / address reuse:** every entry carries a generation. Freeing a
  referent's memory (guest allocator or host) happens only after its
  entry's slot list is empty and the entry is tombstoned; the next
  allocation at the same VA/pointer gets generation+1 and a fresh entry.
  Stale slot registrations naming an old generation are ignored-and-logged
  if ever encountered (they indicate a missed `destroyWeak`, §4.2).
  Host pointer reuse is the host allocator's business; the translator's
  generation check is what prevents a recycled `H` from inheriting a dead
  identity's guest slots — the shadow entry for `H` is retired in `Pg`
  teardown / `H`-death handling before the bridge retain is dropped, i.e.
  before `H` can actually be freed.

---

## 10. Worked traces

Volumes abbreviated: `G:` = guest-table op, `H:` = host-shadow op,
`B:` = bridge op, `→` = interpreter entry.

**A. Guest `__weak` → host object.** Host API returns autoreleased `H`.
Translator wraps: `B:create Pg, retain H (host_bridge_retains=1)`.
Guest ARC stores `Pg` in `__weak` ivar: `G:register slot_gva under Pg`.
Guest drops its strong `Pg` ref: guest refcount → 0 → zero slot_gva,
`B:release H natively`, free `Pg`. Guest weak reads `nil` from that
moment — at Pg teardown, which is exactly when the last guest-visible
strong reference died (§4.3 deviation note).

**B. Guest `__weak` → guest object.** Store: `G:register`. Last strong
release (guest code): hook decrements to 0 → mark deallocating, snapshot,
zero slot, →run guest `dealloc` interpreted, free `G`. `objc_loadWeak`
concurrent on another guest thread during zeroing: takes shard, sees
deallocating, returns `nil`, leaves slot zeroed.

**C. Host `__weak delegate` → guest object.** Host code assigns delegate:
translator has wrapped `G` in `Ph` on exposure; host `storeWeak` is
native, registered in host libobjc's table keyed by `Ph`. Guest code
drops last strong `G` ref: →guest `dealloc`, `G:` zeroing, then
`B:release guest bridge retain` — wait, order: `G` reaches zero only
after `Ph`'s bridge retain was dropped by `Ph` dealloc. The actual
sequence when host code drops its strong `Ph` ref: host `release(Ph)` →
0 → native bridge dealloc (§6.4): drop guest bridge retain on `G` → 0 →
→guest `dealloc` + `G:` zeroing (all inside host drain/callback);
host libobjc zeroes the host weak slot as `Ph` deallocates. Both domains'
slots end zeroed; neither runtime wrote to the other's memory.

**D. Guest pool drain with live callbacks.** Guest `@autoreleasepool`
contains `G` and `Pg`. Drain (§6.3): release `G` → guest `dealloc` →
messages host object via `Ph` → host method autoreleases a fresh `H` →
translator wraps it in `Pg2` and host-autoreleases... no: host code
returns it, translator wraps for guest; guest `dealloc`'s ARC
`autorelease` of the return lands in the *outer* guest pool (snapshot
already swapped out). Release `Pg` → proxy teardown → native
`release(H)` → host `dealloc` → messages delegate `Ph2` → bridge IMP →
→nested interpreter invocation on the same guest thread → guest delegate
method runs, autoreleases `G2` into the outer pool. Drain finishes,
exception state clean, outer pool holds `{Pg2?, G2}` per ownership
conventions. Nesting depth 2; contexts stacked per §8.

---

## 11. Diagnostics and failure modes

All failures are loud (translator stderr, guest PC attached where the
context has one; exit behaviour follows the existing `tl` conventions):

| Case | Detection point | Behaviour |
|---|---|---|
| Foreign pointer presented to retain/release/autorelease/storeWeak | Hook entry, registry/range classification (§8) | Trap: symbol, value, classified domain vs. expected, guest PC. No state mutated. |
| Foreign pointer about to enter a pool | `objc_autorelease` insertion (§6.2) | Trap at insertion. Drain-time discovery is a design bug. |
| `loadWeakRetained` / `storeWeak` on deallocating referent | Shard check (§9) | Not an error: return/store `nil` (matches libobjc). Counted under `TL_TRACE_WEAK`. |
| `destroyWeak` on unregistered slot / double-destroy | Guest table lookup | Zero slot, log at trace level; trap in debug builds. Benign in release (ARC with exceptional exits can double-destroy). |
| Zeroing a slot outside mapped writable guest memory | VM write bounds check (§4.1) | Trap naming slot VA and referent. Indicates missed `destroyWeak` (§4.2). |
| Stale-generation registration encountered | Table ops (§9) | Ignore + log; trap under `TL_TRACE_WEAK` strict mode. |
| Guest exception escaping drain | Pool drain loop (§6.5) | Drain completes, exception re-raised into guest context. Escaping a host `Ph` dealloc → trap (host has no handler). |
| Interpreter nesting depth exceeded during drain/dealloc | §8 entry path | Trap with depth, referent, and the `dealloc` chain's selectors where known. |
| Bridge record leak (entry never retired) | Process-exit audit under `TL_TRACE_WEAK` | Report count + keys. Leaks are expected for immortal/singleton referents (§14); anything else is a bug. |

## 12. Acceptance tests

Headless ARC guests (arm64, `-fobjc-arc`, guest-runtime emulation;
host-side checks driven by a small native harness in the translator test
build). Native single-runtime builds of the same sources serve as the
oracle for guest-only cases; bridged cases assert §4.3's documented
semantics explicitly.

1. **Guest→guest zeroing:** `__weak` ivar, last strong released in a
   nested scope; weak reads `nil` afterwards; `loadWeakRetained` across
   the death boundary never resurrects.
2. **Load-retain keeps alive:** `__weak` loaded into a strong local,
   original strong released, object still messages correctly, dies when
   the strong local does.
3. **Guest weak → host proxy:** host stub API returns autoreleased `H`;
   guest `__weak` to it stays non-nil while any guest strong `Pg` ref
   lives (including past a host pool drain — §4.3), zeroes exactly at
   `Pg` teardown; host harness asserts `H` refcount balance (no leak, no
   over-release) after.
4. **Host weak → guest:** host harness holds `__weak` delegate = `Ph`;
   dropping host strong and guest strong (either order) zeroes the host
   slot and runs guest `dealloc` exactly once (marker via host-imported
   write).
5. **Guest pool drain with guest `dealloc`:** objects autoreleased in an
   `@autoreleasepool` whose `dealloc` writes via a host import; assert
   order-insensitive completion, weak slots zeroed, objects autoreleased
   *by* `dealloc` land in the outer pool and drain there.
6. **Host pool drain through `Ph`:** harness autoreleases `Ph` in a host
   pool; drain runs guest `dealloc` interpreted, guest weak slots zero,
   no foreign release (§8 trap counter stays zero).
7. **Negative: foreign pool entry.** Test-only hook enqueues a raw guest
   VA into a host pool / raw host pointer into a guest pool; assert trap
   at insertion, pool unchanged (§6.2).
8. **Reentrant drain (trace D):** guest `dealloc` → host message → host
   `dealloc` → guest delegate callback; assert completion and refcount
   balance both sides.
9. **Weak swap race:** writer threads loop `storeWeak` a slot between two
   live referents while readers loop `loadWeakRetained` (guarding the
   result is either referent or `nil`, never a torn/freed value; message
   the result under the retained reference). Run repeatedly; then kill
   one referent mid-loop and assert zeroing + `nil` loads, no hang
   (lock-order regression test).
10. **Address reuse:** guest allocator cycle alloc/free at the same VA
    with weak registrations between cycles; assert generation isolation
    (stale slots never zero a new incarnation's slot).
11. **Tagged pass-through:** weak var assigned a tagged-pointer value
    (`@42`-style / small string from host stub); load returns it unchanged
    across pool drains; no table entry created.

## 13. Open questions

- **Inline retain/release fast paths in guest code** (§5): confirm by
  disassembly of corpus fixtures whether clang emits imported calls or
  inline `isa`-bit manipulation against our emulated layout. If inline,
  the guest object layout must change (sidecar refcounts the compiler
  cannot see) or those TUs are rejected — decide with the guest-runtime
  agent, not here.
- **Tagged-pointer weak semantics** per host libobjc/OS version (§1):
  fixture against the host on the build machine; do not assume.
- **Immortal referents:** host singletons (`NSNull`, class objects
  themselves as `id`, dyld-cache immortals with `retainCount == ULONG_MAX`
  behaviour). Weak refs to them never zero natively; whether they get
  proxies at all, and how class-object messaging forwards, belongs to the
  dispatch design — lifetime side needs only: never enter them in the
  host shadow table keyed by host pointer with a teardown expectation,
  or explicitly mark the bridge record immortal so teardown is a no-op.
- **arm64e/PAC:** weak slots in authenticated guests may hold signed
  pointers; this design assumes `strip`-mode canonicalisation (agent 15)
  makes slot contents plain guest VAs. If auth mode is ever supported,
  slot values need auth-strip at every hook boundary and the guest table
  key must be the stripped VA — revisit then.
- **Run-loop pool boundaries:** which guest pool a guest `CFRunLoop`/
  `NSRunLoop` shim drains at each iteration, and whether host run-loop
  iterations (host pools) and guest iterations stay paired 1:1, is owned
  by the run-loop design; §6.1's implicit-pool rule is the fallback.
- **`objc_storeStrong` ordering:** ARC strong assignment retains new
  before releasing old; if old == new referent via proxy, the interim
  double-count must not trigger teardown/recreation of `Pg` (I4's unique
  live proxy makes this safe, but the fixture in §12.3 should include
  self-assignment).

## 14. Summary

One logical object, two runtimes, three tables: host libobjc's own side
table (host slots, keyed by host pointer, untouched), a translator host
shadow table keyed by host object pointer (`H` → guest slots → bridge
record), and a translator guest side table keyed by guest referent VA
(`G`/`Pg` → guest slots). Guest weak variables live in guest memory
holding guest addresses of objects or guest proxies; host weak variables
the mirror image. Retain/release/autorelease hooks classify by registry
and range before ever touching `isa`, route to the owning domain, and
enforce that pools contain only their own domain's references — because
pool drain is just mass `release`, and `release`-to-zero is a message
send whose IMP must exist in the domain doing the sending. That is the
IMP problem, and proxies with bridge IMPs in both directions are the
whole answer to it.

