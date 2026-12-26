# 19 — V8 Sandbox Under tl: Pointer Compression, the 1 TB Reservation, and Trusted Space

Agent 19/20 · `agents-node/` series (Node/V8 guests under TranslationLayer)
Scope: what a sandboxed V8 guest (Chrome/Electron/d8-style arm64 build, and
sandbox-capable Node builds) assumes about the process virtual address space,
and what actually happens to those assumptions when the guest runs under
`tl`'s slid guest reservations in the x86_64 host process.

## 0. Verdict

- **A sandbox-enabled arm64 V8 guest is the hardest VM citizen tl will ever
  host**, not because it uses much memory — it commits almost none of its
  reservation — but because it makes *address-space shape* a correctness and
  security invariant: a multi-hundred-GB-to-1 TB contiguous `PROT_NONE`
  reservation with **4 GiB alignment**, **inaccessible guard regions glued to
  both ends**, sub-commits inside the reservation, and raw host pointers
  (its own mmap results) stored in the `x28` cage-base register and in
  out-of-sandbox pointer tables. Pointer compression makes the interpreter's
  job easy (compressed offsets are slide-invariant) and the alignment
  requirement absolute.
- **Under tl today that guest does not run on a designed path — it runs by
  accident, if at all.** tl forwards the guest's `mmap` import verbatim to
  host x86_64 `mmap` (`src/tl.c:846-850`) and dereferences guest integers as
  host pointers (`rd_mem`/`wr_mem`, `src/tl.c:78-87`). A 1 TB `PROT_NONE`
  mmap forwarded verbatim *can* succeed on the host and then work, because
  guest VA and host VA are numerically the same in the current model. It
  fails, nondeterministically, when the kernel does not return a
  4 GiB-aligned address (plain `mmap` never promises alignment), when host
  mappings fragment the hole first, when the region table is full, or when
  V8 silently gives up and falls back to a *partially reserved* sandbox —
  the same JS keeps running with the sandbox's security guarantees removed.
- **The specified `vm.h` window model (`agents/05-vm-memory.md`, `src/vm.h`,
  not yet implemented in `tl.c`) cannot host this guest as written**: its
  whole window is sub-GB (256 MiB heap + 256 MiB mmap partition + 8 MiB
  stack + segments), its base is page/16 MiB-aligned rather than
  4 GiB-aligned, and its rule "a host pointer outside the window is never
  returned to the guest" (§7.2) is incompatible with how V8 allocates its
  cage, trusted cage, and pointer tables. §6 gives the two viable shapes:
  keep identity-model VM passthrough with sandbox-aware interposition (v1,
  recommended), or extend the window into a TB-scale *virtual* reservation
  under a 4 GiB-multiple bias (v2).

Assumptions grounded in current code: `map_guest()` (`src/tl.c:458-483`),
the `mmap` import interception (`:846-850`), `rd_mem`/`wr_mem` and their
no-op `CHECK_MEM` (`:69-87`), the fault handler (`:52-55`, installed
`:992-993`), instruction fetch (`:1009-1020`), `svc_emulate` (`:513-522`,
only exit/read/write), and the 256-entry region cap (`:60-68`).

---

## 1. What the guest V8 expects (native arm64 macOS)

Build-time facts first, because tl cannot infer them from the Mach-O header:
the sandbox is a **build flag** (`v8_enable_sandbox`, requires pointer
compression, requires 64-bit), not a runtime switch. Chrome/Electron/d8
arm64 macOS builds ship sandbox + pointer compression on; **official Node
arm64 builds currently ship pointer compression (hence sandbox) off**,
with unofficial pointer-compression Node builds existing. tl must handle
both populations; the difference is invisible until the guest's first
giant `mmap` (§8 detection). Constants below are current V8 main
(`include/v8-internal.h`); shipped guests vary by version (e.g. guard
sizes), so §6 never pattern-matches one exact size.

### 1.1 Pointer compression cage: 4 GiB, 4 GiB-aligned, at sandbox start

- `kPtrComprCageReservationSize = 1<<32` (4 GiB), base alignment 4 GiB.
- Heap objects are referenced by 32-bit offsets: `host_ptr = cage_base +
  zero_extend(u32)`. The cage base lives in a dedicated register — **x28 on
  arm64** (r14 on x64) — set by guest code from the Isolate's cage-base
  field, which came from V8's own allocator return value (§4, I5).
- Any corrupted 32-bit compressed pointer still decodes inside
  `[cage_base, cage_base+4 GiB)` by construction. A second, older decode
  path derives the cage base from an on-heap address by masking
  (`addr & -4 GiB`, `GetPtrComprCageBaseFromOnHeapAddress`) — **this path
  is only correct if the cage base is 4 GiB-aligned** (§4, I2).
- With the sandbox on, the 4 GiB cage sits at the *start* of the sandbox
  reservation; `sandbox_base == cage_base == x28`. The rest of the sandbox
  holds ArrayBuffer backing stores, Wasm memories, and other sandboxed
  allocations — never executable pages (max in-sandbox permission RW;
  `sandbox.cc` notes EXEC in-sandbox would need `MAP_JIT` on macOS and
  make `fork()` seconds-to-minutes slow for a 1 TB reservation).
- Without the sandbox but with compression, each IsolateGroup still gets
  a 4 GiB cage reservation (plus guard regions around it) — the alignment
  requirement exists in both populations.

### 1.2 Sandbox reservation: 1 TiB + guards, one `PROT_NONE` mmap

On macOS arm64 desktop (`kSandboxSizeLog2 = 40`; 128 GiB on Android/
ChromeOS-arm64, 16 GiB on iOS — not our guest):

```
|<-- guard -->|<--------------- 1 TiB sandbox (2^40) -------------->|<-- guard -->|
+-------------+------------------------------------------------------+--------------+
|  PROT_NONE  | 4 GiB cage (ROS/New/Old/Shared) | ArrayBuffers, Wasm|  PROT_NONE   |
+-------------+------------------------------------------------------+--------------+
              ^ sandbox base == x28           (plus, current V8:
                                                 trailing guard total 288 GiB)
```

- `kSandboxGuardRegionSize = 32 GiB + (kMaxSafeBufferSizeForSandbox+1)`,
  with `kMaxSafeBufferSizeForSandbox = 32 GiB-1`, i.e. **64 GiB per guard
  in current V8** (docs diagrams in older versions say 32 GiB), plus
  `kAdditionalTrailingGuardRegionSize = 288 GiB - guard` trailing
  (worst case: 8-byte element × 32 GiB buffer + bounded offset). Total
  one-shot reservation today: 1 TiB + 2×64 GiB + 224 GiB = **1376 GiB,
  `PROT_NONE`, nothing committed**. Older shipped V8s differ in guard
  accounting; the invariant tl must preserve is "sandbox ± guard band is
  one contiguous inaccessible reservation", not any exact total.
- The guards are load-bearing, not padding: TypedArray accesses compute
  `base + BoundedSize + index*elem_size` with **no bounds check**, relying
  on `BoundedSize` decoding to <32 GiB and the trailing PROT_NONE guard
  absorbing the overshoot as a clean fault.
- Reservation is attempted at a 4 GiB-aligned random hint via the
  platform page allocator (on Darwin, `mmap(PROT_NONE|MAP_ANON|
  MAP_NORESERVE)` subspaces or `mach_vm_map`). **Fallback ladder matters:**
  if the full reservation fails, V8 halves into *partially reserved*
  sandboxes (emulated subspace, only ≥8 GiB `kSandboxMinimumReservationSize`
  actually reserved, no real guards) down to 8 GiB, then fatal OOM.
  `--sandbox_prohibit_insecure_mode` (Chrome sets policy; Node usually
  does not) makes the partial mode fatal instead. A guest that "works"
  after a downgrade is running **without** sandbox isolation (§5, R2).
- The last page of the sandbox is reserved inaccessible and holds the
  empty-backing-store sentinel (`end()-1`); sandboxed pointers are stored
  offset-from-sandbox-base shifted left 24 bits
  (`kSandboxedPointerShift = 64-40`), decoding to `[base, base+1 TiB)` by
  shift alone. All of this arithmetic is on the numeric base value V8
  got from its allocator — see I5 for why tl's address model decides
  whether any of it still lands where V8 thinks.

### 1.3 Trusted space: outside the sandbox, its own 4 GiB cage

Security-sensitive objects — `Code`, `BytecodeArray`, `TrustedFixedArray`,
`ProtectedFixedArray`, Wasm trusted instance data — must not be corruptible
by an in-sandbox write, so they live in **TrustedSpace/SharedTrustedSpace
in a separate 4 GiB TrustedCage reservation** (4 GiB-aligned, `PROT_NONE`
with small (~1 MiB) guards, deliberately allocated above 4 GiB so a
top-bits-cleared trusted pointer cannot alias a compressed pointer).
References cross the boundary only through:

- `ProtectedTaggedMember` (trusted→trusted, compressed against the
  TrustedCage base) — never forgeable from inside;
- **TrustedPointerTable (TPT):** in-sandbox objects hold a 32-bit
  `TrustedPointerHandle`; resolution indexes a pre-reserved table outside
  the sandbox, checks a type tag packed with the entry, and a tag mismatch
  deliberately produces a non-canonical address that faults on use.
  `ExposedTrustedObject`s (`Code`, `BytecodeArray`, …) are registered
  unpublished, verified, then published (`InitDontPublish` → `Publish`);
  unpublished/partially-built objects resolve to inaccessible pointers.
- **JSDispatchTable (JSDT):** `JSFunction` holds a 32-bit dispatch handle;
  calling loads entrypoint + parameter count from one out-of-sandbox
  entry, so an attacker cannot mismatch a function's arity against its
  `Code`. Entry storage is hardware-write-protected where available.
- **ExternalPointerTable (EPT):** off-heap C++ pointers (embedder
  `v8::External`, native callbacks, Node/libuv objects) are stored as
  tagged EPT entries outside the sandbox; in-sandbox fields are handles.

For tl the point is directional: every one of these tables is a *guest
allocation outside the sandbox reservation* that guest V8 code fills with
**raw host pointers** (Code entrypoints in the guest's own code range,
embedder objects from host `malloc`). Whatever tl returns for those
allocations must stay outside the sandbox reservation and must survive
being stored in guest memory and dereferenced by later guest instructions
— true by construction in the identity model, a design problem in the
bias model (§4 I5, §6.2).

### 1.4 Neighbouring reservations the guest also makes

- **Code range** (outside sandbox, executable): 128–512 MiB PROT_EXEC
  reservation for JIT code (on arm64 macOS via `MAP_JIT`). Under tl these
  bytes are *source* for the interpreter, never host-executed (§4, I6).
- **Wasm memories** (inside sandbox): each 32-bit memory reserves ~8 GiB
  VA (memory + guard) `PROT_NONE`, committing only the current size;
  OOB accesses are *expected to fault* and be recovered by V8's trap
  handler (signal/Mach-exception machinery) as a JS trap, not a crash.
- **EPT/CppHeap tables:** 512 MiB reservations (desktop), mostly PROT_NONE.
- **Zero segment:** macOS `__PAGEZERO` (4 GiB) is checked
  (`has_zero_segment_`) as mitigation against Smi-as-pointer confusion.
  tl skips `__PAGEZERO` in `map_guest` (`:460`) — the guest's own check
  then reads whatever tl's environment answers, a benign divergence
  (defense-in-depth check, not a functional one).

---

## 2. What tl provides today — and what `vm.h` specifies

### 2.1 Current `tl.c`: identity model, accident-shaped

```
host process VA (x86_64)
  host image/libc heap ──┐
  tl segment window: mmap(NULL,span,PROT_NONE) then MAP_FIXED segments
                       slide = actual - lo (0x100000000 typical)   (:463-478)
  guest stacks: host mmap + 1 PROT_NONE guard page                 (:1886-1892)
  forwarded guest mmap/malloc results: raw host VA, interleaved anywhere
  guest JS/Wasm/code-range reservations: forwarded verbatim, unaligned,
                                         untracked beyond add_region()
```

- **Guest VA == host VA numerically.** Slide is applied once, at load:
  segment pointers, fixups, and entry are rewritten to slid (host)
  addresses (`:345-429`, `:453`, `:465-481`), and every later pointer the
  guest holds — from host `malloc`/`mmap` returns, from `x28` arithmetic,
  from GOT imports — is already a host VA. `rd_mem`/`wr_mem` dereference
  the guest integer directly; `CHECK_MEM` is a no-op comment ("still try:
  may be host heap ptr", `:77`). This is why forwarded V8 reservations can
  work at all, and why they are fragile: nothing enforces contiguity,
  alignment, guards, or prot; the region list (cap 256, `:60-68`, **silent
  drop past the cap**) only feeds fetch validation (`:1009`) diagnostics.
- **VM-op surface is one verbatim forward:** `mmap` is intercepted by name
  (`:846-850`, args straight through `tl_host_call`, result registered,
  returned raw). `mprotect`/`munmap`/`madvise`/`mach_vm_*` have *no*
  interception — they fall to the generic host-call gate with raw guest
  (= host) pointers, which is faithful and completely unpoliced.
  `svc_emulate` handles no VM syscalls at all (`:513-522`), so a guest
  reaching `mmap` via BSD syscall (guest-libc-internal path) dies with
  "unimplemented svc syscall … 126". V8 guests normally arrive via the
  libSystem import, so this is secondary — but it must be named, because
  nostdlib/minimal guests take the svc path.
- Segment protections are best-effort: `mprotect` failure keeps RW
  (`:477`); commit-time RW↔RX flipping exists only around initializers
  (`:2033-2041`). There is no guest-prot table; W^X for guest mappings is
  whatever the forwarded host page prot happens to be.
- Faults: one `SA_SIGINFO` handler for SIGSEGV/SIGBUS (`:52-55`, `:992`)
  longjmps to `rd_mem`/`wr_mem`, which **exit(139)** (`:80`, `:85`). There
  is no classification and no chaining to a guest handler (I6).

### 2.2 Specified `vm.h` window: bias model, sub-GB, incompatible as-is

`agents/05-vm-memory.md` + `src/vm.h` (spec artifact; no implementation
linked in `tl.c`) define one contiguous window, `host = bias + guest`,
reserved early via non-destructive `mach_vm_allocate` (`VM_FLAGS_FIXED`
probe, else `VM_FLAGS_ANYWHERE`), normalized `PROT_NONE`, partitioned
segments/heap(256 MiB)/mmap(256 MiB)/stack(8 MiB)/guards, with
`tl_vm_guest_to_host` as the only legal dereference and host pointers
outside the window never returned to the guest (§7). Three collisions
with §1, to be resolved before any V8 guest is attempted on that path:

1. **Scale:** the mmap partition (256 MiB default) is 5000× smaller than
   one sandbox reservation. Virtual size is free; the window must grow a
   TB-scale *virtual* service area or exempt huge reservations (§6.2).
2. **Alignment:** candidates step by `max(16 MiB, max_align)` (§3 attempt
   3) — a bias that is not a multiple of 4 GiB moves a 4 GiB-aligned
   guest VA to a non-4 GiB-aligned host VA, breaking decompress-by-mask
   (I2) even when every individual mapping "works".
3. **Pointer universe:** guest V8 stores host pointers in EPT/TPT/JSDT
   entries and in `x28`; under the bias model those fields would need
   per-field translation that a generic gate cannot invent (§4 I5). The
   §7.2 invariant is right for the *interpreter's* dereferences and wrong
   as a blanket rule for embedder-owned pointers.

---

## 3. Interaction map (summary)

| Guest V8 operation | Native assumption | tl today | Failure shape |
|---|---|---|---|
| `mmap(PROT_NONE, ~1.4 TiB)` (+ guards) | 4 GiB-aligned contiguous reservation + PROT_NONE guard bands | Verbatim host mmap, any page-aligned hole | ENOMEM, or unaligned base → CHECK/mask-decode corruption (I1/I2) |
| Sub-commit cage/backing stores (`MAP_FIXED` RW inside) | Range is reserved-owned | Verbatim `MAP_FIXED` host mmap | Clobbers host mapping if tracking desyncs; Darwin has no `MAP_FIXED_NOREPLACE` (agent-05 §1) (I3) |
| `mprotect` commit/decommit, guard pages | Guards stay inaccessible; code pages toggle RX/RW | Verbatim, unpoliced | Guest bug (or JS corruption reaching a syscall) can make guards RW, sandbox pages RX (I3) |
| `munmap`/`vm_deallocate` subrange | VA stays inside reservation, recommit-able | Verbatim free to host allocator | Next host `malloc` may land *inside* the sandbox hole → in-sandbox host objects, escape-by-construction (I4) |
| ArrayBuffer/Wasm alloc return | Inside sandbox, offset-encodable | Host return anywhere | Non-sandbox allocator builds break offset assumption; RLIMIT_AS/window ENOMEM (I5/I9) |
| Wasm OOB load | Faults into guard, trap handler recovers | `rd_mem` SIGSEGV → exit(139) | Whole-process death instead of JS RangeError/trap (I6) |
| `sigaction(SIGSEGV)` (trap handler) | Handler runs, resumes/throws | Forwarded verbatim overwrites tl handler, or tl handler exits first | Host jumps into arm64 guest handler bytes, or trap never delivered (I6) |
| Code-range `mmap(PROT_EXEC\|MAP_JIT)` | Executable reservation, toggled by scope | Verbatim host exec mapping (Intel) / failures under HR | Interpreter fetch needs the range registered; host EXEC is unnecessary risk (§6) (I6/I7) |

---

## 4. Interactions in detail

### I1. Huge `PROT_NONE` reservations through forwarded `mmap`

The reservation commits no pages, so physical RAM is not the constraint;
VA contiguity and accounting are. Forwarded verbatim, the host kernel
must find ~1.4 TiB contiguous free VA on x86_64 macOS. That is plausible
early in process startup and increasingly unlikely after tl has loaded
host frameworks, JIT caches, and the segment window — i.e. exactly the
agents/05 §3 "reserve early" hazard, except the hole needed is 1000×
larger. On failure the guest does not return `ENOMEM` to JS: V8's ladder
(§1.2) retries at half size as a partially reserved sandbox, then `Fatal
OOM` ("Failed to reserve the virtual address space for the V8 sandbox")
kills the process with a message that blames V8, not tl. Two tl-side
multipliers: any `RLIMIT_AS` the worker applies (agent-14 R8) counts
PROT_NONE reservations against the limit and can force the ladder by
policy; and ASLR on x86_64 macOS places host images/mmap region per-launch,
so "worked in testing" proves nothing (agent-05 §1).

### I2. Alignment: the 4 GiB requirement plain `mmap` cannot promise

V8 asks for alignment by hinting a 4 GiB-aligned address and using a
page allocator that can request alignment (subspace allocation). Darwin
`mmap(addr=NULL)` guarantees only page alignment; a non-`MAP_FIXED` hint
below the task minimum is ignored (agent-05 §1 probes). Consequences of
an unaligned-but-contiguous reservation, in increasing subtlety:

1. `CHECK(IsAligned(base, 4 GiB))`-style asserts in debug/some paths → abort.
2. `GetPtrComprCageBaseFromOnHeapAddress` masking (§1.1) computes
   `base & ~0xFFFFFFFF` ≠ `x28` → some decompressions land 0–4 GiB away
   from the same field's other loads → nondeterministic corruption that
   looks like a V8 bug and passes smoke tests that don't hit the path.
3. Sandboxed-pointer/sandbox-base arithmetic still "works" (offsets are
   relative), so the failure is selective — the worst kind to debug under
   an interpreter that cannot single-step host code.

`mach_vm_map` *does* take an alignment parameter — a guest that reserves
via `mach_vm_allocate`/`mach_vm_map` imports gets alignment from the host
kernel for free under verbatim forwarding, while an `mmap`-path guest
does not. tl must not depend on which door the guest walks in (§6 P0.1
handles both).

### I3. Sub-commits: `mprotect` and `MAP_FIXED` inside the reservation

After reserving, V8 commits subranges: cage pages RW, backing-store
chunks RW via `SetPagePermissions` (`mprotect`), huge Wasm reservations
left PROT_NONE beyond current size, decommit via `mprotect(PROT_NONE)` /
discard. All are legal host operations *inside an owned reservation* and
all are footguns outside one: Darwin lacks `MAP_FIXED_NOREPLACE`, so a
forwarded `MAP_FIXED` silently unmaps whatever host mapping occupies the
target (agent-05 §1) — tl's own segment window, a host dylib, the JIT
cache. Today nothing checks that a guest `MAP_FIXED`/`mprotect` target is
inside a guest-owned reservation before forwarding (`:846` handles only
`mmap`, and even it passes `cpu.x[3]` flags through unchecked). Equally,
nothing stops a forwarded `mprotect` from making a *guard* region RW or a
sandbox page PROT_EXEC — operations legitimate V8 never performs
(in-sandbox max is RW, §1.1), but a corrupted-pointer V8 bug reaching a
syscall, or a malicious guest binary (§5 R6), absolutely can. The
interpreter executes guest `mprotect` *calls* faithfully; the protection
V8 wanted was that JS corruption cannot *reach* a syscall with attacker
arguments. tl interposing on the VM surface is therefore both a safety
fix (don't clobber the host) and, for JS-attacker-vs-V8 in-guest, a
second line of defense — but only if tl validates against a reservation
tracker, which does not exist yet.

### I4. Decommit/`munmap`: the hole-reuse escape

Native V8's page allocator decommits by returning pages to inaccessible
state *inside its subspace*; the VA never re-enters the general allocator.
Forwarded verbatim `munmap`/`vm_deallocate` of a subrange does the
opposite: the VA hole goes back to the host kernel, and the next host
`malloc`/`mmap` (tl's own allocations, host libc, a framework) may be
placed inside what V8 still believes is its sandbox. An attacker with
in-sandbox write then corrupts a *host* object that has no business being
there — the sandbox escape the entire design exists to prevent, created
by tl's forwarding, not by a V8 bug. This is the single most important
semantic difference between "forward the syscall" and "emulate the
subspace", and it is invisible in functional testing (everything still
runs; only the security invariant changed). Mitigation is in §6 P0.3:
inside a tracked reservation, decommit means `mprotect(PROT_NONE)`,
never return VA to the host allocator.

### I5. Host-returned addresses vs sandbox-aligned assumptions (mixed universes)

V8's allocator contract, stated plainly: *the embedder's page allocator
must return the reserved base, and everything derived from it stays
offset-consistent.* Under tl's identity model every returned pointer is
a host VA the guest stores and reuses numerically, so consistency holds
iff every VM operation on that range is also identity-forwarded (I1–I4).
Breaks to audit:

- **Hint/asymmetry:** guest passes an aligned hint, host returns a
  different (unaligned) address; V8 code that *assumes* returned == hint
  aligned (mask decode paths, I2) breaks even though both addresses are
  "valid mappings".
- **Embedder allocator:** sandbox builds route ArrayBuffers through the
  in-sandbox allocator (backing stores inside the reservation,
  offset-encodable). Non-sandbox builds use the embedder allocator
  (Node/libuv `malloc`/`aligned_alloc` → forwarded host malloc). A
  sandbox guest whose embedder allocator is misconfigured to return
  host-heap pointers gets sandboxed-pointer overflow — V8 checks/fatals;
  tl's job is only to not *create* this situation by routing its
  guest-mmap partition (vm.h §6) in front of the in-sandbox allocator.
- **Bias model (vm.h §7):** guest VA = host VA − bias. `x28` would hold a
  guest VA; host-call args carrying it must be translated +bias at the
  gate and results −bias on return — including opaque embedder pointers
  stored in EPT entries (host objects the gate never sees typed). This is
  tractable only for intercepted, typed APIs; it is why §6.1 keeps v1 in
  the identity model and treats bias+v8 as a separate design, not a flag.
- **tl's own masks:** `strip_pac` truncates to 36 bits (`:190`,
  `a & 0xFFFFFFFFF`) and chained-fixup paths mask to 36/48 bits
  (`:412`, `:425`). Those are correct for arm64e guest *code* pointers
  today, but any tl path that touches an allocator-returned V8 pointer
  (cage base, backing stores, TPT entries) with a 36-bit mask corrupts
  it: x86_64 host VAs here are ~37 bits (`0x10f…`), already past a 36-bit
  truncation. Rule for §6: pointer masks apply only to pointers tl knows
  are guest *code/data-image* pointers, never to VM-returned values.

### I6. Guard pages, faults, and the trap handler under an interpreter

Three fault consumers collide on one SIGSEGV:

1. **tl's fault handler** (`:52-55`): armed only inside `rd_mem`/`wr_mem`
   memcpy, longjmps and `exit(139)`.
2. **Guest V8's Wasm trap handler** (installed via forwarded `sigaction`
   or Mach exception port): expects to intercept faults from *its own
   generated code*, classify OOB-vs-real, and throw a JS `RangeError` /
   resume. Under tl its accesses happen inside interpreter `memcpy`, so
   tl's handler fires first per-access and kills the process; and if the
   guest handler ever does get installed host-wide (verbatim forward),
   the host kernel will invoke a handler whose address is an arm64 guest
   VA as if it were native x86 code.
3. **Guest JS seeing a sandbox-guard fault** (TypedArray overshoot, I3):
   native semantics is a clean process crash inside V8's crash filter.
   Under tl it is `exit(139)` with a tl diagnostic — acceptable outcome,
   wrong attribution, and indistinguishable in logs from a tl bug unless
   fault classification (§6 P0.4) labels the range (guard vs segment vs
   host bug, the `tl_vm_classify_fault` idea in `vm.h`).

Also note fetch: guest JIT code in the code range must pass the
`in_regions(pc)` fetch check (`:1009`) or interpretation aborts 126 as
"bad jump" — the 256-cap silent drop (§2.1) turns a long-running V8 guest
into a lottery once allocator regions exceed the cap. And forwarded
`PROT_EXEC` for that range is pure downside under an interpreter (fetch
is a read); §6 maps guest-exec ranges host-RW and tracks guest prot in
tl's table instead — which then *requires* prot-aware `wr_mem` to
preserve V8's code-space write-protection scope semantics (I7).

### I7. Trusted space and the future tl JIT

Nothing the interpreter does inherently breaks TPT/JSDT/EPT: the checks,
shifts, and handle loads are ordinary arm64 instructions executed
faithfully, and the tables' pages are ordinary guest mappings host-side.
Two caveats for the roadmap (`agents/19-jit-roadmap.md`):

- A future arm64→x86_64 JIT in tl must treat V8's sandbox invariants as
  *optimization barriers*: it may not elide decompress masking, bounded-
  size shifts, TPT tag checks, or JSDT single-entry loads on the theory
  that "the heap is trusted" — to the guest, a JIT that "helpfully"
  resolves a dispatch handle directly to an entrypoint reintroduces
  exactly the handle-substitution bug class the sandbox removed.
- Conversely the JIT *gains* an enforcement point the interpreter lacks:
  generated code must never be emitted into guest-controlled pages, and
  guest code-range pages must be treated as read-only source (tl JIT
  cache is a separate `MAP_JIT` region per agent-14 §3.2). Host EXEC
  pages for guest code remain unnecessary in both designs.

### I8. Slide, snapshot, and pointer arithmetic that survives translation

- **Compressed pointers are slide-invariant:** a 32-bit offset stored in
  a heap snapshot or a guest data structure means the same thing before
  and after any slide, as long as the cage base is installed at runtime
  (it is: from allocator return, §1.1). V8's startup snapshot is the
  friendly case for tl.
- **Absolute pointers in guest segments are slide-adjusted by the loader**
  (fixups/bindings, `:345-453`) — including any the snapshot embeds —
  and must *continue* to be, exactly, never double-slid. The hazard is a
  pointer that is absolute *and* allocator-derived (e.g. written by
  guest V8 into a segment-resident table after startup): the loader
  already ran, so only identity-model consistency (I5) keeps it valid.
- **Guest VA width:** arm64 macOS user pointers are 47-bit-clean after
  PAC strip; sandbox offsets need 40 bits and host VAs ~37 bits, so no
  truncation is forced by the architecture — only by tl's own 36-bit
  masks (I5). Keep registers full-width; mask only known image pointers.

### I9. Limits and process-shape interactions

- **Region table:** 256 entries, silent drop (`:66`). A V8 guest creates
  regions faster than that (cage commits, backing-store chunks, Wasm
  memories, tables, code range…). Needs a dynamic table with
  kind/prot/owner (segment/sandbox/guard/trusted/code/host) — also the
  substrate for every P0 mitigation in §6.
- **`RLIMIT_AS`:** counts PROT_NONE reservations. Worker limits
  (agent-14 R8) must be set above the guest's reservation appetite
  (~1.5 TiB VA, trivial RAM) or replaced with a *committed-bytes* cap
  enforced in the VM interposition (P0.6). A 2 TiB `RLIMIT_AS` is not a
  memory DoS; committing 2 TiB RW would be, and that is what to cap.
- **`fork()`:** a 1 TB reservation makes macOS `fork()` slow (V8's own
  comment, §1.1). tl must not fork a worker after guest V8 init (spawn
  fresh, or accept the hang); guest `fork` imports forwarded to host
  `fork` inherit the problem and should trap-by-default (agent-14 §11.3
  already denies guest exec/spawn by default).
- **Core dumps / `vmmap`:** a walked 1.4 TiB reservation makes dumps and
  diagnostics slow; log reservations from tl's tracker (`TL_TRACE_VM`,
  §7) instead of enumerating `vm_region_64` over the hole.
- **Multiple isolates/workers:** shared-cage builds (Node workers,
  multi-isolate Electron) share one sandbox; multi-cage builds get one
  per IsolateGroup. tl's 1:1 guest-thread mapping (`guest_thread_entry`,
  `:1883`) is compatible either way — `x28` is just a guest register —
  but each * additional* sandbox is another ~1.4 TiB hole; VA budget and
  reservation tracking must be per-sandbox, not a singleton assumption.

---

## 5. Risks (severity ordered)

- **R1 — Misaligned sandbox base ⇒ silent heap corruption (High, correctness).**
  Unaligned verbatim `mmap` return + mask-decode path (I2.2). Presents as
  flaky V8 crashes; may pass smoke tests. Mitigation P0.1.
- **R2 — Silent partial-sandbox downgrade ⇒ isolation loss with green tests
  (High, security).** Reservation failure ladder (§1.2, I1) ends in a
  working JS engine whose emulated sandbox has no guards and may contain
  host mappings. Nothing in current tl logging can distinguish it.
  Mitigation P0.1 (make full succeed) + P1.7 (detect/log/refuse).
- **R3 — `MAP_FIXED`/`mprotect` clobber of host or tl mappings (High).**
  Unchecked forwarding (I3), Darwin has no `MAP_FIXED_NOREPLACE`. A guest
  bug becomes host-process corruption rather than a clean guest fault.
  Mitigation P0.2/P0.3.
- **R4 — Decommit hole reuse inside sandbox (High, security).** Verbatim
  `munmap` returns sandbox VA to the host allocator (I4). Mitigation P0.3.
- **R5 — Guard-page destruction ⇒ OOB write into host/tl (High, security).**
  Forwarded `mprotect` can undo the exact PROT_NONE the guest relies on
  (I3/I6). Mitigation P0.3 (deny prot-raise on guards, deny EXEC in sandbox).
- **R6 — Trap-handler collision ⇒ Wasm/JS faults kill or corrupt the host
  process (Medium-High, correctness+security).** §4 I6. Mitigation P0.4.
- **R7 — Region-table exhaustion (Medium, correctness).** 256-cap silent
  drop → fetch aborts / misclassification (I6/I9). Mitigation P0.2.
- **R8 — Resource-policy false ENOMEM / fork & dump hangs (Medium).**
  `RLIMIT_AS`, fork-after-init, core-dump walks (I9). Mitigation P0.6/P1.8.
- **R9 — 36-bit mask corruption of allocator pointers (Medium).**
  `strip_pac`/fixup masks applied to V8 VM pointers (I5). Mitigation P0.5.
- **R10 — Over-claiming the sandbox as tl confinement (Medium, process).**
  The V8 sandbox confines *JS/Wasm attackers against V8 bugs*. A malicious
  guest **binary** under tl is translated arm64 that can call forwarded
  host `mmap`/`mprotect`/`dlopen`-adjacent imports directly; tl's
  confinement story remains agent-14's (worker process, mediation,
  Seatbelt), and V8's sandbox adds nothing there. Docs/UI must not imply
  otherwise. (Conversely tl must not *weaken* the in-guest sandbox
  invariants — R2/R4/R5 — and then advertise it.)

Non-risk, worth stating: pointer compression itself needs no tl support
code. It is guest arithmetic on guest registers (`x28` included); the
interpreter already executes it. All tl work is in the VM-op surface and
the fault path.

---

## 6. Recommended tl handling

### 6.1 P0 — make a sandbox guest run deterministically (identity model, v1)

All of this lands at the existing seams; no guest-visible ABI changes.

1. **Reservation service for huge PROT_NONE requests.** Intercept `mmap`
   *and* `mach_vm_allocate`/`mach_vm_map` (name table in
   `host_call_dispatch`, before the generic gate) as one surface. For
   `PROT_NONE` size ≥ cage size (4 GiB; use ≥1 GiB to catch partial/
   fallback and non-sandbox cage reservations generically — never match
   one exact 1376 GiB figure):
   - Allocate with **4 GiB alignment**: prefer host `mach_vm_map` with
     its alignment parameter; for the `mmap` door, loop candidate hints
     stepping 4 GiB, probing each with the non-destructive fixed
     `mach_vm_allocate` test validated in agent-05 §1/§3 (Darwin has no
     `MAP_FIXED_NOREPLACE`; never `MAP_FIXED` an unprobed address), then
     normalize to `PROT_NONE`. Reserve guest segment window and this
     service *before* heavy host allocation (agent-05 §3 "reserve early"
     now applies at TB scale).
   - Verify the result: `base % 4 GiB == 0`, range contiguous, and (for
     the requested size) fully inside the returned reservation. If
     alignment cannot be obtained, fail the allocation (`ENOMEM`) loudly
     in `TL_TRACE_VM` rather than returning an unaligned base the guest
     will trust (R1) — V8's fallback ladder is the guest's choice to
     invoke visibly, not tl's to trigger silently (detectable per P1.7).
   - Record a tracker entry: `{base, size, kind=SANDBOX_RESERVATION,
     owner}` plus its guard bands if the guest's request included them
     (guest requests size+guards atomically, §1.2 — tl records the whole
     requested range; subrange classification happens at commit time).
2. **Dynamic region/reservation tracker** replacing the 256-cap array:
   entries `{lo, hi, kind, guest_prot, host_prot, owner}` with kinds
   `SEGMENT, STACK, SANDBOX, SANDBOX_GUARD, TRUSTED_CAGE, CODE_RANGE,
   WASM, HOST_TABLE, HOST_OTHER`. `add_region` past-cap must become
   impossible (grow or fatal). This table is the single source for
   fetch validation, fault classification, and VM-op policy below.
3. **VM-op policy inside tracked reservations** (identity model):
   - `mmap(MAP_FIXED)` / `mprotect`: allowed only inside an owned
     reservation (or a tracked guest region); round to pages, update
     guest+host prot in the tracker atomically with the host call.
     Target overlapping host/tl mappings → guest `ENOMEM`/`EINVAL` +
     diagnostic, never clobber (R3).
   - Deny `PROT_EXEC` for any range inside a sandbox reservation
     (guest max is RW, §1.1); deny *raising* access on tracked guard
     ranges (R5). Deny RWX everywhere guest-mapped (agent-05 §4.3).
   - `munmap`/`vm_deallocate`/`madvise(DONTNEED)` of a subrange *inside*
     a reservation ⇒ translate to `mprotect(PROT_NONE)` (keep VA owned),
     return success. VA leaves the reservation only when the guest frees
     the whole reservation (or process exit) (R4).
   - Guest exec ranges (code range, JIT): host-map RW (interpreter fetch
     is a read), record guest prot, enforce in `wr_mem`/fetch via the
     tracker; do not forward host `PROT_EXEC`/`MAP_JIT` for guest pages
     (§4 I6/I7). tl's own JIT cache, when it exists, is separate
     (agent-14 §3.2).
4. **Fault classification + trap-handler interposition.** Intercept
   `sigaction`/`signal`/Mach exception-port registration for SIGSEGV/
   SIGBUS instead of forwarding: store the guest handler, keep tl's
   handler installed. On fault (from `rd_mem`/`wr_mem` or host-side),
   classify by tracker: sandbox guard / uncommitted sandbox hole /
   Wasm guard ⇒ deliver as guest trap (v1: synthesize the interpreter
   re-entry that calls the guest handler / throws, or at minimum exit
   with a *named* diagnostic, never silent 139); segment prot fault ⇒
   guest SIGSEGV semantics; outside all guest ranges ⇒ host bug, abort
   with diagnostics (agent-05 §7.3). Until guest-handler re-entry exists,
   Wasm modules relying on native trap recovery will fault the process —
   log it as such; do not pretend otherwise.
5. **Pointer-mask hygiene:** audit every `& 0xFFFFFFFFF`-style mask
   (`strip_pac :190`, fixup paths `:412/:425`) to apply only to
   image/code pointers, never to values returned by the reservation
   service or host allocator imports (R9). Add a debug assert path under
   `TL_TRACE_VM` checking `x28`-class bases for alignment when observed.
6. **Limits:** committed-bytes accounting in the tracker (sum of
   host-RW/RX bytes inside reservations), cap by policy with clean
   `ENOMEM` past it; document that `RLIMIT_AS` for V8 guests must exceed
   ~2 TiB VA or not be set (R8). No fork after first sandbox reservation
   (spawn-fresh workers per agent-14 §11.1 already satisfies this).

### 6.2 P1 — keep the sandbox meaning what it means

7. **Downgrade detection:** in `TL_TRACE_VM`, call out the reservation
   ladder shape (full-size request followed by halving retries, or a
   first request at the 8 GiB minimum) as
   `v8-sandbox: partially-reserved sandbox suspected — isolation degraded`,
   and offer `TL_REQUIRE_V8_SANDBOX=1` to turn suspicion into a fatal
   diagnostic. Heuristic, not proof (§8) — prevention is P0.1.
8. **Host-object hygiene:** tl/host allocations must never be placed by
   the *host kernel* inside a tracked reservation — guaranteed while
   reservations are held `PROT_NONE`-owned (P0.3) and never partially
   `munmap`ed. EPT/TPT/JSDT allocations are guest-chosen ranges *outside*
   the reservation (P0.1 record-keeping must not route them into it).
9. **Guest `fork`/`exec`/`spawn`:** keep default-deny (agent-14 §11.3);
   if ever allowed, only pre-reservation or via fresh worker spawn (R8).

### 6.3 P2 — if/when the `vm.h` bias window lands

Either extend the window to a **TB-scale virtual service area** (window
size is virtual; commit on demand — the §2 layout gains a
`[sandbox service area: ≥1.5 TiB virtual]` partition, reached only via
the emulated guest-VA subspace allocator, never the 256 MiB bump
partition), with **bias a multiple of 4 GiB and host_base 4 GiB-aligned**
(guest preferred base `0x100000000` is already 4 GiB-aligned; agent-05 §3
candidate step becomes 4 GiB), **or** exempt sandbox-class guests from
the window entirely and run them under §6.1 identity passthrough with
per-range bias 0 in the tracker. Note the interpreter consequence either
way: `rd_mem` becomes tracker-mediated (per-range bias + prot check, no
more direct deref), which is the same refactor P0.2/P0.4 already require
for classification — sequence P0 first, reuse it, do not build the bias
window as a second, incompatible mechanism. Host-pointer-returning host
APIs (malloc, embedder buffers) remain identity passthrough ranges
outside the window; `vm.h` §7.2's "never return" rule gets an explicit,
typed exception list (allocator returns, gate-managed handles), decided
with the host-call agent — V8 is the forcing case that proves the list
must exist.

---

## 7. Diagnostics

`TL_TRACE_VM=1` (new env; sibling CLI doc to ratify) logging, one line per
event, all values guest VA (= host VA in v1):

- reservation requests: `vm: reserve base=%#llx size=%#llx align=%#llx
  prot=NONE via=mmap|mach_vm_map result=ok|ENOMEM(unaligned)`;
- commits: `vm: commit base=… size=… prot=RW|NONE in=<sandbox#id|trusted|
  code|wasm|other>`; denied ops name the rule (`vm: DENY mprotect guard
  raise at …`, `vm: DENY exec-in-sandbox at …`,
  `vm: DENY MAP_FIXED clobber at …`);
- decommits translated: `vm: decommit-as-protnone … (orig munmap)`;
- downgrade suspicion per P1.7; fault classification:
  `vm: fault addr=… pc=… class=sandbox-guard|wasm-guard|segment|
  unmapped-in-reservation|host-bug`;
- committed-bytes watermark per reservation.

## 8. Test fixtures

1. **Synthetic reservation guest** (hand-written arm64 Mach-O, no V8):
   request ≥1 TiB `PROT_NONE` with aligned hint; assert return is
   4 GiB-aligned, commit+touch the first/last cage pages, `mprotect` a
   guard RW (expect DENY + diagnostic), `munmap` a committed subrange
   then `malloc` heavily (assert no host allocation lands in the hole,
   via `vmmap` dump), `MAP_FIXED` at a host-occupied address (expect
   DENY, host intact per agent-05 §9.3 pattern).
2. **Alignment negative:** pre-occupy/fragment VA so only unaligned holes
   exist (dummy mappings); guest reservation must fail clean
   (`ENOMEM` + `TL_TRACE_VM` line), host survives, no partial commit.
3. **Real sandbox guests:** arm64 `d8`/Electron-smoke/`node
   --experimental-enable-pointer-compression`-class binary running:
   JS TypedArray OOB (clean trap/crash-in-guest, not host corruption),
   `new ArrayBuffer(2**31)`-class backing-store allocs, a Wasm module
   with deliberate OOB access (expect named trap-path diagnostic under
   P0.4-v1, JS RangeError once handler re-entry lands), worker-thread
   JS (shared sandbox).
4. **Non-sandbox V8 guest** (official Node build): plain 4 GiB-cage or
   no-cage startup still works; reservation service must not misclassify
   ordinary large `mmap`s (file mappings) as sandbox reservations.
5. **Limits:** tiny committed-cap via env → guest gets clean `ENOMEM`
   (fatal OOM inside V8 with tl diagnostic), host survives; 20×
   create/destroy of a large reservation leaks no mappings
   (agent-05 §9.8 pattern at TB scale).
6. **Trap-path fixture:** Wasm OOB at a guard page → assert the
   diagnostic names class `wasm-guard` (P0.4), not a bare 139, and the
   host process state is clean for the next fixture (fresh worker).

---

## 9. Decisions & open questions for the integrator

- **VM agent (`vm.h` owner):** accept §6.3's fork — TB-scale virtual
  service area with 4 GiB-multiple bias, or identity-passthrough
  exemption for sandbox-class guests? Everything in P0 is needed under
  either answer; build P0 first.
- **Host-call/syscall agent:** own the §6.1.1 surface list (`mmap`,
  `munmap`, `mprotect`, `madvise`, `mach_vm_allocate/map/deallocate/
  protect`, `vm_region*`, `sigaction` for SIGSEGV/SIGBUS, BSD `svc`
  numbers 73/74/197-class) and the typed host-pointer exception list
  (§6.3). Pointer-to-pointer APIs (`mach_vm_allocate(&addr, …)`) are the
  first entries to hand-check.
- **JIT agent:** confirm I7 barriers (no elision of sandbox checks, no
  emission into guest pages) are encoded as JIT invariants, and that
  guest code-range handling (§6.1.3) matches the JIT-cache design
  (agent-14 §3.2).
- **Security (agent-14 owner):** ratify R10 wording everywhere V8
  guests are mentioned — sandbox ≠ tl confinement — and decide whether
  `TL_REQUIRE_V8_SANDBOX` ships or stays a trace-only heuristic.
- **Corpus:** pin one sandbox-built arm64 binary (d8 is smallest) and one
  pointer-compression Node build as standing fixtures; official Node
  builds will not exercise this code path (§1) and green Node tests must
  not be read as sandbox coverage. Re-verify guard-size constants per
  V8 version when the corpus moves (§1.2) — the tracker must stay
  size-agnostic.

## References (V8 sources consulted; check the guest binary's own V8 version)

- "The V8 Sandbox", v8.dev/blog/sandbox — build-flag gating, 1 TB
  reservation, Chrome default-on status.
- `v8/v8/docs/sandbox/architecture.md` — sandbox layout diagram, guarded
  `BoundedSize`/`SandboxedPointer` decoding, TrustedPointerTable/JSDT/EPT
  design, publish/unpublish lifecycle.
- `v8/v8/docs/heap/pointer-compression.md` — main cage at sandbox start,
  TrustedCage as separate 4 GiB compression cage.
- `v8/v8/include/v8-internal.h` — `kSandboxSize` (2^40 desktop),
  `kSandboxGuardRegionSize`, `kAdditionalTrailingGuardRegionSize`,
  `kSandboxMinimumReservationSize`, cage alignment constants.
- `v8/v8/src/sandbox/sandbox.cc` — full-vs-partially-reserved fallback
  ladder, RW-max in-sandbox rule + macOS `fork()`/`MAP_JIT` note,
  zero-segment check, `RegisterV8Sandbox` trap-handler registration.
- `v8/v8/src/heap/trusted-range.{h,cc}` — TrustedCage reservation,
  4 GiB alignment/placement rationale, guard size.
- Node `configure.py` / unofficial-builds notes — official Node arm64
  pointer-compression (hence sandbox) off by default; Electron on.
  Sibling tl docs: `agents/05-vm-memory.md` (window, Darwin VM probes),
  `agents/14-signing-sandbox.md` (worker confinement, JIT entitlements).
