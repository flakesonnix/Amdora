# 11 — Guest TLS in dep dylibs

| | |
|---|---|
| Agent | 11/20 — Node deps (guest TLS) |
| Owns | Design for `thread_local`/`__thread` in guest dep dylibs (abseil, libnode, V8) and the main image: descriptor emulation in guest memory, `_tlv_bootstrap` host interception, per-thread TLS blocks, `__tlv_atexit`/`__cxa_thread_atexit` drainage, `errno` cell, `pthread_key_*` virtualization, `TPIDR_EL0` MRS/MSR handling |
| Inputs | Dep-image loader (`src/tl.c:2080` `dep_phase1`, `:2106` `dep_phase2`, `:2164` `load_guest_deps`); named-intercept dispatch (`src/tl.c:817` `host_call_dispatch`); guest-function runner (`src/tl.c:785` `run_guest_fn2`); agents/08 §3 errno tiering, agents-app/06 §4.3 guest errno cell |
| Output | This design. No code in this document's diff. Fixtures in §8 are the acceptance gate. |

**Decision in one paragraph:** emulate Darwin TLV faithfully *in guest memory* and
intercept `_tlv_bootstrap` as a tl host call (same named-intercept pattern as
`pthread_create` at `src/tl.c:864`): the loader scans each image's
`__thread_vars` descriptors, assigns tl keys, copies the thread template
(`__thread_data` + `__thread_bss` size) into a process-lifetime registry *after
binds*, and pre-seeds the import cache so the chained/classic bind that fills
descriptor field 0 (`thunk`) writes tl's bootstrap handler address instead of
the host's. On first access per (guest thread, image) tl allocates a
per-thread block in guest memory, copies the template, runs the image's
`__thread_init` functions through the interpreter, and returns
`block + descriptor.offset`. `errno` gets a per-thread guest cell in a
tl-owned guest TCB page, `pthread_key_*` is virtualized against that TCB's
host-side table, `__tlv_atexit`/`__cxa_thread_atexit` register on a
per-thread list drained at guest-thread exit, and `MRS/MSR TPIDR_EL0` gets a
real decode returning that TCB — as a correctness net only, because (verified
below) clang **never** emits TPIDR-relative TLS access on Mach-O: every
`thread_local` access, in every tls-model spelling, goes through the
descriptor thunk. Host `_tlv_bootstrap` passthrough (today's behaviour) is
reproduced broken in §3 and rejected in §6.

---

## 1. How Darwin arm64 TLS actually works (verified)

Facts below were verified against the SDK headers and a live probe
(`clang -target arm64-apple-macosx13.0 -O2`, disassembled with `otool`), not
from memory. SDK: `mach-o/loader.h:546-553,1653-1660`.

### 1.1 Sections and descriptors

| Section (`__DATA,`) | Type | Contents |
|---|---|---|
| `__thread_data` | `S_THREAD_LOCAL_REGULAR 0x11` | Template: initial values for constant-initialized vars |
| `__thread_bss` | `S_THREAD_LOCAL_ZEROFILL 0x12` | Zero-fill tail (no file bytes) |
| `__thread_vars` | `S_THREAD_LOCAL_VARIABLES 0x13` | Array of `struct tlv_descriptor` (24 B each) |
| (pointer section) | `S_THREAD_LOCAL_VARIABLE_POINTERS 0x14` | Pointers *to* descriptors (imported-var slots); needs no special handling (§5.1) |
| `__thread_init` | `S_THREAD_LOCAL_INIT_FUNCTION_POINTERS 0x15` | Per-thread init functions, run once per thread per image |

```c
struct tlv_descriptor {          // SDK loader.h:1656, 3 × u64
    void *(*thunk)(struct tlv_descriptor*);  // field 0
    unsigned long key;                       // field 8
    unsigned long offset;                    // field 16
};
```

Linked-image facts (probe exe, 3 vars: `pod_tls=7` in `__thread_data`,
`c_tls=3` also in `__thread_data`, `pod_zero` in `__thread_bss`):

- `offset` is **linker-final**: 0, 4, 8 — indexes into the concatenation
  `__thread_data ++ __thread_bss` (data size 8, so bss var lands at 8).
- `key` is **0 in the file** for every descriptor; dyld assigns it at load.
- Field 0 is a **bind fixup slot** (chained or classic) targeting the
  `_tlv_bootstrap` import. Whatever the bind pass writes there is what guest
  code calls on every access. tl's bind passes already write the *host*
  `_tlv_bootstrap` VA there today (§3.1) — the mechanism is right, the
  semantics are not.
- `src/macho.h:157` defines only `0x12`; the loader needs `0x11/0x13/0x14/0x15`
  added. `tl_macho_section_is_zerofill` already treats `0x12` as zerofill, and
  `map_guest` (`src/tl.c:458`) incidentally maps all of these as ordinary
  shared RW image pages — see §3.2.

### 1.2 The accessor pattern (the only clang pattern)

Every `thread_local` and `__thread` access, defined or imported, in exe or
dylib, at `-O2`, compiles to a wrapper (`__ZTW<var>`) and a call through the
descriptor — never an inline TPIDR-relative load:

```asm
__ZTW7pod_tls:
    adrp x0, <__thread_vars page>
    ldr  x0, [x0, #desc_offset]   ; x0 = &tlv_descriptor (via GOT slot for imports)
    ldr  x8, [x0]                 ; x8 = desc->thunk
    blr  x8                       ; -> var address in x0
    ret
; caller: ldr w8, [x0]            ; use the var
```

Verified non-patterns:

- `__attribute__((tls_model("local-exec"/"local-dynamic"/"initial-exec")))`
  is **ignored on Mach-O** — all three spellings above produce the identical
  descriptor+thunk code. (V8's `src/common/thread-local-storage.h` comment
  table claims macOS uses "local-exec"; on Mach-O that table entry has no
  codegen effect. `g_current_isolate_` below still goes through `_tlv_bootstrap`.)
- No `MRS TPIDR_EL0` appears anywhere in the probe exe/dylib text
  (`otool -tV | grep -i mrs` is empty).
- Cross-image access works through the same machinery: `__ZTW<var>` is an
  exported `T` symbol in the defining dylib (verified: `nm -g` shows it), so
  the importing image's GOT binds to the defining image's wrapper, which loads
  *its own* descriptor. Bootstrap keyed by descriptor VA is therefore
  image-agnostic (§5.3).
- Dynamic-init vars (`static thread_local std::string`) add guest-side
  machinery on top of the same bootstrap: a `$tlv$init` function, a
  `___tls_guard` thread_local byte (itself descriptor-accessed), and
  destructor registration via `__tlv_atexit`. tl does not need to understand
  any of it beyond returning stable per-thread storage and never calling
  host destructors (§5.5).

### 1.3 Bootstrap contract

`_tlv_bootstrap(desc) -> void*` must: on first call *for this thread*,
allocate the image's TLS block, copy the template, run the image's
`__thread_init` functions, then return `block + desc->offset` — on **every**
call (the wrapper calls the thunk unconditionally). dyld implements this
against its private thread state reached via TPIDR_EL0; tl implements it
against its own per-thread registry (§5). The guest-visible contract is only
the returned pointer and the side conditions (init funcs ran, storage is
per-thread, destructors registered via `__tlv_atexit` run at thread exit).

### 1.4 errno is not TLV

Darwin `errno` is `(*__error())`; `__error` is a libSystem *function*
returning a pointer to a per-thread cell (in libSystem's own pthread TLS,
not in any guest image's `__thread_vars`). Guest dep code therefore reaches
errno only through the `___error` import — there is no descriptor, no
TPIDR-relative errno slot in dep code. (Contrast agents/09 §5.4, which
describes the Linux/glibc `%fs:` model; it does not apply to Mach-O guests.)
Similarly, V8's `ThreadLocalTop` is a heap object owned by the Isolate, not a
`thread_local` variable; V8's actual thread_locals are
`g_current_isolate_` and `g_current_per_isolate_thread_data_`
(`deps/v8/src/execution/isolate.h`), accessed via §1.2 like everything else.

---

## 2. Where node deps hit TLS

| Surface | Users in the node corpus | Path |
|---|---|---|
| `___error()` | all deps (libuv polls, absl, V8, libnode error paths) | `___error` import → host today (§5.5 replaces) |
| `_tlv_bootstrap` (via descriptor thunk) | abseil `thread_local` vars, libnode `thread_local`s, V8 `g_current_isolate_` et al., libuv `__thread` state | descriptor field 0, bound at load → **the crash in §3.1** |
| `__tlv_atexit` / `__cxa_thread_atexit` | destructors of non-trivial thread_locals (absl, libnode) | import → host today (§3.4) |
| `pthread_key_create/getspecific/setspecific` | absl `ThreadIdentity`, V8 platform TLS, libuv | import → host today (§3.4, §5.5) |
| `MRS/MSR TPIDR_EL0` | **none from clang codegen** (§1.2). Possible only from hand asm, `__builtin_thread_pointer()` users, or vendored runtimes (sanitizers) inside a dep | interpreter skip (`src/tl.c:1020`) → §3.3, §5.6 |

Guest threads are real host pthreads (1:1, `src/tl.c:1883`
`guest_thread_entry`), and `Cpu` is already `_Thread_local` (`src/tl.c:165`)
— the per-guest-thread state this design needs has a natural home next to it.

---

## 3. What breaks today

### 3.1 `_tlv_bootstrap` passthrough — reproduced crash

`resolve_symbol` (`src/tl.c:123`) has no TLS special cases (grep: no
`_tlv_bootstrap`, `__tlv_atexit`, `__cxa_thread_atexit`, `__error`,
`pthread_key_*` intercepts exist). The descriptor's chained bind therefore
resolves `_tlv_bootstrap` flat against the host (`dlsym` on libSystem) and
writes the host x86_64 VA into guest descriptor field 0. Reproduced with the
§1 probe under the in-tree `tl`:

```text
tl-run: import __tlv_bootstrap -> host 0x7ff802600f8b
... ldr x8,[x0] ... blr x8        ; x8 = 0x7ff802600f8b, x0 = 0x10d4cd000 (guest desc)
tl-run: call _tlv_bootstrap(0x10d4cd000,...) -> ret 0x10d4c55e0
(exit 139, no further guest trace)
```

Mechanism: host dyld/libSystem `_tlv_bootstrap` interprets the *guest*
descriptor with *host* thread state — `key=0` (never assigned, because guest
dyld never ran) indexes the host thread's TLV array, and the guest `offset`
indexes a host block whose size/layout the guest image never described. It
returns a garbage pointer (here, a guest-text VA) and the process dies in or
around the call (host stack/state corruption; `g_fault_armed` is 0 inside a
host call, so the fault handler at `src/tl.c:54` `_exit(128+sig)`s). For node
this fires at the **first touch of any dep `thread_local`** — during dep
initializers or the first V8 isolate operation — i.e. before `main` produces
output. Every `thread_local` in absl/libnode/V8 is currently a landmine.

### 3.2 One shared copy (would be wrong even if bootstrap worked)

`map_guest` maps `__thread_vars/__thread_data/__thread_bss` as plain segment
pages: exactly one copy of every thread_local variable, shared by all guest
threads. Even a hypothetical bootstrap returning `image_thread_data + offset`
would silently alias storage across the main thread and every libuv pool /
V8 worker thread. Single-threaded POD vars would *appear* to work, which
makes this the dangerous failure: it corrupts under exactly the concurrency
node creates immediately.

### 3.3 `MRS TPIDR_EL0` — Rt left untouched

`src/tl.c:1019-1020` skips the whole `0xD5000000` MRS/MSR/SYS space without
writing the destination register. (The task brief says "MRS returns 0"; the
code is slightly worse — Rt keeps its previous value.) Consequences for any
guest code that does execute it (hand asm / vendored runtimes, §2):

| Pattern | Result today |
|---|---|
| `mrs x8, TPIDR_EL0; ldr x,[x8,#off]` (off small) | base 0/stale → load from `0x0+off` (__PAGEZERO, unmapped) → interpreter fault, exit 139 at that pc. Loud, but misattributed as a guest null-deref. |
| Rt stale from a prior pointer load | reads/writes *wrong guest memory* silently — corruption with no diagnostic. |
| `msr TPIDR_EL0, x` (guest runtime installing its own TCB) then `mrs` | write dropped, read returns stale/0: set/get asymmetry breaks any guest-managed TLS scheme. |
| NZCV | unaffected (skip touches no flags) — this part must be preserved by the fix (§5.6). |

### 3.4 Destructor registration passthrough

Nothing intercepts `__tlv_atexit`, `__cxa_thread_atexit`, or
`pthread_key_create` (only `pthread_once` at `src/tl.c:818` and the
`pthread_create/join/detach/self/equal/exit` family at `:864-903` are
intercepted). Two bad branches, depending on `dlsym` outcome:

- **Resolves to host:** the host libc++abi/dyld/libSystem registers the
  *guest* fn pointer as a host destructor; at host-pthread exit the host calls
  ARM bytes as x86_64 → SIGSEGV outside the interpreter → process death at
  first guest-thread exit (e.g. libuv pool teardown at loop close — looks
  like a clean run that dies at the end).
- **Misses → `host_stub` returning 0** (`src/tl.c:148`): destructor silently
  never registered; thread_local objects leak/never destruct (benign until
  something depends on the destructor having run).

### 3.5 errno via host `__error` — mostly works, one real hazard

Guest `___error` currently binds to host x86_64 `__error` and returns the
host thread's errno cell pointer. Under the 1:1 host-pthread model that cell
*is* per-guest-thread, and dereferencing it through the interpreter works.
The hazard is the window between a host call returning `-1`+errno and the
guest reading `errno`: any tl-internal libc use on the same host thread in
between (trace `snprintf`, allocation in dispatch paths, diagnostics) can
clobber host errno, so guest code reads a spurious value. libuv/V8 check
errno after every failed syscall, so this is a latent wrong-branch bug, not
a crash. `svc_emulate` (`src/tl.c:513`) never writes any errno cell at all.

---

## 4. Invariants

1. **Guest TLS ≠ host TLS, descriptor is guest memory.** Bootstrap returns
   pointers into tl-allocated *guest* mappings; host `_tlv_bootstrap` is
   never invoked with a guest descriptor (nor vice versa).
2. **Init/destructors are guest code.** `__thread_init` functions and
   `__tlv_atexit`/`__cxa_thread_atexit`/`pthread_key` destructors run through
   the interpreter (`run_guest_fn2`, `src/tl.c:785`), never as host calls.
3. **Reentrancy is the normal case.** An init function may touch other
   thread_locals (same or other images); a destructor may register more
   destructors. No registry lock is ever held across `run_guest_fn2`.
4. **Block-before-init.** The per-thread block pointer is published before
   init funcs run, so recursive bootstrap for the same image returns the
   (being-initialized) block instead of deadlocking or re-running init.
5. **TPIDR_EL0 returns tl's TCB, not dyld's.** dyld's thread-state layout is
   private and versioned; only dyld/libSystem/pthread code needs it, and tl
   loads none of that code. tl defines its own TCB layout (§5.6) and says so
   in the trace.

---

## 5. Recommended design

### 5.1 Image registration (load time)

New process-lifetime registry, populated for the main image and every dep
image (hook both `dep_phase1` successors and the main-image path in
`run_mode`):

```c
typedef struct TlsImage {
    uint64_t image_base;          // slid base (identity key for descriptor lookup)
    uint64_t desc_lo, desc_hi;    // guest VA range of __thread_vars
    uint32_t block_size;          // __thread_data.size + __thread_bss.size
    uint32_t data_size;           // __thread_data.size (template copy length)
    unsigned char *templ;         // copied template bytes (block_size, bss zero)
    uint64_t *init_funcs; int n_inits;   // __thread_init entries, guest VAs
    int id;                        // index into per-thread block arrays
    struct TlsImage *next;
} TlsImage;
```

Ordering rules that matter:

- **Copy the template after binds are applied** (i.e. in `dep_phase2` after
  `apply_image_binds`, and for the main image after its `apply_image_binds` in
  `run_mode`). `__thread_data` can contain pointer initializers
  (`thread_local void *p = &global;`) whose rebased/bound values exist only
  post-bind; copying earlier bakes in preferred-base pointers.
- **Copy, don't borrow.** `dep_phase1`'s `LoaderSnap` is freed after phase 2
  (`src/tl.c:2197`); the per-image `g_file` malloc (`src/tl.c:235`) stays
  allocated only by leak. The registry owns its template copy.
- Assign keys in the same post-bind pass: walk descriptors at
  `section.addr + slide` (stride 24, count = `size/24`; non-multiple → loud
  skip + `TL_TRACE_IMPORTS` note), write `key = ++counter` at `desc+8`.
  `offset` at `desc+16` is linker-final — read, never write. Field 0 is
  written by the bind pass, not by the scan (§5.2); scan must run *before*
  binds complete? No — key writes touch fields 1/2 only, binds touch field 0
  only; the two passes commute. Simplest: scan+key+template all in the
  post-bind pass, with the single constraint in §5.2.
- `__thread_init` entries (type `0x15`) are pointer entries: valid guest VAs
  only after binds — collect them in the same post-bind pass by reading the
  section as guest memory. Fixture-check item: images built with defaults may
  instead carry an offsets form (type `0x16` in a `__thread_init_offsets`
  section, mirroring `__init_offsets` handling at `src/tl.c:2092`); support
  both by section type, verified against a dynamic-init fixture (§8).
- Images with no TLS sections register nothing. `0x14` pointer sections need
  no action (bootstrap keys on descriptor VA, not on the pointer slot).

### 5.2 Thunk binding via import-cache pre-seed

Before *any* bind pass that can rewrite descriptor field 0 (main
`apply_image_binds`, each dep's `dep_phase2`), pre-seed the import cache
exactly as `resolve_symbol` would (`src/tl.c:126` checks `g_imports` first):

```c
static void tl_bootstrap_stub(void){}   // never actually called via SysV gate
register_import_alias("tlv_bootstrap", (void*)tl_bootstrap_stub);
```

Chained and classic binds then write `&tl_bootstrap_stub` into every guest
descriptor's field 0, and `import_name_for_pc` (`src/tl.c:154`) maps that pc
back to `"tlv_bootstrap"` (the stub VA is not in any guest region, satisfying
the `:155` guard). `host_call_dispatch` intercepts it by name *before* generic
marshaling — the `pthread_once` pattern (`src/tl.c:818`): read guest regs,
do tl work, `cpu.x[0] = result; cpu.pc = strip_pac(cpu.x[30])`. The registered
C function exists only so the pc→name map works; if any path ever calls it as
a real host function it returns 0 harmlessly. Consistency bonus: guest code
comparing `[desc]` against the `_tlv_bootstrap` GOT slot sees the same value
on both sides.

**Pre-seed timing is the one hard ordering constraint:** it must precede the
first bind pass over any image containing `__thread_vars`. Seeding once at
`run_mode` entry (before `load_guest_deps`) covers both.

### 5.3 Bootstrap algorithm

```c
// host_call_dispatch intercept: name == "tlv_bootstrap", x0 = guest desc VA
static void tl_tlv_bootstrap(void){
    uint64_t desc = cpu.x[0];
    TlsImage *img = tls_image_for_desc(strip_pac(desc));   // desc_lo<=desc<desc_hi, 24-aligned
    if(!img) fatal("tlv_bootstrap: descriptor %#llx in no TLS image (pc %#llx)", desc, cpu.pc);
    uint64_t off = rd_mem(desc+16, 8);
    if(off >= img->block_size) fatal("tlv_bootstrap: offset %#llx >= block %#x", off, img->block_size);
    GuestTls *tc = tl_guest_tls();                          // §5.4, always exists on a guest thread
    unsigned char *blk = tc->blocks[img->id];
    if(!blk){
        blk = mmap(NULL, align_up(img->block_size,0x1000), PROT_READ|PROT_WRITE,
                   MAP_ANON|MAP_PRIVATE, -1, 0);
        memcpy(blk, img->templ, img->block_size);           // bss tail already zero
        add_region((uint64_t)blk, (uint64_t)blk + align_up(img->block_size,0x1000));
        tc->blocks[img->id] = blk;                          // publish BEFORE init (invariant 4)
        for(i=0;i<img->n_inits;i++)
            run_guest_fn2(img->init_funcs[i], (uint64_t)blk, 0);  // arg convention: §7 fixture-check
    }
    cpu.x[0] = (uint64_t)blk + off;
    cpu.pc = strip_pac(cpu.x[30]);
}
```

Notes: registry lookup is read-mostly (lock held only for the search, never
across `run_guest_fn2` — invariant 3; the `pthread_once` intercept at
`src/tl.c:820` holds its lock across guest code and is the anti-pattern here,
tolerable there only because the control word makes re-entry a no-op wait).
`tc->blocks` is touched only by its owning host thread (no lock). Cross-image
access needs nothing extra (§1.2). Alignment of `block + off` is the linker's
choice encoded in `offset`; no per-var alignment rule is imposed.

### 5.4 Per-thread context and TCB

Extend `ThreadCtx` (`src/tl.c:589`) / add a `_Thread_local GuestTls*`
(mirroring `tls_qsort_compar` at `:812` and `cpu` at `:165`):

```c
typedef struct GuestTls {
    uint64_t tcb_va;                 // guest VA of the TCB page (== cpu.tpidr at entry)
    unsigned char **blocks;          // per-TlsImage block ptrs (host side), cap = n_images
    TlvNode *dtors;                  // __tlv_atexit/__cxa_thread_atexit list (LIFO)
    void **key_values;              // pthread_key values, host side
    uint64_t *key_dtors;             // per-key guest destructor fn (registry-side, see §5.5)
} GuestTls;
```

Allocation points (both *before* any guest code can touch TLS, since dep
initializers at `src/tl.c:2265` may bootstrap):

- **Main thread:** in `run_mode` after scan/binds, before the initializer
  loop. Note `memset(&cpu,0,...)` at `:2241` — set `cpu.tpidr` after it.
- **Guest threads:** in `guest_thread_entry` (`src/tl.c:1883`) after its
  `memset(&cpu,0,...)` at `:1890`, before `run_interp`.

TCB page (one 4 KiB guest mapping, zeroed, `add_region`ed; tl-defined layout,
disclosed in trace output):

| Offset | Contents |
|---|---|
| `+0x00` | self-pointer: the TCB VA itself (`[TPIDR_EL0]` yields TCB ptr) |
| `+0x08` | guest `errno` cell (`int`, §5.5) |
| `+0x10…` | reserved zero (future: block-pointer table for asm fast paths) |

### 5.5 Companion intercepts (same `host_call_dispatch` strcmp pattern)

| Symbol | tl behaviour | Replaces |
|---|---|---|
| `__tlv_atexit(term, obj)` | push `(term,obj)` onto `tc->dtors`; void return | host registration (§3.4) |
| `__cxa_thread_atexit(fn, obj, dso)` | push `(fn,obj,dso)` onto same list; return 0 | host registration. Keep the existing process `atexit` list (`src/tl.c:775`) separate — thread dtors must not run at process exit for still-live threads' blocks |
| `pthread_key_create(&key, dtor)` | assign tl key id (host counter), store guest `dtor` in a registry keyed by id; `*key = id` in guest memory; return 0 | host key + host-called dtor |
| `pthread_getspecific(k)` / `setspecific(k,v)` / `key_delete(k)` | operate on `tc->key_values[k]`; delete clears registry dtor | host per-thread array (equivalent semantics, tl-owned) |
| `___error` (alias `_errno`) | return `tcb_va + 8`; never modifies `*cell` (crt1 writes 0 through it if linked) | host cell (§3.5) |
| `___tls_init` (if a fixture shows it) | fixture-defined signature; run guest init callback via `run_guest_fn2` between guard set/clear. Probe showed the guard logic inlined guest-side for the string case, so this may be a no-op row — decide by fixture (§8) | host passthrough |

**Errno sync rule** (implements agents/08 §3 / agents-app/06 §4.3 against the
TCB cell): in the *generic* host-call epilogues only (`host_call_dispatch`
tail and the FP path), if the host return is `-1`, copy host `errno` into the
guest cell; all tl-synthetic intercepts (above) preserve the guest cell
unless their table says otherwise; `svc_emulate` copies host errno to the
guest cell on `-1` returns. Host errno is saved at dispatch entry and
restored before any synthetic return, so tl diagnostics can never clobber
either cell. (The spec hook already exists in `src/trampoline.h:118`
`guest_errno_ptr`; the single-file `tl.c` has never wired it — this design
wires the equivalent in dispatch.)

**Teardown** (in `guest_thread_entry` after `run_interp` returns, before the
stack `munmap` at `:1901`; and on the main thread before
`drain_atexit_filtered(0)` at `:2273` / in the `exit` intercept at `:854`):

1. Drain `tc->dtors` LIFO via `run_guest_fn2(fn, obj, 0)`, repeating while new
   registrations appear during draining (cap 4 passes + warn, mirroring
   `PTHREAD_DESTRUCTOR_ITERATIONS`). Blocks stay mapped throughout — dtors
   legitimately access other thread_locals.
2. Drain pthread-key destructors: up to 4 passes over set values, clearing
   each slot before calling its guest dtor via `run_guest_fn2`.
3. `munmap` blocks + TCB; remove regions (needs a `region_remove` — today
   `add_region` at `:64` only appends and silently drops past
   `MAX_REGIONS=256`; stale regions would fake-validity for reused VAs).

### 5.6 `TPIDR_EL0` decode (complement, not the mechanism)

Add `uint64_t tpidr` to `Cpu` (`src/tl.c:164`) and audit every `memset(&cpu)`
site (`:788` in `run_guest_fn2`, `:1890`, `:2241`, plus the save/restore
loops at `:787-793` and `:2266-2270` which handle it by `memcpy`):

- In `run_interp`, *before* the blanket skip at `:1020`:
  `MRS Xt,TPIDR_EL0` = `0xD53BD040|Rt` → `cpu.x[Rt] = cpu.tpidr` (Rt=31 discards);
  `MSR TPIDR_EL0,Xt` = `0xD51BD040|Rt` → `cpu.tpidr = cpu.x[Rt]`. All other
  MRS/MSR/SYS keep today's skip. Neither path touches NZCV.
- `run_guest_fn2` must re-install `tpidr` after its `memset` (`:788`):
  `cpu.tpidr = saved.tpidr` — init funcs/destructors are guest code and must
  see the same TCB as their caller.
- Guest threads get a fresh TCB at entry (§5.4); guest `MSR` to its own TCB
  then works transparently for `[tpidr+off]` patterns inside guest memory.
- Trace honesty: on first guest MRS per image, emit under
  `TL_TRACE_IMPORTS=1`: `guest TPIDR_EL0 access: tl TCB (not dyld layout)`.
  Code expecting dyld's private offsets is guest dyld/libSystem code, which
  tl never loads (§2) — if a dep surprises us there, it fails loudly in
  trace rather than silently (§3.3 stale-Rt mode is gone either way).

---

## 6. Alternatives considered

| Option | Verdict |
|---|---|
| **A. Guest-descriptor emulation + `_tlv_bootstrap` interception (§5)** | **Recommended.** Matches the only codegen pattern that exists (§1.2); reuses proven seams (pre-seeded import cache, named dispatch, `run_guest_fn2`); init/dtor semantics fall out naturally. |
| B. Host `_tlv_bootstrap` passthrough (today) | **Rejected — reproduced broken (§3.1).** Host dyld interprets guest descriptors against host thread state; `key=0` collision returns garbage and corrupts the host process. No key-assignment API exists to fix this from outside dyld. |
| C. TPIDR_EL0 emulation only | Necessary complement (§5.6), **insufficient alone**: no clang-emitted TLS access ever reaches it on Mach-O (§1.2), so node would still die at §3.1. |
| D. Patch guest text (rewrite `blr` sites or inject MRS sequences) | Rejected: RX text under chained fixups, position/PAC hazards, misses data-resident descriptors, and the interpreter already intercepts at decode/dispatch — patching buys nothing. |
| E. Synthesize host descriptors (copy desc to host heap, let host bootstrap allocate) | Rejected: minting a valid host `key` is dyld-private; returned blocks would be host TLS shared per host thread with guest init funcs still needing interpreter runs — B's problems with extra steps. |

---

## 7. Risks / fixture-check items

1. **`__thread_init` arg convention.** §5.3 passes `x0 = block base` (dyld
   convention as understood). Verify against a dynamic-init fixture
   (`thread_local std::string`) before freezing; if dyld passes something
   else (e.g. descriptor), the fixture's guard/init behaviour will show it
   immediately.
2. **Offsets-form thread-init section** (§5.1): handle `0x15` always; add the
   `0x16`-offsets form only if a node-corpus image actually carries it.
3. **`___tls_init` presence/signature** (§5.5): probe showed inline guards;
   confirm on fixtures, intercept only if the symbol is actually imported.
4. **`MAX_REGIONS=256`** (`src/tl.c:60`): node-scale estimate — ~6–10 TLS
   images × ~12 guest threads ≈ 120 block regions + TCBs + images/stacks
   already registered. Tight enough to matter: raise the cap (the lock
   already exists) and add `region_remove`; a per-thread slab arena is the
   follow-up if counts still grow.
5. **Fork:** host-forked child inherits blocks/registry copy-on-write;
   dead threads' TCBs/blocks leak in the child. Acceptable MVP divergence,
   documented; `pthread_atfork` hooks are out of scope here.
6. **Late guest `dlopen`:** images loaded after start need scan+register at
   load time — the registry functions must be callable from the guest
   `dlopen` path when it lands; nothing in §5 assumes load-time-only except
   the §5.2 pre-seed, which is permanent.
7. **PAC:** descriptor VAs arriving via guest code may carry PAC bits in
   strip mode; `strip_pac` the bootstrap arg and init-func/target pointers
   consistently with existing dispatch (`src/tl.c:190`).

---

## 8. Verification

Fixtures (new `tests-src/` guests, built by the Makefile's arm64 cross-build):

1. **Probe-shaped POD/__thread guest** (§1): `thread_local int =7`, zero bss
   var, `__thread int =3`; `main` prints the sum. Today: exit 139 (§3.1).
   Acceptance: prints `10`, exit 0; `TL_TRACE_IMPORTS=1` shows no
   `import __tlv_bootstrap -> host` line.
2. **Two-thread isolation:** guest `pthread_create` ×2, each writes its own
   `thread_local` counter, joins, prints both slots. Acceptance: distinct
   values per thread (catches §3.2 aliasing), clean exit (catches §3.4
   destructor passthrough — include a non-trivial `thread_local` with a
   destructor that sets a global flag; assert flag set exactly once per
   thread at exit).
3. **Dynamic-init:** `static thread_local std::string` + function-local
   static thread_local, touched from main and a worker. Acceptance: correct
   values per thread; resolves §7 items 1–3 empirically.
4. **Cross-image:** extern `thread_local` defined in a dep dylib, used by the
   main image (the absl/libnode/V8 shape). Acceptance: same storage from
   both, per-thread isolation preserved.
5. **errno:** preset guest errno 42, do a preserving host call (`getenv`
   miss) and a failing one (`open` nonexistent); assert 42 survives the
   first and `ENOENT` lands after the second.
6. **TPIDR net:** hand-written guest asm doing `MRS TPIDR_EL0`, store/load
   via `[x,8]`, `MSR` round-trip. Acceptance: no fault, value round-trips,
   one trace line under `TL_TRACE_IMPORTS=1`.
7. **Dep-chain rehearsal:** the §1 probe rebuilt as a *dep dylib* loaded by a
   trivial main image through `load_guest_deps` — exercises scan/key/template
   ordering (§5.1) end-to-end before node itself is attempted.
