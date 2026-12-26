# 18 — Build System

Makefile structure for the x86_64 host tools (`tl-run`, `tl-info`,
`tl-list-imports` — see `13-cli.md` for the CLI) and for cross-compiling
arm64 test guests. This file is notes only; no Makefile is created here.
The skeleton in §3 was exercised verbatim (modulo dummy sources) in
`/tmp/tl18make/` on this machine.

## 1. Decision summary

| Artifact | Arch | Why |
|---|---|---|
| `tl-run`, `tl-info`, `tl-list-imports` | **x86_64 only** | They run natively on this Intel host and emulate arm64 guests in-process. An arm64 slice would never execute here. |
| Test guests (`hello`, …) | **arm64 only** (plain `arm64`, not `arm64e`) | The thing being translated. `arm64e` is a different ABI (pointer authentication) — a loader that accepts it by accident is a bug. |
| Fat guest fixtures | `x86_64` + `arm64` via `lipo` | Only to exercise fat-header parsing in `tl-info`/`tl-run`. Not a shipping format. |
| Host "universal2" | **No** (opt-in target only, §5) | Doubles build/artifact size and debug surface for a tool that only needs to run on the build host. Revisit if the host moves to Apple Silicon. |

## 2. Verified on this machine (2026-12-26)

| Fact | Value |
|---|---|
| Host CPU / OS | Intel Core i7-9750H (`uname -m` → `x86_64`), macOS 15.8.5 (24H350) |
| Compiler | Apple clang 17.0.0 (clang-1700.0.13.5), Command Line Tools only (no Xcode.app) |
| Default SDK | MacOSX15.5.sdk (`MacOSX.sdk` → `MacOSX15.5.sdk`); 14/14.5/15/15.2/15.5 also installed |
| `make` | GNU Make 3.81 (the macOS-bundled build — see §6) |
| Tools present | `lipo`, `otool`, `codesign`, `strip`, `xcrun` |

Verified commands (source was `int main(void){return 42;}` in `/tmp/tl18_test.c`):

```sh
clang -target arm64-apple-macosx10.15 \
      -isysroot "$(xcrun --sdk macosx --show-sdk-path)" \
      -Wall -Wextra -Werror -O0 -g \
      -o /tmp/tl18_guest_arm64 /tmp/tl18_test.c
file /tmp/tl18_guest_arm64
# Mach-O 64-bit executable arm64
otool -l /tmp/tl18_guest_arm64 | grep -A4 LC_BUILD_VERSION
#     cmd LC_BUILD_VERSION / platform 1 / minos 11.0 / sdk 15.5
otool -L /tmp/tl18_guest_arm64
#   /usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1351.0.0)
codesign -dv /tmp/tl18_guest_arm64
#   flags=0x20002(adhoc,linker-signed)   <- arm64 slices are ad-hoc signed by the linker
/tmp/tl18_guest_arm64        # zsh: bad CPU type in executable (exit 127) — expected on Intel
clang -target x86_64-apple-macosx10.15 -o /tmp/tl18_host_x86_64 /tmp/tl18_test.c
/tmp/tl18_host_x86_64; echo $?    # 42
lipo -create /tmp/tl18_guest_arm64 /tmp/tl18_host_x86_64 -output /tmp/tl18_fat
lipo -info /tmp/tl18_fat          # Architectures … are: x86_64 arm64
codesign -dv /tmp/tl18_fat        # code object is not signed at all  <- lipo drops the signature
codesign -s - --force /tmp/tl18_fat   # ad-hoc re-sign works
```

### Load-bearing caveat: arm64 `10.15` becomes `minos 11.0`

`-target arm64-apple-macosx10.15` (with or without
`-mmacosx-version-min=10.15`) silently produces `LC_BUILD_VERSION`
`minos 11.0`, because arm64 macOS did not exist before 11.0. The x86_64
slice keeps a real `minos 10.15`. Consequences:

- Keep requesting `…macosx10.15` as the spec/floor in the Makefile, but
  tests must expect **11.0** in arm64 output (e.g. `tl-info`'s `min_os:`
  field, agent 13 §3) — asserting `10.15` will fail against every real
  arm64 Mach-O.
- Do not try `-target arm64-apple-darwin20.1.0` instead: that stamps
  `minos 15.0` (verified). The `macosx10.15` triple is the right floor.

## 3. Proposed layout and Makefile skeleton

```
TranslationLayer/
  Makefile
  src/common/*.c        shared loader/decoder objects (all host tools)
  src/host/tl-run.c  src/host/tl-info.c  src/host/tl-list-imports.c   (one main each)
  guests/*.c            test-guest sources, one self-contained program each
  build/host/  build/guests/  build/fat/    all artifacts (git-ignored)
```

Skeleton (recipes need literal TABs). Per-arch object/binary dirs are
mandatory: the same guest source is built twice (arm64 + x86_64 slice),
so a shared `build/` would collide.

```make
CC = clang   # explicit: `CC ?= clang` is a no-op, make predefines CC=cc
SDKROOT ?= $(shell xcrun --sdk macosx --show-sdk-path)

HOST_MIN ?= 10.15
GUEST_MIN ?= 10.15
HOST_TARGET  = x86_64-apple-macosx$(HOST_MIN)
GUEST_TARGET = arm64-apple-macosx$(GUEST_MIN)

HOST_CFLAGS  = -target $(HOST_TARGET)  -isysroot $(SDKROOT) \
               -std=c11 -O2 -g -Wall -Wextra -Werror -MMD -MP
GUEST_CFLAGS = -target $(GUEST_TARGET) -isysroot $(SDKROOT) \
               -std=c11 -O0 -g -Wall -Wextra -Werror

BUILD = build
HOST_BUILD = $(BUILD)/host
GUEST_BUILD = $(BUILD)/guests
FAT_BUILD = $(BUILD)/fat

COMMON_SRCS = $(wildcard src/common/*.c)
COMMON_OBJS = $(patsubst src/common/%.c,$(HOST_BUILD)/%.o,$(COMMON_SRCS))
HOST_BINS = $(HOST_BUILD)/tl-run $(HOST_BUILD)/tl-info $(HOST_BUILD)/tl-list-imports
GUEST_SRCS = $(wildcard guests/*.c)
GUESTS     = $(patsubst guests/%.c,$(GUEST_BUILD)/%-arm64,$(GUEST_SRCS))
GUESTS_X86 = $(patsubst guests/%.c,$(GUEST_BUILD)/%-x86_64,$(GUEST_SRCS))
FATS       = $(patsubst guests/%.c,$(FAT_BUILD)/%,$(GUEST_SRCS))
.SECONDARY: $(GUESTS_X86)   # else make auto-deletes slices used only for lipo (verified)

.PHONY: all host guests fat check clean
all: host guests
host: $(HOST_BINS)
guests: $(GUESTS)
fat: $(FATS)

$(HOST_BUILD) $(GUEST_BUILD) $(FAT_BUILD):
	mkdir -p $@

$(HOST_BUILD)/%.o: src/common/%.c | $(HOST_BUILD)
	$(CC) $(HOST_CFLAGS) -Isrc/common -c $< -o $@

$(HOST_BUILD)/tl-run: src/host/tl-run.c $(COMMON_OBJS) | $(HOST_BUILD)
	$(CC) $(HOST_CFLAGS) $^ -o $@
# … identical explicit rules for tl-info and tl-list-imports …

$(GUEST_BUILD)/%-arm64: guests/%.c | $(GUEST_BUILD)
	$(CC) $(GUEST_CFLAGS) $< -o $@

$(GUEST_BUILD)/%-x86_64: guests/%.c | $(GUEST_BUILD)
	$(CC) -target $(HOST_TARGET) -isysroot $(SDKROOT) -std=c11 -O0 -g \
	    -Wall -Wextra -Werror $< -o $@

$(FAT_BUILD)/%: $(GUEST_BUILD)/%-arm64 $(GUEST_BUILD)/%-x86_64 | $(FAT_BUILD)
	lipo -create $^ -output $@
	codesign -s - --force $@     # lipo output is unsigned (verified §2)

check: all fat
	file $(HOST_BINS) $(GUESTS)
	lipo -info $(FATS)
	./$(HOST_BUILD)/tl-info $(GUEST_BUILD)/hello-arm64
	./$(HOST_BUILD)/tl-run  $(GUEST_BUILD)/hello-arm64   # via translator, never directly

clean:
	rm -rf $(BUILD)
-include $(COMMON_OBJS:.o=.d)
```

Targets: `make` (= `all`) builds host + arm64 guests; `make fat` for fat
fixtures; `make check` verifies arch/`minos`/signing and smoke-runs one
guest through `tl-run`; `make clean`. Parallel `make -j` is safe
(order-only prerequisites create the dirs once).

## 4. Flag rationale

- `-target <arch>-apple-macosx$(MIN)` + `-isysroot $(SDKROOT)`: the whole
  cross-compile mechanism; the SDK is whichever `xcrun` picks (15.5 here).
  Building with a newer SDK than `MIN` and relying on weak-linking is the
  normal Apple model — there is no 10.15 SDK installed and none is needed.
- Host `-O2 -g`, guests `-O0 -g`: host is production code; guests are
  fixtures that should stay trivially disassemblable/steppable.
- `-Wall -Wextra -Werror` everywhere: cheapest CI for a codebase this size.
- `-MMD -MP` + trailing `-include` of `.d` files: header deps for the host
  objects (guests are single-file by construction).
- **Not used, deliberately:** `-march=native` (host binary must stay
  plain x86_64; guests must stay baseline arm64), `-mavx*` tuning for
  guests, `-nostdlib` (guests link libSystem normally — a guest that
  cannot even resolve `puts` exercises nothing; a freestanding variant
  can be added per-fixture later), `-no-pie` (macOS clang defaults to
  PIE executables; verified Mach-O flags include `MH_PIE`).
- Arm64 slice is ad-hoc linker-signed automatically (§2); x86_64 host
  binaries are unsigned, which is fine for local dev on Intel.

## 5. Fat packaging and "universal2?"

- Fat guests: `lipo -create <arm64> <x86_64> -output build/fat/<name>`,
  then `codesign -s - --force` (lipo strips signatures — verified), then
  `lipo -info` to prove both slices. Purpose is parser coverage only.
- Host tools: **stay x86_64-only.** A fat/universal2 host binary would
  double every build artifact, require per-arch object dirs for
  `src/common` too, and its arm64 slice could not be run or debugged on
  this machine.
- If that ever changes, add an opt-in `make universal` target that
  builds slices into `build/universal/<arch>/` and `lipo`s them — do not
  change the default. (Strictly, Xcode's "universal2" also includes an
  `arm64e` slice; we want plain `arm64` even then, per §1.)

## 6. Pitfalls (all verified or make-3.81-specific)

1. **GNU Make is 3.81.** No grouped targets (`&:`), no `$(file …)`, no
   `$(let …)`. Pattern rules, order-only prerequisites (`| dir`) and
   `.SECONDARY` are all fine. Skills/examples using newer make syntax
   will not work here.
2. **`CC ?= clang` does nothing** — make predefines `CC=cc`. Set
   `CC = clang` (command-line `make CC=…` still overrides).
3. **Intermediate slices get deleted:** make auto-removes the x86_64
   guest slices after `lipo` unless `.SECONDARY:` (or listing them as
   goals) protects them — observed in the `/tmp/tl18make` rehearsal.
4. **Never exec an arm64 guest directly** in `check` — `bad CPU type`
   on this host. Always go through `tl-run`; direct exec is only valid
   for the x86_64 slice, which proves nothing about translation.
5. **`minos` assertions:** arm64 guests report `11.0`, x86_64 slices
   `10.15` (§2). `tl-info` tests must encode exactly that.
6. **`SDKROOT` from the environment wins** over the `xcrun` default
   (`?=`); that is intentional for pinned-SDK builds, surprising
   otherwise — `make` output echoes the full command line, so `make -n`
   shows which SDK was used.
