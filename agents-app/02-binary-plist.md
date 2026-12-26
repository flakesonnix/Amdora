# Agent 02 (agents-app) — Binary plist (`bplist00`) parser: extract `CFBundleExecutable`

Status: **design only** (this document). Proposed implementation: a header-only,
allocation-free `TranslationLayer/src/bplist.h` in the same style as
`src/macho.h` (Agent 01) — no globals, no I/O, all returned pointers borrow the
caller's buffer, every file-supplied number bounds-checked before use.

Target: given the bytes of a binary `Info.plist` (`Contents/Info.plist` inside
an `.app`, or the equivalent for a framework/bundle), return the
`CFBundleExecutable` string so the loader can locate
`Contents/MacOS/<CFBundleExecutable>` and hand that file to the Mach-O parser.
No Foundation/CoreFoundation is available in the translator, and
`NSPropertyListSerialization` cannot be borrowed from the guest — the format
is small enough to parse directly. Full plist materialisation (nested
arrays/dicts, dates, data blobs, UID, reals) is a **non-goal**; only the root
dict → key → value-string path is walked.

Verified layout facts below against `plistlib` (`FMT_BINARY`) output and
`plutil -convert binary1` files; byte examples are from a generated plist.

---

## 1. Pipeline position

```
bundle dir ──► read Contents/Info.plist ──► tl_bplist_get_executable()
                                                │  trailer → offset table
                                                │  → root dict → key scan
                                                ▼
                              executable name (UTF-8, caller buffer)
                                                │
                                                ▼
                    join Contents/MacOS/ + name ──► tl_macho_parse_auto()
```

The parser takes `const uint8_t *data, size_t len` and nothing else. Finding
the plist path, capping the file size it is willing to map/read (a real
`Info.plist` is tens of KiB; a loader-side cap such as 16 MiB is reasonable),
and joining the executable name into a path are the caller's job.

Inputs that are **XML plists** (`<?xml ... <plist`) are detected and rejected
with a distinct `E_NOT_BINARY` so the caller can route them to an XML plist
parser or fail with a clear diagnostic — never silently mis-parsed.

## 2. File layout

```
offset 0 ─┬─ header:   "bplist00"                       (8 bytes)
          ├─ object table: variable-length objects       (8 .. offsetTableOffset)
          ├─ offset table: numObjects × offsetIntSize    (offsetTableOffset .. len-32)
          └─ trailer:  32 bytes                          (len-32 .. len)
```

### 2.1 Header

Exactly the 8 ASCII bytes `62 70 6c 69 73 74 30 30` (`bplist00`). Writers emit
no other version; reject anything else (§7). There is no BOM/byte-order
variant — all multi-byte integers in the file are **big-endian**.

### 2.2 Trailer (last 32 bytes)

| Trailer byte(s) | Field | Notes |
|---:|---|---|
| 0..5 | unused | Writers zero it; minimal parser ignores the value |
| 6 | `offsetIntSize` | Bytes per offset-table entry, **1..8** (typically 1–3) |
| 7 | `objectRefSize` | Bytes per object reference, **1..8** (typically 1–2) |
| 8..15 | `numObjects` | BE u64; number of entries in the offset table |
| 16..23 | `topObject` | BE u64; object-table *index* of the root object |
| 24..31 | `offsetTableOffset` | BE u64; file offset where the offset table starts |

Strict invariant (what real writers emit, and what this parser requires):

```
offsetTableOffset + numObjects * offsetIntSize + 32 == fileSize
```

checked in division form before any multiply (§8): reject if
`numObjects > (fileSize - 32 - offsetTableOffset) / offsetIntSize`.
A tolerant variant (`<` instead of `==`, ignoring slack before the trailer)
is possible but buys nothing for writer-produced plists; strictness catches
truncation early.

### 2.3 Object table and offset table

The offset table holds, per object *index* `0 .. numObjects-1`, a big-endian
unsigned file offset of that object's marker byte, each `offsetIntSize` bytes
wide. Object indices are **not** file order in general — always go through
the table. In practice writers store the root at index 0 and lay objects out
in index order with no gaps (except `0x0F` fill bytes, §3), but the parser
must not assume either: it neither requires sorted offsets nor contiguous
tiling from byte 8 to `offsetTableOffset`. Every accessed offset must lie in
`[8, offsetTableOffset)`.

Duplicate offsets are legal: writers deduplicate equal objects, so two
indices (e.g. two dict values holding the same string) may share one offset,
and one index's object may be referenced many times. References to the root
itself are possible in a corrupt/cyclic file — this parser never recurses
(§4), so cycles cannot loop it.

Worked example (`{'CFBundleExecutable':'MyApp', 'CFBundleName':'MyApp',
'A':'x'*30, 'B':[1,2,3]}` → 147 bytes, `offsetIntSize=objectRefSize=1`,
`numObjects=11`, `topObject=0`, `offsetTableOffset=104`):

| Index | Offset | Marker + payload | Meaning |
|---:|---:|---|---|
| 0 | 8 | `d4 01 02 03 04 05 06 0a 0a` | dict ×4: keys `[1,2,3,4]`, values `[5,6,10,10]` |
| 1 | 17 | `51 41` | ASCII "A" |
| 2 | 19 | `51 42` | ASCII "B" |
| 3 | 21 | `5f 10 12` + 18 B | ASCII "CFBundleExecutable" (extended length, §3.1) |
| 4 | 42 | `5c` + 12 B | ASCII "CFBundleName" |
| 5 | 55 | `5f 10 1e` + 30 B | ASCII "xxx…×30" |
| 6 | 88 | `a3 07 08 09` | array of refs `[7,8,9]` |
| 7..9 | 92, 94, 96 | `10 01`, `10 02`, `10 03` | int 1, 2, 3 |
| 10 | 98 | `55 4d79417070` | ASCII "MyApp" (shared by two values) |

Offset table at byte 104: `08 11 13 15 2a 37 58 5c 5e 60 62`, then trailer.

## 3. Object markers

Each object starts with one marker byte: **high nibble = type, low nibble =
info** (length/count, or type-specific — see table). Payload follows
immediately; there is no self-describing total size, so the length rules
below are the whole validation for a payload.

| Type | Name | `info` meaning | Payload |
|---:|---|---|---|
| `0x0` | simple | `0`=null, `8`=false, `9`=true, `F`=fill | none |
| `0x1` | int | `2^info` byte count (0..4 ⇒ 1,2,4,8,16 B) | BE unsigned magnitude |
| `0x2` | real | `2^info` byte count | IEEE float/double, BE |
| `0x3` | date | must be `3` | 8 B, seconds since 2001-01-01 (BE double) |
| `0x4` | data | length in bytes | `info` bytes |
| `0x5` | ASCII string | length in chars | 1 B/char, 7-bit ASCII |
| `0x6` | UTF-16BE string | length in code **units** | 2 B/char, BE |
| `0x7` | UTF-32BE string | length in code **points** | 4 B/char, BE |
| `0x8` | UID | byte count − 1 (`info+1` bytes) | BE integer |
| `0xA` | array | element count | count × `objectRefSize` refs |
| `0xC` | set | element count | count × `objectRefSize` refs |
| `0xD` | dict | pair count | count key refs, **then** count value refs |

High nibbles `0x9`, `0xE`, `0xF` are reserved/invalid → `E_TYPE`.
Only `0x5/0x6/0x7` (strings), `0xD` (dict) are on the extraction path; other
types are rejected when encountered there, without being decoded further.

### 3.1 Extended length (`info == 0xF`)

For length-bearing types (`0x4, 0x5, 0x6, 0x7, 0xA, 0xC, 0xD`) an `info` of
`0xF` means: the true length is stored in an **inline int object** right after
the marker — marker byte `0x1N` (high nibble must be `1`), then `2^N` BE bytes
with the length value. That int is *not* an offset-table entry. This is the
normal case, not an exotic one: the key `"CFBundleExecutable"` is 18 chars
(`5f 10 12 …`), and a root dict with ≥15 keys encodes as `df 10 <count> …`.

Rules: `N ≤ 3` (length fits in 8 bytes; `N=4` ⇒ 16-byte int → `E_LEN`);
non-minimal encodings (length 5 as `11 00 05`) are accepted; the int bytes and
resulting payload must lie before `offsetTableOffset`; length arithmetic is
checked in division form (`count ≤ (regionEnd − payloadOff) / unitSize`)
before any `count * unitSize` is formed. `info == 0xF` on types
`0x0/0x1/0x2/0x3/0x8` is `E_TYPE` — for those, `F` means fill / absurd byte
counts, never an extended length. (Type `0x0F` fill is the one legal
`0x?F` simple object; it is padding between objects and is never a valid
root/key/value.)

### 3.2 Big-endian readers

Never cast structs onto the buffer (unaligned, BE). Two helpers suffice,
mirroring `macho.h`'s `tl_macho_rd_be32/64` but size-parameterised:

```c
/* Read nbytes (1..8) BE unsigned from p. Caller guarantees the range. */
uint64_t rd_be(const uint8_t *p, unsigned nbytes);
/* offset-table entry i / ref at p, via rd_be with off_sz / ref_sz.   */
```

## 4. Extraction algorithm

Depth is fixed at 2 (root dict → key string → value string); no recursion, no
stack of frames, no allocation. Unrelated objects are never decoded
(§7, lazy validation).

### 4.1 Parse trailer, build the object-offset accessor

```c
status tl_bplist_parse(const uint8_t *buf, size_t len, tl_bplist_t *bp)
{
    if (!buf || !bp) return E_INVAL;
    if (len < 40) return E_TRUNCATED;                 // header + trailer minimum
    if (memcmp(buf, "bplist00", 8) != 0)
        return looks_like_xml(buf, len) ? E_NOT_BINARY : E_MAGIC;
    const uint8_t *tr = buf + len - 32;
    bp->off_sz  = tr[6];  bp->ref_sz = tr[7];
    if (bp->off_sz < 1 || bp->off_sz > 8 ||
        bp->ref_sz < 1 || bp->ref_sz > 8) return E_TRAILER;
    bp->num_objects = rd_be(tr + 8, 8);
    bp->top         = rd_be(tr + 16, 8);
    bp->offtab_off  = rd_be(tr + 24, 8);
    if (bp->num_objects == 0 || bp->top >= bp->num_objects) return E_TRAILER;
    if (bp->offtab_off < 8 || bp->offtab_off > len - 32)   return E_OFFSET;
    /* division form: table must end exactly at the trailer */
    if (bp->num_objects > (len - 32 - bp->offtab_off) / bp->off_sz)
        return E_TRUNCATED;
    if (bp->offtab_off + bp->num_objects * bp->off_sz != len - 32)
        return E_TRAILER;
    /* Cheap for real plists (hundreds of objects): validate every entry
       now so later stages can trust the table. */
    for (i = 0; i < bp->num_objects; i++) {
        uint64_t off = object_offset(bp, i);
        if (off < 8 || off >= bp->offtab_off) return E_OFFSET;
    }
    return OK;
}
```

### 4.2 Decode one object header

Returns type, count/length, and payload offset. Does not copy payload.
Per-type payload-extent checks (§3 table) happen here so callers can trust
`count` — e.g. string: `count ≤ (offtab_off − payload) / unit`; dict/array:
`count ≤ (offtab_off − payload) / ref_sz` (×2 for dict). All divisions, no
overflow-prone multiplies on file-controlled counts.

```c
status decode_header(bp, ref, obj *out)
{
    if (ref >= bp->num_objects) return E_REF;
    uint64_t p = object_offset(bp, ref);          // already range-checked
    uint8_t marker = bp->buf[p++];
    out->type = marker >> 4;  unsigned info = marker & 0xF;
    switch (out->type) {
    case 0x5: case 0x6: case 0x7: case 0x4: case 0xA: case 0xC: case 0xD:
        if (info != 0xF) { out->count = info; }
        else {                                     // extended length, §3.1
            if (p >= bp->offtab_off) return E_TRUNCATED;
            uint8_t im = bp->buf[p];
            if ((im >> 4) != 1) return E_LEN;      // must be an int marker
            unsigned n = im & 0xF;
            if (n > 3) return E_LEN;               // >8-byte length int
            if (p + 1 + (1u << n) > bp->offtab_off) return E_TRUNCATED;
            out->count = rd_be(bp->buf + p + 1, 1u << n);
            p += 1 + (1u << n);
        }
        break;
    case 0x0: /* null/false/true/fill only */ 
        if (info != 0 && info != 8 && info != 9 && info != 0xF) return E_TYPE;
        out->count = 0; break;
    case 0x1: if (info > 4) return E_TYPE;        // 16-byte ints exist
              out->count = 1ull << info; break;   // byte count, §3
    case 0x2: if (info > 3) return E_TYPE; out->count = 1ull << info; break;
    case 0x3: if (info != 3) return E_TYPE; out->count = 8; break;
    case 0x8: out->count = info + 1; break;       // UID byte count
    default:  return E_TYPE;                      // 0x9, 0xE, 0xF
    }
    out->payload = p;
    return check_payload_extent(bp, out);         // §3 table, §8 rules
}
```

### 4.3 Root dict lookup

Dict payload layout is **all key refs first, then all value refs** — pairs
are not interleaved. Getting this backwards is the classic implementation
bug. `CFBundleExecutable` is 18 chars; a key whose code-point count ≠ 18 is
skipped without decoding its bytes (any string type). Only a same-length
candidate is decoded and compared, code point by code point, with no
materialised copy and no allocation.

```c
status dict_lookup_string(bp, dict_ref, key_ascii /*18 chars*/, uint64_t *value_ref)
{
    obj root;  decode_header(bp, dict_ref, &root);
    if (root.type != 0xD) return E_NOTDICT;        // also covers count==0 loop below
    const uint8_t *keys = bp->buf + root.payload;
    const uint8_t *vals = keys + root.count * bp->ref_sz;   // extent checked in decode_header
    for (i = 0; i < root.count; i++) {
        uint64_t kref = rd_be(keys + i * bp->ref_sz, bp->ref_sz);
        obj k;  status st = decode_header(bp, kref, &k);
        if (st == E_REF) return st;                // corrupt table: fail loudly
        if (st != OK) continue;                    // malformed/unrelated key object: skip?
        if (!is_string(k.type)) continue;          // non-string keys cannot match
        if (k.count != 18) continue;               // cheap pre-filter, no decode
        if (!string_equals_ascii(bp, &k, key_ascii)) continue;
        *value_ref = rd_be(vals + i * bp->ref_sz, bp->ref_sz);
        return OK;                                 // first match wins (§7)
    }
    return E_NOTFOUND;
}
```

(`continue` on malformed keys vs fail-fast is a policy choice; the sketch
above fails only on out-of-range refs. Either is defensible — pick one,
document it, test it. Failing on the first corrupt scanned key is stricter;
skipping is more tolerant of unrelated damage. A decode error *inside* a
same-length candidate key returns `E_STRING` instead, since that key was
meant to be compared.)

### 4.4 String decoding (compare and copy share one iterator)

One forward iterator over a string object yields Unicode code points:

```c
typedef struct {           // streaming decoder state, no allocation
    const tl_bplist_t *bp; const uint8_t *p, *end;
    int type;              // 0x5 / 0x6 / 0x7
    uint32_t pending_hi;   // UTF-16 high surrogate awaiting its low half, or NONE
    uint64_t remaining;    // code units/points left (surrogate pair counts as 2)
} str_iter_t;
/* returns 1 = code point produced, 0 = end, <0 = E_STRING */
int str_next(str_iter_t *it, uint32_t *cp);
```

Per-type step:

- **ASCII (0x5):** byte `b`; `b ≥ 0x80` → `E_STRING` (a well-formed writer uses
  UTF-16 for non-ASCII; never reinterpret as Latin-1). Code point = `b`.
- **UTF-16BE (0x6):** read BE unit `u`. If `pending_hi` set: `u` must be a low
  surrogate (`DC00..DFFF`), else `E_STRING`; `cp = 0x10000 + ((hi-D800)<<10) +
  (u-DC00)`, consuming 2 units. Else if `u` is a high surrogate
  (`D800..DBFF`): stash it and take the next unit within the same call/loop.
  Else if `u` is a lone low surrogate → `E_STRING`. Else `cp = u`.
  String ending with `pending_hi` set → `E_STRING`.
- **UTF-32BE (0x7):** read BE u32 `u`; `u > 0x10FFFF` or `D800 ≤ u ≤ DFFF`
  → `E_STRING`; else `cp = u`.

`string_equals_ascii` runs the iterator against the 18 target bytes
(all ASCII, so code point == target byte) and also requires the iterator to
end exactly. Copy-out runs the same iterator and UTF-8-encodes each code
point (1–4 bytes), so compare and copy can never disagree on decoding:

```c
status string_copy_utf8(bp, &value_obj, char *out, size_t cap, size_t *needed)
{
    size_t used = 0; bool overflow = false;
    while ((r = str_next(&it, &cp)) > 0) {
        char tmp[4]; int n = utf8_encode(cp, tmp);   // cp pre-validated
        if (used + n < cap) memcpy(out + used, tmp, n);  // < cap reserves the NUL
        else overflow = true;                        // keep counting: true length
        used += n;
    }
    if (r < 0) return E_STRING;
    *needed = used;                                  // string bytes, excluding NUL
    if (overflow || used >= cap) return E_BUFSMALL;  // cap==0 sizing query lands here
    out[used] = '\0';                                // success ⇒ NUL-terminated copy
    return OK;
}
```

Allowing `out == NULL, cap == 0` as a pure sizing query falls out naturally.

### 4.5 One-shot convenience entry point

```c
status tl_bplist_get_executable(const uint8_t *buf, size_t len,
                                char *out, size_t cap, size_t *needed)
{
    tl_bplist_t bp;  status st = tl_bplist_parse(buf, len, &bp);
    if (st != OK) return st;
    uint64_t vref;
    st = dict_lookup_string(&bp, bp.top, "CFBundleExecutable", &vref);
    if (st != OK) return st;
    obj v;  st = decode_header(&bp, vref, &v);
    if (st != OK) return st;
    if (!is_string(v.type)) return E_TYPE;           // e.g. int/data/dict value
    st = string_copy_utf8(&bp, &v, out, cap, needed);
    if (st != OK) return st;
    return check_executable_name(out, *needed);      // §5 policy, E_POLICY
}
```

### 4.6 Shared helpers

| Helper | Purpose |
|---|---|
| `rd_be(p, n)` | n-byte (1..8) big-endian unsigned read |
| `range_ok(off, size, total)` | `off ≤ total && size ≤ total − off` (wrap-free), as in `macho.h` |
| `object_offset(bp, i)` | `rd_be(offtab + i*off_sz, off_sz)` |
| `read_ref(bp, p)` | `rd_be(p, ref_sz)`, range-checked by caller via extent proof |
| `utf8_encode(cp, tmp)` | 1–4 byte UTF-8; input guaranteed valid by iterator |

## 5. `CFBundleExecutable` value policy (after decoding)

The decoded byte string is handed to the caller, but three checks belong in
the parser entry point because the value is used as a path component:

1. **Non-empty** — empty string → `E_POLICY`.
2. **Bare filename, no traversal** — contains `'/'` or a NUL code point, or
   equals `"."` / `".."` → `E_POLICY`. (Backslash and `:` are ordinary POSIX
   filename bytes; leading `-` and spaces are legal. The loader builds
   `Contents/MacOS/` + name by concatenation, so a `/` here must never be
   honoured.) Control code points `< 0x20` and `0x7F` → `E_POLICY`.
3. **Length** — parser reports the true byte length via `needed` and returns
   `E_BUFSMALL` when it exceeds `cap`; a hard `NAME_MAX` (255 B) policy is the
   caller's option on top.

Missing key is `E_NOTFOUND`, distinct from malformed (`E_TYPE`/`E_STRING`):
some bundles omit `CFBundleExecutable` and fall back to other keys
(e.g. `CFBundleName`). That fallback is the caller's decision, not this
parser's.

## 6. API summary (proposed `bplist.h`)

| Function | Purpose |
|---|---|
| `tl_bplist_parse(data, len, &bp)` | §4.1: magic, trailer, offset-table validation |
| `tl_bplist_get_executable(data, len, out, cap, &needed)` | §4.5 one-shot; the only entry point most callers need |
| `tl_bplist_dict_lookup_string(bp, key, &value_ref)` | generic root-dict string-value lookup, §4.3 (same depth) |
| `tl_bplist_strerror(st)` | diagnostic strings, as in `macho.h` |

Ownership: `bp` borrows the caller's buffer (must outlive use, unmodified);
the executable copy is the caller's buffer. No allocation, no globals, no
I/O — safe from any thread, reentrant.

Error enum (subset sized to this task):

```c
TL_BPLIST_OK=0, E_INVAL, E_TRUNCATED, E_MAGIC, E_NOT_BINARY /* XML plist */,
E_TRAILER, E_OFFSET, E_REF, E_TYPE /* incl. non-dict root */, E_LEN,
E_STRING /* bad encoding */, E_NOTFOUND /* key absent */, E_BUFSMALL, E_POLICY
```

## 7. Edge cases and validation checklist

Container / trailer:

- `len < 40` (can't hold header + trailer) → `E_TRUNCATED`; `len == 0` →
  `E_TRUNCATED` (or `E_INVAL` for NULL).
- Magic mismatch → `E_MAGIC`, except a leading `<?xml` / `<plist` → distinct
  `E_NOT_BINARY` so the caller can ask about an XML fallback. `bplist01`-style
  variants do not exist in writer output; exact-match `"bplist00"` only.
- `offsetIntSize`/`objectRefSize` = 0 or > 8 → `E_TRAILER`. (Values 1..8
  accepted even if unusual, e.g. 8-byte offsets in a huge file.)
- `numObjects == 0`, or `topObject ≥ numObjects` → `E_TRAILER`. Never assume
  `topObject == 0`.
- `offsetTableOffset < 8`, `> len−32`, or table not ending exactly at
  `len−32` → `E_OFFSET`/`E_TRAILER`. Multiplication `numObjects *
  offsetIntSize` is only formed after the division-form capacity check.
- Offset-table entry `< 8` (points into header) or `≥ offsetTableOffset`
  (into table/trailer) → `E_OFFSET`. Entries are validated up front in
  §4.1's design; a lazy variant validates only accessed refs — either way an
  unchecked offset is never dereferenced. Duplicate/shared offsets: legal.
- Trailing garbage after the trailer is impossible by construction (trailer
  is defined as the last 32 bytes); a file with junk appended shifts the
  trailer window and fails the table-end equality — desired.

Object markers / lengths:

- Marker byte at `offtab_off − 1` with a payload that would cross
  `offtab_off` → `E_TRUNCATED` (payloads must end at or before the offset
  table; the one-byte-past-end read is the bug to avoid — check
  `p + 1 ≤ offtab_off` before every read, in subtraction form).
- Length-bearing object with `info == 0xF` but next byte not `0x1?` (e.g. a
  string marker instead of an int marker), int size `> 8` bytes (`N > 3`), or
  int bytes truncated → `E_LEN`/`E_TRUNCATED`.
- Huge declared lengths: string/array/dict/data counts that exceed the
  remaining object region → `E_TRUNCATED` via division-form extent checks;
  a count like `2^40` in a 200-byte file must fail arithmetically, never
  wrap a 32-bit multiply. On the 64-bit host, `count * unit` is only computed
  after `count ≤ remaining / unit` proves it fits.
- `info == 0xF` on int/real/simple/UID/date → `E_TYPE` (except the single
  legal `0x0F` fill, which as root/key/value is also `E_TYPE`).
- Int object with `info > 4` (would claim ≥32-byte int) → `E_TYPE`; date with
  `info ≠ 3` → `E_TYPE`; simple with `info ∉ {0,8,9,F}` → `E_TYPE`.
- Ref value `≥ numObjects` at any *accessed* dict slot → `E_REF`. Offsets
  behind refs were pre-validated, so `E_REF` vs `E_OFFSET` stays precise.

Dict / refs:

- Root not a dict (array, string, int, fill…) → `E_NOTDICT` (folded into
  `E_TYPE` if a single code is preferred). Empty root dict → key scan finds
  nothing → `E_NOTFOUND`.
- Dict payload extent: `2 * count * ref_sz` must fit before `offtab_off`,
  checked as `count ≤ remaining / (2*ref_sz)` — a dict claiming more pairs
  than fit is `E_TRUNCATED`, not a read of the offset table as refs.
- Key refs then value refs, **not interleaved** (§4.3). A file (or parser)
  that interleaves pairs is the canonical wrong implementation.
- Non-string key objects (int, dict, UID…): cannot equal the target; policy
  choice is skip vs fail (§4.3 note). Value objects are *not* skipped: a
  matching key whose value is not a string is `E_TYPE` — that is a malformed
  `Info.plist` for our purpose, e.g. `CFBundleExecutable = 42`.
- Duplicate `CFBundleExecutable` keys: first match wins (writers dedupe
  keys, so this indicates a hand-crafted/corrupt file; a strict mode could
  reject, minimal parser documents first-wins). Duplicate *values* pointing
  at one shared string object (worked example) are normal.
- Self-referential dict (a value ref pointing back at the root): type check
  rejects it as non-string; no recursion exists to loop. Keys pointing at the
  root dict likewise are non-string keys → skip/fail per policy, never loop.

Strings / encoding:

- ASCII string containing byte `≥ 0x80` → `E_STRING` (also applies to a
  same-length candidate key; non-candidate keys with wrong length are
  skipped without decoding, §4.3 — document this lazy behaviour).
- UTF-16: odd unit count is impossible (byte extent checked), but unpaired
  high surrogate at end, high surrogate followed by non-low, lone low
  surrogate → `E_STRING`. Valid pair (e.g. `🚀` = U+1F680, `d83d de80`)
  decodes to one 4-byte UTF-8 sequence. Surrogate *pairs spelling ASCII* in
  a key can never match (code point > 0x7F ≠ target byte) — compare output
  is simply false.
- UTF-32: value `> 0x10FFFF`, surrogate-range value → `E_STRING`.
- Embedded NUL in ASCII/UTF-16/UTF-32 value: iterator yields code point 0;
  key compare never matches it; copy-out passes it to the §5 policy check
  which rejects the executable name (`E_POLICY`). Length-delimited strings
  may legitimately contain NUL in general plists — rejecting at the
  executable-policy layer, not the decoder layer, keeps that distinction.
- Executable name needing UTF-8 expansion (UTF-16 value `héllo-€app` →
  13 UTF-8 bytes from 10 code units) with a too-small caller buffer →
  `E_BUFSMALL` with `needed` = true total, buffer contents unspecified.
  `cap == 0` sizing query returns the same `needed`.
- Empty value string → `E_POLICY` (§5); value `"/abs/path"`, `"../evil"`,
  `"a/b"` → `E_POLICY` (traversal guard), *not* silently basename'd.

Caller / platform:

- `out == NULL` with `cap > 0` → `E_INVAL`; `out == NULL, cap == 0` is a
  legal sizing query. `needed == NULL` is legal when caller doesn't want it.
- Parser is endian- and alignment-independent (byte-wise BE reads), so it
  works on the x86_64 host over arm64-bundle files without casting — same
  discipline as `macho.h`'s fat-header decoding.
- Truncated *unrelated* objects (a corrupt array elsewhere in the file) are
  not detected: validation is lazy over the accessed path only (plus the
  upfront offset-table range check). A full-validation mode would decode
  every header and extent-check every payload — cost is O(file) and the
  check is the same `decode_header` loop; offer it only if the loader wants
  fail-closed bundle validation. Default: lazy.
- Extremely large `numObjects` cannot force allocation (there is none);
  its cost is bounded by the file-size division check. A hostile tiny file
  claiming `numObjects = 2^60` fails §4.1 arithmetic immediately.

## 8. Security / robustness rules (how "checked" is achieved)

Every file-controlled quantity passes exactly one of: `range_ok(off, size,
total)` in subtraction form, a division-form capacity check
(`count ≤ remaining / unit`), or a direct bound (`ref < numObjects`,
`off ∈ [8, offtab)`). Multiply-then-check on a file count is never used.
Concretely enforced: exact magic, trailer field ranges, table-end equality,
all offset entries in the object region, marker/payload extents for every
accessed object, extended-length int form and size, ref bounds, string
encoding validity on accessed strings, UTF-8 output bounds. Not enforced
(loader policy): XML fallback, missing-key fallback, `NAME_MAX` hard cap,
full-file validation, path joining.

No recursion (depth fixed at 2), no allocation, no unbounded loop whose bound
comes from the file without an extent proof (dict scan bound `count` is
extent-checked; string iteration bound is the checked payload extent).

## 9. Assumptions and limits

- Input is a complete in-memory `bplist00` file (caller read/mmap it whole);
  streaming input would need a different API and is out of scope.
- Root is a dict with string keys — true for `Info.plist`; asserted, not
  assumed silently (`E_NOTDICT`).
- Only `CFBundleExecutable`-shaped lookups: arbitrary nested plist walking,
  sets, UIDs, dates, reals, data, and writing plists are out of scope.
- XML/OpenStep plists are detected (`E_NOT_BINARY`) but not parsed here.
- `topObject` indirection is honoured even though writers use index 0.

## 10. Verification (planned test vectors)

Generate fixtures with `plistlib.dumps(..., fmt=FMT_BINARY)` and
`plutil -convert binary1`, plus byte-level mutations of a known-good file:

1. Minimal dict, ASCII key+value (worked example, §2.3) — expect `"MyApp"`.
2. Root dict with ≥15 keys (extended-length dict `df 10 …`) and an 18-char
   extended-length key and a >14-char value (extended-length strings).
3. UTF-16BE value with non-ASCII (`héllo-€app`) and with a surrogate pair
   (`app🚀`); UTF-16BE-encoded key spelling `CFBundleExecutable`.
4. Missing key → `E_NOTFOUND`; value is int/data/dict → `E_TYPE`; root is
   array → `E_NOTDICT`; XML plist input → `E_NOT_BINARY`.
5. Mutations: truncated file (cut at 20 B, mid-offset-table, mid-trailer);
   `offsetIntSize=0/9`; `topObject` out of range; offset entry pointing at
   header/table; count fields inflated to `2^40`; extended-length int marker
   replaced with a string marker; dict ref `≥ numObjects`; interleaved-pair
   dict (must not match).
6. String abuse: ASCII byte `0xE9`; lone/reversed surrogates; UTF-32 value
   `0x110000`; embedded NUL value; empty value; values `"a/b"`, `".."`,
   `"/etc/passwd"` → `E_POLICY`.
7. Buffer edges: `cap` exactly `needed−1`, `needed`, `needed+1`; sizing
   query `cap=0`; verify `needed` is the true UTF-8 length in all cases.
8. Duplicate key (first wins) and shared value ref (both keys → one string
   object) from hand-built bytes.
9. Oracle cross-check: for a corpus of real app `Info.plist`s, compare
   against `plutil -extract CFBundleExecutable raw -o -` output.
