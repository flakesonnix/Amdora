# 13 — CLI Design (v1)

Simple command-line front end for the translation layer. Three commands, no
config files, no sub-command discovery. All configuration is via argv and
environment variables (see §4).

## 1. Commands

| Command | Purpose |
|---|---|
| `tl-run <arm64-binary> [args...]` | Run an arm64 binary under translation. |
| `tl-info <binary>` | Print static info about one binary. Does not run it. |
| `tl-list-imports <binary>` | Print imported symbols/libraries of one binary. Does not run it. |

Common rules:

- Exactly one `<binary>` argument is required for every command.
- Unknown options are an error (exit 2), never silently ignored.
- `--help` / `-h` prints usage to stdout and exits 0. `--version` prints
  `tl-run 1.0` style line (tool name + version) to stdout and exits 0.
- No binary is read from stdin in v1; `-` is not a valid binary path.

## 2. `tl-run`

```
tl-run <arm64-binary> [args...]
tl-run [options] <arm64-binary> [--] [args...]
```

- Options are recognised only before `<arm64-binary>`. Everything after the
  binary path is a guest argument, passed verbatim (including values that
  start with `-`). `--` before guest args is accepted and stripped, for
  binaries whose path itself starts with `-`.
- v1 options: `--help`, `--version` only. All tuning/control is via env vars
  (§4) so there is a single, testable configuration surface.
- The binary must exist, be readable/executable, and be an arm64 binary the
  loader accepts; otherwise exit 126 (not executable / wrong arch / bad
  format) with a one-line `tl-run:` error on stderr. Missing file: 127.
- Guest argv[0] is the binary path exactly as given on the command line.
  Guest environment is inherited unchanged, except the `TL_*` variables in
  §4 are consumed by `tl-run` and removed from the guest environment so
  guests cannot observe or fake translator settings.
- Guest stdin/stdout/stderr are inherited untouched — they are the guest's,
  byte for byte. Translator diagnostics never go to stdout (see §6).

## 3. `tl-info` and `tl-list-imports`

```
tl-info <binary>
tl-list-imports <binary> [--lib <library>]
```

`tl-info` prints (stdout, one `key: value` per line, in this order, omitting
unknown fields):

```
file:        <path as given>
format:      mach-o | elf
arch:        arm64
bits:        64
type:        executable | dylib | object
entry:       0x<hex>          (executables only)
min_os:      <version>        (or "unknown")
linked:      <library>, ...   (comma-separated, or "none")
imports:     <count>
exports:     <count>          (dylibs/objects only)
```

`tl-list-imports` prints one import per line to stdout:

```
<library> <symbol>
```

in file order, duplicates kept. With `--lib <library>`, only imports from
that exact library name are printed. If there are no imports it prints
nothing and exits 0 (absence of imports is not an error).

Both commands fully parse the binary before printing anything: a malformed
or unsupported file prints one `tl-info:`/`tl-list-imports:` error line to
stderr and exits 126, with no partial output on stdout.

## 4. Environment variables

All optional. Invalid values (non-numeric, negative, empty) are a startup
error: one `tl-run:` line on stderr, exit 2, nothing runs.

| Variable | Values | Default | Effect |
|---|---|---|---|
| `TL_TRACE` | `0`/`false`/`off` (off), `1`/`true`/`on` (on); also `steps`, `imports`, `all` | off | Trace log to stderr (§6). `steps` = per-step count lines only; `imports` = import resolutions only; `all` = both. |
| `TL_TRACE_IMPORTS` | `0`/`1` (or `false`/`true`, `off`/`on`) | off | Shorthand for `TL_TRACE=imports`. If both are set, `TL_TRACE` wins. |
| `TL_MAX_STEPS` | non-negative integer (decimal), `0` = no limit | `0` | Maximum guest instructions/steps to execute. Exceeding it stops the guest (exit 124). |

Notes:

- Boolean parsing is case-insensitive. Any other value in `TL_TRACE` /
  `TL_TRACE_IMPORTS` is invalid (exit 2).
- These three variables affect `tl-run` only; `tl-info` and
  `tl-list-imports` ignore them (except that `TL_TRACE*` has no effect —
  they never execute guest code).
- `TL_TRACE=1` is an alias for `TL_TRACE=all`.

## 5. Exit codes

`tl-run` exit code is the guest's exit code when the guest exits normally
(0–255 passed through unchanged), otherwise:

| Code | Meaning | Applies to |
|---|---|---|
| 0 | Success (`--help`/`--version`, or guest exited 0) | all |
| 1 | Internal translator error (crash in translator, not guest). A guest exit of 1 is indistinguishable and passes through as 1. | `tl-run` |
| 2 | Usage error: bad/missing args, unknown option, invalid env var | all |
| 124 | `TL_MAX_STEPS` exceeded — guest killed, treated like `timeout(1)` | `tl-run` |
| 126 | Binary exists but cannot be executed: not executable, not arm64, bad/unsupported format, load failure | all |
| 127 | Binary file not found | all |

Signal termination: if the guest dies by signal, `tl-run` re-raises the same
signal on itself so a shell/parent sees the identical death (standard
unix convention) — no synthetic exit code. If that is impossible, exit
`128 + signum`.

`tl-info` / `tl-list-imports`: 0 on success, 2 usage, 126 parse failure,
127 not found. There is no guest, so there is no pass-through.

## 6. Output format

- **Guest I/O** (`tl-run` only): guest stdout → real stdout, guest stderr →
  real stderr, untouched. This is the only thing that may appear on stdout
  during `tl-run`.
- **Translator diagnostics**: stderr only, always prefixed `tl-run: ` (or
  `tl-info:` / `tl-list-imports:`), one line per event, plain text, no
  colour, no timestamps. Nothing translator-originated goes to stdout, so
  `tl-run prog > out` captures exactly the guest's output.
- **Trace lines** (stderr, only when tracing is on):

  ```
  tl-run: trace: step <n> pc=0x<hex>          (TL_TRACE=steps|all, every 100000 steps)
  tl-run: trace: import <library> <symbol> -> 0x<hex>   (TL_TRACE=imports|all, per resolution)
  ```

  Step traces are sampled (every 100,000 steps) to keep log volume sane in
  v1; import traces print once per distinct symbol resolution, not per call.
- **Errors**: exactly one line on stderr, e.g.
  `tl-run: TL_MAX_STEPS exceeded (1000000)`, `tl-info: not an arm64 binary: <path>`.
  No stack traces in v1.

## 7. Examples

```sh
tl-run ./hello                      # run it
tl-run ./hello --verbose out.txt    # args after binary are guest args
TL_TRACE=imports tl-run ./hello 2>trace.log
TL_MAX_STEPS=1000000 tl-run ./busy_loop; echo "exit=$?"   # -> 124
tl-info ./hello
tl-list-imports ./hello --lib /usr/lib/libSystem.B.dylib
```

## 8. Explicitly out of scope for v1

JSON/structured output flags, config files, `tl-run` emulation options
(cpu features, memory limits beyond `TL_MAX_STEPS`), debugging attach,
and reading the guest binary from stdin. Add flags only when a real need
appears; env vars are the v1 control plane.
