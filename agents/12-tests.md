# 12 — Test cases: arm64 guest programs for `tl-run` on x86_64

Agent 12 deliverable: four self-contained sample programs under
`TranslationLayer/tests-src/` plus the exact expected `tl-run` output for
each, so the runner built by the other agents can be verified on an
x86_64 host. Everything here is deterministic: no pointer values, no
`printf` formatting (the guests hand-roll decimal conversion), no time,
randomness, environment, stdin, files, floats, or threads.

| File | What it proves | Exit on pass |
|---|---|---|
| `tests-src/hello.c` | Entry, `write`, exit 0 | 0 |
| `tests-src/fib.c` | 64-bit integer add/loop/immediates, exit-code propagation | 0 (`fib: PASS`) |
| `tests-src/args.c` | `argc`/`argv` plumbing through entry (`main` or `_start`) | 0 |
| `tests-src/malloc_test.c` | `malloc`/`calloc`/`realloc`/`free`/`free(NULL)` shim | 0 (`malloc_test: PASS`) |

## Assumed `tl-run` contract (observable behaviour only)

These tests pin down the following; how `tl-run` implements it
(full dyld/crt1 emulation vs. shortcutting straight to `main`, JIT vs.
interpretation) is its own choice.

- **R1 CLI / argv:** `tl-run <guest> [args...]`. Guest `argv[0]` is the
  guest path token **verbatim as typed after `tl-run`** (not canonicalised,
  not replaced by `tl-run`'s own path). If the real CLI needs flags or a
  `--` separator, keep the guest token in the same position.
- **R2 Entry:** libSystem binaries (Mach-O `LC_MAIN`, normally reached via
  crt1) must arrive at `main(argc, argv)` intact. `-nostdlib -static`
  binaries carry an `LC_UNIXTHREAD` register state whose `pc` is `_start`;
  `tl-run` must honour that entry point too.
- **R3 Stack layout (nostdlib):** at `_start`, `sp` points to
  `argc` (8-byte long), then `argv[0]…argv[argc-1]`, then NULL — the
  dyld/macOS layout. Each `argv[i]` is a NUL-terminated string.
- **R4 Output/exit:** guest fd 1 writes go byte-for-byte to `tl-run`'s
  stdout; the guest exit status (return from `main`, `exit(n)`, or raw
  syscall exit) becomes `tl-run`'s exit status. `tl-run` itself must put
  nothing on stdout (diagnostics, if any, to stderr — but see pass
  criteria: stderr must be empty in these tests).
- **R5 Syscalls (nostdlib guests):** raw macOS arm64 syscalls —
  `svc #0x80`, syscall number in `x16`: `exit` = `0x2000001`,
  `write` = `0x2000004` (args in `x0…x2`, result in `x0`). The guests
  loop over short writes, so partial-write handling is exercised anyway.
- **R6 libSystem shim surface:** with the build flags below,
  `hello`/`fib`/`args` import exactly `_write`, and `malloc_test` imports
  exactly `_write _malloc _calloc _free _realloc` (verify with `nm -u`).

## Cross-compile (verified with Apple clang on x86_64)

From the workspace root. `-fno-builtin` stops clang replacing `calloc`
with `malloc`+`memset` (or synthesising `memcpy`/`memset` imports) and
`-fno-stack-protector` stops `__stack_chk_guard`/`__stack_chk_fail`
imports — both keep the import surface at R6. For `-nostdlib`, the Mach-O
symbol for C `_start` is `__start`, hence `-Wl,-e,__start`, and `-static`
makes ld64 emit a static executable (`LC_UNIXTHREAD`) instead of demanding
libSystem; `-DTL_NOSTDLIB` switches the sources to `_start` + raw syscalls.

```sh
mkdir -p TranslationLayer/build/arm64 TranslationLayer/build/arm64-nostdlib
SDK=$(xcrun --sdk macosx --show-sdk-path)

# With libSystem (all four tests). Example for one file:
clang -target arm64-apple-macosx -isysroot "$SDK" -Wall -Wextra -std=gnu11 -O2 \
  -fno-builtin -fno-stack-protector \
  -o TranslationLayer/build/arm64/hello TranslationLayer/tests-src/hello.c
# ...and likewise fib, args, malloc_test:
for t in hello fib args malloc_test; do
  clang -target arm64-apple-macosx -isysroot "$SDK" -Wall -Wextra -std=gnu11 -O2 \
    -fno-builtin -fno-stack-protector \
    -o "TranslationLayer/build/arm64/$t" "TranslationLayer/tests-src/$t.c"
done

# -nostdlib, no libc/Darwin runtime (hello, fib, args only). Example:
clang -target arm64-apple-macosx -nostdlib -static -DTL_NOSTDLIB \
  -fno-builtin -fno-stack-protector -Wall -Wextra -std=gnu11 -O2 \
  -Wl,-e,__start \
  -o TranslationLayer/build/arm64-nostdlib/hello TranslationLayer/tests-src/hello.c
for t in hello fib args; do
  clang -target arm64-apple-macosx -nostdlib -static -DTL_NOSTDLIB \
    -fno-builtin -fno-stack-protector -Wall -Wextra -std=gnu11 -O2 \
    -Wl,-e,__start \
    -o "TranslationLayer/build/arm64-nostdlib/$t" "TranslationLayer/tests-src/$t.c"
done
```

Prerequisite check (all seven binaries):

```console
$ file TranslationLayer/build/arm64/* TranslationLayer/build/arm64-nostdlib/*
... Mach-O 64-bit executable arm64
```

`malloc_test.c` under `-nostdlib`/`-DTL_NOSTDLIB` must fail to compile
with its `#error` ("requires libSystem") — that is expected, TC-10.

## How to run

Run from `TranslationLayer/` so `argv[0]` tokens are short and fixed
(`tl-run` on `PATH`, or substitute its path without changing the guest
token). Run each invocation as a fresh process, capture stdout and stderr
separately (suggested timeout 5 s per case), and diff byte-for-byte.

`hello`, `fib`, and `args` cases run **twice** — once per build flavour —
and must produce identical stdout/exit (for `args`, only the `argv[0]`
path differs, as noted per case). `malloc_test` runs libSystem-only.

```sh
cd TranslationLayer
tl-run build/arm64/hello >out.txt 2>err.txt; echo "exit=$?"   # expect 0
diff -u - out.txt <<'EOF'
Hello from arm64!
EOF
test ! -s err.txt && echo "stderr empty: OK"
```

## Test cases

### TC-01/TC-02 — `hello` (libSystem / nostdlib)

```sh
tl-run build/arm64/hello
tl-run build/arm64-nostdlib/hello
```

Expected stdout (both), exit `0`, stderr empty:

```text
Hello from arm64!
```

### TC-03/TC-04 — `fib` (libSystem / nostdlib)

```sh
tl-run build/arm64/fib
tl-run build/arm64-nostdlib/fib
```

Expected stdout (both), exit `0`, stderr empty. `fib(60)` exceeds 32 bits,
so 32-bit truncation of adds/immediates fails here even if `fib(20)` passes:

```text
fib(0)=0
fib(1)=1
fib(2)=1
fib(3)=2
fib(4)=3
fib(5)=5
fib(6)=8
fib(7)=13
fib(8)=21
fib(9)=34
fib(10)=55
fib(11)=89
fib(12)=144
fib(13)=233
fib(14)=377
fib(15)=610
fib(16)=987
fib(17)=1597
fib(18)=2584
fib(19)=4181
fib(20)=6765
fib(30)=832040
fib(60)=1548008755920
fib: PASS
```

On failure the guest prints the same lines it computed, then
`fib: FAIL` and exits `1` — the first differing line is the first wrong `n`.

### TC-05 — `args`, no extra arguments

```sh
tl-run build/arm64/args
```

Expected stdout, exit `0`, stderr empty (nostdlib flavour: substitute
`build/arm64-nostdlib/args` in the invocation **and** in the `argv[0]` line):

```text
argc=1
argv[0]=build/arm64/args
```

### TC-06 — `args hello world`

```sh
tl-run build/arm64/args hello world
```

Expected stdout, exit `0`, stderr empty:

```text
argc=3
argv[0]=build/arm64/args
argv[1]=hello
argv[2]=world
```

### TC-07 — `args` with empty and space-containing arguments

```sh
tl-run build/arm64/args "" "a b" " x"
```

Expected stdout, exit `0`, stderr empty (note `argv[3]` keeps its leading
space). Proves argv strings are copied verbatim, not re-split:

```text
argc=4
argv[0]=build/arm64/args
argv[1]=
argv[2]=a b
argv[3]= x
```

### TC-08 — `args` with many arguments

```sh
tl-run build/arm64/args a b c d e f g h i j
```

Expected stdout, exit `0`, stderr empty:

```text
argc=11
argv[0]=build/arm64/args
argv[1]=a
argv[2]=b
argv[3]=c
argv[4]=d
argv[5]=e
argv[6]=f
argv[7]=g
argv[8]=h
argv[9]=i
argv[10]=j
```

### TC-09 — `malloc_test` (libSystem only)

```sh
tl-run build/arm64/malloc_test
```

Expected stdout, exit `0`, stderr empty. No addresses are printed (ASLR /
heap base must not leak into the output). `realloc` may keep or move the
block; `after_free_alloc` only requires a usable allocation afterwards:

```text
malloc_nonnull=1
malloc_align16=1
malloc_write_read=1
calloc_nonnull=1
calloc_zero=1
calloc_distinct=1
realloc_nonnull=1
realloc_preserve=1
after_free_alloc=1
free_null_survived=1
malloc_test: PASS
```

On failure the guest stops at the first failed check (`<check>=0`), prints
`malloc_test: FAIL`, and exits `1`.

### TC-10 — `malloc_test` nostdlib build must be rejected (build-only)

```sh
clang -target arm64-apple-macosx -nostdlib -static -DTL_NOSTDLIB \
  -Wl,-e,__start -o build/arm64-nostdlib/malloc_test tests-src/malloc_test.c
# expect: compile error from the #error in malloc_test.c, no binary produced
```

## Pass criteria (all cases)

1. Stdout byte-identical to the expected block, including the final newline.
2. Exit status exactly as stated (`0` for every run case above).
3. Stderr empty (run with `tl-run` debug/logging off).
4. Both build flavours pass where applicable (TC-01…TC-08).

## Reading a failure

- `hello` passes libSystem but not nostdlib → `LC_UNIXTHREAD` entry or
  `svc #0x80`/`x16` syscall handling (R2/R5).
- `fib(n)` first wrong at some `n` → 64-bit add/immediate bug; only
  `fib(60)` wrong → 32-bit truncation.
- `args`: wrong `argc`, shifted/missing entries, or wrong `argv[0]` →
  entry stack layout or `main` forwarding (R1/R3).
- `malloc_test`: the `=0` line names the broken shim entry point (R6).
- Extra/missing lines or a banner on stdout → `tl-run` output discipline (R4).

## Explicitly not covered (by design)

`printf` family, floating point/SIMD, envp/aux vectors, stdin, file I/O,
threads, signals, dlfcn, `malloc(0)` semantics, huge/overflowing
allocations, and double-free — all either non-deterministic across
allocators or outside these guests' deliberately minimal surface.
