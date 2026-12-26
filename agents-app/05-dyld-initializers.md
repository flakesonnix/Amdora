# 05 — dyld/libc startup & static initializers: symbol inventory and classification

| | |
|---|---|
| Agent | 05/50 — dyld initializers / crt1 / `start` |
| Owns | Inventory of every dyld/libc symbol involved in process startup and static initialization of a typical arm64 clang executable, with a per-symbol handling class for TL |
| Classes | **safe host-call** = bind to host `dlsym` and call natively (TL's existing marshaling) · **must-stub-return-0** = bind a stub that returns 0 in `x0` (or bind the slot to 0, where noted) · **must-emulate** = TL implements the semantics itself, host-side or with a guest-aware wrapper; a plain host call or a 0-stub is wrong |
| Inputs | `nm -m`, `otool -l/-tv/-dyld_info/-Iv/-s` of probe executables (below); SDK `crt1.o` and `*.tbd` exports; current `src/tl.c` behaviour |
| Output | The tables in §3–§7 and the loader checklist in §8. No code in this doc. |

**Headline finding (verified by disassembly, §1):** a modern arm64 clang
executable contains **no crt1 code at all**. `LC_MAIN.entryoff` points
*directly at `main`*, and everything a classic `crt1.o` `start` used to do —
`__libc_init`, malloc initialization, running static initializers — is done
by **dyld inside libSystem before jumping to `main`**, i.e. in code that is
never present in, nor imported by, the guest image. TL therefore does not
need to interpret a guest crt1 for typical binaries; it needs to (a) do
dyld's pre-`main` work itself, host-side, in the right order, and (b) refuse
to host-call the handful of startup symbols that *do* appear as guest
imports, because several of them silently corrupt state if called natively
(`___cxa_atexit` is the live example, §1.3).

Spelling note: Mach-O symbol names carry one leading `_` beyond the C name
(`printf` → `_printf`, `__cxa_atexit` → `___cxa_atexit`,
`_dyld_get_image_header` → `__dyld_get_image_header`). All names below are
**Mach-O spellings as printed by `nm`**, so triple-underscore `___dyld_*`
means a C function literally named `__dyld_*`.

---

## 1. Evidence: probes

Probes built on this x86_64 host with Apple clang 17.0.0
(`clang-1700.0.13.5`), SDK `MacOSX.sdk` (macOS 15.x), target
`arm64-apple-macosx13.0` unless noted. Sources: a C hello-world with one
`__attribute__((constructor))` function, and a C++ program with a global
object (constructor registers its destructor via `___cxa_atexit`) plus a
constructor function.

### 1.1 Modern (default target): chained fixups, no binder, `__init_offsets`

```
$ nm -m hello            $ nm -m cpp
0000000100000000 (__TEXT,__text) [referenced dynamically] external __mh_execute_header
000000010000055c (__TEXT,__text) external _main
0000000100000548 (__TEXT,__text) non-external _myctor
                 (undefined) external _printf (from libSystem)
0000000100008000 (__DATA,__data) non-external _x
                             … cpp additionally:
                 (undefined) external ___cxa_atexit (from libSystem)

$ otool -l hello | grep -A3 LC_MAIN        $ otool -l cpp | grep -A3 LC_MAIN
      cmd LC_MAIN                                cmd LC_MAIN
   cmdsize 24                                 cmdsize 24
  entryoff 1372        (= 0x55c = _main)      entryoff 1524        (= 0x5f4 = _main)
```

- **There is no `start`, `__start`, or crt1 symbol anywhere in `nm`
  output**, and no `dyld_stub_binder`, no `__stub_helper`, no
  `__la_symbol_ptr`, no `__dyld_private`. The only stub is the modern
  eager form (`otool -s __TEXT __stubs`):
  ```asm
  _printf stub:  adrp x16, __got-page ; ldr x16, [x16, #got] ; br x16
  ```
  Binds are `LC_DYLD_CHAINED_FIXUPS` into `__DATA_CONST,__got`
  (`otool -dyld_info` shows exactly `_printf`, plus `___cxa_atexit` for cpp).
- Entry register ABI for `main` (and for initializers, §2): `x0=argc`,
  `x1=argv`, `x2=envp`, `x3=`pointer to the `apple` array, on the dyld
  stack layout `[argc][argv…][NULL][envp…][NULL][apple…][NULL]` at `sp`.
  TL already builds exactly this (`src/tl.c:1562-1579`).
- Static initializers are listed in **`__TEXT,__init_offsets`** — uint32
  offsets from the image base (`__mh_execute_header`), *not* pointers:
  ```
  $ otool -s __TEXT __init_offsets hello
  00000001000005b4  00000548                      ; 0x548 = _myctor
  $ otool -s __TEXT __init_offsets cpp
  00000001000006dc  000005d8 000006b0             ; myctor, __GLOBAL__sub_I_cpp.cpp
  ```
  `__GLOBAL__sub_I_cpp.cpp` calls `___cxx_global_var_init`, which
  constructs the global and then calls the `___cxa_atexit` *stub* with
  `(destructor=_G::D1Ev, object=&g, __dso_handle=0)` (disasm at
  `0x100000670-0x6a0`). Order in the section is execution order.

### 1.2 Old deployment target (`-target arm64-apple-macosx10.15`): lazy binds, `__mod_init_func`

Same sources linked for macOS 10.15 produce the pre-chained-fixes layout:

```
$ nm -m probe10.15
0000000100008010 (__DATA,__data) non-external __dyld_private      ; defined, 8-byte slot
                 (undefined) external dyld_stub_binder (from libSystem)
      … _main 0x61c, LC_MAIN entryoff 1564 = 0x61c = _main …       ; still no crt1

$ otool -dyld_info probe10.15   (bind)  __DATA_CONST,__got 0x100004000  dyld_stub_binder
$ otool -Iv probe10.15          __TEXT,__stubs → _printf
                                __DATA,__la_symbol_ptr → _printf
$ otool -s __DATA_CONST __mod_init_func probe10.15
0000000100004008  00000608 00000001     ; one 64-bit pointer 0x100000608 (words lo,hi) = _myctor
```

`__mod_init_func` holds **full rebased function pointers** in
`__DATA_CONST` (dyld applies fixups, then calls each in order). The lazy
machinery is present: `__stubs` branch through `__la_symbol_ptr`, whose
initial value points into `__TEXT,__stub_helper`:

```asm
; __stub_helper (objdump -d --section=__stub_helper):
  ldr  w16, [literal]        ; lazy index
  b    helper
helper:
  adrp x17, 0x100008000      ; x17 = 0x100008010 = &__dyld_private slot
  add  x17, x17, #0x10
  stp  x16, x17, [sp, #-0x10]!
  adrp x16, __got-page
  ldr  x16, [x16]            ; x16 = dyld_stub_binder (via __got)
  br   x16                   ; binder patches the slot, returns target in x16
```

So even in 10.15-style binaries, **crt1 is absent and `LC_MAIN` is `main`**;
only the binder/`__mod_init_func` representation differs.

### 1.3 What TL does today (measured)

- `tl-run hello` prints `hi 42`, not `hi 43`: **the constructor in
  `__init_offsets` is never run.** `grep` finds no `__init_offsets` /
  `__mod_init_func` handling anywhere in `src/` — TL jumps straight to
  `LC_MAIN` (`src/tl.c:247-251`, `1574`).
- `tl-run cpp` prints only `main` (no `myctor`, no `G ctor`), same cause.
  With TL_TRACE_IMPORTS=1 it also shows `___cxa_atexit -> host 0x…`:
  the generic `dlsym` path (`src/tl.c:110`) binds it to the **host**
  `__cxa_atexit`. This is latent breakage: the moment initializers are
  run, guest code will hand host libc a guest (arm64, interpreted)
  destructor pointer, which host `exit` will later call as native
  x86_64 code. → must-emulate (§6).
- `tl-run probe10.15` currently faults (exit 139), with TL_TRACE_IMPORTS=1
  logging an *unresolved import with an empty name* → stub. The lazy-binder
  image is not handled end-to-end today; if/when eager lazy resolution is
  applied to the `__la_symbol_ptr` slots, that empty-name bind is the
  first thing to fix. (`dyld_stub_binder` itself is special-cased to the
  return-0 stub at `src/tl.c:112`, which is only correct under eager
  binding — §4.)

### 1.4 Where the missing startup code lives (SDK evidence)

The SDK's `usr/lib/crt1.o` is an **x86_64** object only (`file` says
Mach-O x86_64). Its `nm` shows the historical shape — `start`, `__start`,
`dyld_stub_binding_helper`, `__dyld_func_lookup`, undefined `_main`,
`_atexit`, `_exit`, `_errno`, `_mach_init_routine`,
`__cthread_init_routine`, `___keymgr_dwarf2_register_sections`,
`___dso_handle`, `_NXArgc/_NXArgv/_environ/___progname`. On arm64 none of
that is linked into the guest; the equivalent work moved into dyld +
libSystem initializers. The `.tbd` export lists (arm64-macos targets)
confirm which startup symbols exist as exports but are *not* imported by
clang guests: `___libc_init` and `__libc_initializer`
(`libsystem_c.tbd`), `___malloc_init` and `___malloc_late_init`
(`libsystem_malloc.tbd`), `dyld_stub_binder` and the `__dyld_*` family
(`libdyld.tbd`). `__dyld_global_setup` appears in **no** `.tbd` — it is a
dyld3-internal function, not an exportable symbol.

---

## 2. The startup sequence TL must reproduce (host-side)

Real dyld, for the main executable (dependent-dylib handling noted):

1. Map image(s), apply fixups (agent 06). TL already does this eagerly.
2. **Global/libc setup**: dyld calls libSystem's initializer chain —
   conceptually `__dyld_global_setup` → `___libc_init(argc, argv, envp,
   apple, stack bounds…)` → `___malloc_init()` / `___malloc_late_init`.
   Guest-visible effects: `_environ`, `___progname`, `_NXArgc`, `_NXArgv`
   now point at the guest stack arrays; errno/TLS, stdio, malloc zones
   exist. On the host, all of this already happened for the *host*
   process, so TL must reproduce only the guest-visible subset by
   writing guest memory (§7) — never by calling the host functions with
   guest pointers.
3. **Static initializers**, in image order (dependencies first on real
   dyld; TL loads no guest dylibs — imports bind to host — so in
   practice only the main image's list exists guest-side):
   - `__TEXT,__init_offsets`: for each uint32 `off`, call
     `image_base + off`;
   - `__DATA_CONST,__mod_init_func`: for each pointer (post-rebase), call it;
   - each called with `(argc, argv, envp)` in `x0,x1,x2` (dyld convention;
     return value ignored), `lr` = a sentinel TL intercepts.
4. **Entry**: `LC_MAIN` target (= `main` in every clang arm64 probe,
   modern and 10.15 alike) with `x0..x3` as in §1.1. TL already sets
   these registers and the stack layout.
5. **Exit path**: guest `exit`/`return from main` → run TL's guest
   `atexit`/`__cxa_finalize` list LIFO (§6), then exit the host process
   with the guest code. (Returning from `main` reaches TL's `lr=0`
   sentinel today; the atexit list must run before that is treated as
   process exit.)

Special case — entry is *not* `main`: if a guest's `LC_MAIN` (0x44 bytes
in, `entryoff`) or `LC_UNIXTHREAD` `pc` points at crt1-style `start` code —
nostdlib/static guests, hand-linked crt0, very old binaries — TL
interprets that code as ordinary guest code (TL already builds the dyld
stack layout such code expects, `src/tl.c:1552-1578`). Initializers are
still TL's job (§2 step 3): crt1 never ran them, dyld always did. The
calls such a `start` makes to libc/dyld helpers are classified in §5 —
several are check-then-call function-pointer slots that must be left
NULL so the crt1 skips them.

---

## 3. Entry & internal init symbols (never imported by clang arm64 guests)

These exist only inside real dyld/libSystem. They appear in a guest image
only if something hand-links crt1/static libc or binds them explicitly.
Classification assumes TL's model: host process already ran real dyld +
libc init (x86_64), guest is interpreted in-process.

| Mach-O symbol | Where seen | Class | Rationale / TL action |
|---|---|---|---|
| `start`, `__start` | SDK `crt1.o` (x86_64 object); nostdlib guests define their own `_start`/`__start` | **must-emulate** (interpret) | If present as guest code, interpret it like any guest function; TL's stack layout (§2) is what it expects. Never substitute a host jump to `main`. Absent in all clang arm64 probes. |
| `main` via `LC_MAIN` | every probe (`entryoff` == `_main`) | — (entry) | Jump here *after* §2 steps 2–3. TL does the jump today, skips steps 2–3. |
| `___libc_init` (C `__libc_init`) | export in `libsystem_c.tbd`; called by dyld with the startup stack args | **must-stub-return-0** | Host libc is already initialized; calling the host function with guest `argv`/`envp` pointers would reinitialize/corrupt host libc state. TL performs the guest-visible subset itself (§7: `_environ`, `___progname`, `_NXArgc/_NXArgv`). |
| `__libc_initializer` (C `_libc_initializer`) | export in `libsystem_c.tbd`, dyld-invoked libSystem constructor | **must-stub-return-0** | Same reasoning; its work (libc globals, locale, stdio setup) either already happened host-side or is covered by §7 writes. |
| `___malloc_init`, `___malloc_late_init` (C `__malloc_init`, `__malloc_late_init`) | exports in `libsystem_malloc.tbd` | **must-stub-return-0** | Host malloc is live (host dyld ran it; TL itself uses it). Re-running init on an established allocator is at best a no-op, at worst heap corruption. Guest `malloc` calls bind to host `_malloc` directly (§7), which lazily initializes. |
| `__dyld_global_setup` | **not exported** (no `.tbd` hit); dyld3-internal | **must-emulate** (loader-side) / must-stub-return-0 as import | TL *is* the dyld here: global setup = TL's own load/fixup/init sequence (§2). If a guest somehow imports it, returning 0 is the only safe bind. |
| `__dyld_initializer` (C `_dyld_initializer`) | export in `libdyld.tbd` | **must-stub-return-0** | Dyld handshake entry point for system images; TL's loader already performed the equivalent work before entry. Never host-call: host dyld would re-enter startup on the host process. |
| `dyld_stub_binding_helper` (crt1) / `__stub_helper` section (guest) | SDK `crt1.o` private; defined in 10.15-style guests | **must-stub-return-0** (via binder, §4) | Guest-side helper code; interpreted if reached, but under TL's eager binding its entry slots are already patched, so it is unreachable. In a crt1-carrying guest, TL's eager binding likewise makes the helper dead code. |

## 4. Lazy-binding infrastructure

| Symbol / mechanism | Seen in | Class | Rationale |
|---|---|---|---|
| `dyld_stub_binder` | bind into `__DATA_CONST,__got` in pre-chained-fixups guests (10.15 probe); export in `libdyld.tbd`; **absent** in modern chained-fixups guests | **must-stub-return-0** in TL's eager model; **must-emulate** only under a future true-lazy design | TL resolves lazy binds eagerly at load (agent 06 §5), so `__stub_helper` is never taken and the binder value is never called. Current code already special-cases it to the return-0 stub (`src/tl.c:112`) — keep that, but note the stub-0 is safe *only because* eager binding guarantees unreachability; a reached binder returning 0 branches to address 0. **Never host-call** the native binder: it implements the x86_64 dyld helper protocol over a host mach_header. (On this host `dlsym` doesn't even export it — the `src/tl.c:112` special case exists because resolution otherwise falls to the generic stub.) If TL ever switches to true lazy binding, the binder must be a TL-side function that resolves `name` via TL's resolver and patches the `la_symbol_ptr` slot — must-emulate, implemented host-side, never a guest-callable trampoline. |
| `__la_symbol_ptr` initial values (pointing at `__stub_helper`+offset) | 10.15 probe | **must-emulate** (loader) | TL overwrites these eagerly with resolved host addresses (via its existing host-call path). Any slot TL fails to overwrite will execute the helper and fault — worth an explicit load-time assertion. |

## 5. crt1 `start` helper calls (only if a guest carries crt1 code)

From SDK `crt1.o` undefined symbols (x86_64 object; the arm64 equivalents
live inside dyld/libSystem, but hand-linked/static guests may contain
them). Several are **function-pointer slots checked for NULL before
calling** — for those, "stub" means leaving the *data slot* bound to 0,
not installing a callable stub.

| Symbol | Class | Rationale |
|---|---|---|
| `_mach_init_routine` (slot) | **must-stub-return-0** (bind slot = 0) | crt1 calls through it only if non-NULL to run mach_init. Guest mach ports are meaningless under TL; leaving it NULL makes crt1 skip, which is correct. |
| `__cthread_init_routine` (slot) | **must-stub-return-0** (bind slot = 0) | Same check-then-call pattern (cthread init). TL provides threads natively; guest cthread state is never consulted. |
| `___keymgr_dwarf2_register_sections` | **must-stub-return-0** | Registers eh_frame sections with keymgr for unwind. TL's interpreter unwinds itself; host unwind info is irrelevant to guest code. |
| `__dyld_func_lookup` (crt1 private) | **must-emulate** if crt1 present | crt1 uses it to fetch dyld functions by name into a buffer. TL would serve it from its own table (`___cxa_atexit` → TL handler, query APIs → §6 handlers). Absent in clang arm64 guests — only relevant for hand-linked crt1. |
| `_errno`/`__error`, `_exit`, `_atexit`, `_main` | errno/exit/atexit: **must-emulate** (agent 08 #1,#4,#29); `main` is guest code | Cross-references only; crt1's own calls beyond the above are ordinary libc. |

## 6. dyld query/registration API (`_dyld_*` / `__dyld_*`) and exit registration

The `__dyld_*` names below are the exports listed in `libdyld.tbd`
(arm64-macos/arm64e-macos targets). Guest code — especially ObjC/Swift
runtimes and C++ static initializers — may import the public
`_dyld_*` forms. None of these is safe to host-call: the host answers
about the *host* (x86_64 `tl` process) images, returning host mach
headers, host slide, and host paths that guest code will parse as if
they described its own arm64 image.

| Symbol(s) (Mach-O) | Class | TL action |
|---|---|---|
| `__dyld_get_image_header`, `__dyld_get_prog_image_header` | **must-emulate** | Return guest image base (host address of guest `__TEXT` start) for index 0 (`_dyld_get_image_header(0)` / prog header); NULL for index > 0 — TL loads exactly one guest image. |
| `__dyld_image_count` | **must-emulate** | Return 1. (Guest code must not enumerate host images.) |
| `__dyld_get_image_slide`, `__dyld_get_image_vmaddr_slide` | **must-emulate** | Return TL's slide (`load_base − preferred_base`) for the guest image. |
| `__dyld_get_image_name` | **must-emulate** | Return pointer to a TL-owned guest string holding the guest path as invoked. |
| `__dyld_get_image_uuid` | **must-emulate** | Copy the guest `LC_UUID` (16 bytes) into the caller's buffer. |
| `__dyld_image_containing_address`, `__dyld_get_image_header_containing_address` | **must-emulate** | Containment check against TL's guest region table; guest header or 0. Never validated against host mappings. |
| `__dyld_register_func_for_add_image`, `__dyld_register_func_for_remove_image` | **must-emulate** | Store the callbacks; fire add-image immediately for the guest image (runtimes depend on this to discover the main executable). Remove-image never fires (TL never unloads). Returning 0 without registering silently breaks ObjC/Swift image discovery. |
| `__dyld_register_for_image_loads` (and bulk variant) | **must-emulate** | Same registration discipline; fire the initial events for the guest image at registration time. |
| `__dyld_atfork_prepare`, `__dyld_atfork_parent`, `__dyld_atfork_child`, `__dyld_fork_child`, `__dyld_dlopen_atfork_prepare/parent/child` | **must-emulate** | Register into TL's own fork hooks with state reset. A stub-0 here silently drops atfork handlers (libc locks, dyld state) that guest `fork()` relies on. (TL's fork support itself is limited; these handlers must at minimum not be *lost*.) |
| `__dyld_objc_notify_register`, `__dyld_images_for_addresses`-style introspection | **must-emulate** (future ObjC) / stub-0 acceptable until ObjC support exists | No guest ObjC classes exist under TL today; returning 0/"none" is honest. Revisit with headless-ObjC work. |
| `__dyld_get_shared_cache_range`, `__dyld_shared_cache_contains_path`, `__dyld_get_shared_cache_uuid` | **must-emulate** (return "no cache") | Guest has no shared cache; host cache addresses returned natively would be dereferenced as guest pointers and fault or lie. Return 0/false. |
| `__dyld_find_unwind_sections`, `__dyld_find_pointer_hash_table_entry`, `__dyld_is_pseudodylib` and similar introspection | **must-stub-return-0** | Returning 0/false is semantically correct: TL registers no guest unwind sections and has no pointer hash table. |
| `_dyldVersionNumber`, `_dyldVersionString` (data) | **must-emulate** | Bind to TL-chosen constants, not the host's x86_64 dyld values. Cheap; avoids guest version-gating on a foreign runtime. |
| `_NSGetExecutablePath` | **must-emulate** | Write the guest path (as invoked) into the guest buffer, return 0 (or −1 with required size if too small). Host-call would write the host `tl` binary's path. |

### Exit/registration symbols initializers call

| Symbol | Class | Rationale |
|---|---|---|
| `___cxa_atexit` (C `__cxa_atexit`) | **must-emulate** | Called by every C++ global initializer (cpp probe: from `___cxx_global_var_init` with the guest destructor address). TL keeps its own LIFO list of `(destructor, arg, dso_handle)` triples in **one list shared with `_atexit`/`_on_exit`** (matching libc semantics), and runs it at guest exit. Host-calling it — today's behaviour via generic `dlsym`, `src/tl.c:110` — stores a guest code pointer in host libc's list; host `exit` would call it natively and crash. This bug is currently masked only because initializers never run (§1.3). |
| `__cxa_finalize` | **must-emulate** | Runs TL-list entries matching the given `__dso_handle` (all entries if NULL), in LIFO order, calling guest destructors with their stored arg. |
| `_atexit`, `_on_exit` | **must-emulate** | Same TL list (handlers take no arg for `atexit`; `on_exit` gets `(status, arg)`). Host `atexit` has the same guest-pointer problem as `__cxa_atexit`. |
| `__register_atfork_routine` / `_pthread_atfork` registration side | **must-emulate** | Record guest prepare/parent/child triples in TL's table; see atfork row above. (The pthread side itself is in agent 09's scope.) |
| `___cxa_guard_acquire`, `___cxa_guard_release`, `___cxa_guard_abort` (C++ function-local statics) | **must-emulate** (lightweight) | Operate on a 64-bit guard word in guest memory (zero-initialized in BSS). A tiny TL implementation over guest memory is trivial and avoids depending on host ABI/host blocking behaviour in the interpreter. (Host-call happens to work under identity mapping today, but is not robust if guest threads ever run out-of-process.) |

## 7. Startup data symbols (bound like functions, but they are storage)

Binding any of these to the host's variable gives guest code a pointer to
host-process storage with host content — wrong values, and writes would
corrupt host state. All are cheap TL-owned guest storage, initialized
before §2 step 3 so initializers can read them.

| Symbol | Class | TL action |
|---|---|---|
| `_environ` (`char**`) | **must-emulate** | Bind to a guest word holding the address of TL's guest `envp` array (already built on the guest stack, `src/tl.c:1570`). |
| `___progname` (C `__progname`, `char*`) | **must-emulate** | Guest word → guest string with `basename(argv[0])`. |
| `_NXArgc` (`int`), `_NXArgv` (`char**`) | **must-emulate** | Guest words mirroring guest `argc`/`argv`. |
| `__dyld_private` | **must-stub-return-0** (value 0) | Defined *in* old-style guests (10.15 probe, `__DATA,__data` slot), not imported. Real dyld stores dyld3 private state there for the stub-helper protocol. Under eager binding nothing reads it; leave TL's zeroed BSS/file value. Absent entirely in modern guests. |
| `___dso_handle` (C `__dso_handle`) | **must-emulate** (data) | Bind to a TL-owned, per-image unique nonzero guest word. Only ever compared for equality by `__cxa_finalize` and passed through by `___cxa_atexit`; the address content is never dereferenced. Binding the host's `&__dso_handle` would make guest `__cxa_finalize` matching compare against a host address — harmless only until it isn't. |
| `___stack_chk_guard` (data) / `___stack_chk_fail` | guard: **safe host-call**† · fail: **must-emulate** | The guard is read-and-compared against itself by guest code, so binding the host guard address works (content is a host secret either way). `__stack_chk_fail` must be TL's diagnostic abort with guest PC, not host `__stack_chk_fail` (which would kill the host process with no guest context — acceptable last resort, wrong primary behaviour). Adjacent to startup; included because hardened guests touch it from the first functions. |

## 8. Safe host-calls reachable from startup/initializers

Very few startup-adjacent symbols qualify. These are the ones TL may bind
natively (existing marshaling, agent 08 tiers apply):

| Symbol(s) | Class | Caveat |
|---|---|---|
| `_malloc`, `_calloc`, `_realloc`, `_free` | **safe host-call**† | Only valid as a set under TL's shared-heap identity model (agent 08 #10–13): host allocator, guest pointers are host pointers into TL's reservation. This is also *why* `___malloc_init` is stub-0 (§3): the host allocator is already initialized. If TL ever gives the guest its own arena, this whole row flips to must-emulate. |
| `_pthread_once` (+ `_pthread_mutex_lock/unlock` used by initializers) | **safe host-call**† | Control structures live in guest (identity-mapped) memory. Wrapper must still validate the pointer range before the host call (agent 08 §2). |
| `_getenv` | **safe host-call**† (wrapper) | Host returns a host pointer into `environ`; pass through only under identity mapping, else copy to guest memory (agent 08 #28). |
| `_printf` family, `_puts`, `_write` … | **safe host-call** (wrapper) | Already-working TL paths (agent 08 #5, #20–24); listed because initializers commonly log. |

† = safe only while guest VA == host VA for the region involved (TL's
current in-process model). The check is agent 08 §2's, applied per call.

## 9. TL loader checklist (derived from the tables)

1. After fixups, before jumping to `LC_MAIN`: run §2 step 3 — walk
   `__init_offsets` (uint32 offsets from image base) if present, else
   `__mod_init_func` (rebased pointers), in section order, each as an
   interpreted guest call with `x0=argc, x1=argv, x2=envp, x3=apple`,
   `lr` = a dedicated initializer sentinel distinct from the main-run
   sentinel. Return values ignored. (Today: skipped — §1.3.)
2. Before step 1, write the §7 guest globals from data TL already built
   (`_environ`, `___progname`, `_NXArgc`, `_NXArgv`, `__dso_handle`
   sentinel, `_dyldVersion*` constants).
3. Add resolver overrides so the following never reach generic `dlsym`:
   `___cxa_atexit`, `__cxa_finalize`, `_atexit`, `_on_exit`,
   `__register_atfork_routine`, `___cxa_guard_*` (must-emulate, §6);
   `dyld_stub_binder` → return-0 stub (already at `src/tl.c:112`);
   `___libc_init`, `__libc_initializer`, `___malloc_init`,
   `___malloc_late_init`, `__dyld_initializer` → return-0 stub if ever
   imported (§3); `_dyld_*`/`__dyld_*` query functions → §6 handlers.
   Log each override under TL_TRACE_IMPORTS=1 like other imports.
4. crt1 slots `_mach_init_routine`, `__cthread_init_routine`: bind the
   *slots* to 0 (§5) — a load-time check, not a callable stub.
5. At guest exit (return from `main` at the `lr=0` sentinel, or guest
   `exit`): drain the TL atexit/`__cxa_finalize` list LIFO, invoking
   guest destructors with their stored args, *before* exiting the host
   process with the guest status.
6. Assert no `__la_symbol_ptr` slot retains a `__stub_helper` initial
   value after eager binding (10.15-style guests), and fix the
   empty-name unresolved import seen for that probe (§1.3).

## 10. Verification

Observed on this machine (clang 17.0.0, SDK macOS 15.x):

- Modern probes: `nm -m` shows no `start`/`__start`/`dyld_stub_binder`/
  `__dyld_private`; `LC_MAIN.entryoff` equals `_main` in both (1372 =
  0x55c; 1524 = 0x5f4); `__init_offsets` contents match the constructor
  and `__GLOBAL__sub_I_` addresses from `otool -tv`;
  `otool -dyld_info` binds only `_printf` (+ `___cxa_atexit` for cpp)
  into `__got`.
- 10.15-target probe: `dyld_stub_binder` bind in `__got`, `__stub_helper`
  and `__la_symbol_ptr` present, `__mod_init_func` pointer at
  `0x100004008`, `__dyld_private` defined at `0x100008010`,
  `LC_MAIN.entryoff` 1564 = `_main` 0x61c.
- SDK `crt1.o`: `file` reports x86_64; `nm -m` lists `start`, `__start`,
  `dyld_stub_binding_helper`, `__dyld_func_lookup` and the §5 undefineds.
  `.tbd` greps: `___libc_init`, `__libc_initializer`
  (`libsystem_c.tbd`); `___malloc_init`, `___malloc_late_init`
  (`libsystem_malloc.tbd`); `dyld_stub_binder` + `__dyld_*` family
  (`libdyld.tbd`, arm64 targets); no `__dyld_global_setup` anywhere.
- TL today: `tl-run hello` → `hi 42` (constructor skipped, expect 43
  once §9.1 lands); `tl-run cpp` → `main` only, with `___cxa_atexit`
  resolved to a host address; `tl-run probe10.15` → exit 139 with an
  empty-name unresolved import.

Acceptance for the implementer of §9:

1. Modern hello prints `hi 43`; cpp prints ctor lines *before* `main`,
   in `__init_offsets` order.
2. A C++ global's destructor (registered via `___cxa_atexit` during
   initialization) runs at guest exit, and TL_TRACE_IMPORTS=1 shows
   `___cxa_atexit` handled by TL, not resolved to a host address.
3. A guest importing `___malloc_init`/`___libc_init` (synthetic) loads
   and runs; host process heap/libc state is undamaged afterwards.
4. `_dyld_get_image_header(0)` from guest returns the guest `__TEXT`
   base; `_dyld_image_count()` returns 1; `_NSGetExecutablePath`-style
   queries (§6/§7 neighbours) return guest values.
5. Old-style (10.15) probe runs to completion with constructors in
   `__mod_init_func` order and no `__stub_helper` slot left live.
