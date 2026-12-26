# 35 — Smallest system GUI app under `tl`: info + timed run, first failure

Host: Intel `x86_64`, macOS 15.8.5 (24H350). Translator: `TranslationLayer/tl`
(x86_64 Mach-O, present in repo). Date: 2026-12-26.

Safety/method: the guest was **never launched natively**. Every `tl run` was
started by a Python `subprocess` wrapper with `cwd=/tmp/tl35-system-app`,
`stdin=DEVNULL`, `start_new_session=True`, and `wait(timeout=10)`; on expiry
it would `killpg(SIGKILL)` (macOS has no GNU `timeout` here). No run timed
out — all failed in <0.04 s — and a post-run `ps` check showed no leftover
Launchpad/TextEdit/Chess/`tl` processes. Extracted slices live only in
`/tmp/tl35-system-app/`.

## Selection: smallest universal app with an arm64 slice

Scanned every `*.app` under `/System/Applications` (recursive, incl.
`Utilities/`): main executable from `CFBundleExecutable`, slices from
`lipo -detailed_info`, kept universal (fat) binaries containing an
`arm64`/`arm64e` slice, sorted by **arm64 slice size**. 60 apps qualified
(thin-only e.g. Image Playground excluded). Smallest five:

| arm64e slice | fat file | app |
|---:|---:|---|
| **51,568** | 100,720 | **Launchpad.app** |
| 51,616 | 100,768 | Mission Control.app |
| 51,696 | 100,848 | Siri.app |
| 52,192 | 101,344 | Time Machine.app |
| 53,888 | 103,040 | Utilities/Screenshot.app |
| 256,880 | 519,024 | TextEdit.app (named example) |
| 632,992 | 1,271,968 | Chess.app (named example) |

Pick: `/System/Applications/Launchpad.app/Contents/MacOS/Launchpad` —
universal `[x86_64 @16384 size 26992] [arm64e @49152 size 51568]`,
subtype `0x80000002`, caps `PTR_AUTH_VERSION USERSPACE 0` (arm64e/PAC).
It is essentially a stub (`LSUIElement=1`, one `__text` function of 0x28
bytes) that posts one Dock notification — the easiest possible GUI-app
guest, which makes it a clean probe.

## `tl info` — succeeds (fat and extracted slice identical)

```
$ ./tl info "/System/Applications/Launchpad.app/Contents/MacOS/Launchpad"   # exit 0
file: /System/Applications/Launchpad.app/Contents/MacOS/Launchpad
arch: arm64 (cputype 0x100000c subtype 0x80000002)
entry: 0x1000006d8
  __PAGEZERO       vmaddr=0 vmsize=0x100000000 fileoff=0 filesize=0 initprot=0 nsects=0
  __TEXT           vmaddr=0x100000000 vmsize=0x4000 fileoff=0 filesize=0x4000 initprot=5 nsects=5
  __DATA_CONST     vmaddr=0x100004000 vmsize=0x4000 fileoff=0x4000 filesize=0x4000 initprot=3 nsects=3
  __LINKEDIT       vmaddr=0x100008000 vmsize=0x8000 fileoff=0x8000 filesize=0x4970 initprot=1 nsects=0
undefined symbols:
  _CoreDockSendNotification
  ___CFConstantStringClassReference
chained fixups: 2 imports
  import _CoreDockSendNotification
  import ___CFConstantStringClassReference
library: /System/Library/Frameworks/ApplicationServices.framework/Versions/A/ApplicationServices
library: /System/Library/Frameworks/Foundation.framework/Versions/C/Foundation
library: /usr/lib/libobjc.A.dylib
library: /usr/lib/libSystem.B.dylib
library: /System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation
```

Same output (exit 0) for the slice extracted to
`/tmp/tl35-system-app/Launchpad-arm64e` via
`lipo -extract arm64e … -output /tmp/tl35-system-app/Launchpad-arm64e`.
For reference, TextEdit `info` also exits 0 (entry `0x1000017f8`,
254 chained-fixup imports, Cocoa/AppKit/Foundation/Swift libs) and Chess
`info` exits 0 (entry `0x1000022d8`).

## `tl run` — first failure: unsupported `braa` in the auth stub

All runs: stdout empty, exit **126**, no timeout. Preferred PC recovered as
`slid_pc − slide`, slide from the `TL_TRACE=1` entry PC.

| guest | run | time | rc | stderr (first/only failure) |
|---|---|---:|---:|---|
| Launchpad (fat) | plain | 0.009 s | 126 | `unsupported instruction d71f0a11 at pc=0x10c37f70c` (slide `0xc37f000` → pref `0x10000070c`) |
| Launchpad (slice in `/tmp`) | plain | 0.008 s | 126 | `unsupported instruction d71f0a11 at pc=0x108dc170c` (slide `0x8dc1000` → pref `0x10000070c`) |
| Launchpad (fat) | re-confirm after `tl` rebuild | 0.011 s | 126 | `unsupported instruction d71f0a11 at pc=0x10cb8e70c` |
| Launchpad (fat) | `TL_TRACE_IMPORTS=1` | 0.007 s | 126 | see below, then same `d71f0a11` |
| TextEdit (fat) | plain / trace | 0.020 s | 126 | `d71f0a11 at pc=0x105a44b10` / trace pc `0x109b3cb10` (slide `0x9b27000` → pref `0x100015b10`) |
| Chess (fat) | plain / trace | 0.037 s | 126 | `d71f0a11 at pc=0x108406eec` / trace pc `0x109608eec` (slide `0x95bf000` → pref `0x100049eec`) |

`TL_TRACE_IMPORTS=1` (Launchpad) prints, before the fatal instruction:

```
tl-run: unresolved import _CoreDockSendNotification -> stub returning 0
tl-run: unresolved import ___CFConstantStringClassReference -> stub returning 0
tl-run: unsupported instruction d71f0a11 at pc=0x1017ad70c (x0=0x1017b1008 x1=0 sp=0x101fbd530)
```

### Decoding the failure

`0xd71f0a11` = **`braa x16, x17`** (PAC-authenticated indirect branch).
In Launchpad it is the last instruction of the `__auth_stubs` stub for
`_CoreDockSendNotification` (`otool -arch arm64e -s __TEXT __auth_stubs`):

```
1000006d8  pacibsp                                   <- LC_MAIN entry
1000006dc  stp x29, x30, [sp, #-0x10]!
1000006e0  mov x29, sp
1000006e4  adrp x0, 4                                ; 0x100004000
1000006e8  add x0, x0, #0x8                          ; @"com.apple.launchpad.toggle"
1000006ec  mov w1, #0x0
1000006f0  bl  0x100000700                           ; stub for _CoreDockSendNotification
1000006f4  mov w0, #0x0
1000006f8  ldp x29, x30, [sp], #0x10
1000006fc  retab
100000700  adrp x17, 4                               ; __auth_got
100000704  add x17, x17, #0x0                        ; _CoreDockSendNotification
100000708  ldr x16, [x17]
10000070c  braa x16, x17                             ; <-- 0xd71f0a11, unsupported
```

`TL_TRACE=1` shows 11 instructions fetched (10 completed): it executes
`pacibsp` (hint-space no-op, `src/tl.c:666`) through the stub's
`adrp/add/ldr`, with `x0` = slid `0x…4008` CFString and `x16` =
`0x6cae00106c55870` (PAC-signed GOT pointer) at the `braa`, then exits 126.
Cause in code: `src/tl.c:707-711` decodes only plain `BR/BLR/RET`
(`0xD61F/0xD63F/0xD65F…` masks); the authenticated `BRAA` encoding
`0xD71F…` (like `BLRAA/RETAA/RETAB`, e.g. the `retab` at `0x1000006fc`
that would be next) falls through to `undef:` at `src/tl.c:1510-1512`,
which prints the message above and returns 126.

Important distinction: the **first failure is the instruction, not symbol
resolution**. `_CoreDockSendNotification` is indeed unresolved (bound to
tl's stub-returning-0, same for `___CFConstantStringClassReference`), but
the interpreter dies on `braa` *before* branching through the GOT entry,
so no host call is ever marshaled. On real arm64e hardware `braa`
authenticates `x16` against modifier `x17` and branches; tl already has
`strip_pac()` (`src/tl.c:165`) used for plain `BR/BLR/RET`, so treating
`BRAA` as `pc = strip_pac(x16)` would be the analogous fix — after which
the unresolved-import stub and `retab` would be the next blockers
(hypothesis, not tested here).

### Cross-checks (same wall, different stubs)

- **TextEdit**: entry `b 0x100015b04` is the auth stub for
  **`_NSApplicationMain`**; trace fetches 5 instructions
  (`b`, `adrp`, `add`, `ldr`, `braa`), `x16=0xc00900000000002a`, dies at
  pref `0x100015b10`. Binding also reports many unresolved Swift/ObjC/AppKit
  imports, but execution never gets past the first stub branch.
- **Chess**: 21 traced instructions (dyld-style entry → helper calls stub
  at pref `0x100049ee0` for **`_getenv("MBC_DEBUG")`**), `x16=
  0xc0090000000000af`, dies at pref `0x100049eec`.

So every arm64e system GUI app tested stops at its **first
`__auth_stubs` → `braa x16,x17` (`d71f0a11`)**, within ~0.01–0.04 s of
entry — far inside the 10 s budget, with nothing left running.

## Repro

```sh
cd TranslationLayer            # tl, tl-info, tl-run present
./tl info "/System/Applications/Launchpad.app/Contents/MacOS/Launchpad"
lipo -extract arm64e "/System/Applications/Launchpad.app/Contents/MacOS/Launchpad" \
     -output /tmp/tl35-system-app/Launchpad-arm64e
# timed run (10 s, cwd=/tmp, kill on expiry), e.g. Python subprocess as above:
#   ["/path/to/TranslationLayer/tl", "run",
#    "/System/Applications/Launchpad.app/Contents/MacOS/Launchpad"]
#   -> tl-run: unsupported instruction d71f0a11 at pc=0x…70c …  (exit 126)
TL_TRACE_IMPORTS=1 ./tl run "/System/Applications/Launchpad.app/Contents/MacOS/Launchpad"  # add timeout wrapper
TL_TRACE=1         ./tl run "/System/Applications/Launchpad.app/Contents/MacOS/Launchpad"  # add timeout wrapper
```
