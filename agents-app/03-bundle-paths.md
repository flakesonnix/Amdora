# 03 — `.app` Bundle Path Resolution for `tl-run`

Normative rules for turning the single target token typed after `tl-run`
into the host file that is actually loaded, when that token names an
application bundle instead of a plain Mach-O file. This document covers
**path resolution only**: it does not launch anything via LaunchServices,
does not interpret `Info.plist` beyond the executable name, and does not
change guest execution semantics (Agent 13 §2, §5, §6 remain in force
except where §8/§9 below amend them explicitly).

## Decision summary

| Question | Rule |
|---|---|
| What triggers bundle handling? | The typed path `stat()`s (following symlinks) to a **directory**. The `.app` suffix is the normal case, not a requirement (§3, §10). |
| Where is the executable? | First existing regular file from the ordered candidate list in §4: modern `Contents/MacOS/<exec>`, then legacy flat `<bundle>/<exec>`, then a sole file in `Contents/MacOS/`. |
| Trailing slashes / `/.` | Stripped for classification and joining (`Foo.app/`, `Foo.app///`, `Foo.app/.` ≡ `Foo.app`); kept verbatim in guest `argv[0]` (§2, §7). |
| Nested `.app` | Resolved exactly as typed, from that directory alone. Never searched for, never recursed into (§6). |
| Guest `argv[0]` | The target token **exactly as typed** — unchanged from plain-file mode and from Agent 13 §2 / Agent 12 R1 (§7). |
| Relative paths | Resolved against `tl-run`'s inherited cwd by the OS at `open` time. No `chdir`, no absolutisation, no `PATH` lookup, no `~` expansion (§5). |
| Errors | Missing target → exit 127; directory with no usable executable → exit 126. One `tl-run:` line on stderr, nothing on stdout (§8). |

## 1. Terms and notation

- **T** — the target token exactly as typed (e.g. `Foo.app/`). In
  `src/tl.c` this is `argv[start]` in `main()`, currently passed straight
  to `load_file()`/`run_mode()` and used verbatim as guest `argv[0]`.
- **B** — T with trailing `/` and `/.` components stripped (§2). Used for
  `stat()` and for building candidate paths. `B` is never shown to the
  guest.
- **R** — the resolved host path actually passed to the loader
  (`load_file(R)`). For a plain file, `R` is `B`; for a bundle, `R` is a
  constructed candidate from §4.
- **Guest `argv[0]`** — always `T` (§7), regardless of `R`.

The resolver is a single function called from `main()` after mode
selection and before `load_file()`/`run_mode()`:

```c
/* Returns 0 and sets *resolved_out (malloc'd) on success;
   returns 127 (not found) or 126 (not executable as a target)
   after printing exactly one "tl-run: ..." line to stderr. */
int resolve_target(const char *typed, char **resolved_out);
```

It must not touch the guest argv array: `run_mode(R, gargc, gargv)` keeps
`gargv[0] == T` by construction. If `tl-info`/`tl-list-imports` later
accept bundles, they reuse this function (with their own diagnostic
prefix per Agent 13 §6); their `file:` line stays `T` per Agent 13 §3.

## 2. Normalisation for classification (B only)

Derive `B` from `T` by repeatedly removing a trailing `/` or trailing
`/.`, with one exception: never remove the final character of a path
that is exactly `/`. Examples:

| T | B |
|---|---|
| `Foo.app` | `Foo.app` |
| `Foo.app/` , `Foo.app///` | `Foo.app` |
| `Foo.app/.` , `Foo.app/./` | `Foo.app` |
| `./Foo.app/` | `./Foo.app` |
| `.` | `.` |
| `./` | `.` |
| `../Foo.app/.` | `../Foo.app` |
| `/` | `/` (exception above) |
| `""` | `""` (fails §3 lookup, exit 127) |

Rules:

- Interior components are **not** lexically normalised: `//`, `./`, `../`
  in the middle are left for the OS (`stat`/`fopen`) to resolve. Only the
  trailing-suffix stripping above is done by `tl-run`.
- `B` is used for `stat()` and for candidate joins, so `tl-run hello/`
  where `hello` is a plain file loads `hello` (lenient; native `execve`
  would fail `ENOTDIR`, but bundle trailing slashes must work and the
  leniency is harmless). Guest `argv[0]` still shows `hello/`.
- Stem derivation (§4) uses the last component of `B`: `alpha.app` →
  `alpha`, `Foo.Bar.app` → `Foo.Bar` (only the final suffix is removed),
  `My App.app` → `My App`. Suffix removal is ASCII case-insensitive
  (`.APP` also strips); the stem's own case is preserved. If the last
  component is `.app`, `.`, or empty (root `/`), the stem is empty and
  stem candidates are skipped.

## 3. File vs directory classification

`stat(B)` once, following symlinks (so a symlink to a bundle or to an
executable classifies by its target). Then:

| `stat(B)` result | Action |
|---|---|
| Fails `ENOENT` / `ENOTDIR` (incl. `T == ""`, `-`, `missing.app`, `hello/extra`) | Exit **127**: `tl-run: no such file or directory: <T>` |
| Regular file | Direct mode (§3.1): `R = B`, proceed to loader unchanged. |
| Directory | Bundle mode (§4). |
| Anything else (FIFO, socket, device), or `ELOOP`/`EACCES` on `stat` | Exit **126**: `tl-run: not a regular file or app bundle: <T>: <strerror>` |

This `stat` must happen **before** `load_file()`: today `load_file()`
`fopen()`s the typed path directly, which is meaningless on a directory.
It also changes one pre-existing behaviour deliberately: a missing
plain file now exits 127 instead of the current 126, aligning code with
Agent 13 §5 ("Missing file: 127"). A `stat`-then-`fopen` race (target
removed in between) is accepted — the loader's existing
`failed to load … as arm64 Mach-O` / 126 path covers it, consistent with
the single-user trust model in the README safety note.

### 3.1 Direct-file mode is unchanged

Existing behaviour for `tl-run <file>` (Agent 13 §2, Agent 12 R1–R4):
`R = B` is handed to the current loader, which still selects the arm64
slice of a fat binary and rejects non-arm64/bad Mach-O with exit 126.
No bundle logic runs. In particular, an explicit executable inside a
bundle is a plain file and stays direct:

```sh
tl-run Foo.app/Contents/MacOS/Foo     # file → direct, no re-resolution
tl-run ./hello                        # file → direct (unchanged)
```

No new executability-bit check is added in direct mode (the loader only
needs to read the file, as today). Bundle mode adds one (§8) because a
misresolved candidate must fail loudly instead of launching a data file.

## 4. Bundle resolution (candidate list)

Given bundle directory `B`, build this ordered candidate list,
deduplicate identical strings preserving first occurrence, and pick the
**first candidate that `stat()`s to a regular file** (following
symlinks). Joins use exactly one `/` between components, built from `B`
verbatim (so `./Foo.app` yields `./Foo.app/Contents/MacOS/Foo`, and
`Foo.app/` yields the same — `B` already has no trailing slash).

Executable names, in priority order:

1. **Modern plist exec** — `CFBundleExecutable` read from
   `B/Contents/Info.plist`, if readable and the value is a plain
   basename (non-empty, contains no `/`, not `.` or `..`).
   Candidate: `B/Contents/MacOS/<plist-exec>`.
2. **Modern stem exec** — bundle stem (§2), if non-empty.
   Candidate: `B/Contents/MacOS/<stem>`.
3. **Legacy flat plist exec** — `CFBundleExecutable` read from
   `B/Info.plist` (bundle-root plist), same basename validation.
   Candidate: `B/<flat-plist-exec>`.
4. **Legacy flat stem exec** — stem, if non-empty.
   Candidate: `B/<stem>`.
5. **Sole `MacOS` file** — if `B/Contents/MacOS/` contains **exactly
   one** regular file (symlinks followed), that file. Appended only
   when the count is exactly one; 0 or ≥2 files generate no candidate.

Candidate shapes:

| Bundle kind | Layout expected |
|---|---|
| Modern macOS `.app` (10.0+) | `B/Contents/Info.plist`, `B/Contents/MacOS/<exec>` — candidates 1–2, 5 |
| Legacy flat bundle (pre-10.0 macOS; also current iOS-style layout) | `B/Info.plist`, `B/<exec>` at bundle root, no `Contents/` — candidates 3–4 |
| Misnamed/stripped modern bundle (no usable plist) | `B/Contents/MacOS/<anything>` — candidate 5 only if unambiguous |

Notes and edge cases:

- **Plist parsing is advisory.** A missing, unreadable, malformed, or
  unparseable plist never fails resolution by itself; it merely drops
  candidates 1/3 and the stem/sole-file fallbacks apply. Extraction is
  in-process only: a minimal XML extractor (find the
  `CFBundleExecutable` key, take the following `<string>` value, unescape
  the standard XML entities) and, for binary plists, the header-only
  `bplist00` parser specified by Agent 02 (`agents-app/02-binary-plist.md`,
  root-dict → key → value-string only) if that lands. Do **not** shell
  out to `plutil`/`defaults`/`open` (PATH-dependent, slow, and a
  process-spawn surface `tl-run` does not otherwise have). `tl-run`
  links only `-ldl` today (`Makefile`); do not add a CoreFoundation
  dependency for this.
- **A present-but-wrong plist name does not hard-fail.** If candidate 1's
  file does not exist, resolution falls through to 2–5. This is a
  deliberate, documented leniency for CLI use; the deterministic order
  above is what tests pin (§10).
- A candidate that exists but is a **directory** (or other non-regular
  file) is skipped, not fatal; the next candidate is tried.
- `CFBundleExecutable` values with spaces/Unicode are joined verbatim as
  bytes. No quoting is ever needed (no shell is involved).
- Each join must be length-checked: if any candidate would exceed
  `PATH_MAX`, resolution fails with exit 126,
  `tl-run: path too long: <T>` — never truncate (a truncated path could
  silently open a different file).
- Architectures/signatures are not consulted here: the existing loader
  picks the arm64 slice of a fat `R` and rejects the rest with 126.

If no candidate is a regular file → exit 126 per §8, listing every
candidate tried. The resolver never picks a nested/helper binary (§6).

## 5. Relative paths and working directory

- All resolution is relative to `tl-run`'s inherited current working
  directory, exactly as typed: `Foo.app`, `./Foo.app`, `../Foo.app`,
  `apps/Foo.app` all work. `R` keeps the user's prefix (no
  `realpath()`/absolutisation), so diagnostics and the `argv[0]`
  invariant stay in the user's own terms. Symlink components in the
  prefix are preserved textually and resolved by the OS at `open` time.
- `tl-run` **never `chdir`s** — not into the bundle, not anywhere. The
  guest inherits the host cwd unchanged, as with plain files (Agent 13
  §2). This differs from LaunchServices (`open` launches with cwd `/`),
  intentionally: `tl-run` is a CLI tool, and `Foo.app`-relative guest
  file access must behave as if the user ran the binary by path.
  Consequently there is no window in which a relative `R` could be
  opened against the wrong directory.
- Running from inside a bundle works by the same rules:
  `cd Foo.app && tl-run .` → `B = "."`, stem empty, candidates come from
  `./Contents/Info.plist` / `./Contents/MacOS/<sole|plist>` and
  `./<flat>`; a modern bundle with a plist or a sole `MacOS` file
  resolves, a stem-only bundle does not (no name to derive) and fails
  with the tried list showing `./…` candidates.
- No `PATH` search: a bare `Foo` (no slash) is still relative to cwd,
  never looked up in `PATH`, matching today's `fopen("Foo")` semantics.
  No `~` expansion (the shell's job). Spaces in one argv token are fine.

## 6. Nested bundles

Resolution is a pure function of the one typed directory `B` — it never
scans children, never globs `*.app`, and never recurses:

| Typed path | Result |
|---|---|
| `Outer.app` (outer exec missing, but `Outer.app/Contents/Frameworks/Helper.app` exists) | **Fail 126** with Outer's tried list. Helpers are never substituted. |
| `Outer.app/Inner.app` | Inner bundle resolved on its own: `Outer.app/Inner.app/Contents/MacOS/<exec>` etc. |
| `Outer.app/Contents/Frameworks/Helper.app` | Helper bundle resolved the same way. |
| `Outer.app/Contents/MacOS/Helper.app` | Same — any depth works, by the identical rules. |
| `Outer.app/Contents/MacOS/Outer` | Plain file → direct mode (§3.1), no bundle logic. |

This keeps `tl-run <path>` predictable: the bundle you name is the
bundle you get; there is no "find the app inside" magic to surprise the
user or to make failures undebuggable.

## 7. Guest `argv[0]` choice

**Guest `argv[0]` is `T`, byte-for-byte as typed — including any
trailing slash.** Resolution changes only the host path handed to the
loader (`R`), never the guest argv array. `tl-run Foo.app/ a b` →
guest sees `argc=3`, `argv[0]="Foo.app/"`, `argv[1]="a"`, `argv[2]="b"`.

Rationale (rejected alternatives in §11):

- One invariant across file and bundle modes: "guest `argv[0]` is the
  token after `tl-run`, verbatim" (Agent 13 §2, Agent 12 R1). Tests for
  the `args` guest assert the typed token either way; a bundle-only
  special case would make golden output mode-dependent for no CLI gain.
- Zero code churn: `main()` already builds guest argv from
  `argv + start`; only the `path` argument to `run_mode()` changes.
- Usage messages print what the user typed (`Usage: Foo.app …`), which
  is the least surprising CLI behaviour.

Consequence, stated plainly: guest code that derives its location from
`argv[0]` (e.g. `dirname(argv[0])/../Resources`) will look relative to
the `.app` directory, not relative to `Contents/MacOS/`. Likewise, a
test expecting byte-identical stdout between bare-exec launch
(`…/Contents/MacOS/Foo`) and bundle launch (`Foo.app`) cannot hold for
any guest that prints `argv[0]` or a function of it (even
`basename(argv[0])`: `Foo` vs `Foo.app`) — such tests need per-form
goldens, differing only in the `argv[0]`-derived token. Bundle-aware
resource lookup in a real guest goes through `NSBundle`/`CFBundle`,
which `tl-run` does not implement — that is a framework-emulation
question for other agents, not something path resolution should fake by
rewriting `argv[0]`. No compensating environment variable (e.g. the
bundle or exec path) is defined by this document; if a later agent
needs one, it must define it explicitly rather than overloading
`argv[0]`.

## 8. Errors and exit codes

One line on stderr, prefixed `tl-run: `, nothing on stdout (Agent 13 §6).
`T` in messages is the token as typed; `R` is the resolved host path.

| Condition | Exit | Message |
|---|---|---|
| No target token | 2 | unchanged usage (Agent 13 §5) |
| `stat(B)` → `ENOENT`/`ENOTDIR` | 127 | `tl-run: no such file or directory: <T>` |
| `stat(B)` → other type / `ELOOP` / `EACCES` | 126 | `tl-run: not a regular file or app bundle: <T>: <strerror>` |
| Joined candidate exceeds `PATH_MAX` | 126 | `tl-run: path too long: <T>` |
| Directory, no candidate is a regular file | 126 | `tl-run: app bundle has no executable: <T> (tried: <c1>, <c2>, …)` — every generated candidate, in order, deduplicated |
| Resolved exec is a regular file but not executable (`access(R, X_OK)` fails) | 126 | `tl-run: executable in app bundle is not executable: <R>` |
| `R` loads but is not arm64 Mach-O | 126 | existing loader diagnostic naming `R` (unchanged text) |

Example failure (note the full tried list — it is the primary debugging
aid and must stay on the single error line):

```console
$ tl-run Foo.app
tl-run: app bundle has no executable: Foo.app (tried: Foo.app/Contents/MacOS/Foo, Foo.app/Foo)
```

Guest exit-code pass-through and signal behaviour are unchanged
(Agent 13 §5). Translator diagnostics never appear on stdout.

## 9. Worked examples

`R` = file loaded; `argv[0]` = guest `argv[0]`; all assume the guest
Mach-O is arm64 and otherwise runnable.

| # | Invocation | Classification | R | Guest `argv[0]` | Outcome |
|---|---|---|---|---|---|
| 1 | `tl-run Foo.app` | dir, modern, plist names `Foo` | `Foo.app/Contents/MacOS/Foo` | `Foo.app` | runs candidate 1 |
| 2 | `tl-run Foo.app/` | dir (B=`Foo.app`) | `Foo.app/Contents/MacOS/Foo` | `Foo.app/` | runs; slash kept only in `argv[0]` |
| 3 | `tl-run ./Foo.app arg` | dir, relative | `./Foo.app/Contents/MacOS/Foo` | `./Foo.app` | runs, cwd unchanged |
| 4 | `tl-run ../Foo.app` | dir, relative | `../Foo.app/Contents/MacOS/Foo` | `../Foo.app` | runs |
| 5 | `tl-run Foo.app/Contents/MacOS/Foo` | regular file | as typed | as typed | direct mode, no plist read |
| 6 | `tl-run Foo.app/Contents` | dir, no candidates exist | — | — | 126, tried list shows `Foo.app/Contents/Contents/…` forms |
| 7 | `tl-run "My App.app"` | dir, stem `My App`, plist exec `MyApp` | `My App.app/Contents/MacOS/MyApp` | `My App.app` | plist wins over stem |
| 8 | `tl-run Legacy.app` (flat: `Legacy.app/Legacy`, `Legacy.app/Info.plist`) | dir, no `Contents/` | `Legacy.app/Legacy` | `Legacy.app` | candidate 4 (or 3) |
| 9 | `tl-run Payload/Foo.app` (iOS-style flat) | dir | `Payload/Foo.app/Foo` | `Payload/Foo.app` | candidate 4 |
| 10 | `tl-run Outer.app` (only `…/Frameworks/Helper.app` inside) | dir, outer exec absent | — | — | 126; helper never substituted |
| 11 | `tl-run Outer.app/Inner.app` | dir (Inner) | `Outer.app/Inner.app/Contents/MacOS/Inner` | `Outer.app/Inner.app` | Inner runs |
| 12 | `tl-run LinkToFoo` (symlink → `Foo.app`) | dir via symlink | `LinkToFoo/Contents/MacOS/Foo` | `LinkToFoo` | runs; suffix not required |
| 13 | `tl-run Missing.app` | stat `ENOENT` | — | — | 127 |
| 14 | `tl-run Foo` (no such file/dir; `Foo.app` exists) | stat `ENOENT` | — | — | 127; `.app` is **not** auto-appended |
| 15 | `tl-run hello` | regular file | `hello` | `hello` | unchanged direct mode |

## 10. What the resolver must not do

- Search inside the bundle (no child scan, no glob, no recursion, §6).
- Auto-append `.app`, strip `.app` from the typed path to go hunting,
  or probe sibling paths.
- `chdir` into the bundle or anywhere else; absolutise/`realpath` `R`.
- Spawn subprocesses (`open`, `plutil`, `defaults`, a shell) or consult
  `PATH`; expand `~`.
- Construct case-folded variants (`contents/macos/…`). Construction is
  exact-case `Contents/MacOS/...`; on a case-insensitive APFS volume
  the OS may still open a differently-cased on-disk layout — that is
  the filesystem's business, not a second candidate.
- Treat `.framework`/`.kext`/`.dSYM` directories specially: given as
  `T` they are probed as bundle roots, find no candidate, and fail 126
  with the tried list. Only `.app`-style layouts (modern or flat) are
  in scope.
- Write anything (no plist caches, no temp files); resolution is
  read-only `stat`/`opendir`/`fopen`.

## 11. Rejected alternatives

- **`argv[0] = R`** (resolved `Contents/MacOS/<exec>`): matches what a
  native `execve` of the inner binary would see, and would make
  `argv[0]`-relative resource paths work. Rejected: it breaks the
  Agent 13 §2 / Agent 12 R1 invariant for bundle mode only, makes
  `args`-style golden tests path-dependent, and `tl-run` file mode
  already promises "as typed". Resource location belongs to bundle/
  framework emulation, not argv rewriting (§7).
- **`argv[0] = <exec> basename`**: matches `PATH`-invocation convention
  but discards location entirely and still breaks the as-typed invariant.
- **Recursive/first-found search inside an outer bundle**: convenient
  when the outer exec is missing, but silently runs a different program
  than named. Rejected (§6) — fail with the tried list instead.
- **Hard-fail when a plist names a missing exec**: stricter, but makes
  slightly-inconsistent bundles (common in repacks) unrunnable when a
  stem/flat/sole candidate is right there. Fall-through with a fixed
  deterministic order (§4) is the CLI-friendly choice; tests pin it.
- **Require the `.app` suffix**: breaks symlink aliases and renamed
  bundles (example 12) for no safety gain — classification is by
  `stat` type, and a directory that yields no candidate fails 126
  regardless of name.

## 12. Implementation checklist

1. Add `resolve_target()` (§1) built from `stat`, trailing-suffix
   stripping (§2), the §4 candidate builder (including the minimal plist
   extractor and the sole-file `opendir` count), and §8 diagnostics.
   Allocate joins dynamically or check against `PATH_MAX`; never
   truncate.
2. In `main()`, resolve `argv[start]` → `R`; on failure return the
   resolver's 127/126 immediately (before `load_file`). On success call
   `run_mode(R, gargc, gargv)` with `gargv` untouched. Apply the same
   call in `info`/`imports` modes if/when they accept bundles.
3. Update `usage()` text only if bundle targets are advertised there;
   guest-arg, env (`TL_*` stripping per Agent 13 §2), and exit-code
   pass-through behaviour are unchanged.

## 13. Tests (minimum matrix)

Build fixtures from the existing `args` guest so `argv[0]` is directly
observable (copy `testdata/args.arm64` into place; `chmod +x` bundle
execs). Each case asserts stdout, stderr (empty on success), and exit
code, following Agent 12 conventions:

- §9 examples 1–5, 7–9, 11, 12, 15 succeed with guest `argv[0]` equal to
  the typed token (example 2 pins the kept trailing slash).
- Example 6 and a bundle whose `MacOS/` holds two non-matching files:
  exit 126, stderr is the single `app bundle has no executable:` line
  with the expected tried list, stdout empty.
- Examples 10, 13, 14: exit 126 / 127 / 127 respectively, stdout empty.
- Plist-named exec missing but stem exec present → stem runs (§4
  fall-through); flat bundle with root `Info.plist` only → flat exec runs.
- `cd` into a modern bundle and `tl-run .` → runs via plist/sole-file
  candidate; guest cwd-dependent file access still resolves relative to
  the invocation directory, not the bundle.
- Missing plain file (`tl-run ./nope`) → 127 (pins the §3 alignment).
