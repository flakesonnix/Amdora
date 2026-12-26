# 14 — Node 26 startup snapshot: embedded blob in `libnode`, Homebrew build path, and what `tl` must provide

Agent 14/20 · TranslationLayer `agents-node/`
Scope: the Node.js (not just V8) startup snapshot in the official
Homebrew arm64 bottle — where the blob physically lives, how it gets
into memory (`mmap`/`read`/neither), how it is validated (magic,
metadata, version, Adler-32 checksum), how the Homebrew formula's
`--shared` build differs from `--without-snapshot`, and the concrete
`tl` obligations for deserialization to succeed.

Primary evidence (verified on this machine, 2026-12-26):

- Bottle extracted at `/tmp/brew-arm/node/26.15.1_2/`:
  `bin/node` (33 KiB Mach-O arm64 stub, links only `@rpath/libnode.147.dylib`
  + `libSystem`), `lib/libnode.147.dylib` (58 MiB, Mach-O arm64 dylib),
  `.brew/node.rb` (the formula, revision 2), `include/node/config.gypi`,
  `include/node/node_version.h` (`NODE_MAJOR_VERSION 26.15.1`,
  `NODE_MODULE_VERSION 147`, LTS "Lithium").
- Disassembly of `libnode.147.dylib` (`objdump -d --start-address=…`
  targeted ranges; `nm` symbol table is intact, not stripped).
  File offsets == preferred vmaddrs for `__TEXT` (vmaddr 0, fileoff 0);
  `__DATA_CONST` vmaddr `0x282c000` == fileoff `42123264`.
- `src/tl.c` as of this writing (line numbers cited below).

Cross-refs: `agents-node/06-v8-startup.md` (overall V8/Node startup
sequence — note its sandbox/pointer-compression assumptions do **not**
match this Homebrew build, §5.1 below), `agents-node/07-v8-jit-mmap.md`
(guest `mmap`/`mprotect` registry redesign), `agents-node/02-dep-initializers.md`
(initializer ordering/caps — load-bearing here, §6.2).

## 0. Bottom line

1. **Default path needs no file I/O and no guest `mmap` for the blob.**
   The blob is already inside `libnode`'s mapped segments. Node's
   `LoadSnapshotData` returns a pointer to a C++ static
   (`SnapshotData` at preferred `0x292d1f0`, in `__DATA,__bss`) that a
   global constructor (`___cxx_global_var_init.10`, from
   `src/node_snapshot.cc`) filled in at load time; that static's V8
   `StartupData` field points **zero-copy** into `__TEXT,__const` at
   preferred `0x1558e6f`, length `0x2fa1d0` (3,121,616 bytes).
   `tl`'s segment mapping (`map_guest`, `src/tl.c:478–503`, host
   `mmap` + `memcpy` of file bytes + `mprotect`) already provides
   those bytes — provided `libnode`'s initializers actually run (§6.2).
2. **Validation is three-layered and all of it is guest code:**
   Node magic `0x0143da19` + metadata strings (`26.15.1` / `arm64` /
   `darwin`) in `SnapshotData::FromBlob`/`Check`; V8 version string
   `14.6.202.34-node.59` (64 bytes at blob+16) in
   `Snapshot::VersionIsValid`; Adler-32 (init 0) over `blob[12..len)`
   vs the u32 stored at blob+8 in `Snapshot::VerifyChecksum`
   (verified numerically against the bottle, §3.2). Any loader bug
   that corrupts/truncates the blob surfaces as one of these guest
   `FATAL`/error messages — a useful canary, not a silent wrong boot.
3. **Homebrew builds *with* the snapshot** (`--shared`, no
   `--without-snapshot`; `config.gypi`: `node_use_node_snapshot=true`,
   `node_use_node_code_cache=true`). The bottle contains **no**
   `lib/internal/*.js` files — bootstrap JS exists only inside the
   snapshot — so for this binary the snapshot is not an optimisation
   `tl` may skip or stub; if the embedded ctor doesn't run, startup
   has no fallback (§4).
4. **`tl` obligations are mostly "don't break what already works"**:
   correct segment mapping + chained fixups, dep initializers run
   after binds (incl. the 248-entry `__init_offsets` table of
   `libnode`), an 8 MiB guest stack for the ~31 KiB snapshot ctor
   frame, large-`memcpy` trampolining (3,944 B in the ctor; 3.1 MB
   only on the `--snapshot-blob` file path), real entropy for the
   hash seed, and unfiltered argv/env for V8 flag handling. No new
   syscall surface is needed for the embedded path. Details §6–§7.

## 1. Two snapshots, three blobs — inventory of the bottle

Conflating these layers is the usual source of confusion:

| # | Blob | Contents | Location in `libnode.147.dylib` (preferred vmaddr) | Size |
|---|---|---|---|---|
| A | **V8 built-in snapshot data** (`v8::internal::blob_data[]`) | Pure-V8 startup heap: read-only heap, shared heap, startup heap, builtins' JS objects, `NativeContext` skeletons; header: context_count=1, field4=1, checksum@+8, version@+16 | `__TEXT,__const` @ `0x14dcbb8` | (default graph; superseded by B at runtime) |
| B | **Node snapshot's V8 payload** (`v8::StartupData` inside `node::SnapshotData`) | Same V8 structures re-serialised **with Node's context added**: header context_count=**4**, field4=1, checksum@+8, version `14.6.202.34-node.59`@+16, spaceoffset pairs @+0x50 (`0x16e718, 0x1d17d8, 0x21d2e8, …`) | `__TEXT,__const` @ `0x1558e6f` (fileoff == vmaddr) | `0x2fa1d0` = 3,121,616 B |
| C | **Node snapshot wrapper** (`node::SnapshotData` object) | Metadata strings (version/arch/platform), B's `{data,len,ownership}`, `IsolateDataSerializeInfo`, `EnvSerializeInfo`, realm/template `PropInfo` tables, code-cache info | Built by ctor into `__DATA,__bss` static @ `0x292d1f0` (size `0x1a0`); raw tables it `memcpy`s are in `__TEXT,__const` (e.g. @ `0x1557f00`) | object 0x1a0 B + heap tables |

Also present, for V8's standalone embedded-blob machinery (used when
no custom blob is set — e.g. `node_mksnapshot` generation, and as the
embedded builtins code source):

- `_v8_Default_embedded_blob_code_` @ `__TEXT` `0xc000`,
  `_v8_Default_embedded_blob_code_size_` = `0x1efee0` (2,031,328 B)
  stored @ `__DATA_CONST,__const` `0x284ea78`;
- `_v8_Default_embedded_blob_data_` @ `__DATA_CONST,__const`
  `0x2834048`, `_v8_Default_embedded_blob_data_size_` = `0x1aa2c`
  (109,100 B) @ `0x284ea7c` (immediately after the data array).

On the default Node path, **B is what `params.snapshot_blob` receives**
(§2.3); A/C's split external form is not consulted. `tl` never needs
to distinguish A from B — it just maps the bytes; guest code picks.

Segment context (`otool -l lib/libnode.147.dylib`):

```
__TEXT       vmaddr 0x0        vmsize 0x282c000  filesize 42123264  r-x
  __text       addr 0xc000     size 0x1417aa4
  __const      addr 0x142a2e0  size 0x7f2880     ← blobs A, B, C tables (§2.2)
  __cstring    addr 0x1c1cb60  size 0xb23122
__DATA_CONST vmaddr 0x282c000  vmsize 0xc8000    filesize 819200   rw-
  __got        addr 0x282c000  size 0x8048
  __const      addr 0x2834048  size 0xbe300      ← _v8_Default_embedded_blob_data_ …
__DATA       vmaddr 0x28f4000  vmsize 0x50000    filesize 147456
  __bss        addr 0x2917e50  size 0x2911c      ← SnapshotData static @0x292d1f0
__LINKEDIT   vmaddr 0x2944000  filesize 17938096 (symtab, chained fixups, …)
```

Note the alignment gift: `__TEXT` fileoff == vmaddr, so a blob's
preferred vmaddr *is* its file offset in this dylib. `tl`'s
`map_guest` copies `filesize` bytes from `fileoff` to
`vmaddr+slide` (`src/tl.c:496`) — blob bytes land correctly iff
slide math and `filesize` (42,123,264 for `__TEXT`, which covers
`0x1558e6f+0x2fa1d0 = 0x185303f`) are right.

## 2. Embedded path, step by step (default, no flags)

### 2.1 Load time: the snapshot ctor (`___cxx_global_var_init.10`)

`nm` shows `__GLOBAL__sub_I_node_snapshot.cc` → `___cxx_global_var_init.10`
at `0x13d9088` (the `.10` is the TU's index — `libnode` has 248
`__init_offsets` entries, section `__TEXT,__init_offsets` size
`0x3e0`). Disassembly summary (verified):

- Stack probe: `mov w9,#0x7870; bl ___chkstk_darwin; sub sp,#0x7000;
  sub sp,#0x870` — a ~31 KiB frame, because the ctor materialises
  hundreds of `std::string`/`PropInfo` temporaries on the stack
  before moving them into the static. (On `tl`: the imported
  `__chkstk_darwin` is a no-op for our purposes — host stub returning
  0 is correct; our 8 MiB guest stack, `src/tl.c:2471`, needs no
  probing. See §6.3.)
- Fills the static at `0x292d1f0` (`x21`):
  ```
  [x21+0x00] = 1                          ; has_code_cache / valid flag
  [x21+0x08] = 0 (byte)                   ; has V8 blob? (set below via +0x60)
  string @+0x10 = "26.15.1"               ; SnapshotMetadata.node_version
  string @+0x28 = "arm64"                 ; .arch
  string @+0x40 = "darwin"                ; .platform
  [x21+0x58] (u32) = 0                    ; metadata tail (flags?)
  [x21+0x60] = 0x1558e6f                  ; V8 StartupData.data  ← adrp+add, slide-relative at runtime
  [x21+0x68] (u32) = 0x2fa1d0             ; V8 StartupData.raw_size
  [x21+0x70] (u32) = 1                    ; data_ownership (kOwned-side; §3.1)
  ```
  The data pointer is **computed by the ctor**, not stored as a
  file relocation: `adrp x8,0x1558000; add x8,x8,#0xe6f` → `0x1558e6f`.
  Under `tl` this yields `actual_base+0x1558e6f` automatically —
  no chained fixup is involved in pointing at blob B. (GOT entries
  *for* functions that read it are a different matter, §6.1.)
- One raw-table copy: `operator new(0xf68)` →
  `[+0x78]=alloc, [+0x80]=alloc+0xf68, [+0x88]=alloc+0xf68`
  (a `std::vector`-shaped triple at `SnapshotData+0x78`), then
  `_memcpy(alloc, 0x1557f00, 0xf68)` — 3,944 bytes from
  `__TEXT,__const` (contents: sequential u64 pairs
  `(0,0),(1,0),(2,0),…` — a raw index/external-reference table
  serialised as data, cf. `node_write_snapshot_as_array_literals=false`).
- Then ~hundreds of `basic_string` ctors for `PropInfo` entries
  (`async_wrap_ctor_template`, `binding_data_default_template`,
  `contextify_global_template`, … — the names are visible as
  literals in the ctor) building the isolate/env/realm tables at
  `SnapshotData+0x78…+0x190`. All of this is ordinary guest C++
  interpreted by `tl`; imports used: `operator new/delete`,
  `memcpy`, libc++ string/vector machinery, `__cxa_guard`/`atexit`
  registration for the static's destructor.

`SnapshotBuilder::GetEmbeddedSnapshotData()` (`0xec12b8`) is three
instructions: `adrp x0,0x292d000; add x0,x0,#0x1f0; ret` — returns
`&static_snapshot_data`. There is no lazy decode: by the time any
Node code runs, the ctor has already run (dyld semantics; under
`tl`, dep-initializer semantics — §6.2).

### 2.2 `LoadSnapshotData` (guest, in `node::Start` path)

`node::LoadSnapshotData(SnapshotData const**)` @ `0x40a3a8`:

1. Reads a path string from `PerIsolateOptions` (`[opts+0x78..]`,
   SSO-aware). **Empty (default)** → branch to `0x40a48c`:
   tests flags word `[opts+0x1d0]` bit 2 (`use_node_snapshot`);
   if clear, return 1 with `*out` untouched (no snapshot);
   if set, `x20 = GetEmbeddedSnapshotData()`, `SnapshotData::Check()`
   must pass, then `*out = x20`, return 1.
2. **Non-empty** (`--snapshot-blob <path>`, or SEA) → `fopen(path,"rb")`
   → `new SnapshotData(0x1a0)` zeroed → `SnapshotData::FromFile`
   (`0x50f00c`: `ReadFileSync(FILE*)` then `FromBlob`) → `fclose` →
   `*out = obj`, return 1. `fopen` failure prints
   `Cannot open %s` to stderr, returns 0.
3. `Check()` failure on the embedded path → return 0, `*out` unset:
   startup aborts downstream (`NodeMainInstance` with null snapshot
   expects a no-snapshot build; this bottle is not one — §4).

`ReadFileSync(FILE*)` @ `0x478c04` (verified from background
disassembly): `ftell` (assert 0) → `fseek(0,SEEK_END)` → `ftell`
(size) → `fseek(0,SEEK_SET)` → `vector<unsigned char>::__vallocate(size)`
(`operator new`) → `bzero` → `fread(ptr,size,1,file)` (assert ==1).
**No `mmap`, no `pread` chunking** — whole-file read into one
allocation. `FromFile` then calls `FromBlob(view, kOwned=0)` and
frees the buffer.

### 2.3 Isolate creation: zero-copy handoff to V8

`SnapshotBuilder::InitializeIsolateParams(snapshot_data, params)`
@ `0x5103a4` (verified):

```
if (params->snapshot_blob != nullptr) Assert(...);   // [x1+0x40]
if (params->external_references == nullptr)          // [x1+0x78]
    params->external_references = CollectExternalReferences()[0];
params->snapshot_blob = snapshot_data + 0x60;        // &SnapshotData.v8_startup_data
```

So `v8::Isolate::CreateParams::snapshot_blob` points **into** the
`SnapshotData` object (the BSS static on the embedded path, a heap
object on the file path). V8 then reads blob B directly from
`__TEXT,__const` guest memory during `Snapshot::Initialize`
(§3.3) — no intermediate copy of the 3.1 MB blob exists on the
embedded path. (Contrast `FromBlob`, §3.1, where ownership forces
exactly that copy.)

## 3. Validation: magic, metadata, version, checksum

### 3.1 Node wrapper (`SnapshotData::FromBlob` @ `0x50f068`, file path only)

Binary format read sequentially via `BlobDeserializer<SnapshotDeserializer>`
(`ReadArithmetic<T>` = bounds-checked memcpy from cursor):

1. `u32 magic` — must equal `0x0143da19`
   (`mov w9,#0xda19; movk w9,#0x143,lsl#16; cmp`), else
   `"The startup snapshot is not a Node.js snapshot blob.\n"`.
   (`SnapshotData::kMagic` @ `0x14b6978`, bytes `19 da 43 01`.)
2. `SnapshotMetadata` — node_version/arch/platform strings +
   flags; then `Check()` @ `0x50f7f4` compares each string
   (SSO-aware `memcmp` + length) against runtime constants in the
   same binary (`"v26.15.1"`, `"arm64"`, `"darwin"`), failing with
   `"Failed to load the startup snapshot because it was built with
   Node.js version %s …"` / `… architecture %s …` /
   `… platform %s …`. On the embedded path these compare against
   strings the ctor itself just wrote — identity, unless the ctor
   never ran (zeroed BSS → empty strings → mismatch → return 0).
3. `v8::StartupData` via `ReadV8StartupData(ownership)` @ `0x50ab60`:
   reads a u32 word-count, `memcpy`s the first words to a stack
   probe, reads the byte length `n`, bounds-checks against the
   remaining blob, then: if `ownership == kOwned (0)`:
   `operator new[](n)` + `_memcpy` the full `n` bytes (**the one
   large memcpy in snapshot loading, ~3.1 MB**); else
   (`kNotOwned`): `data = blob_base + cursor` — borrow, advance
   cursor by `n`. Returns `{data, n}` pair stored at
   `SnapshotData+0x60/+0x68`, ownership at `+0x70`.
4. Then `IsolateDataSerializeInfo`, `EnvSerializeInfo`, realm
   `PropInfo` vectors, async-hooks/perf/tick infos, `CodeCacheInfo`
   — each `Read<T>()` bounds-checked; any truncation sets the
   deserializer's error flag and `FromBlob` returns false.

On the embedded path steps 1–4 never execute: the ctor (§2.1) is
the serialised form, generated at build time by `node_mksnapshot`
and emitted as C++ (`FormatBlob` @ `0x50fb28` writes
`v8_snapshot_blob_data` / `…_ownership` comment blocks — see the
literal templates in `.rodata`). The *checks* in step 2 (`Check()`)
still run via `LoadSnapshotData`.

### 3.2 V8 blob header and Adler-32 (both paths)

Header layout (from `VersionIsValid`/`VerifyChecksum`/`Initialize`
disassembly + numeric verification against blob B):

| Offset | Field | Blob B value |
|---|---|---|
| +0x00 | u32 `context_count` | 4 (A: 1) |
| +0x04 | u32 flags — `can_rehash` encoded here (`<2`; nonzero ⇒ rehash allowed, passed as w4 to deserializers in `Snapshot::Initialize`) | 1 |
| +0x08 | u32 checksum (Adler-32, init 0, over `[+12, len)`) | `0x257e23f8` |
| +0x0c | u32 reserved (covered by checksum) | `0x01cf91d1` |
| +0x10 | char `version[64]` | `"14.6.202.34-node.59"` |
| +0x50 | u32 space offset pairs (RO/startup/shared/context/code ranges fed to `ExtractData`) | `0x16e718, 0x1d17d8, 0x21d2e8, 0x22d3b0, 0x23d328, 0x24d170, 0xc0de06a9(magic), …` |
| after header | context offset table (`context_count` entries; first data at `align8(0x5f + 4*context_count)`) | |

`VerifyChecksum` @ `0xb37030`: if `v8_flags.verify_snapshot_checksum`
(byte @ `v8_flags+0x6b5`, default **1** — `FLAGDEFAULT_verify_snapshot_checksum`
storage @ `0x14c8e14` begins `01 00 00 00 …`) then
`stored = *(u32*)(blob+8)`, `computed = internal::Checksum(blob+12, len-12)`,
compare. `internal::Checksum` @ `0xb36cec` is a 4-instruction
wrapper: assert `len < 2^31`, tail-call `_Cr_z_adler32(0, ptr, len)`
(zlib Adler-32, initial value **0**, not the usual 1 — the
`_Cr_z` prefix is Chromium's bundled zlib, statically linked
*inside* `libnode`, so `tl` never provides this function; guest
code computes it by interpreting the call). Numerically verified
on the bottle:

```
zlib.adler32(blob_B[12:], 0) == 0x257e23f8 == *(u32*)(blob_B+8)   ✓
```

(The naive `adler32(...,1)` gives `0xca0323f9` — mismatch. If
anyone re-implements the canary in `tl`, init=0 is essential.)

`VersionIsValid` @ `0xb36d34`: `len > 0x50`, then
`strncmp(blob+0x10, Version::GetString(), 0x40) == 0`. String is
compile-time `14.6.202.34-node.59` in this build (V8 14.6.202.34,
Node respin .59 — cf. agent 06's `.33`).

### 3.3 `Snapshot::Initialize` (guest, per isolate)

@ `0xb36ddc`: reads `isolate+0x1410` (`snapshot_blob`),
`VersionIsValid` else `V8_Fatal("Version mismatch …")`;
`VerifyChecksum` else fatal; then `ExtractData(blob, from, to)`
per space (bounds-checked vs `raw_size`, returns `blob+from` +
length) and hands RO/startup/shared vectors to
`ReadOnlyDeserializer` / `StartupDeserializer` /
`SharedHeapDeserializer`, which allocate heap pages (§6.4) and
copy/fix up objects out of the blob. Deserialization proper is
agent 06 §Phase 7; the snapshot-specific part ends at handing
over three `{ptr,len}` vectors into `__TEXT,__const`.

### 3.4 Code cache (`node_use_node_code_cache=true`)

`CodeCacheInfo` is part of `SnapshotData` (§3.1 step 4): bootstrap
JS bytecode precompiled at mksnapshot time. `BuildCodeCacheFromSnapshot`
@ `0x51276c`, `WithoutCodeCache(flags)` @ `0x512704`+ — the
`--no-node-snapshot`/code-cache-less fallback re-parses internal
JS, which for this bottle means *nothing* (no JS files on disk,
§4). Treat code-cache presence as part of the snapshot contract.

## 4. `--without-snapshot` vs snapshot path — Homebrew build

### 4.1 What the formula actually does (`.brew/node.rb`, verified)

```ruby
args = %W[
  --prefix=#{prefix}
  --without-npm
  --with-intl=system-icu
  --shared
  --openssl-use-def-ca-store
  --disable-single-executable-application
]
# + --shared-<flag>[=-includes/-libpath] for abseil, ada, brotli, cares,
#   ffi, hdr-histogram, highway, http-parser(llhttp), libuv, merve,
#   nbytes, nghttp2, openssl, simdjson, simdutf, sqlite, uvwasi,
#   zlib (macOS: system), zstd   (devendored from deps/)
args << "--enable-lto" if OS.mac? && ENV.compiler == :clang && build.bottle?
```

No `--without-snapshot` (or `--without-node-snapshot`), no
`--without-inspector`, no V8 snapshot-disabling flag anywhere.
Caveat in formula: *"Single Executable Application is disabled as
it doesn't work with shared libnode"* — hence `--disable-single-executable-application`
and the 33 KiB `bin/node` stub + separate `libnode.147.dylib`.
`config.gypi` in the bottle confirms the resulting configuration:

```
"node_use_node_snapshot": "true",
"node_use_node_code_cache": "true",
"node_write_snapshot_as_array_literals": "false",
"node_use_bundled_v8": "true",   "node_use_v8_platform": "true",
"v8_use_siphash": 1,  "v8_random_seed": 0,  "v8_enable_maglev": 1,
"v8_enable_pointer_compression": 0,  "v8_enable_sandbox": 0,
"v8_enable_external_code_space": 0,  "v8_enable_temporal_support": 1,
"v8_enable_extensible_ro_snapshot": 0,  "v8_enable_lite_mode": 0,
"v8_enable_i18n_support": 1, "v8_enable_inspector": 1, "v8_enable_webassembly": 1,
```

### 4.2 Build-time difference

| | Snapshot build (Homebrew, this bottle) | `--without-snapshot` build |
|---|---|---|
| `node_mksnapshot` tool | Built and **run on the build machine** (same arch as target): starts a throwaway V8 isolate, runs Node bootstrap JS, serialises context+bindings+bytecode via `SnapshotCreator`, emits `node_snapshot.cc` (blob B bytes + `SnapshotData` static ctor §2.1) and V8's own snapshot source | Not built/run; `SnapshotBuilder::GetEmbeddedSnapshotData()` returns an **empty** `SnapshotData` (flags bit clear) |
| `libnode` contents | Blob in `__TEXT,__const` (§1), ctor, code cache | No blob; internal JS (`lib/internal/bootstrap/*` etc.) compiled from bundled sources at first run |
| Runtime startup | `LoadSnapshotData` → embedded (§2.2.1) → `Check` → zero-copy V8 blob → deserialize → context with `process` already built | `LoadSnapshotData` returns no-snapshot → empty context → bootstrap JS parsed+compiled per process (~2–5× slower native startup; under `tl` the difference is larger, agent 06 §6) |
| V8's own snapshot (blob A) | **Present in both** — `--without-snapshot` is a Node-layer switch only. V8 always embeds/externally provides its startup snapshot unless built with external startup data, which Homebrew does not | same |
| On-disk JS | Bottle `lib/` contains **only** `libnode.147.dylib` (npm lives in `libexec/`); no `lib/internal/*.js` to fall back to | Bundled JS is compiled into the binary as source strings regardless (that's how no-snapshot boots) |

### 4.3 Runtime difference users can force on this bottle

`--snapshot-blob <file>` / `--build-snapshot` (§2.2.2) replace the
embedded `SnapshotData` with a file-loaded one (magic+metadata
checked, V8 payload copied out — §3.1). `--no-node-snapshot`
(flags bit 2 clear in `LoadSnapshotData`) skips the embedded blob
entirely and boots from … the code-cache/JS embedded by the
snapshot build path — in practice degraded/broken for this bottle
since bootstrap exists only as snapshot bytecode+objects.
`tl` must pass argv through verbatim (§5) and support the file
path's plain stdio (§6.5); it must **not** "helpfully" strip or
inject snapshot flags.

## 5. V8 flags: what must match, what `tl` must (not) do

Two families matter. Confusing them causes "works on my build,
fatals under tl" bugs.

### 5.1 Compile-time (baked at mksnapshot time — `tl` just must not lie)

`config.gypi` above is the contract blob B was serialised under.
Layout-affecting bits, all **off** in this bottle (contrast agent
06, which assumed upstream defaults): pointer compression **0**,
sandbox **0**, external code space **0**, shared cage **0**,
extensible RO snapshot **0**, lite mode **0**. Consequences:

- No 1 TB sandbox reservation, no pointer-compression cage: heap
  reservation shapes are the classic GB-class `mmap` commits of
  agent 07 strategy B, not strategy A. (`tl` still needs agent
  07's registry work for correctness/perf, but this bottle will
  not exercise `MAP_JIT`/APRR paths.)
- 64-bit tagged pointers in the serialised heap: deserializer
  fixups write full guest VAs. Tl's identity mapping
  (guest VA == host VA in registered regions) is exactly what
  this assumes — a sliding/relocating loader that rewrote blob
  pointers would corrupt it; we don't.
- `v8_use_siphash=1`: string hashing uses SipHash keyed by the
  hash seed (next §).
- `v8_random_seed=0`: blob was serialised with seed 0 baked for
  mmap-hint purposes; runtime `--random-seed` only re-seeds the
  hint RNG, not the heap layout.

*Nothing in `tl` may patch these*: don't rewrite flag defaults,
don't "fix" sysctl answers to claim compression/sandbox features
(cf. `hw.optional.*` handling, `src/tl.c:876–879`).

### 5.2 Runtime flags affecting deserialize

| Flag / input | Default (this bottle) | Effect on snapshot deserialize | `tl` obligation |
|---|---|---|---|
| `verify_snapshot_checksum` (`--no-verify-snapshot-checksum` to off) | 1 (`v8_flags+0x6b5`) | Gates §3.2 Adler check. Off ⇒ corruption may boot into garbage heap instead of failing loudly | Load bytes faithfully; never strip user flag. (Optional canary §6.6) |
| `hash_seed` (`--hash-seed=<n>`, 0=random) | 0 → drawn from entropy at isolate init (`FLAGDEFAULT_hash_seed` @ `0x14c8df8` = 0) | Blob header field4=1 ⇒ `can_rehash`: if runtime seed ≠ baked seed, deserializer rehashes all strings (SipHash). Works under `tl` iff entropy is real | Trampoline `getentropy`/`arc4random_buf`/`/dev/urandom` to host (agent 06 §5.7). Never stub to a constant *and* never forward a host x86 `NODE_OPTIONS=--hash-seed` blindly — env is passed as-is (§5.3), which is correct: user asked for it |
| `random_seed` (`--random-seed`) | 0 | `VirtualAddressSpace::SetRandomSeed` only; no layout effect | Pass through |
| `rehash_snapshot` | on | As above | Pass through |
| `--max-old-space-size`, `--max-semi-space-size`, … | 0 ⇒ `ConfigureDefaults(hw.memsize)` | Sizes heap reservations *around* deserialized objects; does not change blob bytes | `hw.memsize` via guest-profile sysctl (agent 06 §3); currently falls through to host in `src/tl.c:890` — acceptable (host RAM) |
| `--jitless`, `--max-opt`, Maglev/TurboFan toggles | on (Maglev) | No effect on deserialize; huge effect on interpreted-bootstrap cost (agent 06 §6.1) | Recommended bring-up env: `NODE_OPTIONS=--jitless` — `tl` must propagate `NODE_OPTIONS` from guest envp (it copies host environ to guest stack, `src/tl.c:2482–2483`) |
| `--snapshot-blob`, `--build-snapshot`, `--build-snapshot-config`, `--node-snapshot`/`--no-node-snapshot`, `--worker-snapshot` | off / on | §2.2.2 / §4.3 paths. `--build-snapshot` *writes* a blob (guest `SnapshotBuilder::Generate` + mksnapshot binding) | File path: generic stdio trampolines suffice (§6.5). `--build-snapshot`: out of scope — fail loud, don't half-emulate |
| `NODE_OPTIONS`, `NODE_DISABLE_…` env | — | Parsed by guest Node before V8 exists | Copy-out to guest stack (current `src/tl.c:2482` does this); don't filter by host arch |

### 5.3 The one forwarding hazard

`tl`'s bootloader copies the **host's** `environ` into the guest
stack (`src/tl.c:2478–2483`). On an Intel dev machine that env may
contain x86_64-oriented `NODE_OPTIONS` (e.g. `--jitless` is fine;
`--hash-seed` from an x86 test harness is fine functionally —
rehash handles it). The dangerous case is a *host* `DYLD_*` /
`NODE_PATH` pointing at x86_64 modules: guest `require` would load
x86 `.node` addons and fault interpreting them as guest code —
loud exit 126/139, correctly diagnosable, not a snapshot issue.
Snapshot-wise: pass env through, document it, move on.

## 6. What `tl` must provide — mapped to current `src/tl.c`

### 6.1 Loader: segments, slide, fixups (mostly ✓)

`map_guest` (`src/tl.c:478–503`): reserve span `PROT_NONE`, per
segment `mmap(MAP_FIXED, RW)` + `memcpy(filesize)` + `mprotect(initprot)`,
`add_region`. For `libnode`:

- `__TEXT` (42 MiB, RX after mprotect): holds blob A/B and the
  ctor's raw tables. Interpreter reads via `rd_mem` (memcpy from
  host pages) — host RX is fine for reads; no guest store targets
  `__TEXT` bytes. ✓
- `__DATA_CONST` (RW): holds `_v8_Default_embedded_blob_data_`.
  Chained fixups (`LC_DYLD_CHAINED_FIXUPS`, formats handled in
  `apply_image_binds`) rewrite GOT/pointer slots *outside* the
  blob array; the array bytes themselves contain no pointers.
  Risk is a fixup stream that writes past `__const` bounds into
  the blob — would trip §3.2 checksum as a guest fatal. Loader
  canaries (§6.6) localise this instantly.
- `__DATA,__bss`: SnapshotData static zeroed here; ctor fills it.
  `filesize < vmsize` zero-fill is done by the anonymous `mmap`. ✓

Fat binaries: select arm64 slice before `map_guest` (existing
behaviour); blob A/B are slice-relative, version string in §3.2
catches a wrong-slice load immediately.

### 6.2 Dep initializers: the snapshot ctor must run, once, after binds (⚠ verify)

`libnode` is a **guest dep** of `bin/node` (`@rpath/libnode.147.dylib`;
`is_system_libname` `src/tl.c:2367` does not match it — correct).
Its 248 `__init_offsets` entries are collected in `dep_phase1`
(`src/tl.c:2343–2345`: `g_image_actual + arr[i]`, slide-safe) and
executed in `run_mode` (`src/tl.c:2508,2522–2528`) **after**
`dep_phase2` binds and main binds, each with `x30=0`, registers
saved/restored. `___cxx_global_var_init.10` is one of them; the
ctor's imports (`operator new`, `memcpy`, libc++ strings,
`__cxa_guard_*`, `__cxa_atexit`) resolve against binds applied in
phase 2. Execution order within `libnode` is `__init_offsets`
array order — the snapshot TU is early (`.10`), before most
binding ctors that *use* `SnapshotData`, matching dyld.

Hazards (agent 02 §2.2–2.3, restated for this file):

- **512-entry cap** (`src/tl.c:2345,2507`): `libnode` alone
  contributes 248; Homebrew's ~19 shared deps (icu4c, openssl@4,
  libuv, abseil ×8, …) each contribute theirs. Total plausibly
  exceeds 512, and overflow is **silent** (`ninits<512` guards).
  If the snapshot ctor entry is cut off — or any lib it depends
  on is — `SnapshotData` stays zeroed and `Check()` fails (§3.1).
  *Mitigation/first check:* run with `TL_DEBUG_INITS=1`
  (`src/tl.c:2521` dumps the final list) and confirm the libnode
  snapshot-ctor address is present and executed before `main`.
  Proper fix is agent 02 §4 (per-image records, loud caps,
  topo order); for snapshot bring-up, raising/logging the cap
  is the minimum.
- `__mod_init_func` capture in `dep_phase1` reads pre-bind slots
  (agent 02 §2.2) — not applicable to `libnode` (modern
  `__init_offsets`, slide-invariant), applicable to any older
  dep in the closure. Keep in mind when bisecting ctor faults.
- Exactly-once: if `libnode` were reached twice (main-as-dep),
  the ctor would re-run: `operator new` leaks the old tables,
  strings reassign — mostly benign but `__cxa_atexit` double-
  registers the static dtor (double-free at exit). Dedup by
  realpath exists for deps; main-as-dep seeding is agent 02 §4.4.

### 6.3 Guest stack + `__chkstk_darwin` (✓ with one check)

Ctor frame ≈ 31 KiB + nested `basic_string`/`vector` ctor calls
(each maybe a few hundred bytes × depth ~5). Guest stack is
8 MiB (`src/tl.c:2471–2476`, guard page below, `add_region`).
Ample. `__chkstk_darwin` (imported, called with `w9=0x7870`):
if `tl` resolves it to the host x86_64 symbol, the host function
probes the *host* stack — harmless; if unresolved,
`resolve_symbol` falls back to `host_stub` returning 0
(`src/tl.c:166–168`) — also harmless (no probing needed: our
stack pages are committed RW). Either way correct. The same
applies to the other `__chkstk_darwin` callers in V8
deserializer code.

### 6.4 Large copies during deserialize (✓ generic path; watch inlined NEON)

Three distinct copy shapes, three `tl` mechanisms:

1. **Imported `_memcpy` (generic trampoline).** No special case
   for `memcpy`/`memmove`/`memcmp`/`memset` in
   `host_call_dispatch` — they fall through to the generic
   SysV marshaller: GP args `x0=dst, x1=src, x2=len` → host call →
   `rax` (dst) back to `x0`. Used by: ctor 3,944 B table (§2.1),
   `FromBlob` 3.1 MB payload (§3.1, file path only),
   `ReadV8StartupData` word-probe, deserializer bulk copies where
   the compiler chose a call. Requirements: both pointers are
   identity-mapped host VAs (guest `__TEXT` actual-base-relative,
   or host-heap `operator new` result — §6.4 item 3), `len` fits
   a GP register (3.1 MB trivially), no size cap exists on this
   path. The corresponding guest-import stubs in `libnode`
   (`_memcpy` stub @ `0x1427f68` etc.) branch via GOT to the
   trampoline — binds must be applied (§6.2) or the stub jumps
   into a pre-fixup slot.
2. **Guest-inlined copies (NEON pairs).** V8 deserializer page
   copies and string rehash loops are compiled in `libnode`
   itself: `ldp/stp q`, `ldur q`, scalar tail loops — interpreted
   instruction-by-instruction through `rd_mem`/`wr_mem`
   (`src/tl.c:78–89`, permissive `CHECK_MEM` + sigsetjmp recover).
   Requirements: source (`__TEXT`/`__DATA_CONST` regions) and
   destination (heap pages from §6.5) both registered;
   16-byte ops crossing a page/region boundary must decode
   correctly (existing vector load/store handling, agent 16).
   Cost is interpreter throughput, not correctness: ~3.1 MB ÷
   16 B ≈ 200k vector iterations plus per-object fixup work —
   negligible next to bootstrap JS (agent 06 §6.1).
3. **Allocations backing the copies.** `operator new` /
   `operator new[]` in guest code are imported from libc++/libSystem
   and trampolined to the **host** allocator today, so e.g. the
   ctor's 3,944 B table and (file path) the 3.1 MB buffer are host
   heap pointers stored in guest objects. Later guest reads go
   through `rd_mem`'s try-and-recover path (host heap is readable
   in-process; `CHECK_MEM` deliberately still tries). This works
   today and is *why* snapshot loading can succeed before agent
   06's G2 (guest-arena malloc) lands — but it is fragile: any
   future tightening of `rd_mem` to registered-regions-only will
   break it unless malloc moves to the guest arena first. Flag
   this coupling explicitly in any `CHECK_MEM` tightening PR.

`memcmp` in `Check()` (§3.1) is the same generic trampoline with
the same identity-mapping requirement — source is the BSS static
(guest VA) or blob buffer (host heap), dest is a string literal in
`__TEXT,__cstring` (guest VA). ✓ under current permissive model.

### 6.5 Guest `mmap` for heap pages (agent 07 registry; snapshot adds no new shapes)

Deserialize allocates RO/startup/shared heap pages via V8's page
allocator → guest `mmap`/`mprotect`/`madvise` (`tl` dispatch
`src/tl.c:928–932` forwards to host `mmap` verbatim and
`add_region`s `[r, r+len)`). For this bottle (agent 07 strategy
B, no sandbox/compression): `PROT_NONE` reservations + `MAP_FIXED`
RW commits + `PROT_READ` RO pages, sizes in the 256 KiB–256 MiB
class. Known gaps remain agent 07's: overlapping commits append
regions (256 cap, `src/tl.c:60–68`), forwarded `mprotect` to RX
would fault later patch stores, `MAP_FIXED` unchecked. None of
these are *snapshot-specific* — but deserialize is the first
workload that exercises them at scale, so expect `tl` bring-up
failures here before any snapshot-format problem. The embedded
blob itself is never `mmap`ped by the guest (§2): no `MAP_JIT`,
no file mapping, no `mach_vm_remap` of blob B on this path
(builtins-code remap is agent 07 §4.4, strategy-dependent).

File path (`--snapshot-blob`): `fopen/ftell/fseek/fread/fclose`
generic trampolines; guest `FILE*` is an opaque host `FILE*`
returned in `x0`, consumed only by host stdio — correct under
identity model. `fread` destination is the host-heap vector
buffer (§6.4.3) — host `fread` writes it directly, fine.

### 6.6 Optional `tl`-side canary (recommended, cheap)

Before running `main`, `tl` could (host-side, ~10 ms) replicate
§3.2 for libnode specifically: locate `__TEXT,__const`, read the
ctor-written pointer… simpler: directly adler32 the bytes at
`slide+0x1558e6f` length `0x2fa1d0` with init 0 and compare to
`*(u32*)(pt
...[truncated 1109 chars]