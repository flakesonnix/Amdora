# 06 — dyld / crt1 stub table: symbol → behavior to reach `main`

| | |
|---|---|
| Agent | 06/50 — dyld stubs (apps) |
| Owns | The concrete, load-time classification + behavior of every symbol a Mach-O `crt1` (or crt1-less `LC_MAIN` entry) touches *before* guest `main` runs. Nothing post-`main` except the exit path `crt1` itself calls. |
| Inputs | Guest Mach-O symbol spellings (leading `_` included, §2); guest path as typed, `argc/argv/envp/apple`, the actually-applied `slide` (from `src/tl.c:1573`), the eager-bind fixup pass (`src/tl.c:1536`) |
| Output | Resolver rules (§2) + data table (§3) + function table (§4) + errno matrix (§5). Implementable as a static table consulted **before** `dlsym`. |

**Decision in one paragraph:** the loader intercepts the symbols in §3–§4
*before* resolving anything through the host (`src/tl.c:104` `resolve_symbol`
is `dlsym`-first today). Data symbols are bound to loader-owned cells, never
to a function stub; dyld queries are answered from loader state (1 guest
image), never by trampolining to the host's dyld (which would hand the guest
x86_64 host image headers); unknown strong symbols encountered *before*
`main` are a load-time fatal naming the symbol, not the current
generic `host_stub` returning 0 (`src/tl.c:92,112`). Every row states its
return value and whether it must set, must preserve, or must never touch
guest `errno`.

---

## 1. The two entry shapes this table must serve

Verified against a stock modern binary (`clang -target
arm64-apple-macosx13.0` with `printf`/`getenv`): `LC_MAIN` `entryoff` =
`0x460` = `_main` itself, undefined symbols are only `_printf`, `_getenv`.
**There is no crt1.o code in a modern arm64 executable** — dyld calls `main`
directly with `(argc, argv, envp, apple)` in `x0–x3`. The current loader
already does this half (`src/tl.c:1574` `g_entry_pref`, `x0..x3` at
`src/tl.c:1575`, stack block at `src/tl.c:1562`). So:

- **Shape A (modern, `LC_MAIN` → `main`):** no guest crt1 runs. The
  *loader* must do crt1's jobs before setting `pc`: initialize the §3 cells
  (`__progname`, `environ`, `NXArgc/NXArgv`, `__stack_chk_guard`),
  `*errno_cell = 0`, run `__mod_init_func` initializers (§6), then jump.
  §4 symbols are then hit by guest `main`/libSystem-init code, not crt1.
- **Shape B (crt1-linked: `LC_UNIXTHREAD`/`LC_THREAD` `start`, or an
  `LC_MAIN` pointing at a linked crt1 `__start` — pre-10.6 binaries and
  hand-linked crt1 fixtures):** guest crt1 code runs first. Its sequence
  (from the SDK `crt1.o`/`crt1.10.6.o` in
  `MacOSX.sdk/usr/lib/`, undefined symbols `_main`, `__dso_handle`,
  `__keymgr_dwarf2_register_sections`, `__cthread_init_routine`,
  `_atexit`, `_errno`, `_exit`, `_mach_init_routine`, `_environ`,
  `___progname`, defined `_NXArgc/_NXArgv/_environ/___progname`):

  1. store `argc→_NXArgc`, `argv→_NXArgv`, `envp→_environ`;
  2. `___progname = basename(argv[0])`, or `""` if `argv[0]` is NULL;
  3. walk `envp` to find the `apple` vector (4th arg to `main`);
  4. `if (*_mach_init_routine) (*_mach_init_routine)();`
     `if (*__cthread_init_routine) (*__cthread_init_routine)();`
  5. `__keymgr_dwarf2_register_sections(...)`; look up `__cxa_finalize`
     via `__dyld_func_lookup` and call it if found (no-op with an empty
     registry);
  6. `*__error() = 0;`
  7. `exit(main(argc, argv, envp, apple));`

  §3–§4 exist so each numbered step either works or is a safe no-op —
  step 4 dereferences a *cell* (data!), step 6 dereferences the pointer
  `__error()` returns, step 7 needs `exit`/`_exit` trampolines that
  actually terminate the host process with the guest's status.

## 2. Resolver rules (apply in this order, per symbol)

Symbol keys are Mach-O spellings with the leading `_` shown; the loader
strips exactly one leading `_` before lookup (`src/tl.c:106`), so the
table is keyed post-strip. `dlsym` cannot distinguish data from functions
(agents/06 §8) — classification comes from these tables only. Tell-tale:
guest `ldr got; ldr [got]` = data, guest `bl stub→ldr got` = function.

```
1. Image-defined symbol (incl. _main, and _NXArgc/_environ/___progname
   when crt1 is linked in)              -> guest address, table NOT consulted
2. §3 data table                        -> address of loader/host cell
3. §4 function table                    -> loader implementation
4. Host trampoline (dlsym libSystem)    -> only §4.4-listed / resolved libc
5. Unknown, weak import                 -> slot = 0 (address-taken idiom)
6. Unknown otherwise, before main       -> LOAD FATAL: name the symbol.
   (Replaces src/tl.c:112-115 generic host_stub. Returning 0 for an
   unknown pre-main symbol fakes success for -1/NULL-checked calls and
   sends function-pointer stubs to address 0.)
```

One correction to shorthand in circulation: **there are no public
`_dyld_*` data symbols.** The SDK `mach-o/dyld.h` exports only the
functions in §4.1; the only dyld-adjacent data are the guest's own
`__mh_execute_header` (image-defined, rule 1) and the §3 cells. Any
imported `_dyld_*` name is treated as a function (§4).

## 3. Data symbols — bind the GOT slot to a cell, never a stub

| Mach-O symbol | C type / size | GOT slot → | Initial value | If generic-stubbed (today's bug) |
|---|---|---|---|---|
| `___progname` | `char *`, 8, writable | Loader cell `g_progname` | `basename(argv[0])` (after last `/`), or `""` if `argc==0`/`argv[0]==NULL`. Shape B: crt1 overwrites with the same value. **Never alias the host's** — host `__progname` is `"tl"`/`"tl-run"`. | Guest reads a function address as `char*`; first `strcmp`/print segfaults or prints garbage. |
| `_environ` | `char **`, 8 | Loader cell `g_environ` | Guest `envp` array address (the stack array built at `src/tl.c:1557`). §4.4 `setenv` wrappers rebuild this cell after mutating host `environ`. | crt1 step 1 writes through a stub address / reads 0 → `getenv` in `main` sees nothing. |
| `_NXArgc` | `int`, 4 (cell 8-aligned) | Loader cell (shape A only; shape B crt1 defines it) | `= argc` | `main`-adjacent code reading `NXArgc` gets a code address as an int. |
| `_NXArgv` | `char **`, 8 | Loader cell (shape A only) | `= &argv[0]` (guest stack array, `src/tl.c:1576`) | Same, pointer variant. |
| `___stack_chk_guard` | `uintptr_t`, 8 | Loader cell, **one per process**, all threads/images | Random terminator canary: `arc4random_buf`, low byte forced `0x00`, value ≠ 0. Set **before the first guest instruction** (a stack-protected crt1/main prologue loads it immediately). Guest code does `*(uintptr_t*)___stack_chk_guard`. | 0 or a stub address: canary compares equal-to-itself so it limps, but any guest/libSystem-init write/check against a code address corrupts or reads text bytes as the canary. |
| `___dso_handle` | `void *`, 8 | Loader cell | Address of the guest `__mh_execute_header` (identifies this DSO to `__cxa_finalize`). | `__cxa_finalize` matching silently never fires. |
| `_mach_init_routine` | `void (*)(void)`, 8 — **function-pointer variable** | Loader cell | `0` (NULL). crt1 step 4 tests `*cell != NULL`; 0 = skip, correct because the host process's libSystem/mach is already initialized. | Binding a host *function* address: crt1 dereferences the cell, loads the function's first 8 instruction bytes as a pointer, and calls it. |
| `__cthread_init_routine` | `void (*)(void)`, 8 | Loader cell | `0` (skip, same reasoning; obsolete cthread init) | Same as above. |
| `___stdinp` / `___stdoutp` / `___stderrp` | `FILE **`, 8 each | **Host** cell (`dlsym` of stripped `__stdinp` etc.) — value is the host `FILE*` | Host values; guest `fprintf` wrappers already map host `FILE*` identity (agents/08 §3) | Guest dereferences 0/a stub at first stdio use. |
| `_optind` `_optarg` `_opterr` `_optopt` | `int`/`char*`/`int`/`int` | Loader cells | `optind=1, opterr=1, optarg=NULL, optopt=0` (host cells are the *translator's* getopt state — do not alias) | Post-`main` only; listed so a bind never resolves as a callable stub. |
| `_tzname` `___tzname`, `_daylight`, `_timezone`, `_altzone` | `char **` / `long` | Host cells | Host values; read-only in practice pre-`main` | Same class as stdio rows; bind host or 0-cell, never stub. |

Backing store for §4.3: one `int` errno cell per guest thread
(`guest_errno[tid]`, init 0). `___error` returns its address; host-call
errno is copied in/out at every trampoline boundary (agents/08 §3).

## 4. Function symbols — behavior, return, errno

Guest return value lands in `x0`; "preserve" = guest errno cell unchanged
on both success and failure; "set" = write the named errno into the guest
cell. `TL` = loader implementation called without a host call.

### 4.1 dyld image/query API (TL; never trampoline to host dyld)

Trampolining these to the host is the single worst failure available:
`_dyld_image_count()` on the host counts *host* images, and
`_dyld_get_image_header(0)` returns the host binary's x86_64 header, which
interpreted guest code then reads as an arm64 `mach_header`. Answer from
loader state: images = `[guest main executable]`, header =
slid guest base, slide = the applied slide.

| Symbol | Behavior → return (`x0`) | errno |
|---|---|---|
| `_dyld_image_count()` | `1` (guest exe only; host images are not guest images) | preserve |
| `_dyld_get_image_header(i)` | `i==0` → slid guest `mach_header*`; else `NULL` | preserve |
| `_dyld_get_image_vmaddr_slide(i)` | `i==0` → applied `slide` (`intptr_t`); else `0` | preserve |
| `_dyld_get_image_name(i)` | `i==0` → loader-owned copy of guest path as typed, in guest-readable memory for process lifetime (loader strdup, not a stack temp); else `NULL` | preserve |
| `_dyld_get_image_header_containing_address(addr)` | addr inside any guest segment → guest header; else `NULL` | preserve |
| `_dyld_image_containing_address(addr)` | same test → `1`/`0` | preserve |
| `_dyld_bind_fully_image_containing_address(addr)` | in-guest → `1` (TL binds eagerly, `src/tl.c:1536`); else `0` | preserve |
| `_dyld_register_func_for_add_image(cb)` | Append `cb` to loader list; invoke `cb(guest_header, slide)` **once before execution resumes** (queue to the interp boundary if mid-dispatch — header promises an immediate call per existing image). `cb==NULL`: ignore. Returns void. | preserve |
| `_dyld_register_func_for_remove_image(cb)` | Append; **never call** (image is never unmapped). Returns void. | preserve |
| `_dyld_present()` | `1` (always true) | preserve |
| `_dyld_launched_prebound()` | `0` | preserve |
| `_dyld_all_twolevel_modules_prebound()` | `0` (hint only; TL binds flat at load) | preserve |
| `_dyld_shared_cache_contains_path(p)` | `0` always (forces the filesystem/`dlopen` path, which the host resolves) | preserve |
| `__dyld_func_lookup(name, &out)` (accept 1- or 2-leading-underscore spellings; crt1's own `__dyld_func_lookup` shim targets this) | Look up TL's **guest import table first** (§2 rules 2–4), name with/without leading `_`: found → `*out` = guest stub or §3 cell address, return `0`; not found → `*out=NULL`, return `-1`. `out==NULL` → `-1`. crt1 uses this to fetch `__cxa_finalize` (step 5). | **set `ENOENT` on miss, `EINVAL` on NULL `out`; preserve on hit** |
| `_dyld_lookup_and_bind(name,&addr,&mod)` (+ `_with_hint`, `_fully`) | As above; found → `*addr`=guest stub/cell, `*mod=NULL`; miss → `*addr=NULL`. Void return — errno is the only signal. | **set `ENOENT` on miss**; preserve on hit |
| `_NSGetExecutablePath(buf,&size)` | Copies guest path + NUL iff `*size > len`: return `0`, `*size` unchanged; too small: return `-1`, `*size = len+1`. NULL `buf`/`&size` → `-1`. | preserve (size out-param is the signal) |
| `NSVersionOfRunTimeLibrary(n)` / `NSVersionOfLinkTimeLibrary(n)` | `-1` (documented "not loaded/linked" sentinel — *not* 0) | preserve |
| `_dyld_get_sdk_version(i)` / `_dyld_get_platform_version(i)` (private-header users only, if imported) | `i==0` → encoded `LC_BUILD_VERSION` sdk/platform of the guest, else `0` | preserve |

### 4.2 crt1 lifecycle (TL wrappers, not raw host trampolines)

| Symbol | Behavior → return | errno |
|---|---|---|
| `_atexit(cb)` | Append guest `cb` to the guest LIFO list, return `0`. The list is run by the `_exit`→`exit` wrapper below via the interpreter — **never** host `atexit(guest_addr)`. | preserve on success; on allocation failure return non-0, **set `ENOMEM`** |
| `__cxa_atexit(func,arg,dso)` | Append `(func,arg,dso)` triple, return `0`. | preserve on success; `ENOMEM` + non-0 on failure |
| `__cxa_finalize(dso)` | Run queued `__cxa_atexit` entries with matching `dso` (all if `dso==NULL`), guest-side via interpreter queue; empty queue (crt1 step 5) = no-op. Void. | preserve |
| `___keymgr_dwarf2_register_sections(...)` | No-op, void (EH registration is meaningless under the interpreter; explicit row keeps crt1 traces clean). | preserve |
| `exit(code)` (C `exit`) | Noreturn: run guest `atexit`/`__cxa_atexit` lists LIFO, `fflush(stdout)`, host `_exit(code & 0xff)`. | n/a |
| `_exit(code)` / `__exit(code)` / `_Exit(code)` | Noreturn: `fflush` host stdio, host `_exit(code & 0xff)`. (Mach-O `_exit` and its `__exit` alias are the same entry; crt1 step 7 lands here.) | n/a |
| `_abort` / `__abort` | Noreturn: flush, host `abort()` (SIGABRT). | n/a |
| `_tlv_atexit(term,obj)` | Store `(term,obj)` in loader list, void. `_tlv_bootstrap` jumped to = TLS never prepared: fatal diagnostic, noreturn. crt1 itself never calls either — listed so they don't fall through to `dlsym`. | preserve |

### 4.3 errno / stack-guard failure path

| Symbol | Behavior → return | errno |
|---|---|---|
| `___error` (alias `_errno`) | Return `&guest_errno[tid]`. Never writes `*cell` itself — crt1 step 6 writes `0` through it before `main`. | **never modifies `*cell`** |
| `___stack_chk_fail` | Noreturn: write `*** stack smashing detected ***` to host stderr, host `abort()`. Must never return (the frame is corrupt). | n/a |
| `___fortify_fail` / `__chk_fail` | Noreturn: diagnostic + host `abort()`. | n/a |

### 4.4 Pre-main libc probes — host trampoline (the exceptions)

These resolve via `dlsym` (agents/08 tiers) — they are *not* faked.
**Rule:** on failure the host `errno` is copied into the guest cell; on
success the guest cell is preserved. Two overrides, because the host
answer would lie to an arm64 guest:

| Symbol | Behavior | errno |
|---|---|---|
| `_getenv(name)` | Host trampoline; miss → `NULL`. Guest strings are host strings (in-process), pass-through OK. | **preserve on hit *and* miss** (POSIX `getenv` sets no errno) |
| `_setenv` / `_unsetenv` / `_putenv` | Host trampoline, then rebuild the §3 `g_environ` cell from host `environ` (pointers are host strings; guest-visible array lives in loader/guest memory) | failure `-1`: copy host errno (`EINVAL`/`ENOMEM`) |
| `_sysctlbyname(name,…)` | Wrapper over host `sysctlbyname`, overriding: `hw.machine`→`"arm64"`, `hw.optional.arm64`→`uint32 1`, `hw.cpu64bit_capable`→`1`. Unknown name → `-1`. crt1/libSystem probe *misses are expected and tolerated* — they must look like misses, not fake success. | `-1` → copy host errno (typically `ENOENT`) |
| `_sysctl(mib,…)` | Host trampoline except `CTL_HW/HW_MACHINE` → `"arm64"`. | `-1` → copy host errno |
| `_mach_task_self()` / `_mach_host_self()` | Host trampoline: same-process task/host ports are valid for guest kernel calls. Success `kern_return_t 0`. | mach codes are returns, not errno: preserve |
| `_getpid()` | Host trampoline (same process ⇒ same value), never fails. | preserve |
| `_malloc/_calloc/_realloc/_free`, `_strdup`, `_strcpy` | Host trampoline (crt1 variants dup `argv[0]` for `__progname`). `free(NULL)` no-op via host. | alloc failure `NULL` → copy host errno (typically `ENOMEM`); `strdup` NULL → `ENOMEM`; string ops preserve |
| `_isatty(fd)`, `_fcntl(fd,F_GETFL)` probes | Host trampoline. | `-1` → copy (`ENOTTY`/`EBADF`) |

### 4.5 binder + legacy — must not return fake success

| Symbol | Behavior → return | errno |
|---|---|---|
| `dyld_stub_binder` (stripped key; Mach-O spelling varies, `src/tl.c:112` matches post-strip) | **Never returns.** TL binds lazy symbols eagerly (`src/tl.c:1542`), so reaching the binder is a loader bug: diagnostic naming the image/symbol, host exit `126`. Replaces today's mapping to `host_stub` returning 0 (`src/tl.c:112`), which makes the guest jump to address 0. True lazy binding is future work (agents/06 §11). | set `ENOSYS` before exiting (for the diagnostic) |
| `_NSAddImage`, `_NSLinkModule`, `NSCreateObjectFileImageFromFile/Memory`, `NSDestroyObjectFileImage`, `NSLookupAndBindSymbol*`, `NSAddressOfSymbol` (deprecated NS* family) | `NULL`/`false` — "not available, use `dlopen`". crt1 never calls these. | **set `ENOSYS`** |
| any other unresolved `_dyld_*` (private probes) | `0`/`NULL` + one trace line. `0` is the correct "absent" answer for a probe. | **set `ENOSYS`** |
| any other unresolved strong symbol pre-`main` | §2 rule 6: load fatal. Symbols whose sentinel is `-1`/`NULL` must never be silently satisfied with `0`. | n/a (process ends) |

## 5. errno matrix (summary)

| Class | Must **preserve** guest errno | Must **set** guest errno on failure | Noreturn |
|---|---|---|---|
| Members | all §4.1 dyld queries, `_getenv` (hit+miss), `__error`, `atexit`/`__cxa_atexit` success, `_getpid`, mach-port getters, string ops | §4.4 host trampolines on `-1`/`NULL`, `__dyld_func_lookup`/`_dyld_lookup_and_bind` miss (`ENOENT`/`EINVAL`), `atexit` OOM (`ENOMEM`), unknown `_dyld_*` (`ENOSYS`), legacy `NS*` (`ENOSYS`) | `exit`, `_exit`/`__exit`, `abort`, `___stack_chk_fail`, `___fortify_fail`, `dyld_stub_binder` |

Initial state: main guest thread's cell starts `0` (matching crt1 step 6);
every host call copies host→guest on failure only, so a pre-existing
guest errno (e.g. set by guest code before a dyld query) survives the query.

## 6. Loader preconditions that are not symbols

The stub table is necessary but not sufficient; the loader must also, in
order, before setting guest `pc`: apply fixups (incl. §3 cells, which are
written through GOT slots during fixup — the cells themselves must exist
*before* the bind pass runs, `src/tl.c:1538`); zero guest `__bss`; run
`__mod_init_func` sections in order (real dyld runs initializers *before*
crt1/`main`; a crt1 that expects libSystem init done relies on this, not
on any §4 row); build the entry stack/register block (`src/tl.c:1552`,
`x30=0` sentinel, `sp` 16-aligned); initialize §3 cells + `*errno=0`;
only then set `pc` to `LC_MAIN` entry (shape A) or crt1 `start` (shape B).

## 7. Verification

1. **Classification unit check:** feed the resolver the SDK crt1 undefined
   list (`nm -u MacOSX.sdk/usr/lib/crt1.o`) and assert every name lands in
   §3/§4.2–4.3 or rule 1 — none reaches `dlsym` or `host_stub`.
2. **Shape A fixture (existing corpus):** build the stock guest
   *without* the Makefile's `-fno-stack-protector`
   (`clang -target arm64-apple-macosx13.0 -fstack-protector-strong`),
   `main` prints `argc`, `getenv("HOME")`, `__progname` via
   `getprogname()`, and a `0x42`-canary variable. Assert: reaches `main`,
   protector canary loaded from the §3 cell (no fault), output matches the
   native run. (`tests-src/fib.c` etc. pass `-fno-builtin
   -fno-stack-protector` today — that variant would not catch a broken guard.)
3. **Shape B fixture:** a guest linked with a crt1 `start` (crafted
   arm64 crt1 stub mirroring §1 steps 1–7, or a pre-10.6 binary if
   available). Assert: `NXArgc/NXArgv/environ` stored, `__progname` is the
   basename, `*_mach_init_routine`/`*__cthread_init_routine` cells are
   skipped (value 0, not called), `*__error()==0` on entry to `main`,
   `main`'s return reaches host `_exit` with the same status.
4. **dyld probe assertions** (guest `main` prints, compared to expected):
   `_dyld_image_count()==1`, `_dyld_get_image_header(0)==__mh_execute_header`,
   `_dyld_get_image_header(9)==NULL` **with errno unchanged (preset 42,
   still 42)**, `_dyld_get_image_vmaddr_slide(0)==slide`,
   `_dyld_get_image_name(0)==` path as typed,
   `__dyld_func_lookup("_missing",&p)==-1 && errno==ENOENT`,
   `_NSGetExecutablePath` short-buffer returns `-1` with `*size` grown,
   `sysctlbyname("hw.machine")=="arm64"`, unknown sysctl name → `-1/ENOENT`.
5. **Trace gate:** `TL_TRACE_IMPORTS=1 ./tl-run <fixture>` shows zero
   `unresolved import … -> stub returning 0` lines before the fixture's
   "reached main" marker; `dyld_stub_binder` appears only as the §4.5 fatal.
