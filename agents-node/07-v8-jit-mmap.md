# 07 — V8 JIT allocation on macOS arm64, and what `tl` must do with guest `mprotect`

Agent 07/20 (Node investigation series) · TranslationLayer `agents-node/`
Scope: how a macOS-arm64 V8 (as shipped inside an arm64 Node) allocates,
writes, patches, and discards JIT code; which Darwin primitives it uses
(`mmap`/`PROT_EXEC` RWX, W^X flips via `mprotect`, `MAP_JIT` + APRR toggles,
`madvise`); and how the `tl` interpreter on an Intel x86_64 host should
emulate guest `mprotect` of JIT pages. Region registration for guest `mmap`
already exists in `src/tl.c`; this doc says what must be added for
`mprotect`-to-RX-after-writing-code to work, and how the host process's own
code-signing flags (`CS_SIGNED`/`CS_RUNTIME`) interact.

Primary host facts (verified on the dev machine): `uname -m` = `x86_64`,
Intel i7-9750H, macOS 15.8.5, host page size 4096. `./tl` is currently
**not signed at all** (`codesign -dvv ./tl` → "code object is not signed at
all") — that accidental fact hides every restriction in §6. Guest arm64
macOS page size is 16384; V8 hard-codes `kAppleArmPageSize = 1 << 14` for
arm64 targets even in cross builds.

## 0. TL;DR

1. On macOS arm64, current V8 (pointer compression on, external code space
   on — the Node default) **never flips pages with `mprotect` at runtime**.
   It reserves one huge `PROT_NONE|MAP_JIT` region, pre-commits the whole
   thing `RWX`, discards it with `madvise`, and toggles write-vs-execute
   **per thread** with `pthread_jit_write_protect_np(0/1)` (APRR). There is
   no per-page `mprotect` on the hot path because on Apple Silicon
   re-configuring a `MAP_JIT` RWX page with `mprotect` is invalid/refused.
2. The classic `mprotect` W^X flip (`RW` → write → `RX`, `RX` → patch →
   `RWX`, free → `PROT_NONE`) still exists in V8 as the **non-`MAP_JIT`
   configuration** (pointer compression without external code space, and
   older/fallback builds). `tl` must support both sequences, because which
   one a given guest Node was built with is a build-time choice.
3. `tl` executes guest arm64 code by **interpreting bytes it reads with
   `memcpy`**, never by jumping the host CPU into guest pages. Therefore
   *host* `PROT_EXEC`/`MAP_JIT` state is irrelevant for guest JIT pages.
   The correct emulation is to **decouple guest protection from host
   protection**: keep every guest mapping host-`RW`, track guest `prot`
   in the region registry, enforce it in the interpreter (fetch needs X,
   load needs R, store needs W), and make guest `mprotect` a registry-only
   operation. Strip `MAP_JIT` and host `PROT_EXEC` in the guest-`mmap`
   handler, intercept `pthread_jit_write_protect_np*` as no-ops returning
   "supported", and forward only `madvise` discards to the host.
4. Today `src/tl.c` forwards guest `mmap` verbatim and registers
   `[lo,hi)` only (no prot, no split on `MAP_FIXED`, no `munmap`/
   `mprotect`/`madvise` handlers at all). A V8 guest that flips
   `RWX → RX` via forwarded host `mprotect` then patches its own code
   will take a host SIGSEGV and exit 139; a guest that commits hundreds
   of `MAP_FIXED` subranges inside its reservation silently exhausts
   `MAX_REGIONS` (256) and then fails the interpreter's "pc in guest
   memory" check with exit 126. Both are fixed by the registry redesign
   in §5 — no host JIT machinery is needed for the interpreter.
5. Host signing (`CS_SIGNED`/`CS_VALID`/`CS_RUNTIME` on the *tl* process,
   never on the guest) only bites if guest allocations are forwarded
   verbatim: under Hardened Runtime, `MAP_JIT` needs
   `com.apple.security.cs.allow-jit`, and executing unsigned anonymous
   RX pages needs `allow-unsigned-executable-memory` — violations are a
   `SIGKILL` ("Code Signature Invalid"), not an `errno`. Stripping guest
   `MAP_JIT`/`PROT_EXEC` at the `tl` boundary makes the guest immune to
   however `tl` itself is signed, and reserves the single documented
   `MAP_JIT` region + `allow-jit` entitlement for `tl`'s own future
   block-JIT (agent 19 §5), which is a different JIT from the guest's.

## 1. The primitives, as V8 sees them on macOS arm64

V8's platform layer (`src/base/platform/platform-posix.cc`,
`platform-darwin.cc`, `src/base/page-allocator.cc`) exposes five
permissions — `kNoAccess`, `kNoAccessWillJitLater`, `kRead`, `kReadWrite`,
`kReadExecute`, `kReadWriteExecute` — mapped to Darwin as:

| V8 permission | `mmap` prot | extra flags (Darwin) |
|---|---|---|
| `kNoAccess` | `PROT_NONE` | `MAP_PRIVATE\|MAP_ANON\|MAP_NORESERVE` |
| `kNoAccessWillJitLater` | `PROT_NONE` | same **+ `MAP_JIT`** |
| `kRead` | `PROT_READ` | |
| `kReadWrite` | `PROT_READ\|PROT_WRITE` | |
| `kReadWriteExecute` | `PROT_READ\|PROT_WRITE\|PROT_EXEC` | **+ `MAP_JIT`** |
| `kReadExecute` | `PROT_READ\|PROT_EXEC` | |

Notes that matter for emulation:

- `MAP_JIT` is `0x0800` in `<sys/mman.h>` (same value on x86_64 and arm64
  SDKs). It is added for *both* `kNoAccessWillJitLater` reservations and
  every RWX allocation (function `GetFlagsForMemoryPermission`).
- The `fd` argument of anonymous Darwin `mmap` is abused as a VM tag:
  V8 passes `VM_MAKE_TAG(255)` so V8 regions are recognisable in
  `vmmap(1)`. A forwarded guest `mmap` therefore carries a nonsense fd
  that the host kernel ignores for `MAP_ANON` — harmless, but a `tl`
  handler that validates `fd == -1` for anonymous mappings would break it.
- `OS::AllocatePageSize()` on macOS+arm64 returns 16384 unconditionally.
  All V8 reservation/commit sizes and alignments are 16 KiB multiples.
  On the 4 KiB Intel host those are still valid page multiples, so no
  rounding surprises — but guest `mprotect` ranges are 16 KiB aligned,
  and the registry must not assume the host page size when splitting.
- `pthread_jit_write_protect_supported_np()` is queried at compile-time
  level by V8 (`V8_HAS_PTHREAD_JIT_WRITE_PROTECT` is defined for
  `V8_HOST_ARCH_ARM64 && V8_OS_MACOS` regardless of the machine the guest
  binary is interpreted on). Guest V8 *assumes* APRR toggling works.
  `RwxMemoryWriteScope::SetWritable/SetExecutable` call
  `base::SetJitWriteProtected(0/1)` → `pthread_jit_write_protect_np`.

### 1.1 What `MAP_JIT` + APRR actually do (Apple Silicon)

- A `MAP_JIT` mapping is created `RWX` at the VM level and can **never**
  be reconfigured with `mprotect` afterwards (V8 `globals.h`,
  `V8_HEAP_USE_PTHREAD_JIT_WRITE_PROTECT` comment points 1–4; macOS 11.2
  famously refused even `RWX → PROT_NONE`).
- Instead, *per thread*, APRR toggles the whole process's `MAP_JIT`
  pages between `RW` (this thread: writable, not executable) and `RX`
  (this thread: executable, not writable). `pthread_jit_write_protect_np(0)`
  enters write mode, `(1)` restores execute mode. Default state is
  execute. Other threads are unaffected — this is what lets background
  compilation threads patch one module while the main thread runs another.
- The toggle is **not range-addressed**: it applies to all `MAP_JIT`
  pages in the process. V8's comments call this out explicitly
  ("MAP_JIT on Apple M1 cannot switch permissions for smaller ranges").
- Hardened variant: `pthread_jit_write_with_callback_np()` +
  `com.apple.security.cs.jit-write-allowlist` entitlement. Adopting the
  allowlist entitlement **disables** the direct
  `pthread_jit_write_protect_np` API (calls crash). V8's macOS guest does
  not use the callback API; it uses the direct toggle.

### 1.2 `madvise` in V8's Darwin paths

`OS::DiscardSystemPages` → `madvise(MADV_FREE_REUSABLE)` (Darwin value 7),
retrying on `EAGAIN`, falling back to `MADV_DONTNEED` (4).
`OS::RecommitPages` → loop `madvise(MADV_FREE_REUSE)` (8) on `EAGAIN`.
`OS::SetPermissions` → `mprotect`, then (a) to `kNoAccess`: discard;
(b) away from `kNoAccess`: `MADV_FREE_REUSE` for accounting. Two Darwin
quirks are encoded there and both can appear in a guest's syscall stream:

- macOS 11.2+ refuses `RWX → PROT_NONE` via `mprotect`; V8 falls back to
  a bare `MADV_FREE_REUSABLE`.
- `MADV_FREE_REUSABLE` **requires a writable mapping** (recent V8 issue
  598418332): issued *after* `mprotect(PROT_NONE)` it fails `EPERM` and
  V8 falls back to `MADV_DONTNEED` (which does not clear compressed-page
  accounting the same way). Order of `madvise` vs `mprotect` in the guest
  varies by V8 version — the `tl` handler must accept either order (§5.3).

## 2. V8 allocation strategies on macOS arm64

### 2.1 Strategy A — `MAP_JIT` code range (Node default; the hot path)

Active when `V8_HEAP_USE_PTHREAD_JIT_WRITE_PROTECT` is true, i.e.
`V8_HAS_PTHREAD_JIT_WRITE_PROTECT && !(COMPRESS_POINTERS && !EXTERNAL_CODE_SPACE)`.
Official Node arm64 builds (compression + external code space) take this
path. All of this happens through `BoundedPageAllocator` over
`VirtualMemory`/`AddressSpaceReservation`:

1. **Reserve** the code range (size: `kMinimumCodeRangeSize` floor,
   typically up to the maximal code range; hinted near the embedded
   builtins within ±4 GiB so PC-relative calls reach): one
   `mmap(hint, size, PROT_NONE, MAP_PRIVATE|MAP_ANON|MAP_NORESERVE|MAP_JIT, VM_MAKE_TAG(255), 0)`.
   If that fails, V8 retries the reservation *without* `MAP_JIT`
   (`kNoAccess`) — the only place it degrades gracefully.
2. **Pre-commit the whole allocatable region RWX, then discard:**
   `SetPermissions(base, size, kReadWriteExecute)` (one `mprotect` to
   RWX on the `MAP_JIT` reservation — this direction is legal), then
   `DiscardSystemPages` (`MADV_FREE_REUSABLE`→`MADV_DONTNEED`). Pages
   stay VM-`RWX` forever; "free" now means "contents discarded", not
   "protection changed". RAM is only committed on touch.
3. **Allocate code pages** from the `BoundedPageAllocator` with
   `kNoAccessWillJitLater` + `kRecommitOnly` initialization: **no syscall
   at all** — just `MADV_FREE_REUSE` (recommit). The allocator assumes
   free regions are already in the will-jit state.
4. **Write code** inside `RwxMemoryWriteScope` /
   `wasm::CodeSpaceWriteScope` / `WritableJitAllocation`:
   `pthread_jit_write_protect_np(0)` … stores … `pthread_jit_write_protect_np(1)`.
   Re-entrant (per-thread counter in APRR/libpthread). No `mprotect`, no
   icache syscall in this path (APRR mode switch + hardware coherency is
   the contract).
5. **Patch code later** (TurboFan deopt/OSR entrypoints, Sparkplug
   baseline patching, Wasm tier-up, builtin deserialization fixes) with
   the same toggle scope. Execution by other threads is never blocked.
6. **Free code pages** with `PageFreeingMode::kDiscard`:
   `DiscardSystemPages` only. Never `mprotect(PROT_NONE)`, never
   `munmap` a subrange (that would destroy the RWX `MAP_JIT` config).
7. **Embedded builtins** are copied into the end of the code range
   (`CodeRange::RemapEmbeddedBuiltins`): allocate at a computed offset
   with `kNoAccessWillJitLater`, `RecommitPages(kReadWriteExecute)`,
   `memcpy` inside an `RwxMemoryWriteScope`, or — where
   `OS::IsRemapPageSupported()` — `mach_vm_remap` the file-backed blob
   `RX` on top (Darwin `platform-darwin.cc` `RemapPages`). The remap
   variant is `mach_vm_remap`, not `mmap`/`mprotect`; see §4.1.
8. **Tear down** the reservation with one `munmap` of the whole range.

Wasm mirrors this: `WasmCodeManager` reserves its own
`kNoAccessWillJitLater` region, pre-commits RWX, discards, registers the
page with `ThreadIsolation::RegisterJitPage`, and gates every code write
behind `CodeSpaceWriteScope` (same APRR toggle).

### 2.2 Strategy B — `mprotect` W^X flips (fallback configuration)

Active when `V8_HEAP_USE_PTHREAD_JIT_WRITE_PROTECT` is false
(pointer compression **without** external code space — code lives inside
the 4 GiB compression cage, which "has to be reserved with MAP_JIT …
too expensive", and a shared cage must outlive any code range deleted
from it) and in any build targeting a platform without APRR. The
`BoundedPageAllocator` is then configured
`kMakeInaccessible` / `kAllocatedPagesMustBeZeroInitialized`:

1. Reserve `PROT_NONE` (no `MAP_JIT` for the shared cage).
2. **Commit per allocation:** `AllocatePages(access)` →
   `OS::SetPermissions` → `mprotect` to `RW`, `RWX`, or `RX` as asked.
   Code pages are typically committed `RWX` for the duration of
   compilation ("we switch with mprotect between R-X and RWX (due to
   concurrent compilation and execution)" — `code-space-access.h`).
3. **Finalise:** the embedded-builtins copy is the canonical flip
   sequence (non-APRR branch of `RemapEmbeddedBuiltins`):
   `SetPermissions(RW)` → `memcpy` → `SetPermissions(RX)`.
   Note `RW → RX`, never left `RWX` after publishing — except the
   Wasm/JS compile window, which uses `RX ↔ RWX` over the *whole module*
   because per-function ranges fragment and other threads may execute
   concurrently (hence process-wide, slow, and the reason
   `concurrent_sparkplug` is forced off on macOS arm64 in this config).
4. **Patch:** `mprotect(RX→RWX)` … write … `mprotect(RWX→RX)`.
5. **Free:** `FreePages` → `mprotect(PROT_NONE)` + `DiscardSystemPages`
   (`MADV_FREE_REUSABLE`, else `MADV_DONTNEED`). On macOS 11.2 the
   `RWX → PROT_NONE` `mprotect` is refused and V8 falls back to the
   `madvise` alone (pages stay accessible in the guest's view — a
   `tl` handler that *succeeds* the `mprotect` semantically must still
   let step 6 recommit cleanly).
6. **Recommit:** `MADV_FREE_REUSE` + `mprotect` back, or `MADV_DONTNEED`
   zeroing via the discard path.

This is the sequence the task calls "mprotect to RX after writing code".
A guest Node built in this configuration (or an older V8) will call the
libSystem `mprotect` import constantly during tier-up. `tl` must treat
those calls as protection *bookkeeping*, not as host page-table edits (§5).

### 2.3 What never happens

- No `MAP_SHARED`+`PROT_EXEC` file mappings for JIT code (snapshot/blob
  mappings are `PROT_READ` file maps; builtins are copied or `mach_vm_remap`ed).
- No per-function `mmap` (allocations are carved from the one reservation
  by `BoundedPageAllocator`/`RegionAllocator`).
- No `msync` on code pages; discard is `madvise`.
- On the APRR path, no `mprotect` on committed code pages at all after
  the initial RWX commit — a guest that sends `mprotect(addr,len,RX)` on
  a `MAP_JIT` page is *not* running the default Node configuration.

## 3. The host's view: where `tl` sits

`tl` (`src/tl.c`) is an in-process interpreter: guest arm64 VA == host VA
for everything in registered regions (segments are slid into one
reservation, guest `mmap` results are real host pointers). Guest code
fetches are `rd_mem(pc,4)` + `memcpy` (tl.c:78–87, 1013); guest stores are
`wr_mem` → `memcpy` to the same address. The host CPU never executes a
guest byte. Host-call marshaling (`host_call_dispatch`) special-cases
only `mmap` among the VM calls (tl.c:846–850):

```c
if(!strcmp(name,"mmap")){
    long r=tl_host_call(fn,cpu.x[0],cpu.x[1],cpu.x[2],cpu.x[3],cpu.x[4],cpu.x[5],NULL,0);
    if(r!=(long)-1 && r>0) add_region((uint64_t)r,(uint64_t)r+cpu.x[1]);
    cpu.x[0]=(uint64_t)r; cpu.pc=strip_pac(cpu.x[30]); return;
}
```

Current registry (tl.c:59–77): `Region { uint64_t lo, hi; }`, fixed
`MAX_REGIONS 256`, append-only `add_region`, unlocked-scan `in_regions`.
Used for: segment registration (tl.c:478), guest stack (1889, 2218),
the interpreter loop-head pc check (tl.c:1009 → exit 126 "not in guest
memory"), `strip_pac` (190), import-vs-guest-code disambiguation (155),
and stack-arg passing validity (947, 968). `CHECK_MEM` is deliberately
permissive ("still try: may be host heap ptr; segv handler recovers").

Everything else VM-shaped falls through to the generic host trampoline:
`mprotect`, `munmap`, `madvise`, `msync`, `mincore`,
`pthread_jit_write_protect_np`, `pthread_jit_write_protect_supported_np`,
`sys_icache_invalidate` are all resolved against the host's x86_64
libSystem/libpthread and called with guest arguments verbatim. Raw
`svc` guests fare worse: `svc_emulate` (tl.c:513–522) implements only
`exit`/`read`/`write`; a nostdlib guest issuing `svc` `SYS_mmap` (197),
`SYS_mprotect` (74), `SYS_munmap` (73) or `SYS_madvise` (75) exits 126.
(V8/Node guests reach these through libSystem import stubs, so the
import handlers are the load-bearing path; the `svc` numbers are listed
in §5.4 for completeness.)

Consequences today, for a Strategy-B guest (and partly for Strategy A):

| Guest call | Today | Failure mode |
|---|---|---|
| `mmap(PROT_NONE\|MAP_JIT, NORESERVE)` reservation (GBs) | forwarded; `add_region` | works on unsigned Intel `tl`; region table starts filling |
| `mmap(MAP_FIXED, RWX\|MAP_JIT)` commits inside reservation | forwarded; **append** overlapping region | duplicates pile up; no subrange bookkeeping; counter silently stops at 256 (tl.c:66 `if(g_nregions<MAX_REGIONS)`) |
| guest branch into JIT page after table full | `in_regions(pc,4)` false | **exit 126** at tl.c:1009–1011 although the page is valid |
| `mprotect(RWX→RX)` after writing code | forwarded to host `mprotect` | host page becomes RX; next patch store faults in `wr_mem` → armed SIGSEGV handler → **exit 139** (tl.c:83–87) |
| `mprotect(RX→RWX)` to patch again | forwarded, succeeds on Intel | works by accident on unsigned x86_64; breaks under Hardened Runtime (§6) and on any future AS host |
| `pthread_jit_write_protect_np(0/1)` (Strategy A) | forwarded to host x86_64 libpthread | no-op-ish on Intel (supported=false there), harmless **today**; caches nothing; but see §6 for AS/HR |
| `pthread_jit_write_protect_supported_np()` | forwarded → **0 on Intel host** | guest V8 compiled with `V8_HAS_PTHREAD_JIT_WRITE_PROTECT` does not re-query at runtime the way the generic trampoline implies; but any guest code that *does* branch on it would wrongly take the mprotect-fallback path |
| `madvise(MADV_DONTNEED/FREE_REUSABLE)` | forwarded | actually correct on identity-mapped host pages — as long as nobody `mprotect`ed them RX/NONE first (§1.2 ordering trap) |
| `munmap` of a code subrange / reservation | forwarded | host pages gone, registry still lists them → stale-valid reads, or host fault → exit 139; reuse of the VA by a later guest `mmap` "works" only because the host re-maps it |
| `mmap(MAP_FIXED)` onto a loader segment / stack | forwarded unchecked | **host `MAP_FIXED` clobbers `tl`'s own segments** — the exact hazard `agents/05-vm-memory.md` §1 warns about; guest-controlled |

Loader segments have the mirror problem: `load_segments` mprotects each
segment to its real `initprot` (tl.c:477, and the
`apply_image_binds` RW→restore pair at 2033/2041), so `__TEXT` is host-RX.
An interpreted guest store into `__TEXT` (self-patching, or V8 patching
builtins it considers writable) faults the host instead of following
guest semantics. `src/vm.h` already prescribes the cure (§4.3: map RW,
set final prot in the *table*, never leave host RWX) — the interpreter
just doesn't have a prot column yet.

## 4. Sequence walkthroughs (what the handlers must survive)

### 4.1 Strategy A, isolate creation (default Node)

```
mmap(hint≈builtins±4GiB, code_range, PROT_NONE, ANON|PRIVATE|NORESERVE|MAP_JIT, TAG255)  → reserve
mprotect(base, size, PROT_RWX)            // initial commit; legal on MAP_JIT reservation
madvise(base, size, MADV_FREE_REUSABLE)   // discard → fallback MADV_DONTNEED
loop per allocation:
  madvise(pages, MADV_FREE_REUSE)         // "recommit" — no mprotect, no mmap
  pthread_jit_write_protect_np(0)        // guest libpthread import
  ... interpreted stores write arm64 code ...
  pthread_jit_write_protect_np(1)
  madvise(pages, MADV_FREE_REUSABLE)      // on free
```
`tl` trace expectation (`TL_TRACE_IMPORTS=1`): one giant reservation,
one `mprotect` to RWX, then a long tail of `madvise` + toggle calls and
*no* further `mmap`/`mprotect` for JS code. If `tl` forwards the toggle
to the Intel host it happens to be a no-op; the danger is only the
`supported_np → 0` mismatch for any guest that branches on it, and the
`mprotect(RWX)` at step 2 succeeding/failing differently under HR (§6).

### 4.2 Strategy B, compile → publish → patch → free

```
mmap(PROT_NONE, cage/code_range)                       reserve
mmap(MAP_FIXED|ANON|PRIVATE, RWX)  (or mprotect RWX)   commit code pages
mprotect(RX)                                          publish      ← the call in the task
... execute (interpret) ...
mprotect(RWX) ... stores ... mprotect(RX)             patch (tier-up)
mprotect(PROT_NONE); madvise(MADV_FREE_REUSABLE)       free  (order may swap by V8 version)
madvise(MADV_FREE_REUSE); mprotect(RWX)                recommit on reuse
```
Every `mprotect` here is on ranges the guest itself `mmap`ed or
reserved. `tl` must succeed all of them *semantically* (update guest
prot) while leaving host pages RW, so the patch stores between the
flips are interpreted `memcpy`s, not host faults. Note the free-step
ordering trap (§1.2): if `tl` forwarded step 5's `mprotect(PROT_NONE)`
to the host *before* the guest's `MADV_FREE_REUSABLE`, the host
`madvise` would fail `EPERM` (non-writable) — invisible in the guest
(it falls back to `MADV_DONTNEED`), but a silent accounting divergence.
Registry-only `mprotect` + forwarded `madvise` on still-RW host pages
makes both orders work.

### 4.3 Wasm module

Same as 4.2/4.1 but per-module: reserve `kNoAccessWillJitLater`, commit
RWX, discard; lazy-compile patches individual functions inside
`CodeSpaceWriteScope`; in the mprotect-fallback mode the *whole module*
flips `RX ↔ RWX` around tier-up. Jump-table pages are patched through
the same scope. Handler requirement: `mprotect`/`madvise` ranges that
span many small registered subranges (or one big reservation with
`PROT_NONE` holes) must be accepted and applied to every overlapped
registry entry, splitting at boundaries (§5.2).

### 4.4 Embedded builtins remap (either strategy)

`RemapEmbeddedBuiltins` copies the blob into the code range near its
end (`memcpy` under a write scope, after `RecommitPages(RWX)` or a
`SetPermissions(RW)`), or `mach_vm_remap`s it `RX` on top of the
reserved slot. The guest may therefore present `mach_vm_remap`/
`vm_remap` Mach calls. `tl` has no Mach-trap surface at all today;
recommendation: intercept, validate both ranges are registered guest
regions, perform a plain `memcpy` of the page-rounded length, set the
destination's guest prot to `RX`, return `KERN_SUCCESS`. Do not forward
a Mach trap to the host — it would operate on host VM objects the guest
does not own.

## 5. Recommendation: guest-prot registry, host stays RW

This is the `src/vm.h` design (§4.3, §7.1: the region *table* prot is
the authority; host prot may be a superset) applied to the current
single-file interpreter, extended with prot/kind columns.

### 5.1 Registry v2

```c
typedef struct {
    uint64_t lo, hi;        // guest(=host) VA, page-aligned, sorted, non-overlapping
    uint32_t guest_prot;    // TL_VM_PROT_READ|WRITE|EXEC as granted to the guest
    uint32_t kind;          // SEGMENT | MAP | JIT | STACK | HEAP
} Region;                   // dynamic array; grow on demand (drop the 256 cap)
```

Invariants: sorted, non-overlapping, split/merge at every
`mmap(MAP_FIXED)`/`mprotect`/`munmap` boundary, adjacent equal-prot
entries coalesced. Loader segments are registered with
`prot_of(seg->initprot)` (tl.c:230) instead of being host-mprotect'ed
to RX. Host pages for *all* regions are kept `PROT_READ|PROT_WRITE`
(except `PROT_NONE` reservations, which stay `PROT_NONE` until a
`MAP_FIXED` commit or an `mprotect`-up — see §5.3). Interpreter
enforcement replaces host enforcement:

- fetch (`cpu.pc`, tl.c:1009): require a registered region whose
  `guest_prot & EXEC`; keep the existing permissive path for
  unregistered PCs that are genuine host import pointers (checked
  *before*, tl.c:1001–1006).
- load (`rd_mem`): if the address is in a registered region, require
  `READ`; unregistered → today's try-and-recover behaviour (host heap
  pointers returned by forwarded `malloc` etc.).
- store (`wr_mem`): if registered, require `WRITE`; on violation print
  pc + guest addr + region prot to stderr and exit 139 — the same code
  the host-fault path uses today, minus the SIGSEGV roulette. A
  `RX→RWX`-less patch attempt by the guest is a guest bug and should
  look like one, not like a `tl` crash.

Known, accepted leak: host libc calls made through the generic
trampoline (`memcpy`/`memset`/`read`/`write` with guest buffers) write
through host pages directly and bypass the store check. That is
already true for `CHECK_MEM` today; the interpreter-internal stores
(JIT code patching) are the ones that matter for V8, and those go
through `wr_mem`. Tightening the handful of buffer-taking imports is
separate work (agent 08 tiering), not a blocker here.

Concurrency: guest threads are host threads running the interpreter.
`mprotect`/`munmap` mutate the registry under `g_regions_lock`; the
fetch/store checks read it under the same lock (the current unlocked
scan in `in_regions` is a pre-existing race worth fixing while the
struct changes). Because host pages never change prot under a running
thread, the §7.4-of-vm.h "quiesce before unmap" hazard shrinks to
`munmap` itself: remove/split the registry entry *before* the host
`munmap`, accept that a thread already inside `rd_mem` on that range
may still fault — same contract as today, now documented at the call site.

### 5.2 Handlers, in `host_call_dispatch` next to the existing `mmap` case

```c
/* guest mmap: strip what the interpreter does not need.
 * args: x0 addr, x1 len, x2 prot, x3 flags, x4 fd, x5 offset */
if(!strcmp(name,"mmap")){
    uint64_t addr=cpu.x[0], len=cpu.x[1]; uint32_t prot=(uint32_t)cpu.x[2];
    uint64_t flags=cpu.x[3];
    bool jit = !!(flags & 0x800 /*MAP_JIT*/);
    bool fixed = !!(flags & 0x10 /*MAP_FIXED*/);
    uint64_t hflags = flags & ~0x800;                 // never consume host MAP_JIT
    int hprot = PROT_NONE;
    if(prot & TL_VM_PROT_WRITE || prot & TL_VM_PROT_EXEC) hprot = PROT_READ|PROT_WRITE;
    else if(prot & TL_VM_PROT_READ)                     hprot = PROT_READ;
    if(fixed && !region_is_guest_reservation(addr,len)) { cpu.x[0]=(uint64_t)-ENOMEM... }
    long r=tl_host_call(fn,addr,len,hprot,hflags,cpu.x[4],cpu.x[5],NULL,0);
    if(r!=-1 && r>0) region_replace(r, r+round_up(len), prot,
                                    (prot&TL_VM_PROT_EXEC)||jit ? KIND_JIT : KIND_MAP);
    cpu.x[0]=r; cpu.pc=strip_pac(cpu.x[30]); return;
}
```

Points: `MAP_FIXED` is only honoured on top of an existing registered
reservation (the V8 commit pattern); a guest `MAP_FIXED` aimed at
loader segments, the guest stack, or unregistered host space fails
closed (`-1`, `errno=EINVAL` via the guest `__error` cell) instead of
forwarding a host-clobbering `MAP_FIXED`. File-backed anonymous-tag
fds (`VM_MAKE_TAG(255)`) pass through untouched. Length is rounded up
to the *host* page for the registry (guest lengths are already 16 KiB
multiples; host rounding is a superset of the guest's).

```c
/* guest mprotect: registry-only. NEVER call host mprotect for EXEC. */
if(!strcmp(name,"mprotect")){
    uint64_t addr=cpu.x[0], len=cpu.x[1]; uint32_t prot=(uint32_t)cpu.x[2];
    if(len==0){ cpu.x[0]=0; ... return; }
    if(addr & (page-1)) { guest_errno=EINVAL; cpu.x[0]=-1; ... return; }
    if(!region_range_registered(addr, len)) { guest_errno=ENOMEM; cpu.x[0]=-1; ... }
    region_set_prot(addr, len, prot);   // split at boundaries; coalesce
    cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
}
```

Why registry-only, even for downgrades to `PROT_NONE`: (a) the host
page must stay readable for the *next* flip back and for a following
`MADV_FREE_REUSABLE` (§1.2); (b) a guest `RX` page that the interpreter
must fetch from is read by `memcpy`, which needs host `READ`, not host
`EXEC`; (c) any host `PROT_EXEC` we set is a host-signing liability
(§6) buying nothing. The one case host state matters is a
`PROT_NONE` *reservation* that was never committed: it is already host
`PROT_NONE`, and `region_set_prot` to `RW/RWX/RX` must then materialise
it — implement that branch as a host `mmap(MAP_FIXED, RW)` over the
subrange (the `vm.h` §6 "remapped fresh-anon on reuse"), not as
`mprotect`, so the fresh-anon zero-fill guarantee holds.

```c
if(!strcmp(name,"munmap")){
    if(!region_range_registered(addr,len)) → -1/EINVAL
    region_remove(addr,len);                 // split survivors first
    long r=munmap((void*)addr, len);          // host unmap, validated range only
    ...
}
if(!strcmp(name,"madvise")){
    if(!region_range_registered(addr,len)) → -1/ENOMEM
    long r=madvise((void*)addr, len, (int)advice);  // forward: FREE_REUSABLE/DONTNEED/FREE_REUSE
    /* guest_prot unchanged; DONTNEED zeroing is visible because reads
       go to the same host pages. */
}
```

`madvise` validation must accept ranges inside a `PROT_NONE` guest
reservation whose registry prot is `NONE` (V8 discards whole the
pre-committed region; after strategy-A step 2 the registry prot is
RWX, after a strategy-B free it is NONE — both discardable).

```c
if(!strcmp(name,"pthread_jit_write_protect_supported_np")){
    cpu.x[0]=1; cpu.pc=strip_pac(cpu.x[30]); return;   // guest was built expecting APRR
}
if(!strcmp(name,"pthread_jit_write_protect_np")){
    /* no-op: state is always "writable" host-side; guest_prot of JIT
       regions stays RWX. Nested scopes need no counter. */
    cpu.pc=strip_pac(cpu.x[30]); return;
}
if(!strcmp(name,"pthread_jit_write_with_callback_np")){
    /* guest callback is arm64 code — forwarding it to the host libpthread
       would call a guest address as host code. Warn + fail closed. */
    fprintf(stderr,"tl-run: pthread_jit_write_with_callback_np unsupported\n");
    cpu.x[0]=(uint64_t)-1; cpu.pc=strip_pac(cpu.x[30]); return;
}
if(!strcmp(name,"sys_icache_invalidate") || !strcmp(name,"__builtin___clear_cache")){
    cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;  // interpreter reads memory directly
}
```

Returning `supported=1` is deliberate: the guest binary was compiled
with `V8_HAS_PTHREAD_JIT_WRITE_PROTECT=1`; if runtime probing said 0,
correct V8 code would fall back to the mprotect strategy — which our
`mprotect` handler now also emulates, so either answer is survivable,
but `1` matches the guest's build-time assumption and its
`RwxMemoryWriteScope` becomes a no-op. The reciprocal obligation:
JIT-kind regions must allow interpreter stores in *both* toggle states,
i.e. keep their registry prot `RWX` (do not model APRR as prot flips in
the registry — the toggle carries no address, so it cannot be modelled
per-region anyway).

### 5.3 `mprotect` semantics checklist (Darwin surface V8 exercises)

- len 0 → success, no-op. Unaligned addr → `EINVAL` (V8 never does this;
  guest libc might).
- Range partially registered → `ENOMEM`, no partial application
  (atomicity matters: V8 checks the return and `CHECK`s).
- Range spanning a reservation + committed subranges → apply to all.
- `PROT_NONE → RWX` on a never-committed reservation slice →
  materialise host RW pages, zero-filled (§5.2).
- `RWX → PROT_NONE` (strategy-B free) → registry NONE, host pages stay
  RW mapped underneath until `munmap`/reuse; footprint is virtual-only
  anon pages the guest will `madvise`-discard next. Accept the retained
  VA; physical pages were already discarded by the guest's `madvise`.
- Guest `errno` must land in the guest TLS cell (agent 08 §29 pattern:
  sync at the trampoline boundary), not the host `errno` — the current
  generic trampoline's `cpu.x[0]=r` with host `errno` set is *close*
  but the wrappers for these four calls should set the guest cell
  explicitly, as `write`/`read` svc handlers already do with `cpu.C`.

### 5.4 Raw `svc` guests

Share the same helpers from `svc_emulate`: `SYS_mmap` 197, `SYS_mprotect`
74, `SYS_munmap` 73, `SYS_madvise` 75 (from the SDK `sys/syscall.h`).
Return convention there is already `-errno` in `x0` + carry clear on
success (tl.c:518); keep it consistent with the import handlers.

## 6. `CS_SIGNED` / Hardened Runtime restrictions on the *host* process

### 6.1 What the flags are

`CS_SIGNED`, `CS_VALID`, `CS_ADHOC`, `CS_RUNTIME` (= `CS_HARDENED_RUNTIME`)
are kernel code-signing flags on a *process*, derived at exec from that
process's own Mach-O signature (XNU `cs_blobs.h`; **not a public runtime
API** — observable via `codesign -dvv` output such as
`flags=0x10000(runtime)` or `flags=0x2(adhoc)`, never settable by running
code). Roughly: `CS_SIGNED` = signature blob present, `CS_VALID` = it
validated, `CS_ADHOC` = signed with identity `-`, `CS_RUNTIME` = Hardened
Runtime (`codesign --options runtime`). Signing `tl` makes the *`tl`
binary* `CS_VALID`; it signs no page any JIT generates at runtime, guest
or host. The guest Node's own signature is never evaluated by the kernel
in `tl` (we mmap the file as data and interpret it — agents/14 §2), so
guest `CS_*` flags are simply absent from this discussion.

### 6.2 The matrix that matters

| Host (`tl`) signing | Guest `MAP_JIT` forwarded verbatim | Guest RWX `mmap`/`mprotect→EXEC` forwarded | Guest code as emulated above (§5) |
|---|---|---|---|
| Unsigned (current `tl`) | works on Intel | works on Intel | works |
| Ad-hoc, no HR (`CS_ADHOC\|CS_VALID`) | works on Intel | works on Intel | works |
| Developer-ID + HR (`CS_RUNTIME`), no `allow-jit` | `mmap(MAP_JIT)` fails (`EINVAL`); V8 OOMs | execute → `SIGKILL` Code Signature Invalid at first jump; on newer macOS (26) the `mprotect(PROT_EXEC)` on anon pages is itself refused without `allow-unsigned-executable-memory` | **works** — host never requests JIT memory |
| HR + `allow-jit` | works, but consumes the documented **one** `MAP_JIT` region | still killed | works; region left for `tl`'s own JIT |

Key points:

- On Intel, Hardened Runtime is opt-in via the signature; that is why
  unsigned/ad-hoc `tl` "works" in development while a notarized build
  would die. Apple Silicon makes W^X/APRR unconditional, HR or not:
  `RWX` without `MAP_JIT` fails, and `MAP_JIT` pages can only be toggled
  per-thread, never `mprotect`ed. Any future arm64 host port of `tl`
  (Research: agents/19 §5.3) inherits this in full.
- Failure mode is a kill, not an error return: the classic symptom is
  `EXC_BAD_ACCESS (SIGKILL - Code Signature Invalid)` at the first
  execution of unsigned pages, which looks like a random crash far from
  the allocation that caused it. Test signed builds early (agent 19 §8).
- Entitlements are baked in at sign time and silently stripped by a
  later `codesign` without `--entitlements`. `allow-jit` is scoped and
  auditable; `allow-unsigned-executable-memory` is the broad switch
  (any unsigned exec memory, no `MAP_JIT` discipline) — do not take it
  to make forwarded guest allocations work; §5 removes the need.
  `disable-executable-page-protection` (disables AMFI enforcement for
  the process) must never ship (agents/14 §3.2, §13).
- The `jit-write-allowlist` entitlement, if ever adopted for `tl`'s own
  JIT, **disables** `pthread_jit_write_protect_np` process-wide — one
  more reason the guest toggle must be intercepted, never forwarded:
  forwarded, it would crash a host that adopted the allowlist pattern
  for its own codegen (agents/19 §5.3).

### 6.3 Two JITs, one entitlement budget

After this change there are two completely different "JITs" in one
process and they must not share machinery:

1. **Guest V8's JIT** — arm64 bytes in guest pages, interpreted. Needs
   *no* host entitlement, *no* `MAP_JIT`, *no* host `PROT_EXEC`. Its
   `mmap`/`mprotect`/`pthread_jit_*` calls are emulated (§5).
2. **`tl`'s own block JIT** (future, agents/19 phase 4) — real x86_64
   bytes the host CPU executes. Needs the single documented `MAP_JIT`
   arena + `allow-jit` (if HR) + APRR toggling on Apple Silicon hosts,
   or plain `mprotect` flips on Intel. Its arena is allocated by `tl`
   itself, never by forwarding a guest call.

Letting guest `MAP_JIT` mmaps reach the host would spend budget (2)
owns — under HR+`allow-jit` the first guest reservation could become
the process's one `MAP_JIT` region and `tl`'s own allocator would then
fail (or vice versa). Stripping the flag in the guest-`mmap` handler
is what keeps the budgets separate. The discriminating test: a
Hardened-Runtime `tl` signed *without* `allow-jit` must still run a
guest Node that JIT-compiles JavaScript — trivially true under §5,
impossible under forwarding (§8).

## 7. What was *not* needed

- **Dual-mapped aliases** (same pages mapped RW and RX under two VAs,
  the classic pre-APRR W^X trick): pointless under interpretation —
  there is one VA and one consumer (`memcpy`). The registry prot
  replaces the second mapping.
- **`sys_icache_invalidate` / `__builtin___clear_cache`**: the
  interpreter re-reads guest memory for every fetch (tl.c:1013), so
  guest writes are visible immediately on every thread. Forwarding
  x86_64 cache maintenance would be meaningless; no-op (§5.2).
- **Mach `vm_allocate`/`vm_protect`/`vm_remap` forwarding**: guest Mach
  traps have no `tl` surface today; the one V8-shaped case
  (`mach_vm_remap` of builtins, §4.4) is emulated as `memcpy` + prot set.
- **Guard-region tricks for the cage**: V8's pointer-compression cage
  relies on `PROT_NONE` guard spans faulting natively. Under `tl`,
  accesses are registry-checked (`ERR_FAULT` → exit 139 with pc) —
  coarser than a deliverable guest `SIGSEGV`, but fail-closed and
  observable. Delivering signals into guest handlers is agent 09/10
  territory, not this one.

## 8. Verification checklist for the implementer

Synthetic arm64 guests (cross-compiled like `tests-src/`):

1. `mmap(RWX)` → write `add x0,x0,#1; ret` bytes → `mprotect(RX)` →
   call it → returns 2. Then `mprotect(RWX)` → patch immediate → call
   again. (Strategy-B publish/patch loop.)
2. `mmap(PROT_NONE, MAP_NORESERVE)` 64 MiB reservation →
   `mmap(MAP_FIXED, RWX)` commits at reservation+16 KiB and +32 KiB →
   execute both. Repeat 300 commits (registry-cap regression).
3. Strategy-A shape: reservation with `MAP_JIT`, `mprotect(RWX)`,
   `madvise(FREE_REUSABLE)`, `pthread_jit_write_protect_np(0)`, write,
   `pthread_jit_write_protect_np(1)`, execute — with
   `pthread_jit_write_protect_supported_np()` returning 1.
4. `madvise(MADV_DONTNEED)` zeroes a page the guest then reads as 0;
   `MADV_FREE_REUSABLE` issued *before* and *after* a guest
   `mprotect(PROT_NONE)` both succeed (guest returns 0).
5. `munmap` a subrange → branch to it faults (exit 139, not 126);
   re-`mmap` the same VA → fresh zeros, executes new bytes.
6. Guest `MAP_FIXED` onto a loader segment address → fails, loader
   bytes intact (`tl` survives; guest sees `EINVAL`).
7. Store into an `RX` guest region without flipping first → exit 139
   naming pc and the region prot (not a host SIGSEGV backtrace).

Real guests:

8. arm64 Node hello-world + a JIT-forcing workload
   (`--trace-code-range-allocation` in `NODE_OPTIONS` to eyeball the
   reservation; `TL_TRACE_IMPORTS=1` to confirm the §4.1 syscall diet:
   one reservation, RWX commit, then `madvise`/toggle traffic only).
9. A Wasm module that tier-ups (liftoff → turbofan) — exercises
   per-module `CodeSpaceWriteScope` patching.
10. **Signed-build smoke test:** `codesign --options runtime` `tl`
    *without* `--entitlements`, then re-run (8). Must pass unchanged —
    this is the test that proves guest JIT needs no host entitlement,
    and the one an unsigned dev build cannot provide. Re-signing with
    `--entitlements` containing `allow-jit` must *also* pass (future
    block-JIT readiness, agents/19 §5.1).

## 9. References

V8 (consult current `main`; Node vendors the same code under
`deps/v8/`):

- `src/base/platform/platform-posix.cc` —
  `GetFlagsForMemoryPermission` (`MAP_JIT` policy), `OS::SetPermissions`
  (11.2 `RWX→NONE` fallback, `MADV_FREE_REUSE`), `OS::DiscardSystemPages`
  (`MADV_FREE_REUSABLE`→`MADV_DONTNEED`), `CreateAddressSpaceReservation`
  (retry without `MAP_JIT`).
- `src/base/build_config.h` — `V8_HAS_PTHREAD_JIT_WRITE_PROTECT`
  (macOS+arm64 compile-time assumption).
- `src/common/globals.h` — `V8_HEAP_USE_PTHREAD_JIT_WRITE_PROTECT`
  points 1–4 (whole region RWX-then-discard; never reconfigure;
  `kNoAccessWillJitLater` cage exclusion).
- `src/heap/code-range.cc` — reservation/hinting, pre-commit +
  discard, `RemapEmbeddedBuiltins` (APRR vs `SetPermissions(RW→RX)`
  branches, `mach_vm_remap` RX path).
- `src/common/code-memory-access.h` / `-inl.h` —
  `RwxMemoryWriteScope` (`pthread_jit_write_protect_np(0/1)` when
  supported; no-op otherwise), thread-isolation `RegisterJitPage`.
- `src/wasm/code-space-access.h`, `wasm-code-manager.cc` — per-module
  code space, whole-region pre-commit, `RX↔RWX` mprotect fallback note.
- `src/base/bounded-page-allocator.h` — `kRecommitOnly`/`kDiscard` vs
  `kMakeInaccessible` (the two strategies, as allocator modes).

Apple / Darwin:

- Developer Documentation: "Porting just-in-time compilers to Apple
  silicon" (`MAP_JIT`, APRR, one-region expectation under HR,
  callback allowlist + `jit-write-allowlist` disabling the direct toggle).
- Entitlement docs: `com.apple.security.cs.allow-jit`,
  `…allow-unsigned-executable-memory`,
  `…disable-executable-page-protection`, `…jit-write-allowlist`.
- `mmap(2)`, `madvise(2)` (`MADV_FREE_REUSABLE` 7, `MADV_FREE_REUSE` 8,
  `MADV_DONTNEED` 4), `pthread_jit_write_protect_np(3)` man pages;
  SDK headers `<sys/mman.h>` (`MAP_JIT 0x0800`), `<sys/syscall.h>`
  (`SYS_munmap 73`, `SYS_mprotect 74`, `SYS_madvise 75`, `SYS_mmap 197`).

Local design record:

- `agents/05-vm-memory.md` §4.3 (never host-RWX; table prot is the
  authority), §7.1 (translation checks), §7.4 (concurrency/quiesce).
- `agents/14-signing-sandbox.md` §3.2–3.3 (JIT pages, entitlements,
  "SIGKILL Code Signature Invalid"), §13 red lines.
- `agents/19-jit-roadmap.md` §5 (CS flags, `allow-jit` arena design,
  signed-build smoke test) — the *host* JIT half of §6.3 above.
- `src/vm.h` (`TL_VM_PROT_*`, `tl_vm_protect`, `tl_vm_mmap_alloc`),
  `src/tl.c` lines 59–87, 230, 460–483, 846–850, 1009–1013 (current
  registry and mmap handler this doc proposes to replace).
