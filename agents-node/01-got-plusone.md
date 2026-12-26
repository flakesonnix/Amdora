# 01 — GOT slot branches to `host+1` (`0x7ff8025b22c7`) during a dep initializer

Symptom: guest executes the canonical stub sequence

```asm
ldr  x16, [x16, #0x1e0]
br   x16
```

and `x16` becomes `0x7ff8025b22c7`, i.e. a plausible real target
`0x7ff8025b22c6` plus 1. `…2c7` is not instruction-aligned for AArch64
(4-byte) and is not an exact host-import pointer, so tl's host-call
dispatch (exact match in `import_name_for_pc`, `src/tl.c:154-161`) cannot
recognise it either. The `+1` is the fingerprint to explain: something
added exactly 1 to an otherwise-correct pointer, or picked a symbol
whose address happens to be 1 byte past the intended one.

Code references are to `src/tl.c` in this repo unless stated otherwise.

## Hypotheses, ranked

### 1. Chained-bind addend of 1 applied to a correct host symbol (decode, pre-added import addend, or double-apply)

Why first: this is the only mechanism in tl that manufactures
`correct_host_sym + 1` with every other bit unchanged — matching the
observation byte-for-byte. Any wrong-symbol story (below) has to explain
why the wrong address is *exactly* one byte away.

Places a `+1` can be introduced, in `apply_chained` (`tl.c:375-437`):

- Pointer addend, format 6 (`DYLD_CHAINED_PTR_64_OFFSET`, same bind
  layout as format 2): `ad = (raw >> 24) & 0xFF`
  (unsigned 8-bit, `tl.c:411`), then `val = import_vals[ord] + ad`.
- Pointer addend, format 12 (`DYLD_CHAINED_PTR_ARM64E_USERLAND24`):
  `ad = sext((raw >> 32) & 0x7FFFF, 19)` for unauth binds
  (`tl.c:418-421`), `val = import_vals[ord] + ad`. Auth binds correctly
  get `ad = 0` (their bits 32..50 are diversity/key, not an addend).
- Import addend from the chained-imports table, pre-added once at
  `tl.c:387-390`: formats 2/3 (`dyld_chained_import_addend{,64}`) store
  an `addend` that tl folds into `import_vals[i] = resolve_symbol(name) + iadd`
  before the pointer addend above is added on top. dyld semantics do sum
  both — but if the linker encoded the same `+1` in both places, or one
  place says `1` where dyld would not apply it, the sum is `+1`/`+2`.
- Double-apply after chained fixups: `apply_image_binds` (`tl.c:2032-2043`)
  runs chained fixups, then *unconditionally* also runs the classic
  rebase/bind/weak/lazy streams if their sizes are non-zero. A classic
  `DO_BIND` overwriting the same slot writes
  `resolve_symbol(sym) + addend` (`tl.c:347-350`), where the classic
  addend state (`tl.c:333,344`) is set by `SET_ADDEND_SLEB` and never
  reset per symbol/record. A stale addend of 1 from an earlier record
  would corrupt every later bind in that stream.

Honest caveat from reading the code against the SDK header
`mach-o/fixup-chains.h`: the format 6 decode (ordinal:24, addend:8 at
bit 24, next:12 at bit 51, bind at bit 63) and the format 12 decode
(ordinal:24, addend:19 at bit 32, next:11 at bit 51, bind/auth at
62/63) in `tl.c:409-421` both match the documented bitfields, and
`sext` (`tl.c:50`) is correct. So a pure *shift/mask* decode bug is
unlikely — if this hypothesis holds, it is most likely *data* (the raw
addend or import addend really is 1) or *double-application*, not wrong
bit positions. A wrong-format/ordinal misdecode would also usually give
a wildly wrong symbol, not `+1`.

Killer test: dump the raw qword from the file (see Method, step 4) and
print, for this slot: pointer format, raw value, decoded ordinal,
pointer addend, import addend, resolved address. If
`resolved + import_addend + pointer_addend == 0x7ff8025b22c7` with
`resolved == 0x7ff8025b22c6`, this hypothesis is confirmed and the
non-zero term names the exact sub-case. If all addend fields are 0,
this hypothesis is dead.

### 2. Wrong symbol wins — first-wins resolution across deps

Why second: the flaw is real and systemic in tl, even if it fits the
`+1` less tightly than #1.

- `resolve_symbol` (`tl.c:123-153`) ignores the binding library
  ordinal entirely: chained imports use only `name_offset`
  (`tl.c:386-390`, the `lib` field is never read) and the classic
  ordinal opcodes are no-ops (`tl.c:339-342`). Resolution is by bare
  name, stripping one leading `_` (`tl.c:125`).
- Guest exports are tried before host `dlsym` (`tl.c:127-133`), and
  `guest_sym_lookup` (`tl.c:111-114`) is a linear first-match scan over
  `g_guest_syms`; `guest_sym_add` (`tl.c:115-121`) explicitly does no
  dedup ("lookup is first-match, dyld load order"). Every dep's exports
  trie is registered in queue order during `dep_phase1` (`tl.c:2087`,
  `2187-2193`), so the earliest dep exporting `_foo` wins for all later
  deps that import `_foo` from a different library.
- Both caches are global and survive image snapshots: `LoaderSnap`
  (`tl.c:2044-2079`) saves per-image loader state but not
  `g_guest_syms`/`g_imports`, and `dep_phase2` (`tl.c:2106-2114`) binds
  deps through the same global caches the main image later uses. A name
  resolved (or guest-registered) for one dep is therefore frozen for
  every subsequent image.

Against `+1`: a wrong symbol normally lands at a completely different
address (different guest image or different host function), not one
byte past the right one. This needs a coincidence — e.g. the wrong
definer's symbol is a 1-byte object/alias immediately preceding the
intended function, or name-spelling conflation (`_`/`__` variants are
deliberately both registered, `tl.c:2017-2028`) picks a neighbouring
export. Possible, but it must be proven, not assumed.

Killer test: compare the *intended* name+library (Method, steps 3–4)
with what tl actually resolved (replay with `TL_TRACE_IMPORTS=1`;
guest resolutions log at `tl.c:130`, host at `tl.c:149`). Also
`dladdr(0x7ff8025b22c6)` / lldb `image lookup -a 0x7ff8025b22c6` to
name the base address, and enumerate every dep exporting that name
(`nm -gU` per dep). Intended name/lib ≠ resolved name/lib ⇒ confirmed.

### 3. Data-vs-function symbol collision (same name, different kind)

Why third: tl's lookup paths are type-blind, so this is a real hazard,
but it explains "branches into non-code", not "branches to +1".

- Exports-trie registration (`trie_walk`, `tl.c:1986-2013`) registers
  every terminal as a callable guest address and only special-cases
  the stub-and-resolver flag (`0x10`, `tl.c:1995`); it does not check
  which section a defined symbol lives in. (Related sub-bug worth
  checking while here: a re-export terminal `flags & 0x08` carries an
  ordinal + name, not an address — tl would register
  `image_actual + ordinal` as if it were a code address.)
- Host `dlsym` (`tl.c:136-144`) cannot distinguish a function from a
  data object either; a name that is a variable in the host library
  but a function in the intended guest dep (or vice versa — C++ static
  data vs accessor, weak/common symbols, `environ`-style variables)
  resolves silently to the data address.

Against `+1`: data objects are aligned (≥1 byte only for `char`/`bool`
globals), and the result would normally be an aligned data address
that faults on execution semantics — not an odd address one byte past
a function entry.

Killer test: symbol type of both the intended symbol and the
`…22c6` base: `nm` type letters (`T`/`t` = text, `D`/`d`/`B`/`b` =
data/bss) in the intended dep and in the host library `dladdr`
reports; for a guest-defined symbol, its nlist `n_sect` section name
(`__text` vs `__data`/`__bss`). Data kind on either side ⇒ confirmed
as at least a contributing cause.

### 4. The slot is not a function GOT entry at all — guest data pointer with a low-bit tag

Why last: it would explain oddness intrinsically, but it contradicts
the instruction pattern and the address range.

- `adrp x16, <got-page>; ldr x16, [x16, #0x1e0]; br x16` is the
  standard Mach-O stub sequence targeting `__DATA_CONST,__got`
  (next `0x1e0/8 = 60`th slot on that GOT page). If Method step 3 puts
  this slot in `__got`/`__la_symbol_ptr` with an undefined indirect
  symbol, this hypothesis is dead.
- arm64e tagged pointers (ObjC tagged-pointer values) live in the
  tagged-heap canonical range, not at a host text address like
  `0x7ff8025b22c6`; PAC/auth bits occupy the top of the pointer, not
  bit 0 (tl drops auth diversity/PAC at `tl.c:420,426` but never sets
  bit 0); AArch64 has no Thumb bit. A rebased guest *data* pointer
  would point into a guest mmap region — checkable with
  `in_regions(0x7ff8025b22c6)` / the region table. If `…22c6` is a
  known host function entry (Method, step 5), there is no tag to strip.

Residual value of this hypothesis: if step 3 instead places the slot
in `__data`/`__bss`/a callback table (not a GOT section), then the
`ldr/br` interpretation itself is wrong — e.g. tl mis-decoded a
jump-table or callback-pointer load as a stub, or the guest genuinely
branches through a stored function-pointer variable whose own bind is
then subject to hypotheses 1–3. The section lookup decides.

## Concrete method: identify the slot's symbol

### 1. Capture the slot address at the fault

Log, at the `br x16` (or at the first non-guest/non-host pc): the
pre-load `x16`, the loaded target, and `pc`/`lr`. The slot runtime
address is

```
slot_runtime = x16_before_load + 0x1e0
```

(`pc` should also fall inside the same dep's `__text`/`__stubs` —
a free sanity check on dep identity.)

### 2. Map runtime → dep image (base + slide)

During initializers the global `g_slide`/`g_image_actual` describe the
*main* image (dep state is restored from snapshots, `tl.c:2067-2079`),
so dep identity must come from per-dep values, not current globals:

- `TL_DEBUG_INITS=1` already logs each dep at map time:
  `DEBUG dep mapped actual=… slide=…` (`tl.c:2086`) plus install path
  (`tl.c:2181`). Pick the dep whose
  `[actual, actual + vm_span)` contains `slot_runtime`
  (vm_span = align_up(max_seg_end − min_seg_addr, 0x1000), per
  `map_guest`, `tl.c:458-467`).
- Equivalently, keep a small dep table (name → actual, slide,
  preferred base) recorded in `dep_phase1`; bare addresses are all
  `g_dep_inits` stores today (`tl.c:223`), which is why this step is
  currently manual.

Then:

```
slot_pref = slot_runtime − slide_dep        # preferred vmaddr in the dep
```

### 3. Preferred address → section → indirect symbol (the requested path)

Offline, per dep file `<dep>` (arm64 slice):

```
otool -Iv <dep>        # "Indirect symbols for (SEG,SECT) N entries"
otool -l  <dep>        # section headers: sectname/segname/addr/size/reserved1/reserved2/flags
```

or by hand / in tl:

1. Find the segment with `vmaddr ≤ slot_pref < vmaddr+vmsize`;
   `fileoff = slot_pref − vmaddr + seg.fileoff`.
2. Find the section with `addr ≤ slot_pref < addr + size` (in tl:
   `g_sections`, populated at `tl.c:269`). Record `sectname`,
   `flags & SECTION_TYPE`, `reserved1`, `reserved2`.
   Expected for a stub target: `__DATA_CONST,__got`
   (`S_NON_LAZY_SYMBOL_POINTERS`) or `__DATA,__la_symbol_ptr`
   (`S_LAZY_SYMBOL_POINTERS`), entry size 8. Note `__stubs`
   (`S_SYMBOL_STUBS`, `reserved2` = stub size, e.g. 12) is the
   *instruction* site, not the slot — do not apply the /8 formula there.
3. `slot_index     = (slot_pref − section.addr) / 8`
   `indirect_index = section.reserved1 + slot_index`
   (exactly the arithmetic `apply_indirect_fallback` uses,
   `tl.c:448-450`).
4. `sym_index = indirectsymtab[indirect_index]` — uint32 array at
   `LC_DYSYMTAB.indirectsymoff`, length `nindirectsyms`
   (`tl.c:282,441`).
5. `nlist = symtab->nlist[sym_index]` (`LC_SYMTAB`, `tl.c:281,493-495`);
   name = string table at `nstrx`. Decode `n_type` (`N_UNDF` import vs
   `N_SECT` defined, `N_EXT`) and `n_desc`: the library ordinal in
   `n_desc` is *which library this bind was supposed to resolve to* —
   the key datum for hypothesis 2.

`otool -Iv` prints steps 2–5 in one line
(`address  symbol-name` per indirect entry).

### 4. Chained-fixup cross-check (mandatory if the image uses chained fixups)

If the dep has `LC_DYLD_CHAINED_FIXUPS` (tl would have gone through
`apply_chained`), the slot's true provenance is its chained ordinal,
and the indirect table may be absent or vestigial in stripped images.
Use the *file* copy — live memory at the fault has already been
overwritten by tl:

1. `raw = *(uint64_t *)(slice + seg.fileoff + (slot_pref − seg.vmaddr))`
2. Segment's `pointer_format` from `dyld_chained_starts_in_image`
   (`tl.c:393-396`); walk the chain for the page containing
   `slot_pref` (stride from `next`, `tl.c:409-415`) until the chain
   address equals `slot_pref`.
3. Decode by format — 6: ordinal=`raw & 0xFFFFFF`,
   addend=`(raw>>24)&0xFF`, bind=bit63; 9: ordinal=`raw&0xFFFF`,
   addend=sext19 at bit32; 12: ordinal=`raw&0xFFFFFF`,
   addend=sext19 at bit32 (unauth only); auth from bit63 for
   formats 1/9/12.
4. `imports[ordinal]` in the chained-fixups header: name via
   `symbols_offset + name_offset`, plus library ordinal and (formats
   2/3) the import addend folded in at `tl.c:390`.
5. Independent oracle if available:
   `xcrun dyld_info -fixups <dep>` (or `otool -l` chained header)
   filtered to `slot_pref` — prints bind ordinal/name/addend without
   trusting tl's decoder.

Then predicted value =
`resolve(intended_name) + import_addend + pointer_addend`.
Compare term-by-term against `0x7ff8025b22c7`:
which term is `+1`, and does `resolve()` return `…22c6`?

### 5. Resolve-side cross-check

- Name `0x7ff8025b22c6`: `dladdr` in a probe program, or lldb
  `image lookup -a 0x7ff8025b22c6` against the host process. Confirms
  "host addr + 1" and names the base symbol (and its type, hyp. 3).
- Replay the failing run with `TL_TRACE_IMPORTS=1`: the bind of the
  intended name logs `import _foo -> host 0x…` (`tl.c:149`) or
  `-> guest 0x…` (`tl.c:130`). Mismatch with step 3/4's intended
  name+library ⇒ hypothesis 2.
- Enumerate collisions: `nm -gU <each dep>` for the intended name;
  >1 defining dep, or a definition whose load-order position precedes
  the intended library's ⇒ first-wins confirmed (`tl.c:111-121`).

### 6. Minimal tl instrumentation to make this one-shot next time

In `apply_chained`, per bind write to a GOT-class section, and
analogously in the `DO_BIND*` cases of `apply_bind_stream`:

```
CHAINED img=<dep> slot_pref=%#llx fmt=%u raw=%#llx ord=%u name=%s lib=%u
        import_addend=%jd ptr_addend=%jd resolved=%#llx auth=%d val=%#llx
```

Plus the dep-range line in `dep_phase1` (step 2) and a fault line
(`pc`, pre-load `x16`, target, loaded slot address). With those three
lines, steps 1–5 collapse into reading one log.

## Decision tree

```
slot section (step 3)?
├─ not __got/__la_symbol_ptr/__nl_symbol_ptr
│    → hyp. 4: re-examine the instruction sequence / callback-table theory
└─ GOT-class section
     ├─ chained raw addends (step 4): import_addend or ptr_addend == 1
     │    → hyp. 1 (data or double-count; decode verified against SDK)
     ├─ all addends 0, but tl wrote host+1
     │    → hyp. 1 sub-case: double-apply (classic stream overwriting
     │      chained result, stale SET_ADDEND_SLEB state, tl.c:2035-2039/333)
     ├─ intended name/lib (steps 3–4) ≠ name/lib tl resolved (step 5)
     │    → hyp. 2: first-wins across deps (lib ordinal ignored,
     │      global caches, tl.c:111-153)
     └─ names match, addends 0, resolved symbol is data (nm type D/B,
        or guest def in __data/__bss)
          → hyp. 3: data-vs-function collision
     (hyp. 4 only survives if …22c6 is NOT a host text symbol start
      and slot_pref is not in a GOT section)
```
