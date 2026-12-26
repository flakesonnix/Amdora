# Amdora — Translation Layer (Apple Silicon → Intel)

Run **Apple Silicon (arm64) Mach-O CLI binaries on an Intel x86_64 Mac** — the inverse of Rosetta 2.

`tl` is a user-mode Mach-O loader + AArch64 interpreter written in Rust (std-only, no crates):

1. Parses thin/fat arm64 Mach-O (segments, sections, `LC_MAIN` / `LC_THREAD` entry).
2. Maps guest segments into a slid reservation (never clobbers the host image at `0x100000000`).
3. Applies **chained fixups** (`LC_DYLD_CHAINED_FIXUPS`, formats 1/2/6/9/12) and classic dyld bind/rebase streams, resolving imports against the host's x86_64 `libSystem` via `dlopen`/`dlsym`.
4. Interprets AArch64 (integer core, branches, load/store incl. pairs, DP-1/2/3, bitfield aliases, scalar FP single/double — `fadd/fsub/fmul/fdiv/fmax/fmin/fnmul`, `fabs/fneg/fsqrt`, `fcvt` precision, `scvtf/ucvtf/fcvtz*` conversions, `fcmp/fcsel`, `fmadd` family, `fmov` immediate — and a NEON subset: vector load/store, three-same logic/add/sub/compare/shifts, three-different long ops, EXT/ZIP/UZP/TRN, DUP/INS/UMOV/SMOV (incl. scalar INS), MOVI/MVNI, shift-by-immediate, vector FP arithmetic/conversions, across-lanes reductions, FMOV GPR↔SIMD).
5. When guest code branches into an imported symbol (via the usual `__stubs` → GOT pattern), marshals Darwin AAPCS64 arguments to x86_64 SysV (including Darwin variadics, which pass all varargs on the stack; floating-point arguments follow the separate FP register bank, so `printf("%f")` and libm calls like `sqrt/pow/floor` work), calls the host function natively, and resumes at LR.

## Homebrew (Intel Macs)

```sh
# register a local tap from this repo (tap dir + matching git remote name),
# or create a fork named homebrew-amdora on GitHub and `brew tap` that:
mkdir -p "$(brew --repository)/Library/Taps/flakesonnix/homebrew-amdora"
cp -R . "$(brew --repository)/Library/Taps/flakesonnix/homebrew-amdora/"
git -C "$(brew --repository)/Library/Taps/flakesonnix/homebrew-amdora" \
  remote set-url origin git@github.com:flakesonnix/homebrew-amdora.git
brew tap flakesonnix/amdora
brew install --build-from-source flakesonnix/amdora/amdora
```

Installed binaries: `tl`, `tl-run`, `tl-info`, `tl-list-imports` (in `$(brew --prefix)/bin`).

### Running Homebrew arm64 bottles under tl

Extract an arm64 bottle tarball (e.g. `arm64_sequoia` from ghcr) and run its
executables through tl — verified with GNU `hello` 2.12.3:

```sh
tl-run /path/to/extracted/hello/2.12.3/bin/hello   # -> Hello, world!
```

Note: bottles whose binaries link Homebrew libraries by absolute/arm64
`@rpath` paths will not find those libraries this way (host resolution is
flat against the host's x86_64 libraries); libSystem-only tools work today.

## Build & test

Requires macOS + Xcode Command Line Tools on an Intel Mac (host tool is built `x86_64`), plus Rust (`cargo`, e.g. via [rustup](https://rustup.rs)) in `PATH`.

```sh
autoreconf -fi && ./configure   # once, if generated files are absent
make            # builds ./tl, ./tl-run, ./tl-info, ./tl-list-imports (via Cargo)
make test       # cross-compiles arm64 test guests and runs them under tl
```

## Usage

```sh
./tl-run <arm64-binary> [args...]     # run it (guest argv[0] is the path as typed)
./tl-run <Bundle.app>                 # open a .app: CFBundleExecutable resolved from Info.plist
./tl-info <arm64-binary>              # segments, entry, undefined symbols, imports, libraries
./tl-list-imports <arm64-binary>      # one "<library> <symbol>" per line
./tl run|info|imports <binary> ...    # same, explicit form
```

Exit code is the guest's exit code. Translator diagnostics go to stderr.
Environment: `TL_TRACE=1` (per-instruction trace), `TL_TRACE_IMPORTS=1` (import resolution/calls), `TL_MAX_STEPS=N` (step budget, exit 124).

Example (verified on Intel macOS 15.8.5):

```
$ clang -target arm64-apple-macosx13.0 -o hello hello.c
$ ./tl-run hello
hi arm64 42
$ echo $?
7
```

## Tested applications

Verified on Intel macOS 15.8.5 (host tool built `-arch x86_64`):

| Application | How obtained | Result |
|---|---|---|
| GNU `hello` 2.12.3 | Homebrew `arm64_sequoia` bottle | ✅ prints `Hello, world!` |
| `tree` 2.3.2 | Homebrew `arm64_sequoia` bottle | ✅ correct directory listings |
| `jq` 1.8.2 | Homebrew `arm64_sequoia` bottle | ⚠️ `--version` works (`jq-1.8.2`); full query execution crashes in the parser |
| `MiniApp` (bundled demo, `apps/MiniApp/`) | built from source (`make app`) | ✅ opens an AppKit window with a label |
| Neo98 0.2.36 setup wizard | release DMG (arm64) | ✅ wizard window renders and stays in its event loop (`NEO98_CPU=unicorn ./tl-run …/Neo98.app`); actual Windows 98 installation not tested — needs a Win98 SE ISO + product key, and the bundled arm64 setup toolkit cannot run as child processes |
| Guest test suite (`make check`) | cross-compiled from `tests-src/` | ✅ hello, fib, args, malloc, float, NEON, threads, TLS (`thread_local` + destructors) |

Not yet working: Node.js arm64 bottle (loads and binds, crashes during startup initializers), arm64e system apps such as TextEdit (authenticated chained fixups beyond BRAA handling).

## What works / what doesn't (v1)

Works: `.app` bundles (executable resolved from `Contents/Info.plist`, XML or binary plist) — including AppKit apps that use only host classes: frameworks in `LC_LOAD_DYLIB` are dlopened (x86_64 slices), classrefs bind to real host classes, and `objc_msgSend` is marshaled by signature (canonical selectors, GP/FP/struct args, FP returns). Verified end-to-end: `make app && ./tl-run build/MiniApp.app` opens a window with a label (see `apps/MiniApp/`).
Works: arm64 CLI binaries using libc/POSIX — stdio (`printf` family incl. integer `%d/%s/%x` variadics), `malloc` family, string/memory functions, files via host calls, `write`-based and raw `svc #0x80` nostdlib guests (`LC_UNIXTHREAD` `_start` with the dyld stack layout), and guest threads (`pthread_create/join/detach/self/equal/exit` run on real host threads with per-thread guest stacks; mutexes/condvars operate on guest memory via the host functions). Fat binaries: the arm64 slice is selected.

Not yet: Swift runtime code, Metal/custom-drawn views, half-precision arithmetic, narrowing shifts, GCD/libdispatch blocks, `pthread_attr` contents (attributes are ignored; host defaults used), TLS destructor callbacks, struct-by-value arguments in host calls, FP arguments in host calls other than the known libm functions and `printf`-family float conversions, arm64e authenticated pointers (PAC is stripped/no-oped in `strip` mode), and binaries that depend on a full crt1/dyld runtime beyond `LC_MAIN` register entry.

Unsupported instructions and bad addresses fail loudly on stderr with guest PC and exit 126/139 instead of silently misbehaving.

## Layout

```
Cargo.toml        Rust package (std-only; binary `tl`, library `amdora_tl`)
src/lib.rs        crate root, includes the slice modules
src/glue.rs       integration glue: canonical CPU/globals, C-ABI shims, decode dispatch
src/main.rs       binary entry (argv → tl_main_c)
rust-port/NN-*.rs the ported slices (interp 01–35, loader 36–50, memory 51–58,
                  hostcall 59–78, ObjC 79–91, asm gates 87/92, main 93–94, types/FFI 95–99)
rust-port/92-*.rs + 87-*.rs  x86_64 SysV host-call gates as global_asm (tl_host_call,
                  tl_host_call_fp, tl_imp_trampoline)
tests-src/        arm64 guest test programs (hello, fib, args, malloc_test, ...)
agents/           design docs from the 20 parallel design agents (01–20)
Makefile.am       Automake wrapper delegating the default build to Cargo
```

The `agents/` documents are the design record: Mach-O/dyld formats, decoder tables, CPU state, exceptions, libSystem tiering, threads/signals, arm64e/PAC, FP/NEON plan, GUI limits, prior art (Rosetta/QEMU/Unicorn/Darling), build system, and the interpreter→block-cache→JIT roadmap.

## Roadmap

1. More NEON/FP (narrowing shifts, half precision, pairwise ops), `pthread_create` guest threads.
2. Block cache / JIT to x86_64 for speed (interpreter is ~10–50× slowdown), Unicorn as test oracle.
3. Headless Objective-C stubbing (guest-memory libobjc emulation) — GUI remains a research spike, see `agents/17-frameworks-gui.md`.

## Safety note

Translated code runs unsandboxed as the host process, and the guest's code signature is never evaluated by the kernel (we map the file ourselves). Only run binaries you trust — see `agents/14-signing-sandbox.md`.
