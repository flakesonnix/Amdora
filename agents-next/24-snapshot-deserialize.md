# 24 — V8 snapshot deserialize: concrete demands on `tl` (memcpy sizes, NEON copies, hash-seed entropy, Adler-32 init 0)

| | |
|---|---|
| Agent | 24/50 — `agents-next`, snapshot-deserialize requirements |
| Scope | What V8's `Snapshot::Initialize` + Node's wrapper (`SnapshotData::Check`/`FromBlob`) concretely demand from `tl` during Node 26 startup-snapshot deserialization: every large/small copy and which mechanism serves it (host loader, generic import trampoline, guest-inlined NEON), how the hash seed must be drawn (entropy), and how the Adler-32 checksum must (not) be handled. Heap-page `mmap` shapes are agent 07's territory and are only touched where they intersect copies (§6). |
| Inputs | `agents-node/14-node-snapshot.md` (primary: blob inventory, ctor, validation addresses, §6 copy analysis); `agents-node/06-v8-startup.md` §Phase 7 + §5 item 7 (deserialize order, entropy); `agents-node/16-simd-cpu-detect.md` §2/§5 (NEON subset status); current `src/tl.c` (anchors below — line numbers verified against the working tree today; they drift). |
| Evidence | Bottle at `/tmp/brew-arm/node/26.15.1_2/`: blob B re-verified numerically in Python (`adler32(blob[12:],0)==0x257e23f8==stored`, §5); `nm -u libnode.147.dylib` import list (§2, §4); mnemonic scan of `_Cr_z_adler32` (205 insns, §5). No Node run under `tl` claimed. |

**Verdict up front:**

1. **Default (embedded) path needs three copy mechanisms, all of which must work — only one is a guest `memcpy` call.** (a) `tl`'s own loader `memcpy`s `__TEXT` (42,123,264 B) host-side; guest code then reads blob B zero-copy. (b) Imported `_memcpy`/`_memmove`/`_memset`/`_memcmp` trampoline to host libSystem — sizes 3,944 B (ctor) up to ~3.1 MB (file path only). (c) Guest-inlined NEON/GP copies inside the deserializer. Missing any one fails loudly at distinct, diagnosable points (§1).
2. **The single most dangerous `tl` behaviour for deserialize is the `host_stub` fallback** (`src/tl.c:146`, applied at `:244–246`): an unresolved memory or entropy import returns 0 and does nothing — silently. For `_memcpy` that is "success, no bytes copied"; for `_arc4random_buf` that is "success, buffer untouched". Demand: these names must never resolve to the stub; fail loud (exit 126) instead (§2.2, §4.3).
3. **NEON copy demand is narrow and mostly already decoded** — `LDP/STP Q` and `LDR/STR Q/S/D/B/H` (unsigned-imm/unscaled/pre/post) in `libnode`'s own code. Two gaps remain load-bearing: register-offset SIMD loads/stores (`goto undef`, exit 126, `:1920`) and multi/single-structure `LD1/ST1` (no handler at all). The pair handler also bypasses the fault-arming the single handler has (§3).
4. **Hash seed: real entropy, drawn via `_arc4random_buf` (the only entropy import `libnode` actually makes — there is no `_getentropy`).** Current `tl` resolves it correctly by accident of generic `dlsym`; nothing may stub it to a constant, and `--hash-seed`/`--rehash-snapshot` must pass through untouched (§4).
5. **Adler-32 init 0 is guest-internal (`_Cr_z_adler32`, a local `t` symbol in `libnode`) — `tl` must provide nothing, and must not "help".** No import exists to trampoline; no host-side shortcut should be keyed on the name; a `tl`-side canary replicates 14 §6.6 only with init **0** (init 1 gives `0xca0323f9` ≠ stored `0x257e23f8` → guaranteed guest `FATAL`, §5).

---

## 1. Copy inventory: three mechanisms, exact sizes

From 14 §1–§3 (blob B: `__TEXT,__const` preferred `0x1558e6f`, length `0x2fa1d0` = 3,121,616 B, re-verified today):

| # | Site | Size | Mechanism under `tl` | Demand |
|---|---|---|---|---|
| 1 | Loader `map_guest`: `memcpy(actual, g_file+g_slice_off+fileoff, filesize)` (`src/tl.c:574`) for `__TEXT` | 42,123,264 B (covers blob B end `0x185303f`) | Host-side, before any guest code | `filesize`/`fileoff`/slide math exact; wrong fat slice is caught later by version string (14 §3.2), not here |
| 2 | Snapshot ctor `___cxx_global_var_init.10`: `_memcpy(alloc, 0x1557f00, 0xf68)` (14 §2.1) | 3,944 B | Guest → imported `_memcpy` → generic trampoline (§2); `alloc` is host-heap `operator new(0xf68)` result | dst may be a host-malloc pointer stored in guest object; src is guest `__TEXT` VA. Both must be dereferenceable by the host call (§2.1) |
| 3 | `FromBlob` file path only: `ReadV8StartupData` `operator new[](n)` + `_memcpy` of full V8 payload (14 §3.1 step 3); fed by `ReadFileSync`'s single `fread(ptr,size,1,file)` (14 §2.2) | ~3.1 MB class (V8 payload `n`; wrapper adds metadata/tables) | Generic stdio trampolines + generic `_memcpy` | One allocation, one read, one copy — no chunking, no `mmap`. `fread` element-size=`size`, count=1 must survive SysV marshaling verbatim |
| 4 | `ReadV8StartupData` word probe: reads u32 word-count, copies first words to a stack probe, reads byte length `n`, bounds-checks (14 §3.1 step 3) | ≤ a few words (header-sized) | Imported `_memcpy` to guest stack, or inline loads | Stack buffer is a registered guest region; trivially satisfied |
| 5 | `Snapshot::Initialize` → `ExtractData` per space (14 §3.3): returns `{blob+from, to-from}` vectors into `__TEXT,__const`; header pairs @ blob+0x50 in this bottle: `0x16e718, 0x1d17d8, 0x21d2e8, 0x22d3b0, 0x23d328, 0x24d170, 0xc0de06a9(magic), …` (re-read today) | Spans partition most of the 3,121,616 B; **no copy yet** — deserializers then allocate pages and copy/fix up out of these spans | Guest code only | `tl` demand is purely "blob bytes are where the ctor's `adrp+add` pointer says" (slide-exact, no fixup rewrite of blob bytes, 14 §6.1) |
| 6 | Deserializer bulk materialisation: RO/startup/shared page copies + per-object fixups, string/array backing-store copies (agent 06 §Phase 7; 14 §3.3, §6.4) | Bounded by ~3.1 MB total payload; individual copies from 8 B field stores to page-size chunks | Mix: imported `_memcpy` where the compiler emitted a call; guest-inlined NEON/GP sequences where it didn't (§3) | Both mechanisms must accept (guest-VA src in `__TEXT`/`__DATA_CONST`) × (dst in guest `mmap` heap pages **or** host-heap allocation) |
| 7 | `SnapshotData::Check()` string compares (`memcmp`, SSO-aware) (14 §3.1 step 2) | 7–8 B strings (`"26.15.1"`, `"arm64"`, `"darwin"`) | Imported `_memcmp` generic trampoline | src = BSS static or blob buffer, dst = `__TEXT,__cstring` literal — same identity-mapping demand as #2 |

Embedded-blob sizes that are *not* copied on this path (for the record, 14 §1): `_v8_Default_embedded_blob_code_` 2,031,328 B @ `__TEXT 0xc000`, `_v8_Default_embedded_blob_data_` 109,100 B @ `__DATA_CONST 0x2834048`. Builtins code is remapped/used later (agent 07 §4.4), not memcpy'd during deserialize.

## 2. Imported memory functions: generic trampoline, with a stub hazard

### 2.1 What the guest actually imports (verified today)

`nm -u /tmp/brew-arm/node/26.15.1_2/lib/libnode.147.dylib` filtered for memory/entropy names:

```
_CRYPTO_memcmp   _arc4random_buf   _memcmp   _memcpy
_memmove         _memset           _memset_pattern16
```

No `_getentropy`, no `_getrandom`, no `_adler32` (see §5), no `bcopy`. `_memset_pattern16(dst, pattern16, len)` is Darwin-specific and present in host libSystem — same generic forwarding applies.

### 2.2 Mechanism and demands

`host_call_dispatch` (`src/tl.c:948–1207`) has **no special case** for any of these names. They fall through to the generic tail (`:1187–1206`): copy `x0..x5`, `tl_host_call(fn, …)`, `rax → x0`, `pc := x30`. `resolve_symbol` (`:202–251`) finds them in host `libSystem.B.dylib` by `dlsym`. Demands this places on `tl`:

1. **Return-value ABI:** `memcpy`/`memmove`/`memset` return `dst` in `x0` — the generic path delivers host `rax`, which is `dst`. ✓ Correct by construction; any future "optimisation" that special-cases these names must preserve it (deserializer code does use the return value).
2. **Size:** `len` arrives in `x2` as a full GP value; 3,944 B and ~3.1 MB both fit trivially; there is no size cap, no staging buffer, no copy-in/copy-out on this path. ✓
3. **Pointers are identity host VAs.** Guest segment actuals (slide applied) and host-heap allocations (`operator new` trampolined to the host allocator) are both directly dereferenceable by the host call. This is true today and is *load-bearing*: **any tightening of `rd_mem`/`CHECK_MEM` to registered-regions-only (`src/tl.c:111–139`; `CHECK_MEM` at `:126` is currently a deliberate no-op that "still tries") breaks #2/#3/#6 above unless guest `malloc` moves to a guest arena first** (14 §6.4 item 3 — restated because deserialize is where it bites first, before bootstrap JS).
4. **Overlap:** `memmove` semantics are delegated to the host implementation. ✓ No guest-side staging needed.
5. **THE hazard — silent stub success.** If `dlsym` ever fails (renamed symbol, wrong library searched, `_memcpy_chk`-style variant not in libSystem), `resolve_symbol` substitutes `host_stub` (`:146`, `:244–246`), which returns 0. For `_memcpy` the guest then proceeds as if `len` bytes were copied. Downstream symptom is not "memcpy failed" but a corrupted heap surfacing as checksum mismatch or a wild-pointer fault hundreds of thousands of steps later. **Demand: memory-function and entropy names (`memcpy`, `memmove`, `memset`, `memcmp`, `_memset_pattern16`, `CRYPTO_memcmp`, `arc4random_buf`, and any `*_chk` memory variant that appears in a future bottle) must resolve to a real host function or `tl` must exit 126 naming the symbol.** Cheap check today: `TL_TRACE_IMPORTS=1 … | grep -E 'memcpy|memmove|arc4random'` and confirm `-> host …`, never `-> stub returning 0` (the stub path already logs that phrase at `:245` when tracing).

## 3. Guest-inlined NEON copies inside the deserializer

### 3.1 Why they exist at all

Imported `_memcpy` runs the **host x86_64** implementation — guest NEON memcpy code is never interpreted for call sites. But `libnode`'s own compiled code (deserializer page/string copies, fixed-size field copies, the checksum loop §5) contains inlined vector sequences. Clang arm64 emits for these, in decreasing order of frequency:

- `LDP/STP Q` — 32 B per instruction, signed-offset/pre/post-index;
- `LDR/STR Q` — 16 B, unsigned-immediate / unscaled / pre-post;
- `LDR/STR S/D/H/B` and GP `LDP/STP` — scalar tails and field fixups;
- DUP/MOVI splats and vector logic in adjacent loops (rehash, §4) — copy-adjacent, not copies themselves.

### 3.2 Current `tl` coverage (verified in `src/tl.c`)

| Form | Handler | Status |
|---|---|---|
| SIMD load/store pair (`LDP/STP Q`, also S/D-width by `opc`) | `:1863–1881` — `bytes = opc==0?4:opc==1?8:opc==2?16`, modes signed-offset via `addr=base+off`, post/pre writeback `mode==1\|\|mode==3` | ✓ decoded. **But:** bare host `memcpy` to/from `(void*)(uintptr_t)addr` (`:1873`, `:1877`) with **no `in_regions` check and no fault-arming** — see §3.3 |
| SIMD single load/store (`LDR/STR Q/S/D/H/B`, unsigned-imm, unscaled, pre/post) | `:1914–1936` — `bytes=(size==0&&(opc>>1)==1)?16:(1<<size)` | ✓ decoded, fault-armed (`g_fault_armed=1` + `sigsetjmp` at `:1927`/`:1931`) |
| SIMD register-offset load/store (`LDR Q [Xn, Xm, LSL #n]`) | `:1920`: `if(((insn>>21)&1)) goto undef; /* register-offset SIMD deferred */` | ✗ → `undef:` diagnostic + exit 126 (`:2283–2285`) |
| Single/multi-structure (`LD1/ST1` ×1–×4, `LD2–LD4/ST2–ST4`, `LD1R` replicate) | no handler (encoding class `0x4C/0x4D…` matches no ASIMD block at `:1511+`) | ✗ → exit 126. Agent 16 §5 agrees ("missing — tl has single-reg `LD1/ST1` and `LDP/STP Q` only" is itself generous: the single-reg forms present are `LDR/STR Q`, §5-P1 table) |
| GP pair/scalar copy loops | `:1882–1902` (pair), `rd_mem`/`wr_mem` `:127–139` | ✓ (region-checked fast path, permissive fallback for host heap) |

### 3.3 Demands and the pair-handler asymmetry

1. **Register-offset SIMD is the likeliest deserialize blocker of the NEON family.** A loop written as `for (i…) ((v128*)dst)[i] = ((v128*)src)[i]` *can* be emitted with a register offset when the compiler does not strength-reduce the index into a post-increment. Whether V8's deserializer in this bottle does so is a disassembly question, not an assumption: audit method in §7. If present anywhere on the deserialize path, register-offset `LDR/STR Q` (and S/D/B/H) must be implemented in the `:1914` block — it is a ~10-line addition in the existing style (compute `addr = base + (get_reg(rm,1,0) << shift)`, sign/extend per `option`/`S` bits), with the same fault-arming as its neighbours.
2. **Structure loads (`LD1/ST1`) are demand-by-audit, not demand-by-default.** Nothing in 14's trace of the deserialize path shows intrinsics-style code; V8's serializer/deserializer is plain C++ pointer arithmetic. But Chromium's bundled zlib and any `vld1q`-using helper could surprise. Same audit (§7); do not implement speculatively, do not advertise features that would *select* such kernels (agent 16 §4 policy: advertise `min(real Apple Silicon, tl subset)`).
3. **Pair handler fault asymmetry (fix recommended, behaviour change is nil for valid guests).** The pair path at `:1873/:1877` does direct host `memcpy` without `g_fault_armed`/`sigsetjmp`, unlike the single path (`:1927–1932`) and `rd_mem`/`wr_mem`. Consequences: (a) a valid 16 B+16 B access that *crosses a page boundary* works iff both host pages are mapped — true for guest segments and host heap, so the common deserialize cases pass; (b) an *invalid* address kills the process via `fault_handler` → `_exit(128+11)` (`:54–57`) with **no `tl` diagnostic** (no faulting addr/pc line), instead of the `guest memory fault reading … at pc=…` exit-139 path. Demand: arm the pair handler identically (snapshot `addr`/`addr+bytes` into the 16 B buffers under one `sigsetjmp`), keeping the current permissive "try host memory regardless of registry" semantics — do **not** add an `in_regions` gate here, or host-heap destinations (§1 #6) regress.
4. **Unaligned accesses are free.** The interpreter implements vector loads/stores with host `memcpy` (`:1873`, `:1928`), so unaligned 16 B accesses (the norm for deserialized object copies at odd offsets into pages) work. No alignment demand on `tl`; do not add alignment traps.
5. **Throughput is a non-issue.** Worst case ~3.1 MB ÷ 16 B ≈ 195k vector iterations plus fixup work — three orders below bootstrap-JS interpretation cost (agent 06 §6.1). No copy-path fast path is needed for correctness; if a future block-cache wants one, deserialize is still not where the time goes.

## 4. Hash-seed entropy: `_arc4random_buf`, real bytes, rehash semantics

### 4.1 The flow (14 §5.1–§5.2, agent 06 §Phase 7)

- This bottle: `v8_use_siphash=1`, `v8_random_seed=0`, `FLAGDEFAULT_hash_seed = 0` (14 §5.2). Seed 0 means "draw at isolate init".
- Blob B header u32 @+4 = 1 ⇒ `can_rehash=1`: if the runtime seed differs from the baked seed, the deserializers rehash every string in the snapshot with SipHash keyed by the runtime seed (06 §Phase 7). This is a *supported* path, not an error — but it only produces a consistent heap if the runtime seed is a real, stable-within-the-process value.
- The seed and the mmap-hint RNG are drawn from the OS entropy source before/at deserialize (06 §5 item 7: "`getentropy`, `arc4random_buf`, `getrandom`-style reads, `/dev/urandom` … Never stub to a constant").

### 4.2 What `libnode` actually imports, and what `tl` does today

Verified today: the entropy import is **`_arc4random_buf`** — full stop. No `_getentropy`. (`/dev/urandom` `open`/`read` remains a possible fallback inside libc++-linked helpers, and rides generic stdio trampolines if taken; guest fd = host fd, same table, correct.)

Current `tl` handling: no special case in `host_call_dispatch`; `resolve_symbol` `dlsym`s `arc4random_buf` from host `libSystem.B.dylib` (present on Intel macOS) and the generic trampoline fills the guest buffer **in place** — host writes directly to the guest VA. Correct today, by genericity rather than by design.

### 4.3 Demands

1. **Never the stub (§2.2 applies with full force).** `host_stub` returns 0 = "success" and leaves the buffer untouched (zeroed BSS or stale stack). V8 would then hash with seed-material-that-happens-to-be-there — most likely 0. The process boots; hash-flooding resistance is silently zero; a second draw may read different stale bytes and desynchronise. **Demand: `_arc4random_buf` (and `_getentropy`/`_arc4random` if a future bottle imports them) resolving to `host_stub` must be a loud exit 126.** Preferable implementation: explicit `host_call_dispatch` cases for the entropy family that call the host functions directly and check their return — `getentropy` returns −1 on failure and a guest `CHECK` depends on it (06 §5 item 7); `arc4random_buf` is infallible by design.
2. **Never a constant.** A fixed seed (0 or anything else) makes string hashing predictable (hash-DoS) and defeats the purpose of `can_rehash`. It would *boot* — which is precisely why it must be ruled out by construction, not by test luck.
3. **Pass flags through untouched.** `--hash-seed=<n>` (nonzero ⇒ use exactly `n`, rehash fires), `--rehash-snapshot`, `--random-seed`, and `NODE_OPTIONS` carrying any of them must reach guest V8 verbatim (guest envp is copied to the guest stack at `src/tl.c:2680` area; argv likewise). Forwarding a host user's `--hash-seed` is correct behaviour — rehash exists for exactly this (14 §5.2); do not filter by host arch.
4. **The rehash loop itself is GP integer work** (SipHash rounds over string bytes: loads, xors, rotations-by-variable-amount via `extr`/shift pairs). No NEON demand identified; if the audit (§7) shows vectorised SipHash in this bottle, §3's rules apply. The seed *value* flowing through it is the only `tl`-sensitive input — instruction semantics are arch-true or the heap is garbage regardless of entropy.

## 5. Adler-32 checksum: init 0, guest-internal, hands off

### 5.1 The check (14 §3.2, re-verified today)

- `Snapshot::VerifyChecksum` @ `0xb37030` in `libnode`: gated on `v8_flags.verify_snapshot_checksum` (default **1**, byte @ `v8_flags+0x6b5`; `--no-verify-snapshot-checksum` disables).
- `internal::Checksum` @ `0xb36cec`: asserts `len < 2^31`, tail-calls `adler32(0, blob+12, len-12)`. **Initial value 0**, not zlib's conventional 1.
- Stored value: u32 @ blob+8. For blob B (`len=3,121,616`, checksum over 3,121,604 B):

```
zlib.adler32(blob_B[12:], 0) == 0x257e23f8 == *(u32*)(blob_B+8)   ✓ (recomputed today)
zlib.adler32(blob_B[12:], 1) == 0xca0323f9                          ✗ mismatch
```

### 5.2 The implementation is guest code — and scalar

`_Cr_z_adler32` @ `0xefbb84` is a **local symbol (`t`)** inside `libnode` (Chromium-bundled zlib, statically linked). It is not imported, so `resolve_symbol` never sees it and `tl` provides nothing. Mnemonic scan of its full range (`0xefbb84–0xefbeb8`, 205 instructions) today: **no vector forms** — byte loads (`ldrb [x16,#imm]`) unrolled 16-wide in the ≥5552-byte loop (NMAX chunks; ~562 chunks for this blob), `umulh`-based modulo-65521 reduction, GP core only. So the checksum's `tl` demand is: ordinary interpreted GP execution, ~3.1 M iterations of a short loop — noticeable steps, immaterial time.

Adjacent gates with the same "map the right bytes" demand: `VersionIsValid` (`len > 0x50`, `strncmp(blob+0x10, "14.6.202.34-node.59", 0x40)==0`, re-verified string today) — wrong fat slice or truncated `__TEXT` trips it before the checksum.

### 5.3 Demands (all negative — do-nots)

1. **Do not add a name-keyed host shortcut.** There is no guest import named `adler32`/`_Cr_z_adler32` to intercept; guest-internal calls go through the interpreter by PC. Interposing on the *local* symbol via the guest-symbol table would bypass the very bytes being verified and mask loader corruption.
2. **If a `tl`-side canary is implemented (14 §6.6, recommended, ~10 ms host-side), init must be 0.** Host zlib's `adler32(buf, 0)` gives exactly the `a=0,b=0` start V8 uses — passing the conventional initial 1 produces `0xca0323f9` and a false alarm on every healthy boot. Canary failure signature = loader corruption candidates in order: chained fixup wrote into blob bytes (14 §6.1), wrong slice, short `filesize`, guest `MAP_FIXED` clobbering the blob region (dispatch at `src/tl.c:1049–1070` partially guards overlap).
3. **Do not strip `--no-verify-snapshot-checksum`.** If the user passes it, the guest skips §5.1 and a corrupted blob boots into a garbage heap — faithfully. A canary, if present, must warn-and-continue in that case, never override the flag.

## 6. Coupling: allocations and protections the copies land in (brief)

Deserialize copies (§1 #6) land in (a) guest `mmap` heap pages and (b) host-heap `operator new` buffers. Both couplings are already handled and both are fragile in the same direction — record, don't redesign here:

- **Guest `mmap` dispatch** (`src/tl.c:1049–1070`): strips `PROT_EXEC`/`MAP_JIT` host-side, `MAP_FIXED` overlap-checked against the registry (non-contained overlap → `EINVAL`), success → `add_region(r, r+len)`. Registry is now `MAX_REGIONS 65536` with loud exit 126 at `:82–86` (14 §6.5's "256 cap" is stale). Fine for deserialize's 256 KiB–256 MiB-class reservations on this no-sandbox bottle (14 §5.1, agent 07 strategy B).
- **`mprotect` is a registry-only no-op returning 0** (`src/tl.c:1071–1074`): host pages stay RW. Load-bearing during deserialize — V8 writes fixups into ranges it has marked RO, and the interpreter never executes host-side, so RW-stays is *correct for `tl`*; a future "truthful mprotect" change must add a guest-write window or deserialize fault-loops. Flag in any such PR (cf. 14 §6.5).
- **`munmap`** (`:1075–1079`) removes registry ranges on success. ✓
- **Host-heap destinations** rely on the permissive `rd_mem`/`wr_mem` try-and-recover path and on the NEON handlers' direct host `memcpy` (§3.3.3). Any registry-tightening must be sequenced after guest-arena `malloc` (14 §6.4.3).

## 7. Acceptance checklist (bring-up verification, in order)

1. `TL_TRACE_IMPORTS=1 tl-run <node> -e 'console.log(1)'` — grep the trace: `_memcpy`, `_memmove`, `_memset`, `_memcmp`, `_arc4random_buf` all resolve `-> host …`; **zero** `-> stub returning 0` lines for these names (§2.2, §4.3.1). Also confirms the snapshot ctor ran (no `Check()` failure, 14 §2.2).
2. Adler canary (host, pre-`main`, if implemented per 14 §6.6): adler32-init-0 over `slide+0x1558e6f`, len `0x2fa1d0`, compare `*(u32*)(blob+8)` — expect `0x257e23f8` on this bottle. Init-1 result `0xca0323f9` means the canary itself is wrong (§5.3.2).
3. Disassembly audit of the deserialize path for §3 gaps: `objdump -d` the ranges for `_Cr_z_adler32` (done — scalar, §5.2), `Snapshot::Initialize`/`VerifyChecksum` (14 §3.2–3.3 addresses), and the deserializer `Deserialize` entry points; grep mnemonics for register-offset SIMD loads/stores and `ld1/st1` families. Any hit ⇒ implement before expecting boot (§3.3.1–3.3.2); exit-126 `undef:` diagnostics during bring-up name the exact PC/insn (`src/tl.c:2284`).
4. Entropy/rehash: run once plain (seed drawn, rehash fires against baked seed) and once with `--hash-seed=12345` (argv passthrough, rehash with fixed key) — both must reach user code; `--no-verify-snapshot-checksum` likewise passes through (§4.3.3, §5.3.3).
5. Two-isolate consistency (workers later): host-heap entropy draw must be per-process, not per-isolate reseeded mid-flight — inherent to `arc4random_buf` forwarding ✓ (agent 06 §Phase 7 note on shared read-only heap bit-identity).

**Out of scope (named so they are not rediscovered as snapshot bugs):** heap reservation shapes and sandbox/cage questions (agent 07; this bottle has compression/sandbox/external-code-space all **off**, 14 §5.1); dep-initializer completeness incl. the snapshot ctor itself (14 §6.2 — if `Check()` fails with empty strings, suspect the 512-cap/initializer list before any demand in this file); code-cache/JS bootstrap costs after deserialize (agent 06 §6.1).
