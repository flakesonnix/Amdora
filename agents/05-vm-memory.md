# 05 — VM memory: fixed guest mappings on x86_64 macOS

Owns the guest/host virtual-memory window: reservation, segment mapping,
protections, BSS zero-fill, guest stack, guest heap (`brk`) arena, guest
`mmap` area, and every guest<->host pointer translation. The loader (other
agent) parses ELF/PE/Mach-O and *describes* segments; this layer places them.
The CPU/JIT agent must never cache a raw host pointer as a guest pointer.

Concrete API: `TranslationLayer/src/vm.h` (`tl_vm_*`). This document is the
behavioral contract for its implementation (`vm.c`, not written here).

## 1. Platform facts (x86_64 macOS / Darwin)

Verified against the SDK headers and by probe programs on macOS 15.8.5,
x86_64 (`getconf PAGESIZE` = 4096):

- **Page size is runtime, not a constant.** Intel hosts: 4096. Query with
  `sysconf(_SC_PAGESIZE)` / `getpagesize()`; never hard-code 4096 or 16384
  (16384 is Apple Silicon). All rounding uses the queried host page size,
  and segment alignment (`p_align`) may exceed it.
- **`MAP_FIXED_NOREPLACE` does not exist on Darwin** (absent from
  `<sys/mman.h>`). `MAP_FIXED` silently *unmaps whatever already occupies
  the range* — using it on an unchecked address can destroy the host
  executable, dyld, or libc mappings. It is only safe inside a range this
  layer already owns (§3).
- **`MAP_NORESERVE` is defined** on Darwin but is a hint; do not depend on
  it for overcommit accounting. A large `PROT_NONE` reservation is virtual
  only and commits no physical pages.
- **Low guest link addresses cannot be mapped at all in a 64-bit host
  process.** Probe results (each in a fresh process):

  | address | `mach_vm_allocate` fixed | `mmap(MAP_FIXED)` |
  |---|---|---|
  | `0x400000`, `0x8048000`, `0x10000000`, `0x100000000` | `KERN_INVALID_ADDRESS` (1) | `ENOMEM` |
  | `0x1000000000` (2^36), `0x2000000000` | success | success |

  The task's minimum user address is far above classic guest bases
  (`0x08048000` i386 ELF, `0x400000` x86_64 ELF, `0x100000000` Mach-O).
  **Therefore guest VA != host VA in general; a bias is mandatory** (§2).
  Do not hard-code `0x1000000000` as the minimum — discover validity by
  attempting the non-destructive Mach reservation (§3); the kernel-chosen
  fallback is always >= the minimum.
- **Mach fixed allocation is a safe test-and-reserve.** Probe:
  `mach_vm_allocate(self, &a, 4096, 0 /* VM_FLAGS_FIXED */)` at the occupied
  address of `main` returned `KERN_NO_SPACE` (3) and left the mapping
  intact. Unlike `MAP_FIXED`, it never replaces existing mappings, and it
  is atomic — no check-then-map race.
- Non-`MAP_FIXED` `mmap` hints below the minimum are ignored; the kernel
  returns an address near the host images (observed ~`0x10f60a000`, ASLR-
  dependent, different every launch).
- `VM_FLAGS_ANYWHERE` (=1) in `mach_vm_allocate` asks the kernel to pick a
  free address — the atomic, race-free way to get a relocated base.
- No `MAP_JIT` / `pthread_jit_write_protect_np` needed on x86_64. (Those
  matter only if the host is ever ported to Apple Silicon; out of scope.)

## 2. Address model: one window, one bias

All guest memory lives in **one contiguous host reservation** ("window").
This is a hard invariant — it makes translation a single checked offset
add and guarantees host mappings can never interleave with guest memory.

```
guest_base   = preferred_base from config (link-time lowest guest VA,
               e.g. page-aligned min PT_LOAD vaddr, or 0 for a full 32-bit space)
host_base    = actual reservation address (may differ, see §3)
bias         = host_base - guest_base        (signed, fits int64 on this platform;
               validated at create; internally always use offset form below)
host_ptr     = host_base + (guest_va - guest_base)     // offset form only
guest_va     = guest_base + (host_ptr - host_base)
window_size  = segment_span + heap_max + mmap_size + usable_stack
               + guard pages (computed internally, §5-§6)
```

Layout inside the window (ascending guest VA):

```
guest_base
  [segment area: PT_LOADs, gaps stay PROT_NONE]     segment_span (config)
  [guard page]
  [heap arena: brk grows up]                        heap_max (default 256 MiB)
  [guard page]
  [guest mmap area: grows down from its top]        mmap_size (default 256 MiB)
  [guard page]
  [stack: grows down; usable_stack]                 default 8 MiB, max 256 MiB
  [guard page]
guest_base + window_size
```

Rules:

- `preferred_base + window_size` must not wrap and must stay below the
  user/kernel boundary (reject if `>= 2^47` for a 64-bit guest, or on overflow
  of the guest VA width: 32-bit guests get `window_size <= 2^32 - guest_base`).
- The guest-visible VA of every allocation is computed through the bias;
  guest code/syscalls never see `host_base`. If the relocated fallback is
  used, non-PIC absolute pointers inside the guest image are the loader's /
  JIT's problem: they must operate in guest-VA space and let this layer's
  translation add the bias at dereference/codegen time. If the guest truly
  requires its exact link base (hard-coded absolute references that cannot
  be relocated), set `TL_VM_REQUIRE_EXACT_BASE` and accept failure (§3).
- Changing the base by a page multiple preserves segment congruence
  (`p_vaddr ≡ p_offset (mod p_align)`), provided the step is a multiple of
  the maximum segment alignment. The kernel-chosen fallback is page
  aligned; additionally require step candidates (§3) to be multiples of
  `max(p_align)` rounded up to a page multiple (use 16 MiB steps, which
  satisfies any realistic `p_align`).

## 3. Reservation: choosing the base

`tl_vm_create()` reserves the whole window **before mapping any segment**,
and should be called early (host process start, before worker threads or
heavy host allocation fragment the address space).

```
page = tl_vm_page_size()
window = align_up(computed_size, page);  check overflow (§2)

attempt 1 — preferred base, atomically:
    a = (mach_vm_address_t)preferred_base
    kr = mach_vm_allocate(mach_task_self(), &a, window, VM_FLAGS_FIXED /* 0 */)
    if kr == KERN_SUCCESS: host_base = a            // bias == 0
    // KERN_NO_SPACE      -> occupied (host image/lib/mapping there)
    // KERN_INVALID_ADDRESS -> below task minimum or invalid (§1); NOT a
    //                         reason to retry with MAP_FIXED (it would
    //                         fail too, if below-min, or clobber, if occupied)

attempt 2 — only if TL_VM_REQUIRE_EXACT_BASE is clear, relocated:
    a = 0
    kr = mach_vm_allocate(mach_task_self(), &a, window, VM_FLAGS_ANYWHERE)
    if kr == KERN_SUCCESS: host_base = a            // bias != 0
    // If this fails: TL_VM_ERR_NOADDR. Never MAP_FIXED at preferred.

attempt 3 — deterministic candidates (only for reproducible tests, or if
anywhere-allocation is unavailable): step from preferred_base by
max(16 MiB, max_align) page multiples; for each candidate try the same
non-destructive mach_vm_allocate fixed; first success wins. Bounds:
candidate+window must not wrap nor cross the guest-width/user limit,
and for a 32-bit guest stay < 2^32. Exhaustion -> TL_VM_ERR_NOADDR.

if REQUIRE_EXACT_BASE and attempt 1 fails: TL_VM_ERR_NOADDR. Never clobber.

normalize (range is now exclusively ours, so MAP_FIXED is safe):
    mmap(host_base, window, PROT_NONE,
         MAP_ANON | MAP_PRIVATE | MAP_NORESERVE | MAP_FIXED, -1, 0)
    // any failure -> deallocate whole reservation, return error.
```

Notes:

- `mach_vm_allocate` for the window creates a virtual RW reservation;
  the `mmap(PROT_NONE, MAP_FIXED)` immediately normalizes it. Physical
  pages are committed lazily by later `MAP_ANON` mappings.
- Diagnostics may enumerate existing mappings with `vm_region_64()` to
  report *what* occupies the preferred base — useful for logs, but never
  as the safety gate: the Mach allocation is the gate.
- ASLR reality: the host exe/dyld/libraries and the kernel-chosen mmap
  region slide every launch, so "preferred was free in testing" proves
  nothing. The fallback path must be exercised by tests (§9), and
  disabling ASLR locally (`DYLD_` / `taskpolicy`) must not be the fix.
- Reserve early: every host `malloc`/`mmap` before `tl_vm_create`
  is a chance for host mappings to land in a large low hole the guest
  wanted, and to fragment holes the kernel could have chosen from.
- One window per `TlVm` instance; creating a second instance shares no
  state. Destroy is a single `munmap(host_base, window_size)` — segments
  mapped inside are not separately unmapped.

## 4. Mapping guest segments

`tl_vm_map_segment()` per loader-described segment
(`TlVmSegmentDesc { vaddr, offset, filesz, memsz, prot, fd }`, `fd == -1`
means anonymous-only). Validation first, all overflows checked
(`__builtin_add_overflow` or equivalent): `filesz <= memsz`,
`vaddr + memsz` within `[guest_base, guest_base + segment_span)`,
`offset + filesz` within the file (fd is borrowed; loader owns it),
`vaddr ≡ offset (mod page)` at page granularity. Segments sorted by
`vaddr`; overlapping `memsz` ranges are rejected except for a shared
boundary page (§4.2).

### 4.1 File part and BSS

```
addr_down = align_down(vaddr, page);  head = vaddr - addr_down
off_down  = align_down(offset, page)          // == addr_down-bias congruence
len       = align_up(head + filesz, page)

if filesz > 0:
    mmap(host(addr_down), len, PROT_READ|temp_write,   // §4.3
         MAP_PRIVATE|MAP_FIXED, fd, off_down)
    // MAP_PRIVATE only: writes must COW, never write back to the guest file.
    // Do NOT rely on kernel zero-fill past EOF in the final partial page:
    // bytes past vaddr+filesz in that page are unspecified. Zero the part
    // of the file-mapped range beyond filesz, up to its page end — this
    // also covers BSS that starts inside the same page (memsz > filesz).
    // (If a following segment later shares this page, its mapping/fill
    // in §4.2 overwrites the head bytes again; order maps by vaddr.)
    file_end = vaddr + filesz
    memset(host(file_end), 0, align_up(file_end, page) - file_end)

if memsz > filesz:   // BSS
    bss_start = align_up(vaddr + filesz, page)
    if bss_start < align_up(vaddr+memsz, page):
        mmap(host(bss_start), align_up(vaddr+memsz,page)-bss_start,
             PROT_READ|PROT_WRITE, MAP_ANON|MAP_PRIVATE|MAP_FIXED, -1, 0)
        // Fresh MAP_ANON pages are kernel-zeroed: no memset needed, and
        // the guarantee (not the file mapping) is what BSS relies on.
    // BSS beginning inside the file-backed page (bss_start == addr_down
    // page): memset [vaddr+filesz, page_end) to 0 explicitly — the anon
    // mmap above starts at the NEXT page and cannot do this part.
```

Tail beyond `memsz` to the page end: if no following segment shares the
page, those bytes belong to no region; the region table ends at
`vaddr+memsz` (§7) so guest accesses there fault in translation even
though the host page is mapped. Bytes between segments that lie in the
`PROT_NONE` reservation (page-sized gaps) stay inaccessible — correct.

### 4.2 Shared pages between segments

Adjacent segments may share one host page (tail of one = head of next,
different `prot`s). Handle by coalescing at page granularity:

- Map the union page once with the *union* of requested protections
  (temporary, then final union, §4.3); zero any byte range that is in
  neither segment's `[vaddr, vaddr+memsz)` but inside the shared page.
- The region table keeps per-segment guest ranges with their own `prot`,
  but host page protection is the union — document this weakening: a
  guest read of a neighboring segment's bytes passes the host page but
  must still be rejected by `tl_vm_guest_to_host` range/prot checks (§7).
- Reject (don't paper over) two segments claiming the same byte.

### 4.3 Protections (W^X)

Map guest `prot` bits (`TL_VM_PROT_R/W/X`) to host `PROT_*` per page, but
**never leave a page `PROT_WRITE|PROT_EXEC`**. Two-phase per segment:

1. Map with `PROT_READ | PROT_WRITE` (plus `PROT_EXEC` only if final prot
   has X *and* no W). Loader fixups/JIT writes happen in this phase.
2. After all segments (and any loader relocation writes) are done, call
   the equivalent of `tl_vm_protect()` to set each page's final prot:
   R-only, RW, RX, X-only, or NONE. Update the region table under the VM
   lock in the same critical section as `mprotect()`.
   `tl_vm_protect()` rounds the range to pages and unions protections on
   pages shared with a neighbor (§4.2) instead of silently dropping them.

`PF_R/PF_W/PF_X` -> `TL_VM_PROT_R/W/X` is the loader's mapping; this layer
validates the bitmask and rejects unknown bits.

## 5. Stack

- Size: `config.stack_size`; 0 -> 8 MiB default. Clamp/validate:
  minimum 64 KiB usable, **maximum 256 MiB** (larger requests are a config
  error, `TL_VM_ERR_INVAL` — if a guest legitimately needs more, that is a
  spec change, not a silent clamp). Virtual reservation is cheap; pages
  commit on touch.
- Layout (already inside the window, §2): guard page below, usable stack,
  guard page above. Commit usable range once in `tl_vm_create`:
  `mmap(host(stack_bottom), usable, PROT_READ|PROT_WRITE,
  MAP_ANON|MAP_PRIVATE|MAP_FIXED, -1, 0)`. The guard pages are the
  still-`PROT_NONE` reservation pages flanking it — explicitly registered
  as `TL_VM_REGION_GUARD` so translation and fault handling know them.
- No auto-growth: Darwin does not grow an ordinary `mmap` stack, and
  `MAP_GROWSDOWN` is not used. Overflow hits the guard page -> host
  `SIGSEGV` -> translator reports guest stack overflow (§7.3). Fixed size
  is a feature: bounded guest memory, predictable faults.
- `tl_vm_stack_pointer()` returns the initial guest SP: top of usable
  stack, aligned per the guest ABI the CPU agent supplies (SysV x86_64:
  `SP % 16 == 8` at process entry after the ABI's return-address slot;
  SysV i386: 16-byte alignment). This layer only guarantees the returned
  value is 16-byte aligned and `align_down` available via config; the
  frame layout (argc/argv/envp/auxv) is the loader/CPU agent's.
- The stack is *guest* memory: host code must not use it as a host stack,
  and guest-to-host translation treats it like any other region (§7).

## 6. Heap arena (`brk`/`sbrk`) and guest `mmap` area

Both are partitions of the window (§2), committed from the `PROT_NONE`
reservation on demand with `MAP_ANON|MAP_PRIVATE|MAP_FIXED` + `PROT_READ|PROT_WRITE`.

Heap:

- `heap_max` (config; 0 -> 256 MiB). `heap_base_guest` = start of heap
  partition. Initial commit `heap_initial` (config, default 1 MiB, must be
  `<= heap_max`, page-rounded).
- `tl_vm_sbrk(vm, delta, &old_brk)`: page-round the new brk; reject growth
  past `heap_base + heap_max` (`TL_VM_ERR_NOMEM`) and shrink below
  `heap_base`. Growth commits fresh anon pages (kernel-zeroed — the
  zero-fill guarantee `sbrk` needs). Shrink `munmap`s whole pages above
  the page containing the new brk and `memset`s the partial-page tail
  `[new_brk, page_end)` to zero, so a later re-growth reads zeros, never
  stale guest data. Partial-page growth into an already-committed page
  zeroes `[old_brk, new_brk)`.
- `brk` granularity vs. `sbrk` byte granularity: the *current brk* is a
  byte offset; only whole pages are mapped/unmapped underneath it.
- Host `malloc` never allocates inside the arena, and guest `malloc`
  (running guest libc) reaches memory only through translated
  `brk`/`mmap` syscalls handled here. Single VM lock serializes `sbrk`
  vs. guest-`mmap` allocation; guest threads must be stopped/quiesced by
  the CPU agent around unmap (§7.4).

Guest `mmap` (the syscall emulation allocates from the mmap partition,
growing down from its top, below the stack guard):

- `tl_vm_mmap_alloc(vm, size, prot, &guest_out)` / `tl_vm_mmap_free(...)`:
  bump allocation with a simple free list + coalescing is sufficient for
  this layer; the CPU/syscall agent owns policy (top-down vs bottom-up,
  `MAP_FIXED` guest requests -> exact guest VA if inside the mmap
  partition and free, else error — a guest `MAP_FIXED` must never be
  passed through to host `mmap` unchecked).
- Fresh pages are anon-zeroed (or `MAP_FIXED` remapped anon on reuse after
  free: `munmap` + re-`mmap`, never recycled dirty pages).
- Guest `mmap` with a file fd maps `MAP_PRIVATE` file pages into the
  partition via the same path as §4.1 (`offset` congruence checked).

## 7. Guest<->host pointer translation (the safety boundary)

Every dereference of guest-controlled address values goes through
`tl_vm_guest_to_host()` / `tl_vm_host_to_guest()`. Casting a guest integer
to a host pointer directly is a bug, full stop.

### 7.1 `tl_vm_guest_to_host(vm, guest_addr, len, need_prot, &host_out)`

```
if len == 0: succeed iff guest_addr lies in [r.start, r.end] of some
             region r (end allowed); host_out = bias-translated pointer.
             (lets memcpy(…,0) idioms work without granting access)
// overflow / bounds, BEFORE any pointer arithmetic on guest_addr:
if guest_addr - guest_base >= window_size              -> ERR_FAULT (includes NULL page, < guest_base for low guests)
if len > window_size - (guest_addr - guest_base)       -> ERR_FAULT/ERR_OVERFLOW (addr+len wrapped)
r = region containing guest_addr (sorted table, binary search)
if !r or guest_addr+len > r.end                        -> ERR_FAULT
    // a range crossing into a gap, guard page, or the neighboring
    // segment is rejected even if the host page is mapped (§4.2).
if need_prot & ~r.prot                                 -> ERR_PERM
    // need_prot uses TL_VM_PROT_*; TL_VM_PROT_NONE never satisfies a read.
host_out = host_base + (guest_addr - guest_base)       // offset form, §2
```

- 32-bit guests: guest addresses are zero-extended to 64-bit before any
  check (never sign-extend, never truncate a host pointer down to 32 bits
  for return to the guest — `tl_vm_host_to_guest` returns a full
  `uint64_t` guest VA and the syscall layer width-checks it).
- Alignment of the *access* (e.g. a guest `u32` load) is the caller's
  concern; host x86 tolerates unaligned, and `memcpy` through the
  validated host pointer is the recommended pattern for guest buffers.
- Region kinds (`TlVmRegionKind`): `SEGMENT`, `STACK`, `HEAP`, `MMAP`,
  `GUARD`. Only the first four are translatable; `GUARD` and unmapped
  gaps always fault. Region table invariant: sorted, non-overlapping,
  guest ranges; host prot on shared pages may be a superset (§4.2) but
  the *table* prot is the authority for `need_prot`.

### 7.2 `tl_vm_host_to_guest(vm, host_ptr, len, &guest_out)`

Mirror checks: `host_ptr - host_base` must be `< window_size` (pointer
subtraction on untrusted host pointers only after a range check against
`[host_base, host_base+window_size)` using `uintptr_t` arithmetic), the
range must lie in one translatable region, then
`guest_out = guest_base + (host_ptr - host_base)`. Used for syscall
results, callback trampolines, and signal frame setup. A host pointer
outside the window is `TL_VM_ERR_FAULT` — never returned to the guest.

### 7.3 Faults

Install no handler here by default; if the host process installs a
`SIGSEGV` handler (CPU agent), it must call
`tl_vm_classify_fault(vm, fault_host_addr)`-equivalent logic: inside a
`GUARD` region or stack guard -> guest stack-overflow/`SIGSEGV` delivery;
inside a translatable region with insufficient prot -> guest `SIGSEGV`;
outside the window -> real host bug, abort with diagnostics (do not
deliver to the guest). Expected-guard faults must be distinguishable from
wild host faults in logs. Translations in §7.1 make most guest faults
deterministic errors before any host page is touched.

### 7.4 Concurrency

Region-table reads (`guest_to_host`) take the VM lock (or an immutable
snapshot after load phase); `mprotect`/`munmap`/`sbrk`-shrink/mmap-free
mutate under the same lock. A checked host pointer is only valid while
the caller holds synchronization preventing concurrent unmap — the CPU
agent must quiesce guest threads around operations that unmap (heap
shrink, `mmap_free`, destroy). No translation caches host pointers
across an unlock.

## 8. Errors and cleanup

`TlVmStatus`: `OK, ERR_INVAL, ERR_NOMEM, ERR_NOADDR` (preferred base
unavailable and exact base required / candidates exhausted), `ERR_FAULT`,
`ERR_PERM`, `ERR_OVERFLOW`, `ERR_OS` (errno/kern_return preserved in a
thread-local or out param by the implementation — not in this header's
simple enum; log at the call site).

- Every `mmap`/`mprotect`/`munmap`/`mach_vm_allocate` result is checked;
  partial `tl_vm_create` failure deallocates the reservation and leaks
  nothing. `tl_vm_map_segment` failure mid-segment leaves the window
  usable only for destruction (loader aborts load) — document, don't
  attempt resumption.
- `tl_vm_destroy(NULL)` is a no-op. Destroy is one `munmap` (§3).

## 9. Acceptance checks for the implementer

1. `vm.h` compiles clean as C11 and C++ (`-Wall -Wextra -Werror`), no
   implementation required to include it.
2. Repeated launches (ASLR on): create with a low preferred base
   (`0x08048000`) succeeds via relocated fallback, bias != 0, segments
   readable at guest VAs; create with `REQUIRE_EXACT_BASE` at that same
   base fails `ERR_NOADDR` and the host process survives intact.
3. Pre-occupy the preferred base with a dummy anon mapping in a test
   child: same outcomes as (2); `vm_region_64` dump of host images is
   unchanged (nothing was clobbered).
4. Segment tests: file tail + BSS spanning a page boundary reads zeros;
   segment ending mid-page followed by a gap: gap bytes read via
   translation -> `ERR_FAULT`, host page byte exists but is unreachable;
   final protections contain no RWX page (check via `vm_region_64`).
5. Translation tests: wrap-around `guest_addr+len`, addr below
   `guest_base`, cross-region range, write to RX region (`ERR_PERM`),
   zero-length at region end (ok) vs. in a gap (`ERR_FAULT`).
6. Stack: guard-page fault on deliberate overflow in a forked child is
   classified as stack overflow, not a wild host crash; 8 MiB default and
   a 256 MiB config both create; 257 MiB config is `ERR_INVAL`.
7. Heap: grow/shrink/regrow — regrown bytes are all zero; shrink below
   heap base and growth past `heap_max` are errors, brk unchanged.
8. Twenty consecutive runs of the create/destroy cycle: no leaked
   mappings (window address range identical count via `vm_region_64`
   before/after), no `MAP_FIXED` over any pre-existing host mapping.
