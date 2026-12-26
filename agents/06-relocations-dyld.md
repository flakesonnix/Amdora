# 06 — Relocations & dyld fixups (`LC_DYLD_INFO`, bind/rebase opcodes, chained fixups)

| | |
|---|---|
| Agent | 06/20 — Relocations / dyld |
| Owns | Decoding + applying rebase/bind fixups for a mapped Mach-O image; resolving imported symbols against the **flat host namespace via `dlsym`** |
| Inputs (from loader agent) | 64-bit Mach-O file bytes; segments mapped at `load_base` (writable during fixup phase); `preferred_base`; segment table **in `LC_SEGMENT` load-command order, including a `__PAGEZERO` placeholder at index 0 if present** (all `segIndex` values count it) |
| Inputs (from library agent) | Host `dlsym` scopes: `RTLD_DEFAULT` plus any `dlopen` handles opened for `LC_LOAD_*_DYLIB`s; own-image export lookup (export trie) for self-binds |
| Output | Image with all fixups applied in place, exactly once; counts + unresolved-weak list for diagnostics. No entry-point execution (loader/entry agent) |

**Decision in one paragraph:** MVP supports (a) the full classic
`LC_DYLD_INFO(_ONLY)` rebase + bind opcode streams (`BIND_TYPE_POINTER` only),
with regular, weak, and lazy binds all resolved **eagerly at load**, and
(b) `LC_DYLD_CHAINED_FIXUPS` for the userland pointer formats a modern macOS
binary actually uses (`PTR_64`, `PTR_64_OFFSET`, unauthenticated
`ARM64E`/`ARM64E_USERLAND`/`ARM64E_USERLAND24`). Everything is decoded into one
validated fixup list and all symbols are resolved **before any byte is
written**, so a fatal unresolved symbol aborts the load atomically. Library
ordinals are ignored for scoping: every non-self import is looked up flat in
the host process (`dlsym(RTLD_DEFAULT, …)` first, then explicit handles).
Threaded binds, text binds/rebases, authenticated chained entries, and
kernel/cache/firmware/32-bit chained formats are **hard errors in MVP, never
silently skipped** — see §11.

Constants below are from the macOS SDK `mach-o/loader.h` / `mach-o/fixup-chains.h`,
cross-checked against dyld's own `mach_o/BindOpcodes.cpp`,
`mach_o/RebaseOpcodes.cpp`, and `mach_o/ChainedFixups.cpp`.

---

## 1. Where fixup information lives

| Load command | Value | Payload | MVP use |
|---|---|---|---|
| `LC_DYLD_INFO` | `0x22` | `dyld_info_command` | classic streams (prefer `LC_DYLD_INFO_ONLY` if both ever appear) |
| `LC_DYLD_INFO_ONLY` | `0x22 \| LC_REQ_DYLD` (`0x80000022`) | `dyld_info_command` | classic streams |
| `LC_DYLD_CHAINED_FIXUPS` | `0x34 \| LC_REQ_DYLD` (`0x80000034`) | `linkedit_data_command` → `dyld_chained_fixups_header` | modern binaries; **replaces** the classic streams |
| `LC_DYLD_EXPORTS_TRIE` | `0x33 \| LC_REQ_DYLD` (`0x80000033`) | `linkedit_data_command` → export trie | only via the self-export lookup hook (§8) |

`dyld_info_command` fields (all `uint32_t` file offsets/sizes into the file,
normally inside `__LINKEDIT`): `rebase_off/size`, `bind_off/size`,
`weak_bind_off/size`, `lazy_bind_off/size`, `export_off/size`. A zero size
means "stream absent". MVP rules:

- If `LC_DYLD_CHAINED_FIXUPS` is present → use chained fixups. The
  `dyld_info` rebase/bind/weak/lazy sizes **must** be zero/absent; if both
  describe fixups, fail with an "ambiguous fixup source" error rather than
  guess (real modern binaries never do this).
- If neither is present (object file, or pre-10.6 binary with classic
  section relocations): MVP fails if the image would need rebasing
  (`slide != 0`) or has external symbols. Classic section `relocation_info`
  entries (`LC_SEGMENT` `nreloc`) are **deferred** (§11).
- Assumption: **64-bit guest on 64-bit host**, pointer size 8 everywhere.
  A 32-bit Mach-O is rejected up front instead of being half-applied.

## 2. Classic stream decoding rules (`LC_DYLD_INFO`)

Rebase and bind information are byte streams. Each byte is
`opcode (high nibble, mask 0xF0) | immediate (low nibble, mask 0x0F)`, followed
by zero or more operands. Streams are a compressed encoding of a table of
tuples — state changes only when an opcode says so:

- Rebase tuple: `<segIndex, segOffset, type>`
- Bind tuple: `<segIndex, segOffset, type, libOrdinal, symbolName, weakImport, addend>`

Operands:

- **ULEB128** — unsigned LEB128. Reader rejects: running past stream end,
  >10 bytes (64-bit), overflow. Checked `uint64_t` arithmetic everywhere;
  wrapped `segOffset`/`count` is a malformed-stream error, not a write.
- **SLEB128** — signed LEB128 (addends), sign-extended.
- **Symbol name** — NUL-terminated bytes immediately after
  `SET_SYMBOL_TRAILING_FLAGS_IMM`; must terminate inside the stream.
  Copy it out before resolving (resolver cache keys must not point into the
  file buffer).

Conceptually: decode the whole stream into fixup records first (§9), validate
each location against the segment table (`segIndex < nSegments`,
`segOffset + accessSize <= mappedLength(segment)`), resolve symbols, then
apply. Never write while decoding — besides atomic failure, this is what
makes chained fixups safe (§7.4).

## 3. Rebase opcodes

Types: `REBASE_TYPE_POINTER = 1`, `REBASE_TYPE_TEXT_ABSOLUTE32 = 2`,
`REBASE_TYPE_TEXT_PCREL32 = 3`.

| Opcode | Name | Operand | Effect |
|---|---|---|---|
| `0x00` | `DONE` | — | end of stream (≤15 trailing padding bytes tolerated, matching dyld) |
| `0x10` | `SET_TYPE_IMM` | imm = type | set current type |
| `0x20` | `SET_SEGMENT_AND_OFFSET_ULEB` | imm = segIndex, then ULEB | set segIndex + segOffset |
| `0x30` | `ADD_ADDR_ULEB` | ULEB | `segOffset += uleb` |
| `0x40` | `ADD_ADDR_IMM_SCALED` | imm | `segOffset += imm * pointerSize` |
| `0x50` | `DO_REBASE_IMM_TIMES` | imm = count | rebase at segOffset, advance `pointerSize` per item, `imm` times |
| `0x60` | `DO_REBASE_ULEB_TIMES` | ULEB count | as above, count from ULEB |
| `0x70` | `DO_REBASE_ADD_ADDR_ULEB` | ULEB skip | rebase once, then `segOffset += skip + pointerSize` |
| `0x80` | `DO_REBASE_ULEB_TIMES_SKIPPING_ULEB` | ULEB count, ULEB skip | rebase `count` times, `segOffset += skip + pointerSize` after each |

Semantics (MVP: type must be `POINTER`; types 2/3 → error, §11):

```text
slide  = load_base - preferred_base          (unsigned wrap arithmetic)
value  = *(uint64_t*)loc + slide             // stored preferred-base pointer
*(uint64_t*)loc = value
```

If `slide == 0`, rebase writes are no-ops and may be skipped (still decode
for validation). Note the stored slot holds a plain preferred-base pointer
for classic rebases — unlike chained fixups, where the slot holds packed
chain bits and must be decoded field-by-field (§7.5).

## 4. Bind opcodes

Types: `BIND_TYPE_POINTER = 1`, `TEXT_ABSOLUTE32 = 2`, `TEXT_PCREL32 = 3`
(MVP: `POINTER` only).

Special library ordinals: `SELF = 0`, `MAIN_EXECUTABLE = -1`,
`FLAT_LOOKUP = -2`, `WEAK_LOOKUP = -3`. Symbol flags (immediate of
`SET_SYMBOL_TRAILING_FLAGS_IMM`): `WEAK_IMPORT = 0x1`,
`NON_WEAK_DEFINITION = 0x8` (record/ignore in MVP; it flags strong
definitions seen during weak-definition coalescing, which we don't do).

| Opcode | Name | Operand | Effect |
|---|---|---|---|
| `0x00` | `DONE` | — | end (regular/weak) or end-of-record (lazy, §5) |
| `0x10` | `SET_DYLIB_ORDINAL_IMM` | imm | `libOrdinal = imm` (0–15) |
| `0x20` | `SET_DYLIB_ORDINAL_ULEB` | ULEB | `libOrdinal = uleb` |
| `0x30` | `SET_DYLIB_SPECIAL_IMM` | imm | imm 0 → ordinal 0; else ordinal = `(int8_t)(0xF0 \| imm)` — sign-extended nibble, so `0xF→-1`, `0xE→-2`, `0xD→-3` |
| `0x40` | `SET_SYMBOL_TRAILING_FLAGS_IMM` | imm = flags, then NUL-terminated name | set symbol + weakImport |
| `0x50` | `SET_TYPE_IMM` | imm | set current type |
| `0x60` | `SET_ADDEND_SLEB` | SLEB | `addend = sleb` |
| `0x70` | `SET_SEGMENT_AND_OFFSET_ULEB` | imm = segIndex, ULEB offset | set location |
| `0x80` | `ADD_ADDR_ULEB` | ULEB | `segOffset += uleb` |
| `0x90` | `DO_BIND` | — | bind at segOffset; `segOffset += pointerSize` |
| `0xA0` | `DO_BIND_ADD_ADDR_ULEB` | ULEB | bind; `segOffset += uleb + pointerSize` |
| `0xB0` | `DO_BIND_ADD_ADDR_IMM_SCALED` | imm | bind; `segOffset += imm*pointerSize + pointerSize` |
| `0xC0` | `DO_BIND_ULEB_TIMES_SKIPPING_ULEB` | ULEB count, ULEB skip | bind `count` times; `segOffset += skip + pointerSize` after each |
| `0xD0` | `THREADED` | imm = subopcode | legacy arm64e scheme — §6 |

Bind application (type `POINTER`):

```text
value = resolved_address(symbol) + addend     // checked, unsigned wrap
*(uint64_t*)loc = value
```

Validation before any `DO_BIND*` is honoured: segment set, symbol set,
ordinal set (weak stream excepted, §5), type known. Initial state per stream:
`type = 0` (must be set before binding; lazy streams implicitly start at
`POINTER`), `addend = 0`, `weakImport = false`, `libOrdinal = 0/self` until set.

Ordinals are decoded faithfully and passed to the resolver for diagnostics
and self/weak-lookup handling (§8), but **do not scope the lookup** in MVP:
ordinal ≥ 1, `-1`, and `-2` all do the same flat host lookup. (Record the
raw ordinal on each fixup so a future two-level implementation doesn't need
a re-decode.)

## 5. Regular vs weak vs lazy bind streams

Same opcode machine, different streams, termination, and failure rules:

| | Regular (`bind_off`) | Weak (`weak_bind_off`) | Lazy (`lazy_bind_off`) |
|---|---|---|---|
| `DONE` | terminates stream | terminates stream | terminates **one record**; more records may follow. Reset per record: `type=POINTER`, `addend=0`, `weakImport=false`; require segment+symbol set before binding. |
| Implicit ordinal | none (must be set) | `-3` (`WEAK_LOOKUP`) for every bind — opcode may still set it | none (must be set per record) |
| Sorted by symbol? | no | yes (dyld uses this for weak-definition coalescing) | no |
| Missing symbol | **fatal** (unless `weakImport` flag bit set on that bind → write 0) | write 0, continue | MVP: eager, so fatal like regular (see below) |
| MVP timing | at load | at load | **eagerly at load** (deviation, below) |

**Weak binds in MVP.** Real dyld uses the weak stream to coalesce weak
definitions (C++ inline functions/statics) so all images share one copy, and
to rebind slots a regular bind already filled. Flat host binding has no
per-image definitions to coalesce, so MVP treats a weak bind as "same flat
lookup, missing → 0". One hazard: a weak bind may target a slot a regular
bind already resolved — a weak miss writing 0 would clobber a good pointer.
MVP rule: when the same location appears in both streams, the regular bind
wins; a weak fixup writes 0 only if no regular bind wrote that location.
(The unified fixup-list design in §9 gives this for free: dedupe by location
with regular > weak priority. Two fixups of different kinds — or two regular
binds — at one location is a malformed-image error.)

**Lazy binds in MVP: eager.** Real dyld defers lazy binds: `__la_symbol_ptr`
slots start pointing at stub helpers, and the first call resolves via the
offset the helper pushes. MVP instead resolves every lazy bind at load and
writes the real address into the slot; the helper path is simply never taken
for pointer binds through `__la_symbol_ptr`, and stubs jump straight to the
real function. Trade-offs, accepted for MVP: a missing non-weak lazy symbol
fails the load instead of failing at first call; a missing weak lazy symbol
writes 0 and calling it crashes (same as real dyld behaviour for an
unresolved weak lazy symbol). A true lazy-binder hook is deferred (§11) and
belongs with the stub/entry agent, not here.

## 6. Threaded binds (`BIND_OPCODE_THREADED`, `0xD0`) — legacy, deferred

Pre-chained-fixups arm64e scheme: `DO_BIND`s before an
`APPLY` populate a bind-ordinal table (subopcode 0,
`SET_BIND_ORDINAL_TABLE_SIZE_ULEB`, takes a ULEB table size), then subopcode 1
(`APPLY`) walks pointers threaded through the image data, looking each up in
that table. The threaded pointer encoding is arm64e-specific.

Current dyld rejects these outright ("old arm64e bind opcodes not supported")
in favour of chained fixups; `otool` can still display them. MVP:

- Parse `0xD0`/imm 0 (consume the ULEB, remember the declared size).
- `0xD0`/imm 1 (`APPLY`) → **load error** naming the threaded scheme.
  Do *not* approximate by applying the preceding `DO_BIND`s as ordinary
  binds: in a threaded stream most real binds exist only as threaded data,
  so the result would be silently wrong pointers. Unknown threaded
  subopcodes likewise error.

## 7. Chained fixups (`LC_DYLD_CHAINED_FIXUPS`)

Modern macOS binaries (recent SDKs / deployment targets) carry fixups as
**in-place pointer chains** instead of opcode streams: each fixup slot packs
`{target/ordinal, addend, next, bind/auth bits}` in the pointer itself, and
slots on a page are linked by `next` offsets. There is no separate rebase/
bind stream — one walk produces both kinds. On stock macOS dyld may hand the
starts table to the kernel for page-in linking; our loader has already
mapped the bytes, so we walk every chain eagerly before entry (§9).

### 7.1 Payload layout

`linkedit_data_command.dataoff/datasize` points at `dyld_chained_fixups_header`:

```c
struct dyld_chained_fixups_header {   // version must be 0
    uint32_t fixups_version;          // 0 in MVP; other → error
    uint32_t starts_offset;           // → dyld_chained_starts_in_image
    uint32_t imports_offset;          // → imports table
    uint32_t symbols_offset;          // → NUL-terminated symbol-name pool
    uint32_t imports_count;
    uint32_t imports_format;          // 1, 2, or 3 below; other → error
    uint32_t symbols_format;          // 0 = uncompressed; 1 = zlib → MVP error
};
```

Imports table entry `i` (0-based) is what bind ordinal `i+1` refers to.
Ordinal 0 is invalid in a chained bind (it is *not* "self" here).

| `imports_format` | Entry | Extra vs. previous |
|---|---|---|
| `DYLD_CHAINED_IMPORT` (1) | `lib_ordinal:8, weak_import:1, name_offset:23` (uint32) | addend 0 |
| `DYLD_CHAINED_IMPORT_ADDEND` (2) | same, then `int32_t addend` | per-import addend |
| `DYLD_CHAINED_IMPORT_ADDEND64` (3) | `lib_ordinal:16, weak_import:1, reserved:15, name_offset:32` (uint64), then `uint64_t addend` | 64-bit addend |

`lib_ordinal` decoding: for formats 1–2, values `> 0xF0` are negative
specials (`(int8_t)value`: `0xFF→-1` main, `0xFE→-2` flat, `0xFD→-3` weak
lookup); format 3 uses `> 0xFFF0` → `(int16_t)value`. Ordinals otherwise
decode as-is and are ignored for scoping (flat lookup, §8) — except that
self/weak-lookup ordinals trigger the own-export check. `name_offset` is an
offset into the symbols pool; it must land inside the payload on a
NUL-terminated string.

Effective bind addend = **chained-entry addend + import-table addend**
(both; entry addend is 0 for authenticated binds, which have no addend field).

### 7.2 Starts tables

At `starts_offset`: `dyld_chained_starts_in_image { uint32_t seg_count;
uint32_t seg_info_offset[] }` — offsets relative to the starts struct,
0 = segment has no fixups. `seg_count` may be ≤ number of segments (missing
trailing segments have no fixups); index basis is the same `LC_SEGMENT`
order as classic `segIndex`.

Per segment, `dyld_chained_starts_in_segment`:

```c
uint32_t size;
uint16_t page_size;        // 0x1000 or 0x4000 — used for page arithmetic as given
uint16_t pointer_format;   // §7.3
uint64_t segment_offset;   // offset of this segment from the image base
uint32_t max_valid_pointer;
uint16_t page_count;
uint16_t page_start[];     // per page: offset of first chain entry in that page
```

`page_start` sentinels: `0xFFFF` (`DYLD_CHAINED_PTR_START_NONE`) = no fixups
on that page, skip. `0x8000` (`..._START_MULTI`) = multiple chain starts on
the page (index into the tail of `page_start[]`) — a **32-bit-only** feature;
MVP (64-bit) rejects it if seen. Page `p`'s bytes start at
`load_base + segment_offset + p*page_size`; cross-check `segment_offset`
against the mapped segment (`seg.vmaddr - preferred_base`) and fail loudly
on mismatch rather than writing into another segment.

### 7.3 Pointer formats

`pointer_format` is per-segment but in practice identical across an image;
MVP accepts a single format family per image and rejects mixed/unknown
formats instead of guessing. All MVP formats are 64-bit.

| # | Format | Stride | Binding? | Rebase target `T` | MVP |
|---|---|---|---|---|---|
| 1 | `DYLD_CHAINED_PTR_ARM64E` | 8 | yes | vmaddr | unauth entries only; auth → error |
| 2 | `DYLD_CHAINED_PTR_64` | 4 | yes | vmaddr | **support** |
| 3 | `DYLD_CHAINED_PTR_32` | 4 | yes | vmaddr (32-bit) | reject (32-bit guest) |
| 4 | `DYLD_CHAINED_PTR_32_CACHE` | 4 | no | cache offset | reject |
| 5 | `DYLD_CHAINED_PTR_32_FIRMWARE` | 4 | no | vmaddr | reject |
| 6 | `DYLD_CHAINED_PTR_64_OFFSET` | 4 | yes | image offset | **support** |
| 7 | `DYLD_CHAINED_PTR_ARM64E_KERNEL` | 4 | no | vm offset | reject (kernel) |
| 8 | `DYLD_CHAINED_PTR_64_KERNEL_CACHE` | 4 | no | cache target | reject |
| 9 | `DYLD_CHAINED_PTR_ARM64E_USERLAND` | 8 | yes | image offset | unauth only; auth → error |
| 10 | `DYLD_CHAINED_PTR_ARM64E_FIRMWARE` | 4 | no | vmaddr | reject |
| 11 | `DYLD_CHAINED_PTR_X86_64_KERNEL_CACHE` | 1 | no | cache target | reject |
| 12 | `DYLD_CHAINED_PTR_ARM64E_USERLAND24` | 8 | yes | image offset | unauth only; auth → error |
| 13 | `DYLD_CHAINED_PTR_ARM64E_SHARED_CACHE` | 8 | no | cache offset | reject |
| 14 | `DYLD_CHAINED_PTR_ARM64E_SEGMENTED` | 4 (32-bit entries) | **no bind form defined** | segIndex + segOffset | reject in MVP (see risk note §12) |

Rebase application per family (binds: §7.1 addends, then `resolved + addend`):

- vmaddr families (1, 2): `runtime = load_base + vmOffset`, where
  `vmOffset = (high8 << 56) | (target - preferred_base)` with `target` the
  stored field (dyld's parse; `high8` is the top byte of the pointer, 0 for
  ordinary userland images).
- image-offset families (6, 9, 12): `runtime = load_base + ((high8 << 56) | target)`.

### 7.4 Chain walk (and the one rule that matters)

```text
for each segment with starts:
  for each page p where page_start[p] != NONE:
    loc = pageBase(p) + page_start[p]
    while loc != null:
        entry = read64(loc)              // BEFORE overwriting anything
        nextLoc = entry.next == 0 ? null
                                  : loc + entry.next * stride
        record fixup(loc, decoded entry) // decode from `entry`, not from memory
        validate: nextLoc in same page, strictly increasing, stride-aligned
        loc = nextLoc
```

**Save `next` before writing the slot.** Applying a fixup overwrites the
packed chain bits with a plain runtime pointer; reading `next` afterwards
walks garbage. Decoding the entire chain into the fixup list before applying
anything (§9) makes this structurally impossible — keep it that way. Cap
iterations at `page_size / stride` per chain as a corruption guard.

### 7.5 Bit layouts of the MVP formats

Bitfields are LSB-first as in `fixup-chains.h`. `auth` entries are listed
because the walk must *recognise and reject* them, never strip-and-write.

**`DYLD_CHAINED_PTR_64` / `_64_OFFSET` (2, 6)** — stride 4:

| Kind | Layout (low → high) |
|---|---|
| rebase | `target:36, high8:8, reserved:7, next:12, bind=0` |
| bind | `ordinal:24, addend:8 (unsigned 0–255), reserved:19, next:12, bind=1` |

**`DYLD_CHAINED_PTR_ARM64E` / `_USERLAND` (1, 9)** — stride 8, `next:11`
multiplied by 8:

| Kind | Layout |
|---|---|
| unauth rebase | `target:43, high8:8, next:11, bind=0, auth=0` |
| unauth bind | `ordinal:16, zero:16, addend:19 (signed), next:11, bind=1, auth=0` |
| auth rebase | `target:32 (runtime offset), diversity:16, addrDiv:1, key:2, next:11, bind=0, auth=1` → **reject** |
| auth bind | `ordinal:16, zero:16, diversity:16, addrDiv:1, key:2, next:11, bind=1, auth=1` → **reject** |

Arm64e bind `addend:19` is a signed 19-bit field (sign-extend from bit 18;
±256K range). Don't copy dyld's internal `signExtendedAddend` reparsing —
it's compensating for their overlapping struct view.

**`DYLD_CHAINED_PTR_ARM64E_USERLAND24` (12)** — same as arm64e above except
unauth bind is `ordinal:24, zero:8, addend:19 (signed), next:11, bind=1,
auth=0`, and auth bind widens `ordinal` to 24 likewise (still reject auth).

**Authenticated entries — why reject instead of degrading:** an auth pointer
must be signed with the arm64e key (`key` 0=IA/1=IB/2=DA…), `diversity`, and
optional address diversity (`addrDiv`: diversity XORed with the slot address)
*for that exact location*. Writing the raw address with the auth bit cleared
produces a pointer the guest will re-authenticate on use and fault. MVP
therefore errors on `auth=1` (naming segment/page/offset). If the target
corpus turns out to be arm64e system binaries full of authenticated
`__const` pointers, promoting auth support (host `ptrauth` signing at apply
time) becomes a load-bearing decision for the lead agent — see §12.

## 8. Flat host binding (`dlsym` resolver)

MVP has **no two-level namespace**: library ordinal never scopes a lookup.
Every import resolves by name against the host process, tried in this order:

1. **Self-image exports** — only when the ordinal is `SELF (0)` or
   `WEAK_LOOKUP (-3)`: search the image's own export trie (hook owned by the
   exports/loader agent) and use `load_base + export_offset` if found.
   (Flat host lookup would usually miss private symbols; dyld semantics for
   self-binds is "this image first".) `STUB_AND_RESOLVER` exports are not
   special-cased in MVP.
2. **`dlsym(RTLD_DEFAULT, candidate)`**.
3. **`dlsym(handle, candidate)`** for each library handle the library agent
   opened, in `LC_LOAD_DYLIB` order.

Name candidates, tried in order, deduplicated: the Mach-O name **as-is**
(correct for a Mach-O host, whose `dlsym` also expects the leading `_`),
then the name with one leading `_` stripped (correct for an ELF host), then
— if the name contains `$` — the prefix before `$` (compatibility-suffixed
names like `foo$UNIX2003`). The host agent decides candidate policy; the
default above is safe on both host kinds because as-is is tried first.

Resolver contract:

```c
// Returns symbol address, or 0 if not found anywhere.
// weak => caller writes 0-weak-miss; non-weak miss is fatal at load (§5 table).
uintptr_t resolve_flat(const char* name, int raw_lib_ordinal, bool weak_import);
```

- Clear `dlerror()` before, check after; convert `void*` → `uintptr_t` via
  `memcpy` (POSIX-sanctioned, avoids function-pointer cast UB).
- Cache by exact Mach-O name for the process lifetime (hit and miss).
  Symbols don't move unless libraries are unloaded; MVP never unloads.
- Data and function symbols are indistinguishable via `dlsym` — same
  pointer-sized write handles both. Thread-local symbols are **not**
  supported by this path (nothing in a bind says "TLS" — deferred, §11).
- Weakness sources that make a miss write 0 instead of failing: bind flag
  `WEAK_IMPORT`, any bind in the weak stream, chained `weak_import` bit,
  ordinal `WEAK_LOOKUP`. Everything else missing = load-time failure with
  the symbol name and fixup location in the message.
- Apply the addend after resolution: `value = addr + addend` with overflow
  check. (For chained binds: entry addend + import addend, §7.1.)

## 9. Pipeline (decode → resolve → apply)

One pass over whichever source(s) the image carries, producing a single
fixup list, then one apply pass. Classic and chained fixups never mix in one
image (§1), but the list shape is common:

```c
struct Fixup {
    uintptr_t loc;            // runtime address of the slot
    enum { REBASE, BIND } kind;
    uint64_t target_vm_offset;         // REBASE: offset from preferred base
    const char* symbol;                // BIND: copied name
    int64_t addend;                    // BIND (entry + import, chained)
    bool weak;                         // BIND: any weakness source (§8)
    int lib_ordinal;                   // raw, for diagnostics/future scoping
    uint32_t source_offset;            // file offset of opcode / seg+page+off
};
```

Steps:

1. **Decode** classic streams and/or chained walks into `Fixup[]`.
   Locations are computed from segment mapping (`segmentBase + segOffset`)
   or chained `segment_offset` arithmetic — cross-check both agree.
2. **Validate** every location (in-bounds, pointer-aligned for `POINTER`
   fixups, no duplicate locations except regular-over-weak, §5).
3. **Resolve** every distinct bind symbol once via §8; collect *all* fatal
   misses and report them together, writing nothing.
4. **Apply** with segments temporarily writable (loader agent contract:
   mapping starts RW, or is re-protected RW for this phase — chained
   rebases legitimately target `__TEXT` const slots). Classic rebase:
   `+= slide`. Classic/chained bind: `= resolved + addend`. Chained rebase:
   decoded target per §7.3 (never `+= slide` on the packed bits).
5. **Finish**: flush icache (`__builtin___clear_cache`) over any executable
   range written (chained entries can live in `__TEXT`); loader re-protects
   segments to final permissions; mark image `fixups_applied` — applying
   twice would corrupt chained slots (their `next` bits are gone), so a
   second call is an error, not a no-op. Return stats: counts per stream/
   kind/format, weak-miss names.

Ordering note: rebases and binds address disjoint slots in any valid image,
so a single sorted-by-location apply is fine; no inter-stream ordering
constraints beyond the weak-priority rule in §5.

## 10. Malformed-input checklist

Treat the Mach-O as hostile. Reject (with stream offset in the message) on:

- Any `dataoff`/`*_off` + size outside the file (overflow-checked), or
  payload overlapping the next structure where the format forbids it.
- ULEB/SLEB unterminated or >10 bytes; symbol name not NUL-terminated in-stream.
- `segIndex >= nSegments`; `segOffset` (or chained page arithmetic) outside
  the segment's mapped length; misaligned `POINTER` slot.
- `DO_BIND*` before segment/symbol/ordinal is set; unknown opcode, unknown
  bind/rebase type, unknown threaded subopcode.
- Chained: `fixups_version != 0`; `symbols_format != 0`; unknown
  `imports_format`; `starts_offset`/`imports_offset`/`symbols_offset` out of
  payload; `seg_info_offset` or segment `size` overrunning the starts table;
  `page_size` not `0x1000`/`0x4000`; `page_start` beyond page size; `MULTI`
  start in a 64-bit image; `next` leaving the page or not increasing;
  bind ordinal `0` or `>= imports_count`; import `name_offset` outside the
  symbols pool or unterminated; mixed `pointer_format` across segments.
- Both chained and classic streams describing fixups (§1).

## 11. MVP scope — must support vs defer

**Must support**

- Classic rebase opcodes `0x00`–`0x80`, type `POINTER`.
- Classic bind opcodes `0x10`–`0xC0` (all `DO_BIND` forms), special-ordinal
  decoding, `WEAK_IMPORT` flag, SLEB addend.
- Regular + weak streams; lazy stream **eagerly resolved** (§5).
- Chained fixups: header/imports formats 1–3, starts walk incl.
  `START_NONE` pages; formats `PTR_64` (2), `PTR_64_OFFSET` (6), and
  unauthenticated entries of `ARM64E` (1) / `ARM64E_USERLAND` (9) /
  `ARM64E_USERLAND24` (12); embedded + import addends; `weak_import`.
- Flat `dlsym` resolution (§8) incl. self-export hook, name candidates,
  caching, weak-miss → 0, fatal-miss atomicity.
- Full §10 validation; decode-then-apply; icache flush; apply-once guard.

**Defer — explicit error, never silently skip**

- `BIND_OPCODE_THREADED` `APPLY` and any unknown threaded subopcode (§6).
- Bind/rebase types `TEXT_ABSOLUTE32` / `TEXT_PCREL32` (32-bit text fixups;
  essentially absent from 64-bit userland images).
- Authenticated chained entries (`auth=1`, any format) — §7.5.
- Chained formats 3, 4, 5, 7, 8, 10, 11, 13; format 14 `SEGMENTED` (§7.3);
  `MULTI` page starts; `symbols_format = 1` (zlib pool).
- 32-bit Mach-O; classic section relocations (`relocation_info` in sections,
  for object files / very old binaries).
- True lazy binding (stub-helper/dyld_stub_binder protocol) — stub agent.
- Two-level namespace / ordinal scoping, interposition, weak-definition
  coalescing across images, symbol versions, TLS imports,
  `STUB_AND_RESOLVER` export handling.
- Unloading / re-applying fixups.

## 12. Interfaces assumed & open risks

Assumed from sibling agents: segment table in load-command order **including
`__PAGEZERO`**; segments writable during the fixup phase and re-protected
after; `load_base`/`preferred_base` such that the whole image is one
contiguous mapping (chained `segment_offset` values are relative to it);
library agent's handle list and own-export lookup (§8); diagnostics format
for the errors above.

Open risks to check against the real target corpus before freezing MVP:

1. **Segmented format (14)** has no bind form in `fixup-chains.h` (rebases
   only), so images using it must get binds elsewhere — if fixtures built
   with the newest SDK on the target macOS actually emit format 14, this
   needs a dedicated investigation, not a guess. Inspect fixtures with
   `otool -l` (`LC_DYLD_CHAINED_FIXUPS` payload → `pointer_format`).
2. **Authenticated arm64e pointers** are common in system-binary `__const`
   data. If the corpus is arm64e-only, unauth-only MVP may reject most
   images; promoting host-side `ptrauth` signing is then required.
3. Pointer-format mix: verify fixtures really are formats 2/6 (x86_64/arm64)
   or 9/12 (arm64e userland); adjust §11 if the corpus disagrees.

## 13. Verification

- Synthetic unit streams: hand-encoded bytes exercising every opcode in §3/§4
  (incl. `DO_*_TIMES_SKIPPING`, special ordinals `0x30|0xF/E/D`, SLEB addends,
  lazy multi-record), asserting the decoded fixup list — locations, order,
  advances — before any apply.
- Chained fixtures: tiny hand-built payloads per MVP format (multi-page,
  `START_NONE` holes, `next=0` ends, weak imports, import addends), plus
  corruption cases from §10 (chain leaving page, ordinal OOB, auth entry).
- Real binaries: build a hello-world executable and a small dylib with the
  host clang in both modes (default, which on current SDKs emits chained
  fixups; and with chained fixups disabled for the classic streams). For
  each, dump the reference decode with `otool -dyld_info` (binds / weak
  binds / lazy binds / rebases / exports) and `nm -u`, and assert the MVP
  decoder's fixup list matches it location-for-location and symbol-for-symbol.
  Also record each fixture's chained `pointer_format` (and whether any
  `auth=1` entries or format 14 appear) to close the §12 risks.
- End-to-end (with loader/entry agents): mapped fixture runs; a fixture with
  one deliberately unresolvable regular import fails at load with that symbol
  named and no partial writes; a weak-import fixture loads with a 0 slot.
- Acceptance: decoder output matches `otool -dyld_info` on all fixtures;
  every §11 "defer" case errors by name instead of loading; no fixup is
  applied to memory outside the target segment in the corruption cases.
