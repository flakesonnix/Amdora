# Agent 01 — Mach-O 64 parser spec

Status: implemented in `TranslationLayer/src/macho.h` (header-only, no allocation).
Target: load **arm64/arm64e Mach-O 64** executables and dylibs from a user-mode
loader/translator running on **Intel x86_64 macOS 15**. This document is the
contract between the parser and the mapping, dyld-binding, and emulation agents.

Verified against the macOS SDK headers `<mach-o/loader.h>` and `<mach-o/fat.h>`
on the host. All multi-byte fields in a *thin* arm64 slice are little-endian;
all fields in a *fat* header are big-endian. x86_64 and arm64 agree on thin
endianness, so a validated thin slice can be cast to structs on either host.

---

## 1. Pipeline position

```
file bytes ──► probe ──► (fat? select arm64 slice) ──► tl_macho_parse()
                                                        │  validates everything
                                                        ▼
                              segment/section views, entry, dyld-info ranges,
                              chained-fixups / exports-trie ranges, dylib refs
                                                        │
                                                        ▼
                              mapping agent reserves & maps segments (slide)
                                                        │
                                                        ▼
                              binding agent consumes LC_DYLD_INFO(_ONLY) and/or
                              LC_DYLD_CHAINED_FIXUPS + LC_DYLD_EXPORTS_TRIE
```

The parser never maps, relocates, or dereferences a *guest* address. It only
turns file bytes into checked views and converts between file offsets and
*preferred* vmaddrs (§11). Runtime addresses are always `preferred + slide`.

## 2. Magics and container formats

Read the first four bytes as a little-endian `uint32` (`tl_macho_rd_le32`):

| LE-read value | Bytes on disk | Meaning | Parser action |
|---|---|---|---|
| `0xfeedfacf` (`MH_MAGIC_64`) | `CF FA ED FE` | thin 64-bit, LE | parse (§3) |
| `0xcffaedfe` (`MH_CIGAM_64`) | `FE ED FA CF` | thin 64-bit, BE | reject `E_BYTESWAP` |
| `0xfeedface` / `0xcefaedfe` | `CE FA ED FE` / `FE ED FA CE` | 32-bit thin | reject `E_UNSUPPORTED32` |
| `0xbebafeca` (`FAT_CIGAM`) | `CA FE BA BE` | fat, 32-bit arch entries | select slice (§2.1) |
| `0xbfbafeca` (`FAT_CIGAM_64`) | `CA FE BA BF` | fat, 64-bit arch entries | select slice (§2.1) |
| anything else | — | not Mach-O | reject `E_MAGIC` |

Fat magics are stored big-endian on every host, hence the byte-swapped-looking
LE-read constants `TL_FAT_CIGAM(_64)` in the header.

### 2.1 Fat selection (`tl_macho_fat_select_arm64`)

`fat_header { u32 magic; u32 nfat_arch; }` followed by `nfat_arch` entries:

- `fat_arch` (20 B): `i32 cputype, i32 cpusubtype, u32 offset, u32 size, u32 align`
- `fat_arch_64` (32 B): `i32 cputype, i32 cpusubtype, u64 offset, u64 size, u32 align, u32 reserved`

All fields big-endian — decode with `tl_macho_rd_be32/64`, never cast.
`align` is log₂ of the slice's file alignment (arm64 slices are typically
`align = 14`, i.e. 16 KiB).

Rules, in order:

1. The full arch table (`8 + nfat_arch × entry_size`) must fit in the buffer
   before any entry is read; `nfat_arch == 0` ⇒ `E_NOTFOUND`.
2. Only `cputype == CPU_TYPE_ARM64 (0x0100000c)` slices are candidates.
   A slice whose `[offset, offset+size)` escapes the buffer, or is smaller
   than a `mach_header_64`, is skipped.
3. Subtype policy: matching is on the **base subtype** (low 24 bits).
   `cpusubtype` is `base | capability flags (top byte)` — real arm64e
   slices read `0x80000002` (base 2 plus `CPU_SUBTYPE_PTRAUTH_ABI`), and
   64-bit library slices may carry `CPU_SUBTYPE_LIB64`; use
   `tl_macho_subtype_base()` / `tl_macho_has_ptrauth_abi()`, never compare
   the raw field. An explicit `want_subtype` (a base value) must match
   exactly. With
   `TL_MACHO_SUBTYPE_ANY`, preference is `ARM64_ALL (0)` → `ARM64_V8 (1)` →
   `ARM64E (2)` → any other arm64 subtype; file order breaks ties.
   Plain arm64 is preferred because a first-cut translator need not emulate
   pointer-authentication-signed pointers. `slice.cpusubtype` is returned so
   the caller can enforce its own policy (e.g. reject arm64e until PAC
   support exists); `tl_macho_is_arm64e()` is a convenience.

`tl_macho_parse_auto()` = probe → thin parse, or fat-select(`ANY`) → parse
slice. Slice-relative file offsets (`fileoff`, dyld-info ranges, …) are all
relative to the **slice base**, and all returned pointers borrow the caller's
whole buffer. Precondition: buffer and slices are ≥8-byte aligned (true for
`mmap` and for real fat slices) and stay alive/unmodified while in use.

Not supported, by design: archives (`!<arch>`), filesets (`LC_FILESET_ENTRY`
is skipped as an unknown command), dSYMs as loadable images.

## 3. `mach_header_64` (32 bytes)

| Off | Field | Notes |
|---:|---|---|
| 0 | `u32 magic` | `TL_MH_MAGIC_64` |
| 4 | `i32 cputype` | must be `0x0100000c` (arm64), else `E_CPU` |
| 8 | `i32 cpusubtype` | base `0`=all, `1`=v8, `2`=arm64e (low 24 bits); top-byte capability flags, e.g. `0x80000000`=PTRAUTH_ABI/LIB64 — real arm64e is `0x80000002` |
| 12 | `u32 filetype` | `2`=MH_EXECUTE, `6`=MH_DYLIB, `7`=MH_DYLINKER, `8`=MH_BUNDLE |
| 16 | `u32 ncmds` | number of load commands that follow |
| 20 | `u32 sizeofcmds` | total byte size of those commands |
| 24 | `u32 flags` | link-editor flags; loader policy, parser only records it |
| 28 | `u32 reserved` | 64-bit only; ignore value |

## 4. Load-command walk (invariants the parser enforces)

Commands start at byte 32, back to back. The walk is fully validated in one
pass; every accessor later re-walks with the same bounds discipline.

1. `32 + sizeofcmds ≤ slice_size`, else `E_TRUNCATED`.
2. Per command, **check remaining ≥ 8 before reading `cmd/cmdsize`**.
   `cmdsize ≥ 8`, `cmdsize % 8 == 0` (64-bit commands are 8-byte aligned),
   `cmdsize ≤ remaining`, else `E_CMDS`.
3. After `ncmds` commands, `remaining` must be exactly 0 — `sizeofcmds` may
   not advertise trailing slack, else `E_CMDS`.
4. Known fixed-size commands must have `cmdsize ≥ sizeof(struct)`
   (segment, main, dyld-info, uuid, linkedit-data, encryption-info, dylib).
5. Singleton commands — `LC_MAIN`, `LC_DYLD_INFO(_ONLY)`,
   `LC_DYLD_CHAINED_FIXUPS`, `LC_DYLD_EXPORTS_TRIE`, `LC_CODE_SIGNATURE` —
   must appear at most once, else `E_DUP`. (First `LC_UUID` wins;
   duplicates there are harmless.)
6. Unknown commands are skipped by `cmdsize`. Convention: a command with
   `LC_REQ_DYLD (0x80000000)` set that a loader does not understand **must**
   be rejected by that loader (Apple's rule for dyld); the parser surfaces
   commands verbatim through `cmd` values in views and leaves that policy
   to the loader/binder agents. Known-but-ignored here: `LC_RPATH`,
   `LC_FUNCTION_STARTS`, `LC_DATA_IN_CODE`, `LC_BUILD_VERSION`, `LC_NOTE`, …

Relevant command ids: `LC_SEGMENT_64 0x19`, `LC_UUID 0x1b`,
`LC_DYLD_INFO 0x22`, `LC_DYLD_INFO_ONLY 0x80000022`, `LC_MAIN 0x80000028`,
`LC_LOAD_DYLIB 0xc`, `LC_LOAD_WEAK_DYLIB 0x80000018`,
`LC_REEXPORT_DYLIB 0x8000001f`, `LC_LAZY_LOAD_DYLIB 0x20`,
`LC_LOAD_UPWARD_DYLIB 0x80000023`, `LC_ID_DYLIB 0xd`,
`LC_ENCRYPTION_INFO_64 0x2c`, `LC_DYLD_EXPORTS_TRIE 0x80000033`,
`LC_DYLD_CHAINED_FIXUPS 0x80000034`.

## 5. `LC_SEGMENT_64` and sections

`segment_command_64` (72 B), immediately followed in the same command by
`nsects` × `section_64` (80 B each); `cmdsize` covers both, and the parser
checks `72 + nsects×80 ≤ cmdsize` (division form, no overflow).

| Off | Field | Meaning |
|---:|---|---|
| 0 | `u32 cmd` / `u32 cmdsize` | `0x19` / includes sections |
| 8 | `char segname[16]` | NUL-padded; may be unterminated at 16 chars |
| 24 | `u64 vmaddr` | preferred load address |
| 32 | `u64 vmsize` | bytes reserved in memory (≥ filesize for file-backed segs) |
| 40 | `u64 fileoff` | file offset **within the slice** |
| 48 | `u64 filesize` | bytes backed by the file |
| 56 | `i32 maxprot` | `VM_PROT_READ=1, WRITE=2, EXECUTE=4` ceiling |
| 60 | `i32 initprot` | protection at map time (same bits) |
| 64 | `u32 nsects` | |
| 68 | `u32 flags` | e.g. `SG_READ_ONLY 0x10` (becomes RO after fixups) |

`section_64` (80 B): `sectname[16], segname[16], u64 addr, u64 size,
u32 offset, u32 align (log₂), u32 reloff, u32 nreloc, u32 flags,
u32 reserved1..3`. Section type is `flags & 0xff`; the rest are attributes
(`S_ATTR_PURE_INSTRUCTIONS 0x80000000`, `S_ATTR_SOME_INSTRUCTIONS 0x400`).

Names: always compare with `tl_macho_name_equals()` (16-byte, possibly
unterminated), never `strcmp`. `tl_macho_format_name()` renders one into a
17-byte buffer for logging.

Parser checks per segment: `vmaddr+vmsize` must not wrap; if `filesize > 0`,
`[fileoff, fileoff+filesize)` must lie in the slice and
`vmaddr ≡ fileoff (mod 0x1000)` (without congruence no single mapping offset
can honour both). Per section with `size > 0`: `addr+size` must not wrap,
`align < 64`, and file-backed sections must lie in the slice. Zero-fill
section types (`S_ZEROFILL 0x1`, `S_GB_ZEROFILL 0xc`,
`S_THREAD_LOCAL_ZEROFILL 0x12`) own no file bytes — their `offset` is ignored.

### 5.1 Segment roles the loader must handle

| Segment | Contents | `initprot` | Loader action |
|---|---|---|---|
| `__PAGEZERO` | nothing (`vmaddr=0, filesize=0`) | `0` | **Never map.** It is a guard reservation over the low 4 GiB so null-pointer derefs fault. Skip it entirely (or reserve `PROT_NONE` in the *guest* layout bookkeeping only). |
| `__TEXT` | header, load commands, `__text`, `__const`, … | `R+X` | Map file-backed, read+execute. First page contains the mach header itself. |
| `__DATA_CONST` | `__got`, `__mod_init_func`, const pointers | `R` (often `R+W` pre-fixup via segments) | Map; writable only during binding if `initprot` says so, then drop to `maxprot`-consistent RO. |
| `__DATA` / `__DATA_DIRTY` | `__data`, `__bss` (zerofill), TLS | `R+W` | Map file part + zero-fill tail (§11). |
| `__LINKEDIT` | dyld streams, symbol/string tables, code signature | `R` | Map read-only; the binder reads streams from the *file* (or via this mapping) — offsets in §6 are file offsets regardless. |

Older binaries use a single `__DATA`; newer ones split `__DATA_CONST` /
`__DATA_DIRTY`. The parser is name-agnostic except for `__TEXT` (entry
resolution) and `__PAGEZERO` awareness, so both layouts work.

## 6. `LC_DYLD_INFO` / `LC_DYLD_INFO_ONLY` (48 bytes)

Six `(off, size)` pairs of **file offsets within the slice** (not vmaddrs),
all validated to lie in the slice when `size > 0`:

| Pair | Stream |
|---|---|
| `rebase_off/size` | classic rebase opcodes |
| `bind_off/size` | non-lazy bind opcodes |
| `weak_bind_off/size` | weak (coalesced) bind opcodes |
| `lazy_bind_off/size` | lazy bind opcodes (stub-driven) |
| `export_off/size` | export trie |

The streams are byte-oriented (ULEB128/SLEB128 opcodes); no endian handling
is needed to *locate* them — decoding is the binder agent's job.
`LC_DYLD_INFO_ONLY` means "ignore any legacy table" (there is none here).

**Modern arm64 reality (macOS 15 era):** many binaries carry empty/absent
dyld-info streams and instead use
`LC_DYLD_CHAINED_FIXUPS (0x80000034)` and `LC_DYLD_EXPORTS_TRIE (0x80000033)`,
both `linkedit_data_command { cmd, cmdsize, dataoff, datasize }` (16 B)
pointing at blobs in `__LINKEDIT`. The parser stores all of them
(`has_chained_fixups`, `has_exports_trie`, `dyld_info`) with ranges checked;
precedence (chained fixups first when present and non-empty) is the binder's
decision, not the parser's.

## 7. `LC_MAIN` (24 bytes, MH_EXECUTE only)

`entry_point_command { u32 cmd; u32 cmdsize; u64 entryoff; u64 stacksize; }`

- `entryoff` is a **file offset** (the `__TEXT`-relative offset of `main`'s
  entry, per `<mach-o/loader.h>`; `__TEXT.fileoff` is 0 in practice).
- `stacksize == 0` ⇒ loader default; non-zero is the desired main-thread
  stack size from `-stack_size` at link time.

The parser resolves both forms and fails the parse (`E_RANGE`) if the entry
byte is not file-backed:

```
entry_vmaddr (preferred) = __TEXT.vmaddr + (entryoff − __TEXT.fileoff)
                         = fileoff_to_vmaddr(entryoff)   // fallback path
runtime entry            = entry_vmaddr + slide
```

An `MH_EXECUTE` with no `LC_MAIN` is rejected (`E_NOENTRY`); dylibs/bundles
normally have none. This is the user-mode entry (`main`-adjacent shim);
there is no `LC_UNIXTHREAD` register state to synthesize.

## 8. `LC_UUID` (24 bytes)

`uuid_command { cmd, cmdsize, u8 uuid[16] }` — a 128-bit build identifier.
Copied into `img->uuid` (`tl_macho_get_uuid()`). Use: diagnostics, and
matching a dylib against a specific build when the loader later caches
translated/bound images. Display as the canonical `8-4-4-4-12` hex form.

## 9. `LC_ENCRYPTION_INFO_64` (24 bytes)

`{ cmd, cmdsize, cryptoff, cryptsize, cryptid, pad }`. `cryptid == 0` ⇒ the
range is plaintext (the usual case for binaries from the Mac App Store off
a decrypted system). `cryptid != 0` ⇒ `__TEXT` is encrypted; a user-mode
loader must refuse or hand off to a decryption step — the parser records
`cryptid/cryptoff/cryptsize` and validates the range, but does not decrypt.

## 10. `LC_LOAD_DYLIB` family

Classic `dylib_command` (24 B + string):
`{ cmd, cmdsize, u32 nameoff, u32 timestamp, u32 current_version, u32 compatibility_version }`.
The install name is a NUL-terminated string at `cmd_start + nameoff`, inside
`cmdsize`. Parser requires `nameoff ≥ 24`, `nameoff < cmdsize`, and a NUL
before `cmd_start + cmdsize`. Versions are packed `X.Y.Z` (`major << 16 |
minor << 8 | patch`).

**macOS 15 alternate encoding.** Newer linkers emit the same command ids
with `dylib_use_command` (28 B header):
`{ cmd, cmdsize, nameoff, marker, current_version, compat_version, flags }`
where `marker == 0x1a741800` (`DYLIB_USE_MARKER`) and
`flags` ∈ {`WEAK_LINK 0x1`, `REEXPORT 0x2`, `UPWARD 0x4`}.
`tl_macho_dylib_view_from_cmd()` detects it by the marker and normalizes
both forms into `tl_dylib_view_t` (`is_use_encoding`, `use_flags`;
`timestamp` is 0 for the new form). Both forms are validated during the
parse walk, so a malformed name fails the whole parse early.

Dependency semantics for the loader:

- Iterate with `tl_macho_dylib_at(img, i, …)` in **command order** — that
  order is the link order and matters for flat-namespace resolution.
  Included: `LOAD`, `LOAD_WEAK_DYLIB`, `REEXPORT_DYLIB`, `LAZY_LOAD_DYLIB`,
  `LOAD_UPWARD_DYLIB`. Weak/lazy may be absent at runtime; weak-link is
  carried in `use_flags` for the new encoding and in the command id for the
  classic one.
- `LC_ID_DYLIB` is the image's *own* identity, exposed separately via
  `tl_macho_dylib_id()`, never as a dependency.
- Paths may start with `@executable_path/`, `@loader_path/`, `@rpath/`
  (see `LC_RPATH` commands, same `lc_str` layout: `{cmd, cmdsize, offset}`).
  Resolving them is the loader's job; the parser returns the raw string.
- Version check at load time: user's `compatibility_version` ≤ library's
  `current_version`, else the binding agent should fail the load.

## 11. vmaddr ↔ file-offset mapping

Segments define the only mapping. For one segment:

```
file byte at fileoff + δ  ⇔  vmaddr + δ        for δ ∈ [0, filesize)
file byte at …             (no backing)          for δ ∈ [filesize, vmsize)  ← zero-fill
```

- `tl_macho_fileoff_to_vmaddr(off)` — first segment with
  `fileoff ∈ [seg.fileoff, seg.fileoff+seg.filesize)` wins; `__PAGEZERO`
  (`filesize=0`) and pure-BSS segments own no file bytes.
- `tl_macho_vmaddr_to_fileoff(vm)` — same test on the vm side, but returns
  the distinct `E_ZEROFILL` for the `[vmaddr+filesize, vmaddr+vmsize)` tail
  instead of a bogus offset. **Zero-fill windows must generate zeros, never
  file reads** — this distinction is how the mapping agent implements `__bss`.
- Section `addr/size` are preferred vmaddrs in the same space; section
  `offset` duplicates the segment-relative file position for file-backed
  sections and is meaningless for zerofill types (§5).

## 12. Page alignment (guest 16 KiB on a 4 KiB host)

- Guest page size: **16 KiB** (`0x4000`). arm64 Mach-O segments are emitted
  16 KiB-aligned in both `vmaddr` and `fileoff` (and fat slices carry
  `align = 14`). Host (x86_64 macOS) page size: **4 KiB** (`0x1000`).
- The parser enforces only the cross-host invariant
  `vmaddr ≡ fileoff (mod 0x1000)`; 16 KiB alignment is the linker's promise,
  checked by the mapping agent when planning reservations.
- Reservation: round each segment's `vmaddr` **down** and
  `vmaddr+vmsize` **up** to the guest page for the *reservation* layout, but
  map with the host page: mapping offset must be rounded down equally
  (`map_addr = vmaddr & ~(host_page−1)+slide`, `map_off = fileoff &
  ~(host_page−1)`) — congruence above guarantees both deltas match.
  Use `tl_macho_align_up_u64/down_u64()` (overflow-checked) and
  `tl_macho_segment_map_length()` (= `align_up(vmsize, host_page)`).
- **Tail-page trap:** `mmap` length rounded up past EOF can fault with
  `SIGBUS` when the last file page is touched beyond EOF granularity. Safe
  patterns: (a) anonymous-map the reservation, `memcpy` the file bytes in,
  `mprotect` per segment; or (b) file-map only `align_down(filesize,
  host_page)` (+ the partial page if the fs allows) and anonymous-map the
  remainder through `vmsize`. Never file-map `align_up(filesize, guest_page)`
  blindly — file pages between EOF and the guest-page end are not guaranteed
  to be readable.
- Adjacent segments whose guest-page rounding would *share* a host page
  (e.g. `__TEXT` end and `__DATA_CONST` start within one 16 KiB window on
  some layouts) cannot take different protections on that page. The mapping
  agent either merges their reservations, pads the slide layout to guest
  pages (the usual, dyld does this), or copies instead of mapping. The
  parser intentionally does not decide this; it guarantees the raw numbers.
- `__PAGEZERO`: do not reserve it on the host at all. The guest's low
  addresses (starting at its slide-adjusted `__TEXT`, usually 0x100000000)
  are what the translator/emulator sees; a host-side `PROT_NONE` reservation
  of 4 GiB is wasteful and unnecessary because guest faults are translated
  by the emulator, which should report null derefs itself.

## 13. API summary (`macho.h`, all `static inline`, status-returning)

| Function | Purpose |
|---|---|
| `tl_macho_probe(data, size, &kind)` | classify buffer (thin/fat32/fat64/err) |
| `tl_macho_fat_select_arm64(data, size, want_subtype, &slice)` | pick arm64 slice, §2.1 |
| `tl_macho_parse(slice, size, &img)` | validate thin arm64 image fully |
| `tl_macho_parse_auto(data, size, &img)` | probe + select + parse |
| `tl_macho_segment_at / _find_segment` | segment views in file order |
| `tl_macho_section_at / _find_section` | section views (`segname=NULL`=any) |
| `tl_macho_fileoff_to_vmaddr / _vmaddr_to_fileoff` | §11 conversions (`E_ZEROFILL`) |
| `tl_macho_dylib_at / _dylib_id` | normalized dylib refs, §10 |
| `tl_macho_get_uuid`, `tl_macho_is_arm64e`, `tl_macho_subtype_base`, `tl_macho_has_ptrauth_abi` | identity helpers (capability-bit aware) |
| `tl_macho_segment_map_length`, `tl_macho_align_up/down_u64` | §12 planning |
| `tl_macho_name_equals / _format_name`, `tl_macho_strerror` | names, diagnostics |

Ownership: everything borrows the input buffer; the image struct and the
small fixed snapshots (dyld-info, blobs, uuid, encryption) are copies.
No allocation, no globals, no I/O — safe to call from any thread.

## 14. Security / robustness checklist (what "validated" means)

Every number read from the file passes one of: `tl_macho_range_ok(off, size,
total)` (`off ≤ total && size ≤ total−off`, wrap-free), an explicit
`vmaddr+vmsize` / `addr+size` wraps-uint64 check, or a division-form
capacity check (`nsects ≤ (cmdsize−72)/80`). Multiply-then-check is never
used on file-controlled counts (`nfat_arch` table size included).
Concretely enforced: magics/CPU, command walk (§4), segment file ranges +
congruence, section file ranges, all six dyld-info ranges, chained-fixups /
exports-trie / code-signature / encryption ranges, dylib string
termination, singleton-command uniqueness, exact consumption of
`sizeofcmds`, entry-point file backing. Not enforced (loader policy):
`maxprot ⊇ initprot`, segment overlap/sort order, 16 KiB alignment,
unknown-required-command rejection, image path resolution.

## 15. Loader algorithm sketch (for the mapping agent)

1. `tl_macho_parse_auto(buf, len, &img)`; fail on any status. If
   `img.cryptid != 0` and `filetype == MH_EXECUTE`, stop (encrypted).
   Record `img.cpusubtype` (arm64e policy decision).
2. Compute `slide`: choose a guest base such that every segment's
   guest-page-rounded range fits without overlap (skip `__PAGEZERO`);
   for `MH_EXECUTE` the preferred bases are usually absolute
   (`__TEXT` at `0x100000000`) and slide is typically 0 for the main
   executable in a traditional layout — decide per-image in the translator
   design, the parser only supplies preferred addresses.
3. For each segment in order: reserve `align_up(vmsize, guest_page)` at
   `vmaddr+slide`; map/copy `filesize` bytes per §12 tail rules; apply
   `initprot`; leave `[filesize, vmsize)` as anonymous zero pages.
4. Hand `img.dyld_info` and/or `img.chained_fixups` + `img.exports_trie`
   (ranges are slice file offsets) plus the dependency list from
   `tl_macho_dylib_at()` to the binding agent.
5. Entry: `runtime_entry = img.entry_vmaddr + slide` (executables only;
   assert `img.has_entry`). `img.stacksize` or the loader default for the
   initial guest stack.

## 16. Assumptions and limits

- Little-endian thin images only; byte-swapped and 32-bit images are
  rejected loudly, never byte-swapped silently.
- arm64 slices only (subtype any, §2.1). x86_64 slices in a fat file are
  ignored by selection, not parsed.
- `MH_OBJECT` files parse structurally but the loader contract assumes
  linked images (`MH_EXECUTE` / `MH_DYLIB` / `MH_BUNDLE`).
- Struct layouts, magic handling, and constants mirror the macOS SDK
  headers; the `TL_` prefix exists solely to coexist with them.

## 17. Verification

```
clang -std=c11 -Wall -Wextra -fsyntax-only TranslationLayer/src/macho.h
clang -std=c11 -Wall -Wextra -fsyntax-only -x c TranslationLayer/src/macho.h
```

Plus a synthetic in-memory image exercise (thin + fat + `LC_MAIN` +
both dylib encodings + zerofill conversion) compiled and run against the
header only — no fixture files required. Test vectors downstream agents
should add: truncated segment, `cmdsize` overrun, `nsects` overflow,
non-terminated dylib name, dyld-info range past EOF, duplicate `LC_MAIN`,
missing `LC_MAIN` in `MH_EXECUTE`, fat file with only an x86_64 slice.
