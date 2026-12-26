# 06 — V8 Startup Sequence in Node 26 (arm64 → tl on x86_64)

Agent 06/20. Status: analysis/spec for tl bring-up of the official
`node` arm64 Mach-O (macOS). Sources are the `v26.0.0` tag of
`nodejs/node` (V8 14.6.202.33, Chromium 146; the `.34` respin changes
nothing in this sequence). File paths below are relative to that tag,
e.g. `deps/v8/src/init/v8.cc`, `src/node.cc`.

## 0. Bottom line

Getting Node 26 from `main` to the first user-JS statement is not
"run some C++". It is, in order:

1. **Terabyte-scale virtual reservations** — V8's sandbox reserves
   ~1.32 TB of `PROT_NONE` address space (1 TB sandbox + 36 GB front
   guard + 260 GB trailing guard) before it probes the CPU. tl's
   current guest-`mmap` pass-through (`src/tl.c:846`, returns the raw
   host pointer) cannot survive this: the returned address must be a
   *guest* VA that later guest dereferences (interpreter loads/stores,
   cage-relative addressing from `x28`) resolve through tl's region
   registry.
2. **Two snapshot deserializations in layers** — first V8's own
   startup snapshot (read-only heap + shared heap + startup heap,
   embedded in the binary image), then Node's embedded snapshot
   (context with `process`, internal bindings, pre-compiled bootstrap
   bytecode). Both execute as interpreted guest code under tl.
3. **A JS bootstrap** — after deserialization, Node runs its internal
   JS (`internal/bootstrap/*`, then `internal/main/run_main_module`)
   on V8's Ignition interpreter, all of it guest instructions under tl.

Estimated cost to first user JS: **~100–350 M guest instructions** and
**~30–60 MB committed heap** (plus the ~1.33 TB uncommitted
reservation). At a realistic tl throughput of 10–40 M instr/s that is
roughly **5–35 s of pure startup** before any user code runs. Native
arm64 Node does the same in ~25–45 ms.

Three tl gaps are P0 (startup cannot complete without them):
guest-faithful huge `mmap` reservations (§5 item 11), guest TLS
(§5 item 18), and virtualized guest `sigaction` for
SIGSEGV/SIGBUS (§5 item 13). Details in §7.

---

## 1. Two snapshots — do not conflate them

| Snapshot | Contents | Where it lives | Deserialized in |
|---|---|---|---|
| **V8 startup snapshot** | Read-only heap (maps, roots, oddballs), shared heap, startup heap (builtins' JS-side objects, `NativeContext` skeletons), embedded blob code | Linked into the Node binary (`Snapshot::DefaultSnapshotBlob()`, `deps/v8/src/snapshot/`); header has context count, rehashability flag, checksums, 64-byte version string, offsets to RO/startup/shared/context sections | `Isolate::Init` → `SharedHeapDeserializer` + `StartupDeserializer` |
| **Node embedded snapshot** | Node's main context: `process` object, internal bindings, bootstrap JS functions already compiled to bytecode | Also linked into the binary; exposed to Node as `SnapshotData` (`src/node_snapshot_builder.cc`, `GetEmbeddedSnapshotData()`) | `CreateEnvironment(empty-context)` after isolate init; context pulled via `ContextDeserializer` |

Both are in-image blobs (no file I/O on the default path — good for
tl: the loader's segment mapping already provides the bytes). Only
with `--snapshot-blob <file>` or a SEA build does Node read a blob
from disk (`LoadSnapshotData`, `src/node.cc`).

---

## 2. Ordered initialization sequence

### Phase 0 — before `main` (guest code, interpreted by tl)

macOS dyld would normally: map segments, apply chained fixups, bind
imports, run `__mod_init_func` constructors and C++ static
initializers (libc++, ICU, OpenSSL, libuv, V8 static tables), set up
TLS. Under tl, **the loader replaces dyld** and every constructor is
guest code the interpreter executes. Any C++ exception thrown by a
static initializer needs guest unwinding through interpreted frames —
see §7, item G4.

### Phase 1 — `node::Start` → `InitializeOncePerProcessInternal` (`src/node.cc`)

1. `PlatformInit()` (POSIX): `atexit(ResetStdio)`;
   `setvbuf(stdout/stderr, _IONBF)`; ensure fds 0–2 valid
   (`fstat`, on `EBADF` `open("/dev/null", O_RDWR)` + `dup2`);
   `ResetSignalHandlers()` — loop `sigaction(nr)` for nr = 1..~63
   (except SIGKILL/SIGSTOP), resetting inherited `SIG_IGN` to
   `SIG_DFL` and SIGPIPE/SIGXFSZ to `SIG_IGN`; record fd flags
   (`fcntl(F_GETFL)`, `tcgetattr` if tty); `pthread_sigmask` blocks
   SIGUSR1 (inspector); install `SignalExit` for SIGINT/SIGTERM;
   **raise `RLIMIT_NOFILE`** by binary-search `setrlimit` toward
   `min(rlim_max, 1<<20)`.
2. `InitializeNodeWithArgsInternal()`: parse config-file flags, then
   CLI args (`options_parser::Parse`); collect V8 flags and call
   `V8::SetFlagsFromCommandLine`; append implicit flags
   (`--harmony-import-attributes`, `--js-source-phase-imports`,
   `--max_old_space_size` if percentage form given); initialize ICU
   (`i18n::InitializeICUDirectory` — probes `NODE_ICU_DATA` /
   `--icu-data-dir`, falls back to in-binary minimal data; a missing
   `.dat` file must fail with clean `ENOENT`, cf. §5 item 8);
   `SafeGetenv("TZ")` on non-POSIX (skipped here).
3. OpenSSL init: `OPENSSL_init_crypto(OPENSSL_INIT_LOAD_CONFIG)`
   (reads `openssl.cnf` — must `ENOENT`-fail cleanly), then
   `CHECK(ncrypto::CSPRNG(nullptr, 0))` seeds the CSPRNG, then
   `V8::SetEntropySource(...)` — comment in source: *"Node.js will
   mean that CSPRNG() will be called by V8 as part of its
   initialization … Better to abort"* than run with weak entropy.
   This ordering (entropy before `V8::Initialize`) is load-bearing.
4. Early exits in this phase (`--version`, `--v8-options`,
   `--help`) return before V8 exists — useful bring-up milestones
   (§8).

### Phase 2 — platform creation (`src/node_v8_platform-inl.h`, `src/node_platform.cc`)

`per_process::v8_platform.Initialize(thread_pool_size)`:

1. Create the tracing agent (`tracing::Agent`, controller, trace-file
   writer handle). No threads yet.
2. `new NodePlatform(thread_pool_size, controller)` — the constructor
   builds a `WorkerThreadsTaskRunner`:
   - `DelayedTaskScheduler` thread: `uv_loop_init`, `uv_async_init`,
     `uv_sem_post` handshake (`uv_thread_create`).
   - `max(1, thread_pool_size)` worker threads
     (`thread_pool_size < 1` ⇒ `uv_available_parallelism() - 1`),
     named `node-V8Worker` via `uv_thread_setname`; each decrements a
     pending counter under mutex/condvar; the constructor **blocks
     until all workers signal readiness**.
3. `V8::InitializePlatform(platform)` (`deps/v8/src/init/v8.cc`):
   advances the startup state machine (`kIdle →
   kPlatformInitializing → kPlatformInitialized` — out-of-order calls
   are a hard `FATAL`), stores the platform pointer, installs the
   stack-trace printer, `TracingCategoryObserver::SetUp()`,
   `CppHeap::InitializeOncePerProcess()`.

Note: Node does **not** use libplatform's `DefaultPlatform`; it uses
its own `NodePlatform` (a `MultiIsolatePlatform`). The interactions
are the same shape (worker pool + per-isolate foreground runner over
a `uv_async_t`), but thread counts/names differ.

### Phase 3 — `cppgc::InitializeProcess(page_allocator)` (`src/node.cc`)

Uses `platform->GetPageAllocator()` (Note: Node passes `nullptr`
here; V8's built-in allocator is used). Pure in-process setup; the
first page-allocator calls come in Phase 5's sandbox reservation.

### Phase 4 — `V8::Initialize()` (`deps/v8/src/init/v8.cc`)

In source order:

1. State machine advance; `CHECK(platform_)`.
2. `ChooseAbortMode()` → `FlagList::EnforceFlagImplications()` →
   `FlagList::Hash()` → optionally `FreezeFlags()`.
3. `base::OS::Initialize(gc_fake_mmap)` — caches page sizes. On
   macOS arm64, `OS::AllocatePageSize()`/`CommitPageSize()` return
   the **compile-time constant `kAppleArmPageSize` (16 KiB)**; the
   `sysconf(_SC_PAGESIZE)` fallback is compiled out for this target
   (see §3).
4. Random-seed plumbing: `PageAllocator::SetRandomMmapSeed`,
   `VirtualAddressSpace::SetRandomSeed` (only under `--random-seed`).
5. `ThreadIsolation::Initialize(platform->GetThreadIsolatedAllocator())`
   — fetches the thread-isolated allocator once, keeps the pointer
   in protected memory. Node's platform returns its own allocator
   object; on POSIX this may allocate a protected page (extra
   `mmap`+`mprotect`).
6. **`Sandbox::InitializeDefaultOncePerProcess(GetPlatformVirtualAddressSpace())`**
   — the 1.3 TB reservation (§4) happens here, *before* CPU probing.
   On failure it halts down by halving (`kSandboxSize` → …
   → `kSandboxMinimumReservationSize` = 8 GB partially-reserved
   mode); ultimate failure is `FatalProcessOutOfMemory`. tl must
   make the first try succeed (or implement the halving fallback
   faithfully — §8 tests both).
7. `IsolateGroup::InitializeOncePerProcess()`,
   `Isolate::InitializeOncePerProcess()`.
8. **`CpuFeatures::Probe(false)`** — see §3.
9. `ElementsAccessor::InitializeOncePerProcess()`,
   `Bootstrapper::InitializeOncePerProcess()` (static tables),
   `CallDescriptors::InitializeOncePerProcess()`,
   `wasm::WasmEngine::InitializeOncePerProcess()`,
   `ExternalReferenceTable::InitializeOncePerIsolateGroup(...)`.

### Phase 5 — Wasm trap handler (`src/node.cc`, POSIX path)

`CanEnableWebAssemblyTrapHandler()`: `getrlimit(RLIMIT_AS)`; if
finite, requires `≥` the wasm cage size for a 64 KiB minimum memory
(`V8::GetWasmMemoryReservationSizeInBytes`, ~4 GB + guards class).
Then `sigaction(SIGSEGV, SA_SIGINFO)` and, on `__APPLE__`,
`sigaction(SIGBUS, SA_SIGINFO)` with `TrapWebAssemblyOrContinue`,
which chains to the previously installed handler (stashed by Node's
own `RegisterSignalHandler` interposition) or re-raises with
`SIG_DFL`. Finally `V8::EnableWebAssemblyTrapHandler(false)` tells
V8 to omit bounds checks and let the signal handler do the work.

For tl this is the sharpest interaction: the guest installs signal
handlers that must coexist with tl's own fault handler (§5 item 13).

### Phase 6 — Node snapshot load (`src/node.cc` `LoadSnapshotData`)

Default path: `SnapshotBuilder::GetEmbeddedSnapshotData()` returns
the in-image Node blob; `read_data->Check()` validates version.
`--snapshot-blob`/`--build-snapshot`/SEA paths take file-I/O
branches (out of scope for the default bring-up target, but the file
must open or fail cleanly).

### Phase 7 — isolate creation + V8 snapshot deserialize (`src/node_main_instance.cc`, `src/api/environment.cc`, `deps/v8/src/snapshot/snapshot.cc`, `deps/v8/src/execution/isolate.cc`)

1. `ArrayBufferAllocator::Create()` (C++ `new`, malloc-backed).
2. `NewIsolate(params, uv_default_loop, platform, snapshot_data)`:
   `Isolate::Allocate(group)`; `SnapshotBuilder::InitializeIsolateParams`
   sets `params->snapshot_blob = Snapshot::DefaultSnapshotBlob()` and
   `external_references`; a `static first_params` copy forces every
   later isolate to reuse the **first** isolate's blob/references
   (shared read-only heap requires bit-identical snapshots).
   `platform->RegisterIsolate(isolate, event_loop)` creates the
   per-isolate `uv_async_t` foreground-task flush handle.
   `CppHeap::Create(...)`.
3. `SetIsolateCreateParamsForNode()`:
   `uv_get_total_memory()` / `uv_get_constrained_memory()` →
   if `max_old_generation_size_in_bytes == 0`,
   `constraints.ConfigureDefaults(total_memory, 0)` (this is what
   sizes the heap in §4 — `hw.memsize` reaches V8 through libuv).
4. `Isolate::Initialize(isolate, params)` → `Isolate::Init` →
   `Snapshot::Initialize(isolate)`:
   - `CheckVersion(blob)`: `strncmp` of the blob's 64-byte version
     string against the V8 binary's — mismatch is a hard `FATAL`
     ("Version mismatch between V8 binary and snapshot"). tl must
     load the *matching* arm64 Node binary; there is no tolerance.
   - `VerifyChecksum(blob)` when enabled (default on): hashes
     everything after the checksum slot.
   - `MaybeDecompress` per section (RO / startup / shared-heap):
     `V8_SNAPSHOT_COMPRESSION` is **off** in default Node builds, so
     these are no-ops — but keep the branch in mind if a build flag
     changes.
   - `InitWithSnapshot(...)` → `Isolate::Init(create_heap_objects=false)`:
     allocators/caches/stub caches constructed; `heap_.SetUp(...)`:
     `Heap::ConfigureHeap(constraints, cpp_heap)` computes
     semi-space/old-generation sizes (§4); **code range**
     reservation (`EnsureCodeRange`, 128/256 MB class, §4);
     trusted-cage page allocator; `MemoryAllocator(MaxReserved())`;
     `Heap::SetUpSpaces()` creates spaces (OLD, NEW semi-space,
     NEW_LO, CODE, LO, CODE_LO, TRUSTED, shared spaces on the
     shared-space isolate).
     Then, in order:
     `ReadOnlyDeserializer::DeserializeIntoIsolate()` (RO heap
     materialized into its reserved pages),
     `SharedHeapDeserializer::DeserializeIntoIsolate()`,
     `StartupDeserializer::DeserializeIntoIsolate()` — every startup
     object is placed, embedded-blob code pointers relocated,
     strings rehashed if `can_rehash && hash_seed` differs from the
     snapshot's seed (the hash seed is drawn from the entropy source
     at this point — §5 item 7),
     `InitializeBuiltinJSDispatchTable()`,
     `interpreter_->Initialize()`, `heap_.NotifyDeserializationComplete()`,
     `Builtins::InitializeIsolateDataTables()`,
     `Assembler::QuietNaN(...)`, hole-payload decommit (§4).
   - Misc handlers (`SetIsolateMiscHandlers`) run after
     deserialization in snapshot mode.

### Phase 8 — Node context from the embedded snapshot (`src/node_main_instance.cc`)

`CreateIsolateData(...)` (wraps the snapshot's embedder data), then
`CreateMainEnvironment()`: because `snapshot_data != nullptr`,
`CreateEnvironment(isolate_data, Local<Context>() /* empty */, …)`
— the empty context is the signal to read the main context from the
Node snapshot. `crypto::InitCryptoOnce(isolate)` runs here.

### Phase 9 — JS bootstrap to `run_main_module`

`LoadEnvironment` → `StartExecution` → `internal/main/run_main_module`
(or `eval_string` / `repl` / `worker_thread` variants). The bootstrap
JS itself comes from the deserialized context — i.e. by this point
hundreds of internal functions exist as bytecode and execute on
Ignition. "Startup done" for tl purposes = control reaches
`SpinEventLoopInternal` with user code about to run.

Explicitly **not** startup: Wasm compilation, `worker_threads`,
child processes, inspector — none allocate/reserve during Phase 0–9.

---

## 3. CPU feature detection — what actually issues sysctls

V8 core (`deps/v8/src/base/cpu.cc`, `CPU::CPU()`, arm64/macOS):

- **macOS desktop (non-iOS) arm64: no syscalls at all.** The source
  hard-codes `has_jscvt_ = has_dot_prod_ = has_lse_ = has_pmull1q_ =
  has_fp16_ = has_sha3_ = true` with the comment *"ARM64 Macs always
  have JSCVT, ASIMDDP, FP16 and LSE."* `CpuFeatures::Probe` therefore
  costs ~nothing — but it also *commits* the code generator to those
  features. In particular JSCVT (`fcvtz` JS-conversion sequences in
  Maglev/TurboFan) and FP16 will be emitted by JIT compilers later;
  during startup the interpreter mostly needs them to exist in the
  decoder, not to be fast.
- **iOS branch (not our target):** six
  `sysctlbyname("hw.optional.arm.FEAT_JSCVT" / FEAT_DotProd /
  FEAT_LSE / FEAT_PMULL / FEAT_FP16 / FEAT_SHA3, int64)` probes.
  tl never sees these from a macOS binary — listed here so nobody
  wires them up by mistake.
- Page size: compile-time `kAppleArmPageSize` = 16 KiB on macOS
  arm64 (`OS::AllocatePageSize`). `sysconf(_SC_PAGESIZE)` is *not*
  called by V8 core for this target. It **is** called by other guest
  code (libc++ internals, libuv paths, malloc). tl pass-through
  returns the Intel host's 4096 — every size the guest rounds is a
  multiple of 16 KiB, so 4 KiB rounding is arithmetically safe, but
  any guest code that caches "the page size" and later hands it to
  `mmap`/`mprotect` alignment checks expects 16 KiB. Emulating
  `sysconf(_SC_PAGESIZE)`/`getpagesize()` → 16384 is the safe choice
  (§5 item 12).

The sysctls that *do* occur during startup come from Node's other
libraries, all through imported libSystem symbols:

| Caller | Mechanism | Effect if wrong |
|---|---|---|
| libuv `uv_get_total_memory()` | `sysctlbyname("hw.memsize")` (+ `sysconf` fallback) | Heap sizing (§4). Returning the **host's** RAM is correct; returning an Apple-Silicon-typical value larger than host RAM only over-reserves virtual space (commit is lazy) but invites OOM-kill pressure later. On error/0, Node skips `ConfigureDefaults` and V8 falls back to its browser defaults (max old ≈ 1.4 GB on 64-bit) — still bootable, different limits. |
| libuv `uv_available_parallelism()` | `sysctlbyname("hw.logicalcpu")` | Platform worker count (`parallelism − 1`) and V8 concurrent-marking/sweeping thread counts. Must return a sane small int; returning the host count is fine. Returning 0/1 collapses pools to 1 thread — bootable, slower GC later. |
| libuv `uv_get_constrained_memory()` | cgroup/rlimit based | 0 on macOS (unconstrained) — pass through. |
| OpenSSL/BoringSSL `OPENSSL_cpuid_setup()` | `sysctlbyname("hw.optional.arm.FEAT_SHA512"‖"hw.optional.armv8_2_sha512")`, `…FEAT_SHA3`, `…FEAT_DIT`, `…FEAT_SB` (only when the corresponding `__ARM_FEATURE_*` macros are absent at build time) | Feature bits for crypto algorithms. Startup only exercises RAND seeding; SHA-512/SHA-3 code paths are not hit until user crypto runs. Answering 1 (Apple-Silicon truthful) is safe *iff* tl implements the guest instructions before user crypto; answering error/-1 selects software fallback in OpenSSL — also safe. Prefer error over a lying 1 until the decoder covers FEAT_SHA512. |
| Node/libuv misc | `sysctlbyname("kern.ostype")`, `hw.machine`, … | Informational (os module, lazy). Unknown name ⇒ `-1`/`ENOENT` is the correct answer; several callers assert `len == sizeof(int)` on success only. |

General tl rule for `sysctlbyname`/`sysctl`: **answer from a fixed
guest-profile table** (`hw.memsize` = host RAM, `hw.logicalcpu` =
host CPUs, `hw.pagesize` = 16384, `hw.cachelinesize` = 128,
`hw.optional.*` = error except where §5 says otherwise), never
forward the name to the host kernel — the host is x86_64 and would
answer x86 questions (or fail) that the guest code then misreads.

---

## 4. Heap reservation sizes (Node defaults, arm64 macOS, 16 GB RAM)

All sizes from `deps/v8/src/heap/heap.cc` (`ConfigureHeap`),
`deps/v8/include/v8-internal.h`, `deps/v8/src/common/globals.h`,
`deps/v8/src/sandbox/sandbox.cc`. `--max-old-space-size` /
`NODE_OPTIONS` override the computed numbers; the table is the
no-flags default.

### 4.1 The big virtual reservations (all `PROT_NONE`, `MAP_NORESERVE`, committed lazily)

| Reservation | Size | Alignment | Where |
|---|---|---|---|
| **V8 sandbox** (logical) | 1 TB (`kSandboxSizeLog2 = 40`) | 4 GB (`kSandboxAlignment = kPtrComprCageBaseAlignment`) | `Sandbox::Initialize` |
| Sandbox true reservation | 1 TB + 36 GB front guard + 260 GB trailing guard ≈ **1.32 TB** (`kSandboxGuardRegionSize` = 36 GB; `kTotalTrailingGuardRegionSize` = 260 GB) | 4 GB | guards allocated as `PROT_NONE` guard regions inside the subspace |
| Pointer-compression cage | first **4 GB** of the sandbox (shared cage; RO/New/Old/Code/LO spaces live in it) | 4 GB | `kPtrComprCageReservationSize = 1<<32` |
| Trusted cage | ≤ **1 GB** reserved (`kMaximalTrustedRangeSize`), ≥ 512 MB | page | trusted space + pointer tables |
| Code range | **128 MB** (pointer compression, no external code space) or **256 MB** (external code space) — arm64 row of the `kMaximalCodeRangeSize` table; Node's arm64 build uses external code space ⇒ expect 256 MB, verify from the binary | large-page aligned | `EnsureCodeRange` in `Heap::SetUp` |
| JSDispatch table | **256 MB** reservation | page | `kJSDispatchTableReservationSize` |
| External-pointer / trusted-pointer / code-pointer / cppheap-pointer tables | 256 MB class each (sandbox mode) | page | isolate-group tables |
| Wasm memory cages | **not reserved at startup** — allocated per instantiated Wasm memory (4 GB cage + 32 GB guard class for memory32) | — | lazy |

Failure handling that tl must reproduce: if the 1.32 TB reservation
fails, V8 halves the *actually-reserved* portion down to the 8 GB
minimum partially-reserved sandbox (`InitializeAsPartiallyReservedSandbox`)
— the logical 1 TB layout (and every sandboxed-pointer decode) is
unchanged. tl should therefore treat "guest asked for ~1.3 TB
`PROT_NONE`" as a normal, expected startup event, not an anomaly;
and its `mmap` emulation must support the fallback sizes too.

### 4.2 Inside the cage — computed heap limits (`Heap::ConfigureHeap`)

Inputs: `physical_memory` from `ResourceConstraints` (via
`ConfigureDefaults(total_memory)` in Phase 7 — i.e. `hw.memsize`),
flags default 0.

- Semi-space max: `DefaultMaxSemiSpaceSize` = **32 MB** (scavenger),
  rounded up to a power of two; min/initial semi-space = **1 MB**
  (≥512 KB floor).
- Young generation max reserved = `(2 semi-spaces + 1 new-LO ratio) ×
  32 MB` ≈ **96 MB** (`YoungGenerationSizeFromSemiSpaceSize`).
- Old generation max: `DefaultMaxHeapSize(physical)` =
  1024 MB × heap-limit multiplier, doubled to **4 GB** when
  physical ≥ 15 GB, then clamped by the allocator limit
  `kPtrComprCageReservationSize − young_max` ⇒ **≈ 4 GB − 96 MB**.
  (On an 8 GB machine: ≈ 2 GB.) Initial old generation is a small
  fraction of that (tens of MB committed at startup).
- `Heap::MaxReserved()` = young reserved + new-LO + max-old —
  the number handed to `MemoryAllocator` as the reservation budget.
- Regular heap page: **256 KiB** (`kPageSizeBits = 18`), large-object
  threshold 128 KiB. Pages are carved from the cage reservation and
  committed with `mmap(MAP_FIXED)` + `mprotect` at 16 KiB OS-page
  granularity (3 reserved OS pages per executable V8 page on arm64).

### 4.3 Committed at startup end (the part that touches RSS)

Read-only heap pages (few MB, mapped read-only from the snapshot,
never written again), shared-heap + startup-heap objects in old
space (~10–25 MB), semi-spaces (2 × 1 MB initial), embedded-blob
builtins code (~2–5 MB in code space), Node context objects from
Phase 8 (~5–15 MB more old space), pointer-table headers, isolate
bookkeeping. **Total committed heap at first user JS: ~30–60 MB.**
Everything else in §4.1 stays `PROT_NONE`. Native Node's RSS at the
same point is ~30–45 MB including binary text; under tl add the
interpreter, host malloc arena, and tl's region bookkeeping.

### 4.4 Threads and stacks

- Platform: 1 delayed-scheduler thread + `parallelism − 1` workers
  (typ. 7–15 threads on desktop parts). Each is a host pthread via
  libuv `uv_thread_create`; default stack virtual reservation
  8 MB/thread (Darwin default), committed on touch.
- V8 background threads (concurrent marking/sweeping, optimizing
  compile dispatcher) are created lazily via the platform task
  runner — typically *after* startup, during first GCs/compiles.
- Guest main stack: V8's own limit is `V8_DEFAULT_STACK_SIZE_KB` =
  984 KB against the OS stack; deep C++ init recursion under the
  interpreter still consumes the guest stack at roughly native rate.
  tl's 8 MiB guest stack (agent 05 default) is ample.

---

## 5. Ordered host interactions tl must support

Ordered by first use during startup. Status refers to current tl
(`src/tl.c` trampolines, agent 05 VM design). **T** = trampoline to
host libSystem symbol (valid — guest runs in-process, pointers are in
tl's window), **W** = wrapper (translate/validate), **E** = emulate
in tl (host answer would be wrong), **✗** = currently missing.

1. **Loader + dyld substitutes** [E, partially done]. Chained fixups,
   binds to libSystem/libc++/libpthread (Node is a single Mach-O with
   static libuv/llhttp/simdutf/ICU — system imports only), plus fake
   dyld APIs the guest calls: `_dyld_image_count`,
   `_dyld_get_image_header` (return guest `__TEXT` base),
   `_dyld_get_image_name`, `_NSGetExecutablePath` (used by
   `uv_exepath`; must return the guest-visible argv[0] path in a
   guest buffer). A stubbed `0` for a load-critical import is worse
   than a loud failure.
2. **Static constructors + `__cxa_atexit`** [E/W]. Guest C++ ctors run
   interpreted; `atexit`/`__cxa_atexit` already tracked by tl.
   Exception unwinding through interpreted frames: **✗** (see G4).
3. **stdio hardening**: `fstat`, `fcntl(F_GETFL/F_SETFL)`,
   `tcgetattr`/`tcsetattr`, `open("/dev/null")`, `dup2`,
   `setvbuf` [T]. All scalar/fd shaped — pass-through is correct.
4. **Signal disposition resets**: `sigaction` for ~all signals,
   `pthread_sigmask` [W]. tl must accept guest dispositions into a
   guest-side table; for SIGSEGV/SIGBUS it must *not* overwrite tl's
   own handler (item 13). SIGPIPE/SIGXFSZ → `SIG_IGN` must be
   honored by tl's host-call write paths or guest writes will kill
   the host process with SIGPIPE.
5. **`getrlimit`/`setrlimit`** [T, with care]. Node's NOFILE
   binary-search loop must terminate: tl must return the host's real
   `rlim_max` (guest-visible), or the loop spins under interpretation.
   Raising the host limit is harmless and actually required (libuv
   opens many fds later). `RLIMIT_AS` is read for the wasm-trap-host
   check (Phase 5): pass-through is truthful.
6. **Environment**: `getenv`/`setenv`/`unsetenv`/`clearenv` [W].
   Values live in host `environ`; tl's current pass-through returns
   host pointers that guest code then dereferences through
   `rd_mem` — only works while the string bytes are inside a
   registered region. Copy-out into a guest buffer (agent 08 §2
   rule) for startup-critical vars (`NODE_OPTIONS`, `TZ`,
   `OPENSSL_CONF`, `NODE_ICU_DATA`). `environ` array itself: if the
   guest walks it, tl must present a guest copy.
7. **Entropy**: `getentropy`, `arc4random_buf`, `getrandom`-style
   reads, `/dev/urandom` [T]. Must be real: OpenSSL seeding
   `CHECK`s it, V8 draws the hash seed and mmap-hint RNG from it.
   Never stub to a constant (snapshot rehash + hash-flooding
   resistance both depend on it).
8. **Startup file probes**: `fopen`/`fread`/`fclose`/`stat`/
   `access` for ICU `.dat`, `openssl.cnf`, timezone files [W].
   The contract that matters is *clean failure*: `ENOENT` ⇒ guest
   takes its in-binary fallback. A stubbed success with empty/garbage
   contents is a post-startup landmine (ICU data corruption is
   fatal-looking and hard to debug).
9. **Threads (libuv)**: `uv_thread_create/join`, `uv_sem_*`,
   `uv_mutex_*`, `uv_cond_*`, `uv_async_init/send`,
   `uv_timer_init/start/stop`, `uv_loop_init/run/close`,
   `uv_thread_setname` (→ `pthread_setname_np`, 64-byte truncation),
   `uv_available_parallelism`, `uv_hrtime` [T over host pthread +
   guest-thread machinery]. tl already creates real host threads for
   guest `pthread_create`; `pthread_attr` contents are ignored
   today (default stack size) — acceptable at startup, revisit when
   V8 requests specific stack sizes for compile threads.
10. **Clocks**: `clock_gettime(CLOCK_REALTIME/CLOCK_MONOTONIC)`,
    `gettimeofday`, `mach_absolute_time` + `mach_timebase_info`
    (V8 `TimeTicks` and libuv `uv_hrtime` on Darwin use the mach
    pair) [T]. Host values are self-consistent for guest-only
    comparisons; `mach_timebase_info` is 1/1 on both Intel and Apple
    Silicon, so pass-through is safe. `sleep`/`usleep`/`nanosleep`
    [T] — the delayed-task scheduler's timers depend on them.
11. **`mmap`/`munmap`/`mprotect`/`madvise` — the big one** [E].
    Required shapes, in startup order:
    - `mmap(NULL, ~1.32 TB, PROT_NONE, MAP_ANON|MAP_PRIVATE|MAP_NORESERVE, -1, 0)`
      with a random 46-bit-masked hint (sandbox subspace). tl must
      return a **guest VA** (4 GB-aligned) and register a sparse
      reservation region; it must not attempt a 1.3 TB host commit
      beyond a `PROT_NONE` reservation (host x86_64 macOS user VA
      may or may not grant 1.3 TB contiguous — if the host refuses,
      tl should retry at a different guest VA and only then let
      V8's halving fallback engage).
    - `mmap(guest_hint, size, PROT_NONE, …)` subspace carve-outs
      (guards, pointer tables, code range) [E].
    - `mmap(addr, size, RW|RX, MAP_FIXED|ANON|PRIVATE)` commits
      inside an owned reservation (cage pages, code pages) [E —
      `MAP_FIXED` only inside tl-registered reservations, agent 05
      §3 rule; never forwarded raw to the host].
    - `mmap(…, MAP_JIT)` for RWX JIT pages (Darwin arm64 flag;
      no-op on x86_64 host — accept and drop, but still flip
      protections via `mprotect` semantics) [W].
    - `mprotect` RW↔RX flips at 16 KiB guest granularity for JIT
      code commit (`OS::SetPermission`), and `PROT_NONE` for hole
      payloads/unmap-holes [W — round to host pages, keep region
      table at guest granularity].
    - `munmap` of whole reservations and subranges [E];
      `madvise(MADV_DONTNEED|MADV_FREE|MADV_NOCORE)` and V8's
      `DiscardSystemPages` (which on Darwin is an `mmap(MAP_FIXED,
      PROT_NONE)` — covered above) [W: map DONTNEED/FREE to
      `munmap`+re-reserve or `madvise` on the host mapping].
    - Alignment over-reservation: `OS::Allocate` requests
      `size + alignment − page_size`, then trims head/tail with
      `munmap` — tl's emulation must tolerate trim-shaped unmaps.
    Current tl (`src/tl.c:846`) forwards guest args to host `mmap`
    and returns the host address: **wrong twice** (host VA leaks into
    guest heap objects; `MAP_FIXED` can clobber host mappings).
    This is gap G1.

    Note on agent 05's window: the default VM window partitions
    (~256 MiB heap + ~256 MiB mmap) are three orders of magnitude
    below these reservations. Reservations must live in a **sparse
    side registry** (range list keyed by guest VA), not inside the
    contiguous window, and not as per-page bitmaps (1.3 TB / 16 KiB =
    80 M entries — a range list is mandatory).

12. **sysctl family** [E]. `sysctlbyname` and raw `sysctl` (MIB form
    used by some libuv/libc++ paths): answer from the guest-profile
    table in §3; unknown names ⇒ `-1`/`ENOENT`. `sysconf(_SC_PHYS_PAGES)`,
    `sysconf(_SC_PAGESIZE)` → host physical pages × **16384**;
    `getpagesize()` → 16384. See §3 for why host pass-through values
    are wrong here. (tl currently trampolines both to the host: gap G5.)
13. **Signals, guest-installed** [E]:
    Node installs SIGINT/SIGTERM (`SignalExit`), blocks SIGUSR1, and
    in Phase 5 installs SIGSEGV/SIGBUS `SA_SIGINFO` handlers. tl
    installs its own SIGSEGV/SIGBUS fault handler at startup
    (`src/tl.c:992`). Required policy: guest `sigaction` is recorded
    in a guest disposition table and never replaces tl's host
    handler; on a host fault inside a guest guard/wasm region, tl
    classifies (agent 05 §7.3), builds a guest-view `ucontext`
    (fault address translated host→guest VA), and invokes the guest
    handler *as guest code* through the interpreter; faults outside
    the window are host bugs → abort with diagnostics. The chain
    must also implement Node's "previous handler" semantics: guest
    SIGSEGV handler (wasm) calls the stashed previous handler for
    non-wasm faults — under tl that previous handler is a guest
    function pointer tl recorded, so this falls out naturally if
    dispositions are table-driven. Gap G3.
14. **Host-libc internal calls from guest static code**: guest
    libc++ uses `pthread` primitives, `malloc`, `memcpy` etc. All
    are imported symbols ⇒ trampolined [T]. The exception class to
    audit: **inline `svc #0x80`** in statically linked guest code
    (BSD syscall stubs inlined by toolchains, mach traps). Node's
    statically linked libuv goes through the imported `syscall`
    wrapper, but the bring-up scan (§8) must confirm no raw `svc`
    executes during Phases 0–9; any that do need an emulation switch
    (agent 08/10). Unknown-svc must fail loudly, not NOP.
15. **dyld/runtime queries** [E]: `_NSGetExecutablePath` (item 1),
    `dladdr` (used by crash/backtrace code paths — during startup
    only on fatal errors; return failure gracefully rather than
    stub-0 success), `getprogname`/`program_invocation_*` [T/W].
16. **Locale/timezone**: `tzset`, `stat` on zonefiles, `localtime`
    family (DateCache primes during isolate init) [T/W]. Values are
    data; pass-through with pointer validation. Wrong results here
    corrupt `Date` only, not boot.
17. **Memory allocation**: `malloc/calloc/realloc/free`,
    `posix_memalign`/`aligned_alloc` (V8 isolate/page metadata,
    4 GB-aligned allocations go through `mmap` instead since
    14.x), `malloc_zone_*`/`malloc_create_zone` (Darwin-specific;
    if guest code probes for zones, answer with a single fake zone
    or fail — do not return a host zone pointer into guest memory)
    [T†/W]. Current tl trampolines the malloc family to the host
    allocator — valid only while guest-visible pointers to malloc'd
    memory are always dereferenced through identity mapping
    (agent 08 T† caveat). V8's cppgc heap and isolate structs are
    malloc'd C++ objects whose pointers are stored in guest heap
    fields with sandbox encoding — those *must* be guest VAs. As
    long as tl's malloc pass-through returns host pointers and guest
    code treats them as opaque (stores/loads), the interpreter's
    `rd_mem` translation will fault on the first such dereference
    unless the allocation happens to land in a registered region.
    **This is the second-order trap behind item 11**: every
    allocator that feeds V8 objects must return guest addresses.
    Practically: guest `malloc` should be backed by tl's guest heap
    arena (agent 05 §6), not the host allocator, once Node is the
    target. Gap G2 (shared with item 18).
18. **Guest TLS** [E — the other P0]. Three layers:
    - `pthread_key_create/setspecific/getspecific`, `pthread_once`
      [T over host pthread] — works today *if* each guest thread is
      a host thread (tl does this) **and** key out-params/specific
      values round-trip through guest memory correctly. V8's
      `ThreadLocalStorage` (isolate pointer per thread) uses this
      layer.
    - C++ `thread_local` variables and `__thread` in guest code →
      `__tlv_get_addr` (imported from libSystem). Trampolining to
      the **host** `__tlv_get_addr` returns a host TLS address —
      wrong universe. tl must allocate per-guest-thread TLS blocks
      initialized from the guest image's `__thread_data`/
      `__thread_bss` sections (the loader currently describes no
      TLS handling; README notes TLS destructors unsupported).
      Node + libc++ startup code uses `thread_local` (e.g. in
      exception/thread-id machinery), so this fires in Phase 0.
    - `errno` via `__error`: must return the guest per-thread cell
      (agent 08 already specifies this) — with real guest TLS this
      becomes one of the keys above.
    Gap G2.
19. **Atomics-backed primitives in guest code** [E in decoder].
    Linux-style futexes do not exist on Darwin; libuv/libc++
    synchronization on macOS is pthread/mach-semaphore based ⇒
    host-passed. But V8's own guest code (task queues, safepoints,
    atomic counters in `base::Atomic32/64`) compiles to LSE atomics
    (`ldadd`, `cas`, `swp` — `has_lse_ = true`) and `ldar`/`stlr`
    pairs *inside the guest binary*. The interpreter must implement
    LSE + acquire/release correctly across real host threads (use
    host C11 atomics or locked x86 ops in the load/store path;
    a global interpreter lock is a correctness shortcut that will
    deadlock the platform worker handshake in Phase 2 — the workers
    spin on guest atomics while main waits on a condvar, so at
    minimum atomics must not require the interpreter lock that the
    waiting thread holds conceptually… in tl's model each guest
    thread runs the interpreter loop on its own host thread, so
    per-instruction host atomics are the answer).
20. **Process identity/misc**: `getpid` [T — same process],
    `getuid/geteuid/getgid`, `gethostname`, `uname` [T],
    `isatty` [T], `lseek/read/write` on startup-opened files [T/W].
    `fork`/`exec*`: **fail loudly** — not used in single-process
    startup; a silent stub would corrupt later phases if reached.

---

## 6. Instruction and memory demands

### 6.1 Instruction counts by phase (native arm64, order-of-magnitude)

No public counter exists for "Node 26 startup instructions to first
user JS"; the table is an engineering estimate from phase structure
(deserialize blob sizes, bootstrap JS volume) and total wall time
(~25–45 ms at ~2–4 G instr/s effective ⇒ ~10⁸ instructions total).
Treat as planning numbers, ±3×.

| Phase | Est. guest instructions | Dominant instruction classes |
|---|---:|---|
| 0. dyld-substitute load + static ctors | 20–80 M | integer DP, pairs, memcpy inlined (NEON `ldp/stp q`, `ldur q`) |
| 1. PlatformInit + args + ICU/OpenSSL | 5–20 M | string/table code, SHA-256 in RAND seeding (host-trampolined if via libSystem OpenSSL symbols — guest-static OpenSSL would execute it as guest NEON/ scalar; verify linkage at bring-up) |
| 2. Platform threads | ~1–5 M (+ wall wait) | mutex/cond loops in guest code are thin; most blocking is in host pthread |
| 4. `V8::Initialize` + sandbox reservation | ~2–10 M | table setup; ~50 syscalls dominate wall time |
| 5. Trap handler | negligible | register saves |
| 7. V8 snapshot deserialize | 20–80 M | pointer fixups, string hashing/rehash (CLZ, bitfield ops), page-metadata writes across the full RO+startup heap |
| 8. Node snapshot context | 10–40 M | second pointer-fixup pass over process/bindings objects |
| 9. JS bootstrap to user code | 50–200 M | Ignition bytecode impl (guest V8 code interpreting Node's internal JS): loads/stores, calls, property lookups — the most "normal program" mix of the whole startup |
| **Total to first user JS** | **~100–350 M** | |

Under tl at 10–40 M instr/s ⇒ **~5–35 s** to first user statement,
interpreter-only, no JIT benefit (guest V8's own JIT compiles
*more* guest code to interpret — Maglev/TurboFan during bootstrap
adds codegen cost; consider `--jitless` / `-max-opt` style flags
via `NODE_OPTIONS` for bring-up, at the accepted cost of slower
bootstrap JS thereafter).

### 6.2 Memory demands

- **Virtual**: ~1.33 TB sandbox reservation + ~1 GB trusted +
  256 MB code range + 4 × 256 MB pointer tables + guest heap/mmap
  arenas. All `PROT_NONE` except committed pages. tl bookkeeping
  must be sparse ranges (see §5 item 11), and app-level limits
  (`RLIMIT_AS` pass-through) must not be "helpfully" reduced.
- **Committed/RSS (native at first user JS)**: binary text/data
  mapped ~60–90 MB file-backed (Node arm64 Mach-O `__TEXT` class;
  verify with `tl-info` at bring-up), heap committed ~30–60 MB
  (§4.3), stacks touched ~1–2 MB total. RSS ~30–45 MB private +
  shared text.
- **Under tl, add**: host process + interpreter code, per-region
  metadata (must stay range-based, §5 item 11), host malloc arena
  if still trampolined (§5 item 17 — another reason to move guest
  malloc onto the guest arena), and the guest stack/heap of the VM
  window itself. Plan for ~2× native RSS during bring-up profiling.

### 6.3 Decoder checklist for startup code paths

Beyond agent 02's MVP, startup execution will hit, in rough order:

- **Load/store pair, register-offset, literal** forms — everywhere
  (agent 16/02 already track pair basics; literal loads appear in
  static-init code).
- **Bitfield ops** (`SBFM/UBFM/BFM`, `EXTR`) — snapshot bit-unpacking,
  hash functions. MVP currently rejects these (§15 of agent 02):
  required for Phase 7.
- **DP-1 source** (`CLZ/CLS/RBIT/REV`) — hashing in deserialization.
- **Conditional compare/select** — hash tables, flag code.
- **LSE atomics + `LDAR/STLR` + exclusive-free synchronization** —
  Phase 2 workers and V8 task queues (§5 item 19). MVP rejects
  exclusive/atomic forms: required.
- **FP scalar conversions** (`FCVTZ*`, `SCVTF/UCVTF`, `FCVTZS` JS
  sequences) — light at startup, mandatory once JIT code runs (§3).
- **NEON Q-register loads/stores and three-same ops** in
  guest-inlined `memcpy`/hash code in V8/libc++ static code (host
  libSystem `memcpy` is trampolined, but *inlined* copies in guest
  V8 code are not). Agent 16 Phase 3 subset covers the needed core.
- **HINT space**: `bti` and other hint encodings must decode as NOP
  (agent 02 accepts only exact `NOP` today). Official arm64 macOS
  binaries are built without enforcement, but `bti` may still be
  emitted at function entries — treat the whole HINT encoding space
  as NOP except the architecturally trapped ops (WFI etc. — none
  occur in user code).
- **PAC**: official Node darwin-arm64 is plain `arm64` (no
  `arm64e` authenticated pointers); confirm with `tl-info` on the
  exact binary. If `e` appears, `strip`-mode handling (agent 15)
  applies unchanged.
- **SVE/SME**: not emitted (baseline armv8-a target, `has_sve`
  false in V8's model). No z-register state needed.

---

## 7. tl gap summary (ranked)

| ID | Gap | Needed by | Fix sketch |
|---|---|---|---|
| G1 | Guest-faithful TB-scale `mmap` reservations; `MAP_FIXED` only inside owned reservations; sparse region registry outside the VM window | Phase 4 sandbox; all heap commits | New reservation registry (guest-VA range list); host backing = one `PROT_NONE` host reservation per guest reservation where needed, or pure emulation with host pages committed on subrange `mmap(MAP_FIXED)`. Return guest VAs only. |
| G2 | Guest TLS: `__tlv_get_addr` emulation + per-guest-thread TLS blocks init from `__thread_data/__thread_bss`; guest `malloc` on guest arena so V8 object pointers are guest VAs | Phase 0 (libc++ `thread_local`), Phase 2+ (V8 isolate TLS) | Loader describes TLS sections; runtime allocates blocks per guest thread; `__tlv_get_addr` is a tl wrapper, never host-trampolined. Move malloc family to agent-05 arena (E tier). |
| G3 | Guest `sigaction` virtualization + SIGSEGV/SIGBUS chaining with translated ucontext | Phase 5 (wasm trap handler); Phase 1 resets | Guest disposition table in tl; host handler stays tl's; classify faults (agent 05 §7.3), deliver to guest handler as interpreted guest code with guest-VA fault address. |
| G4 | C++ exception unwinding through interpreted frames (`__cxa_throw`, `__unwind_info`/`LSDA`, personality) | Phase 0 static ctors (throw ⇒ abort today) | Verify empirically whether any Phase 0–9 path throws (OpenSSL/ICU/V8 init are largely noexcept-by-contract). Minimum viable: catch-and-fail-loud with guest PC; full LSDA-walking unwinder is a later agent. |
| G5 | `sysctlbyname`/`sysctl`/`sysconf(_SC_PAGESIZE)`/`getpagesize` guest-profile answers (§3) | Phase 1 (rlimits are fine), Phase 7 (`hw.memsize`) | Fixed answer table; unknown ⇒ `ENOENT`. |
| G6 | Decoder: bitfield ops, DP-1, conditional select/compare, LSE atomics + `LDAR/STLR`, HINT-as-NOP | Phases 0, 2, 7 | Extend agents 02/16 scope; atomics via host C11/locked ops (item 19). |
| G7 | dyld fake APIs + `_NSGetExecutablePath`; `getenv`/`environ` copy-out | Phase 1, `uv_exepath` | Loader/runtime glue; copy-out per agent 08 §2. |
| G8 | `pthread_attr` honored (stack size at least) | Phase 2 workers (currently defaults) | Pass requested stack size to host `pthread_attr`; other fields trap-log. |

Non-gaps worth recording: `mach_vm_allocate` and friends are not
called by V8/Node startup code (POSIX `mmap` path) — a fail-loud stub
is correct. `MAP_JIT` is a no-op on the x86_64 host. Snapshot blobs
need no file I/O on the default path.

---

## 8. Verification checklist for the implementer

1. `tl-info` on the target Node binary: segment sizes, CPU subtype
   `arm64` (not `arm64e`), import count, TLS sections present,
   `svc` encodings present in `__text` (scan; expect none on the
   startup path).
2. Milestone 1: `tl-run node --version` exits 0 — validates Phases
   0–1 (loader, arg parsing, ICU probe failure path) with no V8.
3. Milestone 2: `tl-run node --v8-options` prints flags — validates
   Phase 4's flag machinery entry (still pre-`V8::Initialize` return:
   exits inside `InitializeNodeWithArgsInternal` help handling).
4. Milestone 3: `TL_TRACE_IMPORTS=1 tl-run node -e ''` — log every
   `mmap` size/prot/flags and `sysctlbyname` name for the first
   seconds; assert: one ~1.3 TB `PROT_NONE` reservation, zero
   `MAP_FIXED` outside owned reservations, `hw.memsize` answered,
   no stub-0 for `pthread_create`/`getentropy`/`sysctlbyname`.
5. Force the sandbox fallback (cap host reservation in tl test
   mode): startup must still complete via the 8 GB
   partially-reserved sandbox — proves the halving path faithfully.
6. Snapshot version CHECK passes (no `FATAL`): proves the loaded
   binary's embedded V8 blob matches its code — i.e. tl loaded the
   right slice of a fat binary and didn't corrupt `__TEXT`.
7. Measure: retired-instruction count and wall time to first user
   JS (`node -e 'console.log(1)'`), committed RSS; compare against
   §6 estimates and refine this document's table with measurements.
8. Negative control: `TL_MAX_STEPS` budget stops startup cleanly
   (exit 124 class) at each phase boundary without host crash —
   phases are the natural breakpoints for bisection when a bring-up
   run hangs (most likely Phase 2 worker handshake or Phase 7
   deserializer).

---

## Sources

- `nodejs/node` tag `v26.0.0`: `src/node.cc` (PlatformInit, args,
  OpenSSL/entropy, trap handler, snapshot load),
  `src/node_v8_platform-inl.h`, `src/node_platform.cc` (NodePlatform,
  worker pool, delayed scheduler), `src/node_main_instance.cc`,
  `src/api/environment.cc` (`NewIsolate`, `ConfigureDefaults`),
  `src/node_snapshot_builder.cc`.
- V8 14.6.202.33 in `deps/v8/`: `src/init/v8.cc` (state machine,
  `V8::Initialize`), `src/base/cpu.cc` (macOS arm64 feature
  hard-coding), `src/base/platform/platform-posix.cc` (`OS::Allocate`,
  page sizes, `MAP_JIT` flagging), `src/heap/heap.cc`
  (`ConfigureHeap`, `MaxReserved`), `src/heap/code-range.*`,
  `src/sandbox/sandbox.cc` + `include/v8-internal.h` (1 TB sandbox,
  36 GB/260 GB guards, halving fallback), `src/snapshot/snapshot.cc`
  (blob layout, version/checksum), `src/execution/isolate.cc`
  (`Isolate::Init`, deserializer order), `src/common/globals.h`
  (code-range/trusted-range sizes), `src/base/build_config.h`
  (`kPageSizeBits = 18`, 16 KiB minimum OS page on macOS arm64).
- Node 26.0.0 release notes (V8 14.6.202.33, Chromium 146).
- Cross-refs within this repo: `agents/02-arm64-decoder.md` (MVP
  decoder + §15 rejections), `agents/04-interpreter-core.md`
  (trampoline dispatch), `agents/05-vm-memory.md` (window, region
  table, fault classification), `agents/08-libsystem-syscalls.md`
  (T/W/E tiers, pointer identity), `agents/16-float-neon.md`
  (FP/NEON plan), `agents/10-exceptions.md` (signal/unwind design).
