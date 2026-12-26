# 35 — Decision spec: guest-memory ObjC runtime emulation vs host registration

| | |
|---|---|
| Agent | 35/50 — next-batch decision spec |
| Owns | The go/no-go and routing decision between (A) a guest-memory ObjC runtime emulation in the translator (`objc_msgSend` interception walking guest `class_ro_t` lists by SEL text) and (B) registering guest images with host `libobjc`. **No implementation; this spec fixes the gate, the owner-per-class rule, and the MVP scope of A.** |
| Inputs | `agents-app/09-register-image.md` (host registration procedure + cross-arch gate, §7), `agents-app/07-objc-classlist.md` (guest metadata layouts + host-interpretation hazards, §2–§7), `agents-app/11-selectors.md` (SEL universes, one-owner-per-image rule, §2/§6/§7), `agents-app/08-imp-trampoline.md` (host→guest IMP trampolines), `agents/17-frameworks-gui.md` §6.2 (v2 headless ObjC), `README.md` (current state: arm64 guest on x86_64 host; host-class messaging works, guest-defined classes return nil) |
| Decision point | Before any guest-defined ObjC class is messaged. Host-class binding (today's working path) is not re-decided here. |

**Decision in one paragraph:** exactly **one owner per class** — the host
runtime or the guest-memory emulator, never both (07 §7.4, 11 §7). On
TranslationLayer as built today (arm64 guest, x86_64 host, interpreted
execution) host registration of guest classes is **forbidden by the
cross-arch gate** (09 §7): host `libobjc` would jump to arm64 IMPs as
x86_64 code and rewrite guest `bits`/cache state into host-tagged forms
the guest walker cannot re-read. The only legitimate route to live
guest-defined classes on this host is therefore **(A) guest-memory
emulation**: intercept the guest `objc_msgSend` family, walk the
identity-mapped guest `class_ro_t` method lists comparing selectors
**by string text**, and interpret the winning IMP as guest code —
bridging to host `objc_msgSend` only when the walk crosses into a host
class (07 §7.6). Route (B) `_objc_map_images` host registration
(09 §3–§4) becomes permissible only when *every* conjunct of the §2
gate holds, arch equality being necessary but not sufficient: an
interpreter that still owns execution must not also hand the class to
host `libobjc`. Until A lands, images that depend on guest-runtime
tables are rejected loudly (09 §7 row 2), not silently nil-messaged.

---

## 1. The question, and the four options

"Support guest-defined ObjC classes" names three separable mechanisms
that must not be conflated (09 §5, 07 §7.5):

1. **Binding** — fixups fill classref/GOT slots with host `Class*` for
   *imported* classes (`_OBJC_CLASS_$_NSString`). Works cross-arch
   today; needs no runtime decision here.
2. **Mapping/realization** — some runtime builds `class_rw_t` state,
   uniqued SELs, a by-name class table, attached categories, and runs
   `+load` for *guest-defined* classes. This is the decision.
3. **Dispatch/execution** — whoever calls a guest IMP must either run
   it natively (same-arch only) or interpret it (or trampoline to the
   interpreter, 08).

| Option | What it is | Verdict on TL today |
|---|---|---|
| **A. Guest-memory emulation** | Translator intercepts guest branches to the `objc_msgSend` family (GOT/`__objc_stubs` funnel, 07 §7.6.1), walks guest ro lists by SEL text, interprets the IMP. Guest classes/categories/protocols/`+load` live in translator tables; guest `bits`/cache words are ignored. | **Selected** — the only route consistent with the cross-arch gate (§2). This is `agents/17` §6.2 v2 item 1, scoped in §3. |
| **B. Host registration** | Call private `_objc_map_images` / `_objc_load_image` (09 §3) so host `libobjc` realizes guest classes in its own tables. | **Forbidden today** (§2 gate fails on arch and on execution-owner). Permissible only under the full §4 gate. |
| **C. Bind-only (status quo)** | Classrefs bound to host classes; host-class messages marshaled by signature (README: MiniApp works); messages to guest-defined objects return nil. | **Kept as the host-class half of A**, and as the whole story for images using only host classes. For guest-dependent images it is a loud reject, not a silent nil (§6.3). |
| **D. Host proxy classes** | Synthesize *host* classes via `objc_allocateClassPair` (07 §7.6.3, 08 §2) whose IMPs are native trampolines into the interpreter, so host AppKit can call back into guest delegates. | **Complement, not substitute.** Required only when host code must dispatch *into* guest IMPs; gated on 08 landing. D creates unrelated host classes — it does not realize guest metadata and never replaces A for guest→guest messaging. |

## 2. The cross-arch gate (hard veto, from 09 §7)

Host registration requires **all** of the following. Any failure is a
veto, not a score deduction; logging the failed conjunct and falling
back to A (or C/reject) is the defined behaviour.

| # | Conjunct | TL today |
|---|---|---|
| G1 | **Arch equality:** guest `cputype`/`cpusubtype` == host process arch (09 §4 step 1, §7). Host IMPs x86_64 vs guest IMPs arm64 is unbridgeable by registration alone (07 §7.3). | ✗ arm64 guest / x86_64 host (README) |
| G2 | **Pointer-auth posture:** arm64e guests whose RO metadata host libobjc expects signed fail fatally (`class_rx signing mismatch`, 09 §7) once TL has canonicalised auth slots to plain pointers (07 §6.2). | ✗ for PAC-stripped arm64e |
| G3 | **Execution owner is the host runtime:** dispatched guest IMPs run natively, or via 08 trampolines. If the interpreter owns execution, registration is a second owner: it rewrites `bits` to a tagged heap `rw` (07 §3.3/§7.4), uniquifies SELs into host pointers (07 §7.2), and fills caches the interpreter ignores — while host dispatch bypasses interpreter step-limits/fault handling. | ✗ interpreter owns execution |
| G4 | **Registration hygiene available:** faithful header page + `__objc_imageinfo`, fixups applied exactly once before mapping, one bulk dependency-ordered map, quiescence, explicit load phase, process-lifetime commitment (no unregister, 09 §4/§6). | Loader can meet this; moot while G1/G3 fail |
| G5 | **Private prototype verified for the target OS:** `_objc_map_images` arity has drifted across dyld eras (09 §3, §12.1); a null/stale `dlsym` must fail the load loudly. | Re-derive per OS before any B use |

09 §7's table is the canonical statement and this spec inherits it
verbatim: same-arch → §4 of 09; cross-arch today → bind host classrefs
only, never map; cross-arch with emulation → run 09 §2's *algorithm*
(map/realize/attach/load) against **guest** tables, never calling host
`libobjc` with guest headers. Binding host classes across the arch
boundary works; mapping guest classes into the host runtime does not.
Do not blur the two (09 §7).

## 3. Route A — guest-memory emulation (selected for cross-arch)

### 3.1 Ownership and residency rule

Per class, exactly one owner (07 §7.4). Determined by **isa residency**
at each walk step, rechecked per step because hierarchies cross the
boundary (`Base07(guest) → NSObject(host)`, 07 §2 worked example):

- `isa` inside a guest reservation → guest-emulated class: translator
  tables own it; §3.2 snapshot applies.
- `isa` outside (dyld cache / host heap) → host class: host `libobjc`
  owns it; §3.7 bridge applies.

Host `libobjc` must never realize, register, categorize, or cache on a
guest struct (07 §7.6.3). The one host-safe "create a class" path,
`objc_allocateClassPair`, creates an unrelated *host* class (route D).

### 3.2 Load-time snapshot / translator-side rw

After fixups are applied exactly once (agents/06) and before the
image's first guest instruction or thread starts (07 §8, 09 §2
writable-window note):

1. Walk `__objc_classlist` / `__objc_catlist` / `__objc_protolist`
   (07 §1). Absence of any list is normal, not an error.
2. Validate each class: entry inside the guest reservation, 8-aligned,
   `bits` decoded per 07 §3.3 masked form points at a plausible ro
   (readable name, sane `instanceSize`). Malformed images fail here
   with a named diagnostic, not mid-dispatch.
3. Snapshot into translator-owned tables (never written back over
   guest `bits`/cache; guest cache words `+0x10/+0x18` are ignored
   forever — 07 §2, §7.4):

   ```c
   typedef struct TlGuestClass {
       uint64_t  guest_class;     /* &objc_class in guest memory      */
       char     *name;            /* strdup of ro->name               */
       uint64_t  ro;              /* guest class_ro_t for this side   */
       uint64_t  superclass;      /* resolved guest-or-host Class*    */
       TlMethod *precedence;      /* snapshot lists in search order:  */
                                  /* attached categories, runtime-    */
                                  /* added, then ro base list (§3.4)  */
       int has_load, load_done;
   } TlGuestClass;
   TlMethod { char *sel_text; char *types; uint64_t imp; uint64_t owner; };
   ```

   Method lists are parsed per 07 §4 (small 12-byte relative entries
   *and* large 24-byte absolute entries; enter only through the owning
   struct, never linear-scan `__objc_methlist`). Swift-tagged `bits`
   (`RO_IS_SWIFT*`, 07 §3.3) are **rejected/deferred loudly** in MVP —
   never decoded as ObjC ro.
4. Build guest name tables now: class name → class ptr, protocol name
   → protocol ptr (07 §8.2). These back `_objc_opt_class` /
   `objc_getClass` / `NSClassFromString` interception; host
   `libobjc`'s table is never consulted for guest names (07 §7.5).

Pages holding guest metadata stay writable only if the emulator needs
guest-side writes; the snapshot design above needs none, so guest ro
pages may go RO after snapshot (pick one, document next to
`map_guest()`, 07 §8.5). Ivar offset slots are already correct from
the linker (07 §3.1); allocation sizing uses ro `instanceSize`
(arch-identical for MVP ivar types; SIMD/`long double` ivars are a
listed risk, §7).

### 3.3 Selectors: compare by text, one universe per image

Guest SELs in the file are `char*` into `__objc_methname` reached via
`__objc_selrefs` slots — **not** host-canonical SELs (07 §7.2: a
malloc-duplicated `"dynAct"` passed to host `objc_msgSend` aborts with
"does not match selector known to Objective C runtime"; the method
exists, the pointer is not canonical). Therefore:

- **Authoritative comparison is SEL text bytes.** Dispatch cache keys
  are `(starting_class, sel_text)`, never SEL pointers (07 §7.6.1).
- **Classify every incoming SEL in this order** (mirrors 11 §6.1,
  inverted for the guest side): `NULL` → nil-receiver rules (§3.4);
  member of the host-SEL set → recover text via `sel_getName`;
  PAC-stripped pointer inside a guest region with a bounded,
  in-region NUL-terminated string → that text; otherwise loud failure
  naming the API context. Never dereference an unvalidated value;
  never call `sel_getName`/`sel_isMapped` on one (11 §5/§6.1).
- **Method-list side:** small-list `nameOff` targets a selref slot —
  dereference the slot (bounded) to get text (07 §4.1); large-list
  `name` fields likewise yield guest text, unless the value is in the
  host-SEL set (then `sel_getName`). Snapshot-time dedup by text is
  the translator's canonicalisation.
- **Guest `sel_registerName`/`sel_getUid`** (intercepted imports):
  look the text up in a **guest** table `text → guest string copy`
  (copied into a translator-owned guest scratch region, 11 §6.3
  pattern); return the copy's guest VA. Same text → same VA, giving
  guest-side pointer equality without ever minting a host SEL. The
  copy is process-lifetime, bounded by the image's selector vocabulary.
- **One owner per image (11 §7):** emulation images opt *out* of 11
  §4's host-canonical selref rewrite — selref slots keep guest name
  pointers, and any guest-runtime table treats slot values as guest
  SELs. Mixing modes within an image, or switching after entry, is
  forbidden. Images not in emulation mode keep 11's host canonical
  path unchanged. The mode is a recorded per-image flag set at load.

### 3.4 Dispatch algorithm (`objc_msgSend` interception)

Interception points are the guest's existing funnel (07 §7.6.1): the
GOT slots / `__objc_stubs` for `_objc_msgSend`, `_objc_msgSend_stret`,
`_objc_msgSendSuper`, `_objc_msgSendSuper2` (and any `_fpret` spelling
present in an x86_64 guest — arm64 guests do not emit it). The
interpreter recognizes a branch to the bound import address *before*
the SysV host-call gate; host `objc_msgSend` is never entered with a
guest receiver/SEL.

```text
tl_guest_msgSend(cpu, super_start = NULL):
    recv = x0;  cmd_bits = x1
    if recv == nil: return zero-result per variant   # 0 in x0/v0; no walk
    sel_text = classify(cmd_bits)                    # §3.3; fail loud if neither universe
    start    = (super_start ?? *(Class*)recv)        # receiver's isa; metaclass
                                                     # walks unify class methods (§3.5)
    for klass = start; klass != NULL; klass = klass->superclass:
        if klass is HOST-resident:                   # §3.1, checked per step
            bridge_to_host(recv, sel_text, klass)    # §3.7; return its result
        cache_lookup(klass_start, sel_text) -> hit: run IMP (below)
        for m in klass->precedence:                  # categories → runtime → ro
            if m.sel_text == sel_text: cache_store; run IMP; return
    unrecognized_selector(recv, klass_name, sel_text)   # §3.6: loud, never silent nil
run IMP: nested guest run (08 §5 tl_run_guest pattern) with
    x0 = recv (unchanged), x1 = cmd_bits (unchanged bit pattern —
    guest IMPs expect a guest SEL), other regs/stack exactly as the
    caller set them; LR/sentinel per the nested-run contract.
```

Notes that are load-bearing:

- **Search precedence** mirrors realize-time merging (07 §5.4,
  09 §8): category methods win over the class's own; among categories,
  last-attached wins on duplicate selectors; runtime-added methods
  (`class_addMethod` etc., §3.6) sit above the ro base list. The
  snapshot's `precedence` list is built in this order so dispatch is
  first-match. Same-image "categories" need no attach — the linker
  already merged them into the ro list (07 §1.1); synthesising
  catlist entries is forbidden.
- **Cache invalidation** is total and cheap: any category attach,
  `class_addMethod`, `method_setImplementation`, or swizzle bumps a
  per-class generation counter; cache entries carry the generation
  and are dead on mismatch. Flush-per-mutation is the MVP rule (09 §8
  cache-flush semantics); finer invalidation is an optimisation
  behind the same fixture suite.
- **Concurrency:** multiple guest threads dispatch concurrently. The
  cache/table lock is never held across interpreting an IMP (guest
  code re-enters dispatch); entries are immutable once published
  (08 §3.1 pattern). Snapshot is read-only after load except through
  the mutation APIs of §3.6.
- Variants (`_stret`, super forms) differ only in entry register
  setup already performed by guest callers; the walk is variant-blind
  once `(recv, _cmd, start)` are extracted. Nil-receiver zeroing and
  FP/vector return registers follow the caller's variant, as today
  for host marshaling.

### 3.5 Super and metaclasses

- `_objc_msgSendSuper(2)`: arg1 is an `objc_super*`; start the walk at
  its `super_class` field (guest-or-host pointer after fixups,
  09 §2 superref row), receiver unchanged. If that superclass image
  was never mapped/snapshotted, the residency check cannot pass —
  loud failure naming the superref, not a fallthrough.
- Class methods need no separate path: messaging a class object reads
  its `isa` (the metaclass) and walks metaclass supers exactly as
  instance dispatch walks classes (07 §2/§3). Snapshot captures
  metaclass ro lists identically (`RO_META`, instanceSize 40).
- Root-class termination: guest root `superclass == NULL` with the
  root metaclass's superclass pointing at the class itself (07 §2) —
  the loop terminates on NULL *class* superclass and on entering the
  host-resident check; the metaclass self-loop is not followed
  because meta-side `superclass` chains are walked as data.

### 3.6 Categories, protocols, `+load`, runtime mutation, lookup

| Feature | MVP rule |
|---|---|
| External category on a **guest** class (`__objc_catlist` present, 07 §1.1/§5.4) | Attach in snapshot precedence (§3.4), dependency order across images by load order; target resolved by guest name table (09 §8 bulk-order rule, translator-side). Category `+load` runs after target realization (§3.6 `+load` row). |
| External category on a **host** class (e.g. on `NSString`) | **Deferred loudly** in A: attaching via host `libobjc` would prepend arm64 IMPs to process-global host classes (07 §5.4/§7.5). Permitted only under route D (08 trampolines) or route B same-arch. Trace names class + category. |
| Protocols (`__objc_protolist`, ro protocol lists) | Guest protocol table from snapshot; `conformsToProtocol:` evaluated by walking guest `protocol_list_t`s (pointer identity within guest memory, or text if a host duplicate crossed). `methodTypes` strings are safe to read host-side (07 §5.3) but unneeded for guest dispatch. |
| `+load` (`RO_HAS_LOAD_METHOD`) | Run by **interpreting** the IMP at emulator realize time, classlist order, image by dependency order; category `+load` after its target class is realized (07 §7.6.4, 09 §4 rule 5). Never via host load callback. A mapped-but-never-loaded image is a logged decision, per-image. |
| Name lookup (`objc_getClass`, `_objc_opt_class`, `NSClassFromString`, `objc_lookUpClass`) | Guest name table (§3.2.4); guest names never answered from host table (07 §7.5). Unknown guest name → `nil` (correct runtime semantics, distinct from the loud-failure cases). |
| Introspection used by dispatch-adjacent code (`respondsToSelector:`, `isKindOfClass:`) | Answered by the same walk / snapshot hierarchy (guest classes), host bridge for host classes. These arrive as messages, so §3.4 covers them when the *receiver's* class is the subject — `isKindOfClass:` sends from host classes to guest instances are a §3.7 crossing. |
| Runtime mutation (`class_addMethod`, `method_setImplementation`, `class_replaceMethod`, swizzling via `method_exchangeImplementations`, `objc_registerClassPair`) | **MVP boundary:** `class_addMethod`/`method_setImplementation` implemented against translator tables (precedence insert + generation bump); swizzle helpers likewise operate on snapshot entries. `objc_registerClassPair` with guest code: allocates a *guest-runtime* class entry (not a host pair) only if the fixture corpus needs it — otherwise loud unsupported naming the selector. Unimplemented mutation entry points fail with class+selector diagnostics, never half-apply (cf. 08 §2.3 for the D-route mirror rules). |
| Forwarding (`forwardInvocation:`, `respondsToSelector:` fallback chains, `objc_msgForward`) | **Out of MVP.** Unrecognized selector (§3.4) is a loud fatal naming class + selector text, feeding a stub-coverage log (agents/17 §6.2). Silently returning nil (today's C behaviour for guest objects) is explicitly retired for emulation images — it converts missing methods into wrong control flow. |
| ARC `retain`/`release`/`autorelease`, associated objects, weak refs | Guest IMPs themselves when defined on guest classes (dispatched by §3.4) or host-bridged when inherited from a host superclass (§3.7 caveat). Translator-side guest-only lifetime bookkeeping (`agents/17` §6.2 item 3) is a sibling spec; A must not invent refcount semantics at the dispatch layer. |

### 3.7 Host crossing (the C half of A)

When the §3.4 walk reaches a host-resident superclass, or the
receiver's isa was host-resident from the start:

1. Canonicalise by text: `host_sel = sel_getUid(sel_text)` (11 §6.1
   guest-name branch; identical implementation to `sel_registerName`,
   11 §2.1). Cache `text → host SEL` translator-side.
2. Marshal through the existing signature-driven guest→host path
   (README: host `objc_msgSend` marshaling by type encoding already
   works for host classes), using the **host method's** type encoding
   obtained from the host runtime — the guest ro types string, if a
   guest override was passed over, does not describe the host IMP.
3. The receiver handed to the host IMP is the same pointer (identity-
   mapped process). Caveat recorded as risk (§7): host superclass IMPs
   touching ivars/`isa` of a guest-subclass instance assume a realized
   host `isa`; cases that break are diagnosed per-selector, and the
   fix (proxy receivers, route D) is out of MVP.

Host→guest direction (host AppKit calling a guest IMP) is **not** A's
problem: it is 08's trampolines + route D, and a guest IMP address
must never appear in host-readable metadata (08 §2.1 invariant).

## 4. Route B — host registration (only past the §2 gate)

When every §2 conjunct holds — the expected case is a future
same-arch, native-or-trampoline execution core, *not* TL today — the
procedure is 09 §4 verbatim, summarised so this spec needs no second
copy:

1. Verify arch/subtype, intact header page, `__objc_imageinfo`.
2. Apply fixups exactly once (classrefs bound here; registration
   never resurrects a missed bind, 09 §5).
3. One bulk `_objc_map_images(count, headers, slides)`,
   dependency-ordered, segments still writable, process quiesced
   (09 §4 rules 1–4). Resolve the symbol with both underscore
   spellings; absent → fail load loudly (09 §3).
4. Explicit per-image load phase (`+load` decision logged, 09 §4
   rule 5); map-all-then-load ordering.
5. Process-lifetime commitment: no unload of a registered image
   (09 §6 converse hazard — dangling IMPs in host method lists).

Route B and route A are **mutually exclusive per class** (§3.1): a
class realized by host `libobjc` has tagged `bits` and host-canonical
SELs; the A walker must refuse it (snapshot validation asserts the
plain-ro form, §3.2.2), and vice versa. Switching an image between
routes after entry is forbidden (11 §7).

## 5. Decision matrix

| Scenario | Route |
|---|---|
| TL today (arm64 guest / x86_64 host, interpreter), guest-defined class messaged | **A** (this spec §3); until A lands: loud reject (C) |
| Host classes only (`NSString` classrefs, MiniApp shape) | **C** bind-only suffices; A not engaged |
| Guest subclass of host class, method found on guest side | A walk, then §3.7 bridge if walk crosses to host superclass |
| Category on guest class | A attach (§3.6). Category on host class: deferred-loud under A; attach only under B (same-arch) or D (trampolined) |
| Host framework must call back into guest delegate IMP | **D** on top of A (or B same-arch): 08 trampolines; A alone never exposes guest IMPs to host dispatch |
| Same-arch host, native execution core adopted (future) | **B** permissible/preferred once §2 gate verified per OS; A retained for cross-arch |
| Swift-tagged class metadata | Reject/defer under both routes in MVP (07 §3.3, 09 §12.3) |
| arm64e guest, PAC canonicalised, same-arch host | B vetoed by G2 until RO-signing replicated; A after the §6 stride prerequisite |

## 6. Go / no-go for building A, and MVP scope

### 6.1 GO criteria (all required before A is switched on for an image)

1. **Corpus demand:** a fixture/binary messages a guest-defined class
   (C alone returns nil today — README). Host-only images never
   trigger A.
2. **Prerequisites landed:** (a) arm64e chain-stride verified — 07
   §6.2 flags `tl.c` multiplying fmt 9/12 `next` by 4 where the
   fixture shows stride 8; fix/verify with agent 06 before trusting
   arm64e metadata; (b) re-entrant nested guest execution
   (`tl_run_guest` status-returning core + TLS `Cpu*`, 08 §5) —
   dispatch must interpret IMPs nested inside any outer guest frame;
   (c) per-image mode flag implementing 11 §7 one-owner (emulation
   images skip host-canonical selref rewrite); (d) interception
   inventory per image: which msgSend-family symbols its GOT/stubs
   actually reference, resolved by name at load.
3. **Snapshot walker green** on the §8 fixtures, including the
   guest→host superclass termination and metaclass walk.

### 6.2 NO-GO / stay at C when

Any §6.1 prerequisite is missing, or the image's guest-runtime
surface exceeds §3.6 MVP (forwarding-dependent, Swift-tagged,
dynamic-class-heavy). NO-GO means: bind host classrefs as today and
reject the image at load with the specific unsupported feature named
(agents/17 §1.2 discipline) — never register (B) as a shortcut, and
never half-emulate by walking ro lists while host `objc_msgSend`
still touches the same objects.

### 6.3 Loud-failure rule

Every A failure path (unrecognized selector, unclassified SEL,
unsupported mutation/forwarding, host-class category) exits through
the loader's established unsupported-input diagnostic (`126`, image +
class + selector text + types where known; 11 §9 format). A bare host
crash inside `libobjc`, or a silent nil, is a spec violation — both
convert translator bugs into guest-visible wrong behaviour.
`TL_TRACE_OBJC=1` (proposed) logs snapshot counts per image
(classes/categories/protocols/`+load`s), cache hits/misses, and every
§3.7 crossing.

## 7. Risks and open questions

1. **Host-superclass IMPs on guest instances** (§3.7.3): `isa`-sensitive
   NSObject methods may misbehave on guest-allocated subclass objects.
   Mitigation is per-selector diagnosis; structural fix is route D
   proxies. Measure on the corpus, do not pre-build D.
2. **Runtime mutation completeness:** real frameworks swizzle and add
   methods at load. MVP covers the §3.6 list; each addition extends
   fixtures first. `method_getImplementation` returning IMPs to guest
   code yields the *guest* IMP (snapshot original), never a trampoline
   address — the 08 §2.3 mirror rule for route D.
3. **Contamination guard:** if any path ever hands a guest class to
   host `objc_msgSend`/`class_*` realization APIs, `bits` becomes
   tagged and the snapshot is stale-wrong. §3.2.2 validation at
   snapshot time plus a dispatch-time assert (`bits` still plain-ro
   masked form; failure = loud fatal naming the class) is the tripwire.
4. **Ivar layout divergence** for arm64-only alignments (NEON,
   `long double`) if host realize ever recomputed offsets — avoided
   by A (linker offsets stand, 07 §3.1/§7.5); revisit if B is ever
   adopted for such classes.
5. **Exceptions/blocks crossing dispatch:** a guest IMP throwing via
   emulated `objc_exception_throw`, or a block `invoke` used as IMP,
   is out of MVP (§3.6); both get the loud path. Block-IMP objects
   (`_NSConcreteStackBlock` isa outside guest reservation) classify
   as host-resident and would mis-bridge — name this in the §3.7
   diagnostic when the sel/type looks block-shaped.
6. **Duplicate classes / flat namespaces:** two guest images defining
   the same class collide in fixups before either route sees them
   (09 §12.4); A detects duplicate snapshot names at load and logs —
   it cannot unhappen a wrong bind.
7. **arm64e:** beyond the stride prerequisite (§6.1.2a), A on arm64e
   needs auth slots canonicalised (07 §6.2) — the same canonicalisation
   that vetoes B via G2. One mechanism, opposite verdicts per route.

## 8. Verification

Fixtures reuse the 07 doc's builds (`-target arm64-apple-macosx13.0`,
arm64e and `-Wl,-no_fixup_chains` classic variants; Base07/Child07 +
`NSString` category + P07 protocol):

1. **Guest→guest dispatch:** instance method, synthesised accessor,
   and class method (metaclass walk) on Base07/Child07 resolve by
   selref SEL; malloc-duplicated selector *text* (new allocation,
   same bytes) also resolves — proving text comparison, where the
   host-runtime equivalent aborts (07 §7.2).
2. **Boundary walk:** Child07 method inherited from guest Base07;
   `NSObject` method (e.g. `description` chain) crosses to host via
   §3.7 and returns a host result; `isKindOfClass:` answers correctly
   in both directions tested.
3. **Super:** `objc_msgSendSuper` from Child07 into guest Base07 and
   into host NSObject both land correctly, receiver preserved.
4. **Categories:** same-image merged category dispatches (no catlist);
   external category on the guest class dispatches and wins over the
   class's own same-selector method; external category on `NSString`
   defers loudly and host `NSString` behaviour is unchanged.
5. **Protocols/`+load`:** `conformsToProtocol:P07` true via guest
   walk; a `+load` side-effect flag set exactly once, after which a
   second message still works; mapped-but-load-skipped control logs
   the decision (09 §11.3 analog).
6. **Name lookup:** guest `objc_getClass("Base07")` non-nil via guest
   table; unknown name nil; host `NSString` lookup still resolves via
   binding path.
7. **Mutation:** `class_addMethod` then dispatch finds the new method;
   swizzle via `method_exchangeImplementations` swaps behaviour;
   cache generation invalidation proven by dispatch-before/after a
   category attach with no stale IMP.
8. **Nil & garbage:** nil receiver returns zero for every variant;
   fabricated SEL bits exit 126 naming the API — host process does not
   crash inside `libobjc`.
9. **Negative/gate controls:** (a) cross-arch image forced down route
   B in a child process fails the §2 gate check (arch conjunct) before
   any `_objc_map_images` call — documents the veto; (b) Swift-tagged
   fixture rejected at snapshot; (c) host-only MiniApp fixture and
   `make test` C fixtures unchanged under mode C.
10. **Concurrency smoke:** two guest threads messaging the same guest
    class concurrently with a category attach — no torn cache entries
    (generation check), no lock held across IMP interpretation.

Acceptance: fixtures 1–10 pass on plain-arm64 and classic-fixup
images; arm64e variants pass once §6.1.2a closes. No path exists that
calls host `objc_msgSend` with a guest receiver, or host realization
APIs with a guest class, without a §3.7 crossing or §2 gate.

## 9. Interfaces assumed & decision record

Assumed from siblings: fixups exactly once before snapshot (06);
host-call marshaling + signature trampolines for §3.7 crossings (07
host-call machinery, README); nested-execution refactor (08 §5);
selref host-canonical mode + `host_sel_set` classification helpers
for mode-C images (11 §4/§6); IMP trampolines if D is ever built
(08); PAC canonicalisation policy (agent 15). Open: guest `set`
forwarding semantics, ARC/weak ownership (§3.6), Swift (§7) — each
routed to its sibling spec, none silently absorbed here.

```text
Date / decision-maker:
Host arch / guest arch: ______ / ______   §2 gate conjuncts G1..G5: ______
Route chosen for target corpus (A / B / C-only / A+D): __________
§6.1 prerequisites (stride verified / nested run / mode flag / intercept
inventory): __________   Fixture suite §8 green on: plain / arm64e / classic
Corpus features deferred loud (§3.6): __________
Revisit trigger (arch change, native core, trampolines land): __________
```

**Summary of the rule:** bind host classes always (C); never register
guest classes into a host runtime of a different arch or an
interpreter-owned execution core (B's gate, §2); realize guest
classes exactly once, in translator tables, by snapshot, and dispatch
by walking those tables by selector **text** (§3) — with host
registration reserved for a future same-arch native world where it
stops being a category error.
