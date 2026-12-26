# Agent 11 (agents-app) — Selectors: SEL representation and host canonicalization

Status: **design spec, not yet implemented** in `src/tl.c`. This document is the
contract for the load-time pass that makes every `SEL` a guest program can hold
bit-identical to a host `libobjc` selector, so that guest code may pass
selectors to host APIs (and receive them back from host callbacks) with no
per-call translation on the common path.

Grounding facts below were verified on the Intel x86_64 host (macOS 15.8.5,
MacOSX15.x SDK, `clang -target arm64/x86_64-apple-macosx13.0`) by compiling a
minimal `@selector(bar:baz:)` program for both architectures and inspecting
`__objc_selrefs`/`__objc_methname` with `otool`, and by running a host program
against `-lobjc`. Where a claim is host-observed, it says so; the normative
rules (§4–§6) do not depend on undocumented representation details.

---

## 1. Pipeline position

The pass is a loader step, not an interpreter step. It runs per guest image,
after relocations have turned file bytes into real guest pointers and before
any guest instruction executes:

```
load_file ──► map_guest ──► fixups ──► canonicalize_selrefs ──► mprotect(initprot) ──► entry
   (parse)    (slid mmap)   chained/    (THIS DOCUMENT)          (tl.c:1544)
                              classic/
                              indirect
```

In current `src/tl.c:run_mode` terms: segments are made RW at line 1536,
`apply_chained()` / `apply_bind_stream()` / `apply_indirect_fallback()` run at
lines 1538–1543, and segments are re-protected to `initprot` at line 1544.
`canonicalize_selrefs()` goes **between 1543 and 1544**. For each additional
guest image the loader maps later (guest dylibs), the same order applies to
that image independently: fixups → this pass → expose to guest code.

Consequences of this placement, which §4 relies on:

- **After fixups:** a chained-fixup slot has already been rewritten from an
  encoded offset to a full slid guest VA (§3). Reading slots earlier would
  dereference link-time offsets as pointers.
- **Before re-protect:** the pass writes back over the slots. Running it while
  pages are still RW works whether `__objc_selrefs` sits in `__DATA` or in a
  read-only-after-load segment such as `__DATA_CONST`.
- **Before entry/initializers:** no guest code, guest `+load`, or guest thread
  can observe a half-canonicalized slot. After the pass, every compiler-
  emitted selector load in the image yields a host `SEL` with **zero
  interpreter changes** — guest `ldr` instructions just load different bits.

The only host state created is inside the host process's own `libobjc`
(`sel_registerName` uniquing table, §2) plus a translator-side cache (§4.4).

---

## 2. SEL representation

### 2.1 Public contract vs. implementation

Publicly, `SEL` is opaque: `typedef struct objc_selector *SEL;`
(SDK `<objc/objc.h>`), and programs must treat it as a pointer-sized token
whose only legal operations are equality comparison, passing to runtime APIs,
and `sel_getName()`. Translator code obeys the same contract: **the only ways
we inspect a host `SEL` are `sel_getName()` and pointer equality.** We never
cast a host `SEL` to `char *` to read its name.

Implementation (host-observed on macOS 15.8.5, modern `libobjc.A.dylib`): a
`SEL` points directly at a runtime-owned, NUL-terminated copy of the selector
name, uniqued process-wide. Host-verified consequences the design uses:

| Fact | Evidence |
|---|---|
| Same name ⇒ same `SEL` pointer, forever | `sel_registerName("bar:baz:")` called twice returned identical pointers |
| `sel_registerName` ≡ `sel_getUid` | both returned the identical pointer; SDK header states the implementations are identical (the pre-10.0 "return `NULL` if unregistered" `sel_getUid` semantics no longer exist) |
| `sel_getName(sel)` returns the name C string | `sel_getName(a)` printed `bar:baz:` and equalled `(char *)a` on this host — representation detail; translator code must still call the API |
| Empty name is registrable | `sel_registerName("")` returned a non-NULL `SEL` |
| `NULL` (`nil`/`Nil`) is the valid empty selector | guest code routinely passes it (e.g. `respondsToSelector:nil`) |

Lifetime: registered selectors and their name copies are owned by host
`libobjc` for the life of the process and are never freed. A selector value
written into guest memory at load therefore stays valid until process exit;
there is no refcounting or invalidation to track. `sel_registerName` copies
the input string into runtime storage, so the guest string it was read from
need not outlive the call.

**Pointer equality is name equality.** Host uniquing gives the property the
whole design rests on: two guest references to the same selector name — two
selref slots, or a selref slot and a dynamically registered selector — must
compare equal in guest code. §4 achieves this by routing every static
reference through host registration.

### 2.2 The three selector universes in a translated process

Before the pass, a guest image contains **no selector objects at all** — only
`char *` name pointers (§3). The pass introduces host values into guest memory
exactly once. Naming the universes prevents the classic bug of mixing them:

| Universe | Bit pattern | Where it lives |
|---|---|---|
| **Guest name pointer** (pre-canonicalization) | Slid guest VA of a string in `__TEXT,__objc_methname` | selref slots, method-list `sel_name` fields, in the file/after fixups |
| **Host-canonical SEL** (post-canonicalization) | Pointer into host `libobjc` storage | selref slots after §4; values returned by host APIs; `_cmd` in host→guest callbacks |
| **Guest-runtime SEL** (only in the §7 opt-out mode) | VA of a string in guest runtime tables | values fabricated by an emulated guest `libobjc` |

The invariant for the default (host-bridging) mode: **guest memory visible to
guest code contains only host-canonical SELs.** Guest name pointers survive
only where §8 lists them (method lists of guest-defined classes), and §6
converts those at the host boundary if they ever cross.

---

## 3. Guest `__objc_selrefs` anatomy

Verified by `otool` on linked arm64 and x86_64 binaries built from one source
file (`@selector(bar:baz:)` + `sel_getName`):

- **Section:** `__objc_selrefs`, matched **by sectname only**, irrespective of
  segment (observed in `__DATA`; the pass is segment-agnostic, §1). Section
  flags observed: type `S_LITERAL_POINTERS (0x05)` | attribute
  `S_ATTR_NO_DEAD_STRIP (0x10000000)` — i.e. `0x10000005` — alignment 8.
  Entries are pointer-sized; count = `size / 8`. `size % 8 != 0` is malformed
  (§9).
- **Names:** `__TEXT,__objc_methname` holds packed, NUL-terminated selector
  name strings (`S_CSTRING_LITERALS`), with no pointers. Several slots may
  reference the same string; the linker deduplicates the strings, not the
  slots. In a relocatable object each slot carries a relocation to its
  methname string; in a linked image that becomes a fixup (next bullet).
- **Slot contents in a linked image depend on the fixup flavour:**
  - *Chained fixups* (`LC_DYLD_CHAINED_FIXUPS`, the current default): the file
    holds an encoded dyld target (observed raw value `0x760` = image-relative
    offset of `bar:baz:`). `apply_chained()` in `tl.c` rewrites it to a full
    slid VA (`tgt + g_slide`, or `g_image_actual + tgt` for offset formats).
  - *Classic dyld info:* the stream carries a rebase to the string's
    preferred VA. Note a current `tl.c` limitation: the rebase opcodes in
    `apply_bind_stream()` compute segment/offset but never write the value
    (`is_rebase` branches at lines 291–297 are empty), so classic-image
    selref slots may still hold **preferred (un-slid) VAs** when the pass
    runs. §4.2 handles both forms.
- **Use:** `@selector(name)` (and `NSSelectorFromString`-family literal
  references, and Swift `@objc` selector references — same section, no Swift
  awareness needed) lowers to a load of the slot's contents. The guest program
  never computes a selector from a string at the use site; it loads the slot.
  That is precisely why rewriting slot *contents* once at load is sufficient
  for the static references.
- **Absence is normal.** C/C++-only binaries have no `__objc_selrefs` section.
  The pass is then a no-op and must not reject the image (§9). All current
  `tests-src/` fixtures are in this class.

---

## 4. Load-time canonicalization pass

### 4.1 Ordering and ownership invariants

1. Run after **all** fixup flavours for the image (chained, classic bind/
   rebase, indirect fallback) and before final segment protections.
2. Run before the image's entry point, initializers, or any guest thread is
   started in it.
3. **Exactly one owner per image** (§7): in host-bridging mode this pass is
   the only writer of selref slots. Guest code itself never writes selrefs
   (compiler-generated, load-only); a guest `libobjc` loader would, which is
   why guest-runtime emulation mode must opt out explicitly.
4. Idempotent: re-running the pass over an already-canonicalized image is a
   no-op (§4.2, already-host-SEL case). This protects against double-driving
   the pass when a future multi-image loader revisits images.

### 4.2 Resolving a slot to a name — never dereference blindly

For each slot, let `v` be the 8-byte value (`rd_mem`). Candidates, in order:

1. **`v == 0`** — leave as `NULL`, emit a trace warning, continue. Do not call
   `sel_registerName(NULL)`.
2. **`v` is already a host SEL** (member of the translator's host-SEL set,
   §4.4) — already canonicalized; skip. This check comes before any string
   interpretation and makes the pass idempotent.
3. **`v` (PAC-stripped via the existing `strip_pac()` helper) lies inside a
   guest region** (`in_regions(v, 1)` in `tl.c`) — the normal post-fixup
   slid VA. Use it.
4. **`v + g_slide` lies inside a guest region** — preferred VA that no rebase
   wrote (classic-image case, §3 `tl.c` limitation). Use `v + g_slide`.
   Trace-log when this branch fires; it indicates the classic rebase path.
5. **Otherwise: fail loud** (§9) naming image, section, slot index, and raw
   value. Never dereference `v`: an un-slid preferred VA is not necessarily
   mapped in the host process, and blindly reading it can segfault the
   translator or, worse, read unrelated host memory and register garbage as a
   selector name.

If both (3) and (4) are in-region (possible in principle), (3) wins: it is the
post-fixup canonical form.

### 4.3 Reading the name string

The resolved address must yield a NUL-terminated string **bounded by guest
memory**: scan with `rd_mem(...,1)` (or bounded `memchr` over the validated
region) until NUL or region end. Prefer validating against the containing
`__objc_methname` section when the address falls in one; region bounds are
the minimum. Unterminated-within-region is a §9 failure, not a truncated
registration. An empty string registers successfully on the host (§2.1) —
warn in trace, register anyway, matching host `libobjc` behaviour.

Because guest segments are mapped directly in the host address space
(`map_guest()` mmaps at `preferred + g_slide` in-process), the validated
guest VA is also a valid host `char *`. The pass may therefore hand the
string to `sel_registerName` in place — zero copies — **after** the §4.2
validation, never before.

### 4.4 Registration, write-back, and translator caches

```
for each image:
  for each section with sectname == "__objc_selrefs":
    validate size % 8 == 0 and [addr, addr+size) within mapped guest memory
    for i in 0 .. size/8 - 1:
      slot = sect_addr_slid + 8*i
      v    = rd_mem(slot, 8)
      if v == 0: warn; continue
      if host_sel_set contains v: continue            // idempotent
      name_addr = resolve(v)                           // §4.2; fail loud if none
      name      = bounded_read_cstr(name_addr)         // §4.3
      s         = name_cache[name]  or  sel_registerName(name)
      wr_mem(slot, (uint64_t)(uintptr_t)s, 8)
      host_sel_set.insert(s); name_cache[name] = s
```

Translator-side state (host process only, never written to guest memory
except via the slot write-back):

- `host_sel_set`: every host `SEL` value this process has canonicalized or
  minted (§6). Membership test is §4.2 case 2 and §6's fast path.
- `name_cache`: `name → SEL`, so repeated slots with the same string (common)
  cost one hash lookup instead of one `sel_registerName` call, and so §6 can
  convert a guest name pointer without re-reading guest memory.

Threading: the load pass itself is single-threaded (pre-entry). Both sets are
read later from guest threads during host-call marshaling (§6) and extended
by §6 conversions, so guard them with a mutex (or publish read-only after
load and lock only on insert). `sel_registerName` itself is serialised
internally by host `libobjc`.

### 4.5 Guarantees after the pass

For every selref slot in the image: loading the slot yields a host-canonical
`SEL`; two slots for the same name hold equal pointers; a slot's value
equals the result of host `sel_registerName(name)`/`sel_getUid(name)` and of
`NSSelectorFromString(name)`; `NULL` slots stay `NULL`. No guest instruction
stream changes were required to achieve this.

---

## 5. Host APIs used

Only three entry points, all from host `libobjc`, linked into the `tl` host
binary (`-lobjc` added to the host link line in the `Makefile` — currently
only `-ldl`; do **not** link Foundation for this):

| API | Use in this design |
|---|---|
| `sel_registerName(const char *)` | **The canonicalizer.** §4.4 and §6. Registers if absent, returns the uniqued `SEL`, copies the string. Never returns `NULL` for non-NULL input. |
| `sel_getUid(const char *)` | Identical implementation (§2.1) — guest imports of `_sel_getUid` marshal here (§6.2). Translator code calls `sel_registerName` for clarity and must not expect lookup-only/`NULL`-if-absent semantics; none exist. |
| `sel_getName(SEL)` | Reverse direction: diagnostics (§9), and recovering a name from a host `SEL` when one must be materialised as a guest string (§6.3). Precondition: non-NULL, host-valid `SEL`. Guard `NULL` in translator code and substitute `"(null)"` in messages. |

Explicitly **not** used for validation: `sel_isMapped(SEL)`. Its own header
warns an invalid reference may crash. Guest-supplied values are validated by
set membership and region checks (§4.2/§6.1) before any host runtime call
touches them.

Legacy note: `sel_registerTypedName(name, types)` (typed selectors) is
deprecated; modern runtime uniquing is by name. If a guest imports it,
marshal by name through `sel_registerName` and drop the types — do not
attempt typed distinctness.

---

## 6. Boundary canonicalization: selectors that bypass selrefs

§4 covers compiler-emitted references. Selectors also reach host APIs without
ever passing through a selref slot. Every host-call marshaling site that
forwards a guest-supplied `SEL` argument to host `libobjc`/Foundation must
first run it through one conversion:

### 6.1 The conversion rule

```
host_sel(v, context):
  if v == NULL: return NULL
  if v ∈ host_sel_set: return v                      // already canonical
  if v (PAC-stripped) ∈ guest regions and bounded-cstr(v) readable:
      s = name_cache[cstr] or sel_registerName(cstr) // guest name pointer
      host_sel_set.insert(s); return s
  fail loud (§9): "non-canonical SEL %#llx passed to <context>"
```

Order matters for safety, mirroring §4.2: set membership first (a host `SEL`
*is* a pointer to a host string, so "interpret as guest string" would be a
category error if tried first), then the guest-name interpretation, then a
diagnostic. Never dereference an unvalidated value to "see what it looks
like", and never call `sel_getName`/`sel_isMapped` on an unvalidated value.

### 6.2 Where it applies

Per-API tables are owned by the messaging/host-call agents; this document
normatively requires the conversion at **every** site of these kinds:

- Guest imports of runtime selector APIs, when the guest `libobjc` entry
  points are intercepted at the import boundary: `sel_registerName`,
  `sel_getUid`, `sel_registerTypedName` — read the guest string arg
  (bounded, §4.3), return host `sel_registerName(name)` in `x0`. The guest
  now stores a host-canonical value; all later uses take the §6.1 fast path.
  `sel_getName`/`sel_isMapped` — convert the arg with §6.1 first (§6.3 for
  the return value of `sel_getName`).
- Foundation/runtime APIs taking a `SEL` argument and forwarding it to host
  code: e.g. `respondsToSelector:`, `performSelector:withObject:`,
  `class_getMethodImplementation`/`method_getName`-family arguments,
  `NSSelectorFromString`'s inverse direction (an incoming `SEL`).
- Values host code hands *to* guest code need no conversion in the return
  direction: a host `SEL` returned by `NSSelectorFromString`, an intercepted
  `sel_registerName`, or delivered as `_cmd` (arg 2) to a guest IMP invoked
  from host code is already host-canonical, and — this is the point of §4 —
  compares **equal** in guest code to the same selector loaded from a
  rewritten selref slot.

### 6.3 Returning name strings to guest code (`sel_getName` result)

`sel_getName(host_sel)` (§5) returns a pointer into host `libobjc` storage,
which is **outside** every guest region. Handing that raw pointer back as the
guest return value works only incidentally under `tl.c`'s current direct-map
design (guest loads dereference host pointers) and breaks as soon as guest
memory access is region-checked. Specified behaviour: copy the name into
guest memory owned by the translator (a scratch guest region or guest heap),
return its guest VA, and cache by name so each distinct selector name costs
one copy ever. Lifetime is process-long (leaked by design, like the host
registration itself); selector names are short and the distinct count is
bounded by the image's selector vocabulary.

The same rule applies to any other host API whose guest-visible result is a
`char *` naming a selector. (`NSString` results are object-bridging, owned
by other agents.)

### 6.4 Worked flows

| Flow | Path | Result |
|---|---|---|
| `@selector(x)` → `respondsToSelector:` | selref slot rewritten at load (§4); guest loads host `SEL`, passes in arg register | §6.1 fast path; host API receives canonical value; no load-time or call-time name work beyond the pass |
| Guest calls `sel_getUid("x")` (intercepted) | §6.2: host `sel_registerName("x")` | Guest stores host `SEL`; later compares equal to `@selector(x)` |
| Guest method-list name pointer passed to host `sel_getName` | §6.1 guest-name branch (§8: method lists are *not* rewritten) | Converts by name on crossing; correct value, small per-call cache hit thereafter |
| Host delegate callback `_cmd` | Host runtime passes host `SEL` into guest IMP trampoline | Already canonical; guest `sel_getName(_cmd)` works via §6.2/§6.3 |
| Guest passes fabricated/garbage bits as `SEL` | §6.1 final branch | Loud failure with context — never a host crash inside `libobjc` |

---

## 7. Interaction with guest-runtime (`libobjc`-emulation) mode

An emulated guest runtime (headless-ObjC direction) would traditionally walk
`__objc_selrefs` itself, register names in *guest* tables, and write *guest*
SELs back. That is incompatible with this pass: whichever writes last wins,
and the loser's values are type-confused pointers into the other universe.

Rule: **one owner per image**, recorded as a per-image flag
(e.g. `TL_SEL_HOST_CANONICAL`):

- **Host-bridging images (default for agents-app):** §4 owns selrefs; guest
  `libobjc` selector-entry imports are intercepted per §6.2 and never run
  guest registration code. Any guest-runtime table the program builds for
  its *own* classes must treat values in selref slots as host SELs (recover
  names via §5/§6.3, never by dereferencing the slot as a guest `char *`).
- **Pure guest-emulation images (opt-out):** §4 is skipped for that image;
  its selref slots keep guest name pointers for the emulated runtime. Such
  images must still pass every selector through §6.1 before it crosses to
  any host API — the §6.1 guest-name branch exists precisely for this mode.

Mixing modes within one image is forbidden; switching modes after entry is
forbidden (values already handed to guest code cannot be recalled).

---

## 8. Explicit non-goals (owned by sibling agents)

This pass guarantees selector *values* only. The following also contain
selector-name pointers in guest images and are **not** rewritten here; each
owning agent must either rewrite them by the §4 method before registering the
structures with the host runtime, or rely on §6.1 conversion at crossings:

- `__objc_classrefs` / `__objc_superrefs` (Class pointers — class agent; no
  selref involvement, listed here only to prevent confusion of section names).
- Method-list `sel_name` fields in `__objc_const`/`__objc_data` class and
  category structures for guest-defined classes and protocols
  (`method_list_t` entries, protocol method lists). If the class/messaging
  agent registers a guest class with host `libobjc`
  (`objc_allocateClassPair` + `class_addMethod`), it **must** rewrite these
  name fields to host SELs first, exactly as §4.4, or host dispatch will
  read guest name pointers as host SELs.
- `objc_msgSend`/`objc_msgSend_stret`/`objc_msgSendSuper2`/`…_fpret`
  dispatch itself, IMP trampolines, `_cmd` synthesis for host→guest calls,
  and argument marshaling — messaging agent. This document's contribution to
  that work is the §4.5 guarantee plus §6.1/§6.2 conversion points.
- Swift runtime selector interop beyond the selref slots Swift shares with
  ObjC (§3) — Swift agent.

---

## 9. Diagnostics

Failures exit `126` (the loader's established unsupported-input code in
`tl.c`) with the image path, segment/section, slot index, raw slot value, and
(§6.1) the API context string. Format mirroring existing `tl-run:` style, e.g.:

```
tl-run: <image>: __objc_selrefs slot 17 value 0x… is not a guest string or host SEL
tl-run: non-canonical SEL 0x… passed to sel_getName
```

Never emit a bare host crash (`SIGSEGV` inside `libobjc`) for guest-supplied
values: §4.2/§6.1 validation exists to convert those into the diagnostics
above. `TL_TRACE_SELECTORS=1` logs, once per distinct name: name → host
`SEL`, plus per-image counts (slots rewritten, already-canonical skips,
preferred-VA branch hits, NULL slots). Default: silent, matching
`TL_TRACE_IMPORTS` being opt-in.

Malformed-input conditions (all §9 failures): section size not a multiple of
8; section range outside mapped guest memory; slot resolving to no candidate
in §4.2; unterminated name string within its region; (§6.1) value in neither
universe. `NULL` slots and empty names are warnings, not failures (§4.2/§4.3).

---

## 10. Implementation checklist (`tl.c` / `Makefile` terms)

1. `Makefile`: add `-lobjc` to the host `tl` link (line 9). No Foundation
   link needed for selectors.
2. New `canonicalize_selrefs`-style function in `tl.c` (name per surrounding
   style), reusing existing primitives: `rd_mem`/`wr_mem`,
   `in_regions()`/`add_region()` region list, `strip_pac()`, and the
   `g_sections[]` table (mind its 1024-section cap and single-image scope —
   a future multi-image loader must run the pass per image over that image's
   own section list; `tl_macho_find_section()` in `src/macho.h` is the
   spec-artifact equivalent for library-style loaders).
3. Call site in `run_mode()` between the fixup block and the
   `mprotect(..., prot_of(...))` restoration (§1). Guest dylibs loaded later
   call it per §1 before exposure.
4. Translator caches `host_sel_set` + `name_cache` (§4.4) and the §6.1
   `host_sel()` conversion helper exposed to the host-call marshaler; the
   marshaler's per-API `SEL`-argument sites are wired by the messaging agent
   (§8), this agent supplies the helper and the §6.2 intercept list.
5. Scratch guest region for §6.3 name copies (or guest-heap allocation hook
   if the guest heap agent provides one; scratch region is the fallback).

No interpreter, decoder, or CPU-state changes. No new guest-visible symbols.

---

## 11. Verification

Fixtures (arm64 guests cross-built like `make guest-tests`, run under `tl`):

1. **Static reference to host API:** guest loads `@selector(performedBy:)` from
   selrefs and passes it to a host `sel_getName`/`respondsToSelector:`-shaped
   intercepted import; stdout shows the exact name. Fails pre-pass (guest VA
   interpreted by host as a `SEL`).
2. **Uniquing across sources:** guest compares (a) two distinct `@selector`
   slots with the same name, (b) a slot value vs. intercepted guest
   `sel_getUid(name)`, (c) a slot value vs. host-returned `NSSelectorFromString`
   result — all equal, exercising §4.5 + §6.2.
3. **Classic-fixup image:** same guest linked with
   `-Wl,-no_fixup_chains`; pass takes the §4.2 preferred-VA branch (trace
   shows it) and fixture 1 still passes.
4. **Non-selref crossing:** guest passes a method-list `sel_name` guest
   pointer (§8) to intercepted `sel_getName`; §6.1 converts by name; (§6.3)
   returned guest string reads correctly.
5. **NULL selector:** guest passes `nil` to `respondsToSelector:`-shaped
   import; passthrough, no diagnostic.
6. **Garbage selector:** guest passes a fabricated non-pointer bit pattern;
   process exits 126 with the §9 diagnostic naming the API — host does not
   crash.
7. **No-selrefs regression:** existing `make test` C fixtures unchanged
   (pass is a no-op, §3).

Acceptance: fixtures 1–6 pass with `TL_TRACE_SELECTORS=1` showing one
registration per distinct name; fixture 7 plus the full existing suite green.
