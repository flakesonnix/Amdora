# 04 — arm64 crt1 start: LC_MAIN entry, `start`/`__start`, stack & registers

Agent 04/50. Scope: how an arm64 Mach-O executable gets from kernel/dyld to
`main`, what the entry instructions actually are, and exactly what our
loader (`src/tl.c:run_mode`) must therefore provide in registers/stack.

Method (host: Intel x86_64, Apple clang 17.0.0, SDK 15.5):

```sh
clang -target arm64-apple-macosx13.0 -o /tmp/tl04/hello hello.c   # printf+return 7
otool -hl/-tv/-Iv, nm, objdump --macho -d   # hello, /tmp/MiniApp.app/Contents/MacOS/MiniApp
./tl-run /tmp/tl04/hello a b                # -> "hi arm64 3 ..." , exit 7
```

Sources for the parts that are *not* in the guest binary (dyld, libdyld
start-glue, crt1): Apple OSS `dyld/dyldStartup.s`, `dyld/dyldMain.cpp`,
`dyld/src/start_glue.s`, `Csu/start.s`, `Csu/crt.c` (URLs at the end).

---

## 1. Headline: modern arm64 `LC_MAIN` contains no crt1 at all

`LC_MAIN.entryoff` points **straight at `_main`** in every binary inspected
(fresh clang-17 build, `testdata/*.arm64`, and MiniApp):

| binary | `LC_MAIN entryoff` | `__TEXT` vmaddr | symbol at entryoff | `stacksize` |
|---|---|---|---|---|
| built hello | 1120 = `0x460` | `0x100000000` | `_main` @ `0x100000460` | 0 |
| `testdata/hello.arm64` | 1120 = `0x460` | `0x100000000` | `_main` @ `0x100000460` | 0 |
| `/tmp/MiniApp.app/.../MiniApp` | 2024 = `0x7e8` | `0x100000000` | `_main` @ `0x1000007e8` | 0 |

Corroborating facts:

- `nm hello` shows only `T _main` (+ `U _printf`, `__mh_execute_header`) in
  `__TEXT,__text` (size `0x80`); there is no `start`/`__start` in the guest.
- `clang -v` link line for arm64: `ld … hello.o -lSystem …/libclang_rt.osx.a`
  — **no `crt1.o` is linked**. (The SDK's `usr/lib/crt1*.o` on this Intel
  machine are x86_64 objects and are for the legacy `LC_UNIXTHREAD` path, §4.)
- dyld release history says the same thing in so many words: dyld-202
  *"Get rid of crt1.o and jump straight into main() from dyld"*.
- Both binaries carry `LC_LOAD_DYLINKER /usr/lib/dyld` and
  `LC_LOAD_DYLIB /usr/lib/libSystem.B.dylib`; MiniApp additionally loads
  Cocoa/AppKit/CoreFoundation/libobjc. All of that loading/binding/init is
  dyld's job (§3), not crt1's.

⇒ For an `LC_MAIN` guest there is **no guest `__start` to execute**. The
"crt1 work" (parse kernel stack → argc/argv/envp/apple, run initializers,
set up ProgramVars, arrange return-to-`exit`) is done by dyld before the
jump, and the guest entry is an ordinary AAPCS64 function (`main`).

## 2. Disassembly of the LC_MAIN entry (built hello = `_main`)

```asm
_main:                                      ; 0x100000460
  sub  sp, sp, #0x40
  stp  x29, x30, [sp, #0x30]                ; save fp/lr (lr = return-to-exit glue)
  add  x29, sp, #0x30
  stur wzr, [x29, #-0x4]
  stur w0,  [x29, #-0x8]                    ; argc  <- x0  (REGISTER, not [sp])
  stur x1,  [x29, #-0x10]                   ; argv  <- x1  (REGISTER)
  ...
  ldr  x10, [sp, #0x18]                     ; argc (saved)
  ldr  x8,  [sp, #0x10]                     ; argv[0]
  mov  x9, sp                               ; varargs area at sp...
  str  x10, [x9]                            ; ...%d
  str  x8,  [x9, #8]                        ; ...%s
  adrp x0, "hi arm64 %d %s\n"               ; 0x1000004ec
  bl   0x1000004e0                          ; __stubs -> __got -> _printf (host in tl)
  mov  w0, #7                               ; main's return value
  ldp  x29, x30, [sp, #0x30]
  add  sp, sp, #0x40
  ret                                       ; ret via x30 (see §3.3)
```

Two ABI facts are visible in the first five instructions and must hold at
entry: **argc arrives in `x0/w0`, argv in `x1`** (this `-O0` main never
reads `[sp]`), and the prologue immediately allocates its frame *below*
the entry `sp` regardless of what is at `[sp]`.

MiniApp's `_main` @ `0x1000007e8` shows the other half of the contract —
dyld/libc/libobjc initialisation is already complete before entry, and the
entry never touches `x0..x3`:

```asm
_main:
  stp  x22, x21, [sp, #-0x30]!
  stp  x20, x19, [sp, #0x10]
  stp  x29, x30, [sp, #0x20]
  add  x29, sp, #0x20
  bl   _objc_autoreleasePoolPush            ; __stubs @0x100000920 -> __got
  ... objc_alloc / _objc_msgSend$...        ; __objc_stubs / classrefs
  mov  w0, #0
  ldp  x29, x30, [sp, #0x20] ...
  ret
```

## 3. How real dyld reaches `main` (kernel → `__dyld_start` → entry)

### 3.1 Kernel stack handed to dyld

For a dynamic executable the kernel maps the main image + dyld, sets
`pc = __dyld_start`, `sp` = (diagram from `dyldStartup.s`, LP64):

```
                 STRING AREA (bytes of argv/env/apple strings)
sp+0x00  mh      address of main executable's mach_header
sp+0x08  argc    (int, but stored in an 8-byte slot)
sp+0x10  argv[0] … argv[argc-1], NULL
         envp[0] … envp[n-1],   NULL
         apple[0] … apple[m-1], NULL     ("apple" params, e.g. exec path)
```

Current arm64 `__dyld_start` (dyld4) is only:

```asm
__dyld_start:
  mov x0, sp            ; KernelArgs* = pointer to above layout
  and sp, x0, #~15      ; 16-byte align
  mov fp, #0            ; terminating frame
  mov lr, #0
  b   start             ; dyld::start(KernelArgs*)  (C++)
```

Classic (dyld3-era) arm64 `__dyld_start` did the equivalent parsing in asm
(`mov x28,sp; and sp,x28,#~15; stp xzr,xzr,[sp,#-16]!; mov fp,sp;
sub sp,sp,#16; ldr x0,[x28]; ldr x1,[x28,#8]; add x2,x28,#16; … bl
dyldbootstrap::start(…,&startGlue)`), and — crucially — its post-call
`Lnew:` tail is the canonical LC_MAIN register transfer (§3.3). dyld4 moved
that tail into C++ (`appMain(argc, argv, envp, apple)`), same values.

### 3.2 dyld work done before the jump (loader must substitute all of it)

`dyld::start` → `prepare`/`_main`, in order:

1. Rebase dyld itself; `mach_init()`; `__guard_setup(apple)` (stack-canary
   seed is taken from the apple array).
2. Load all dependents of the main executable; apply rebases/binds
   (chained fixups / bind streams) so `__stubs`→`__got`→import works.
3. Fill ProgramVars in libdyld: `mh`, `NXArgc`, `NXArgv`, `environ`,
   `__progname` (basename of argv[0]).
4. Run initializers for all images: `__mod_init_func` sections, C++
   constructors, ObjC `+load`, libSystem's own init. (Pre-LC_MAIN crt1 did
   this via `__dyld_make_delayed_module_initializer_calls`, §4 — modern
   dyld does it before `main`.)
5. Resolve the entry: `getEntry(entryOffset, usesCRT)` —
   `LC_MAIN` ⇒ `entry = mh + entryOffset`, `usesCRT=false`;
   else `LC_UNIXTHREAD` ⇒ thread-state `pc`, `usesCRT=true`.

### 3.3 LC_MAIN register transfer (the contract `main` sees)

Classic dyld3 asm tail (`Lnew:`), identical values to dyld4's C++ call:

```asm
Lnew: mov lr, x1                    ; startGlue (see below)
      ldr x0, [x28, #8]             ; x0 = argc
      add x1, x28, #16              ; x1 = &argv[0]
      add x2, x1, x0, lsl #3
      add x2, x2, #8                ; x2 = &envp[0]   (= argv + (argc+1)*8)
      mov x3, x2
Lapple: ldr x4, [x3], #8
        cmp x4, #0
      b.ne Lapple                   ; x3 = &apple[0] (first slot past env NULL)
#if __arm64e__
      braaz x16                     ; entry in x16 (authenticated)
#else
      br    x16
#endif
```

Note what is **not** done: `sp` is *not* reset to point at `argc`. It stays
on dyld's aligned stack (kernel-args block is above it). So a conforming
LC_MAIN `main` must take argc/argv from `x0/x1` — exactly as §2 shows.
(`x28` still holds the original kernel `sp` in dyld3, but x28 is
callee-saved and is clobbered by normal calls; guest code must not rely
on it, and on arm64e the entry jump is `braaz`.)

**Return path.** `lr` is set to the libdyld start-glue `startGlueToCallExit`
(dyld3) — arm64 `start_glue.s`:

```asm
_start:                             ; in libdyld.dylib, private_extern
  nop                               ; backtraces shouldn't end in "start"
Lstart:
  bl  _exit                         ; x0 already holds main's return value
  brk #3
```

dyld4 instead literally calls, in C++:
`int result = appMain(argc, argv, envp, apple); … exit(result);`
(i.e. `exit`, running atexit handlers, vs the older `_exit` glue — for tl
both collapse to "host exit with `w0`"). Either way: **`ret` from `main`
never returns to guest code; it exits the process with `w0`.**

## 4. crt1 `start` / `__start` — the legacy LC_UNIXTHREAD path

This is the path the task name refers to; it is *not* used by the binaries
in §1, but our loader still meets it in `-nostdlib` guests
(`testdata/*.nostdlib.arm64`: `LC_UNIXTHREAD`, `pc=0x100000338`=`__start`).

### 4.1 Entry conditions

No `LC_MAIN` ⇒ dyld takes the `LC_UNIXTHREAD` thread-state `pc` (the crt1
`start`), restores `sp` to the kernel stack **minus the `mh` word**
(classic asm: `add sp, x28, #8`), so crt1 sees `[sp]=argc`, and jumps
(`br x16`). Registers other than `sp/pc` are unspecified; `fp/lr` still
form dyld's zero terminating frame.

### 4.2 arm64 crt1.o `start:` (Csu `start.s`, __arm64__ — verbatim logic)

```asm
start:
  mov  x5, sp                  ; save initial sp (points at argc)
  ldr  x0, [x5]                ; argc            (8-byte slot)
  add  x1, x5, #8              ; argv = &argv[0]
  add  x4, x0, #1
  add  x2, x1, x4, lsl #3      ; envp = argv + (argc+1)*8
  and  sp, x5, #~15            ; align stack for C calls
  mov  x3, x2
L1: ldr x4, [x3], #8           ; scan envp for NULL terminator...
    cmp x4, #0
    b.ne L1                    ; ...x3 now = &apple[0]
  bl   _main                   ; main(x0=argc, x1=argv, x2=envp, x3=apple)
  b    _exit                   ; exit(result in x0)
```

Key points: crt1 `start` trusts **`[sp]=argc`** (stack ABI, opposite of
§3.3), derives everything else itself, aligns `sp` (the kernel `sp` may
be only 8-aligned), and does **not** set `fp/lr` (it inherits the
terminating frame; its `bl _main` sets `lr` normally). There is no
separate `__start` C function in the arm64 crt1 — unlike x86_64.

### 4.3 x86_64 crt1.o `start` → `__start` (for contrast; locally disassembled)

`/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/usr/lib/crt1.o`
(the `OLD_LIBSYSTEM_SUPPORT` generation, Csu `crt.c:_start`):

```asm
start:  push $0; mov rsp,rbp; and $-16,rsp
        mov 8(rbp),rdi        ; argc
        lea 16(rbp),rsi       ; argv
        ... rdx = envp ...
        call __start          ; __start(argc, argv, envp)
        hlt
__start:                     ; crt.c
        NXArgc=argc; NXArgv=argv; environ=envp; __progname=basename(argv[0])
        apple = envp; while(*apple) apple++; apple++
        if (mach_init_routine) mach_init_routine();
        if (_cthread_init_routine) _cthread_init_routine();
        __keymgr_dwarf2_register_sections();
        _dyld_func_lookup("__dyld_make_delayed_module_initializer_calls",&init); init();
        _dyld_func_lookup("__dyld_mod_term_funcs",&term); if(term) atexit(term);
        errno = 0;
        exit(main(argc, argv, envp, apple));
```

The subsequent `crt1.10.5.o` generation drops `__start` entirely —
`start` computes argc/argv/envp/apple itself and calls `_main` then
`_exit` directly (same shape as arm64 `start.s`). On modern systems all
of `__start`'s init list (mach_init, cthread init, initializers,
ProgramVars, `errno=0`) is performed by dyld/libSystem before `main`, so
neither arm64 nor current x86_64 guests contain it.

### 4.4 Local nostdlib exemplar (`testdata/hello.nostdlib.arm64`)

User `_start` (exported as `__start`, the `LC_UNIXTHREAD pc`) — a pure
stack-ABI consumer, confirming §4.2's input contract:

```asm
__start:                       ; 0x100000338, LC_UNIXTHREAD pc
  sub sp, sp, #0x20
  stp x29, x30, [sp, #0x10]
  add x29, sp, #0x10
  mov x8, sp                   ; NB: after sub, this reads the *saved* sp slot
                               ;     the compiler spilled (orig sp) …
  str x8, [sp, #8]
  ldr x8, [sp, #8]
  ldr x8, [x8]                 ; argc = [orig_sp]
  mov x0, x8
  ldr x8, [sp, #8]
  add x1, x8, #8               ; argv = orig_sp+8
  bl  _tl_main
  bl  _tl_exit                 ; -> svc #0x80, x16=0x2000001 (exit)
```

(≡ tests-src/hello.c `TL_NOSTDLIB`: `sp[0]`=argc, `sp+1`=argv.)

⚠️ Naming trap — three different symbols: crt1 **`start`** (guest,
LC_UNIXTHREAD), libdyld **`_start`** (start-glue, §3.3, never in guest),
and user **`_start`/`__start`** in nostdlib guests. Key loader behaviour
off the load command, never the symbol name.

## 5. Stack layouts the entry code expects (summary)

```
(a) kernel->dyld          (b) LC_UNIXTHREAD crt1 start      (c) LC_MAIN main (dyld3/4)
[sp+0]=mh                   [sp+0]=argc  <- sp               sp = dyld stack (aligned)
[sp+8]=argc                 [sp+8]=argv[0]…                  [sp] = dyld scratch/locals
      argv[],NULL                 argv[],NULL                argc/argv/envp/apple live
      envp[],NULL                 envp[],NULL                in x0..x3; the same arrays
      apple[],NULL                apple[],NULL               remain readable above sp
      strings                     strings                    via x1/x2/x3 pointers
```

- Alignment: AAPCS64 requires 16-byte `sp` at call boundaries. dyld
  aligns before `start`/before the `main` call; crt1 `start` aligns
  (`and sp,#~15`) before `bl _main`. Kernel `sp` itself may be 8-aligned.
- Size: `LC_MAIN.stacksize` is the requested main-thread stack size
  (0 = system default, as in all samples here). A loader should honour
  `max(default, stacksize)` rather than always using one fixed size.

## 6. What our loader must provide (`tl.c:run_mode` today, and gaps)

Current `run_mode` builds a 8 MiB guest stack (guard page below), copies
env/argv strings from the top down, lays out
`[argc][argv…,NULL][envp…,NULL][apple…,NULL]` 16-aligned at `sp0`, then
`memset(cpu,0); pc=entry; sp=sp0; x0=argc; x1=sp0+8;
x2=sp0+8+(argc+1)*8; x3=envp+(nenv+1)*8; x29=x30=0` (LR-sentinel:
`run_interp` stops when `pc==0`). Verified: hello prints `hi arm64 3 …`
and exits 7 through exactly this path.

Per-entry-type requirements:

### LC_MAIN (99% of real arm64 guests, incl. MiniApp)

| item | must provide | tl today |
|---|---|---|
| `pc` | `__TEXT.vmaddr + (entryoff − __TEXT.fileoff) + slide`. (Samples have `__TEXT.fileoff=0`, and `tl.c` uses `g_image_pref_base+entryoff` — equivalent there; prefer the fileoff-corrected form from `macho.h`.) | ✅ (modulo fileoff≠0 caveat) |
| `x0/w0` | `argc` | ✅ |
| `x1` | `&argv[0]` | ✅ |
| `x2` | `&envp[0] = x1 + (argc+1)*8` | ✅ |
| `x3` | `&apple[0]` = first slot past envp NULL. Real apple[] is non-empty (exec-path/launch keys, also dyld's canary source); tl gives an empty (single-NULL) list — acceptable for guests that don't read x3, unfaithful for those that do. | ⚠️ empty |
| `sp` | 16-aligned, writable, ≥ stacksize (0⇒default). Real dyld leaves `sp` on its own stack *below* the kernel-args block, **not** at `argc`. tl sets `sp=&argc` — non-conforming but harmless for conforming mains (frame goes below `sp`, arrays stay above), and it simultaneously satisfies LC_UNIXTHREAD guests. Keep this dual use; document it. | ✅ (dual-use) |
| `lr/x30` | return-to-exit glue: old libdyld `_start: bl _exit`, dyld4 `exit(result)`. tl's `0` sentinel + `pc==0` break is the equivalent interception, provided nothing dereferences LR. A synthetic unmapped glue PC intercepted as `exit(w0)` would be observable-identical and safer. | ✅ (sentinel) |
| `fp/x29` | pointer to a zero terminating frame `{0,0}` (dyld3: `stp xzr,xzr,[sp,#-16]!; mov fp,sp`). tl sets `x29=0`: fine unless guest unwinder walks `[fp]`. Cheap to fix: push a `{0,0}` pair below `sp0`. | ⚠️ 0 |
| `x4…x28, v0…, cpsr` | unspecified by dyld (dyld4: whatever its C++ call left; dyld3: `x28`=kernel sp). Zeroing (tl `memset`) is safe/deterministic; do not document any reliance. | ✅ zeroed |

### LC_UNIXTHREAD (crt1 `start` / nostdlib `__start`)

| item | must provide |
|---|---|
| `pc` | thread-state `pc` field (`tl.c` reads `state[32]` — ✅) |
| `sp` | `&argc` with the `mh` word **stripped** (kernel layout minus first slot); may be 8-aligned — crt1 aligns it itself. tl's `sp=sp0=&argc` ✅ (this is why the dual layout matters) |
| stack contents | `[argc][argv…,NULL][envp…,NULL][apple…,NULL]`, strings above the arrays, pointers guest-absolute ✅ |
| registers | none required by crt1 `start` (it derives x0–x3 from stack); tl also pre-sets x0–x3 — harmless ✅ |
| return | crt1 guests never return (`b _exit` / svc exit); a guest `ret` to `lr=0` sentinel ends the run ✅ |

### Before-the-jump work the loader (not the guest) must have done

Because §2's entry code assumes it all happened: map segments at the
slide, apply chained fixups + classic bind/rebase (so `__stubs`→`__got`
lands on host functions in tl), and apply final segment protections.
tl does this (`apply_chained`/`apply_bind_stream`, then `mprotect` to
`initprot`) ✅.

Real gaps worth closing, in expected-impact order:

1. **Guest initializers**: dyld runs `__mod_init_func`/C++ ctors/+load
   before `main`. Neither hello nor MiniApp has a `__mod_init_func`
   section, and tl currently never looks for one — a C++ guest's static
   constructors would silently not run. (Host libSystem/libobjc init is
   already done by the host process, which covers MiniApp's imports.)
2. **Terminating frame + glue LR** as above (replace `x29=x30=0` with a
   `{0,0}` frame at `x29` and a synthetic glue PC for `x30`).
3. **Non-empty apple[]**: at least the executable path string, so
   x3-reading guests and `__guard_setup`-style consumers see a real list.
4. **__stack_chk_guard**: if a guest references it, its GOT slot must
   resolve to a stable, writable, non-zero cell (dyld seeds it from
   apple[]); host `dlsym` alone may hand back a host-process address —
   decide explicitly rather than by accident.
5. **`LC_MAIN.stacksize`**: honour non-zero values when sizing the stack.
6. Minor: tl caps copied environment at 200 entries (`nenv<200`) — a guest
   launched with more env vars would see a truncated envp.

## 7. Bottom line for the loader

- `LC_MAIN`: jump to `entryoff` with **`x0=argc, x1=argv, x2=envp,
  x3=apple`, 16-aligned writable `sp`, `lr`=exit-glue, `fp`=zero frame**;
  everything else (all dyld/libc init) is loader/host responsibility.
  The stack array at `[sp]` is *not* part of this contract.
- `LC_UNIXTHREAD`/crt1: jump to thread-state `pc` with **`sp=&argc`** and
  the full kernel-derived arrays on the stack; crt1 derives the rest.
- tl's single setup (arrays at `sp0`, `sp=sp0`, x0–x3 set, `x29=x30=0`,
  zeroed rest) satisfies both contracts simultaneously — keep it, and
  close the §6 gaps (initializers, terminating frame/glue, apple).

---

### References (fetched/read during analysis)

- Local: `otool -hl/-tv/-Iv`, `nm`, `objdump --macho -d` on built hello,
  `/tmp/MiniApp.app/Contents/MacOS/MiniApp`, `testdata/*.arm64`,
  SDK `usr/lib/crt1.o` / `crt1.10.5.o` (x86_64).
- https://github.com/apple-oss-distributions/dyld/blob/main/dyld/dyldStartup.s
  (kernel stack diagram; current arm64 `__dyld_start`)
- https://github.com/apple-oss-distributions/dyld/blob/main/dyld/dyldMain.cpp
  (`appMain(argc,argv,envp,apple)` → `exit(result)`; `usesCRT` entry logic)
- https://github.com/apple-opensource/dyld/blob/master/src/start_glue.s
  (arm64: `nop; Lstart: bl _exit; brk #3`)
- Classic dyld3 arm64 `__dyld_start`/`Lnew:` listing (x28 kernel sp,
  x16 entry, `lr`=startGlue, x0–x3 derivation) — dyld-750-era `dyldStartup.s`.
- https://github.com/apple-oss-distributions/Csu/blob/master/start.s
  (arm64 crt1 `start:` quoted §4.2)
- https://github.com/apple-opensource/Csu/blob/master/crt.c
  (`_start`/`__start` init sequence quoted §4.3)
