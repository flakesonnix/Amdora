# 08 — libSystem / BSD symbols: trampoline vs. emulate

Scope: Mach-O imports from `libSystem.B.dylib` (BSD/libc surface) in guest
apps. Assumption: guest code is loaded **in-process** on the host (native
or JIT-translated to host CPU). If a future mode runs the guest out-of-process,
no guest pointer is ever a valid host pointer — every item below marked
with an identity check (`*`/`†`) becomes copy-in/copy-out.

## Resolution order

For each bound/lazy symbol (`__stubs` / lazy symbol pointers), strip the
Mach-O leading `_`, then resolve in this order, caching the result:

1. **TL emulation wrapper** — symbols with ABI, opaque-object, or
   guest-state semantics (§3–4). Wrapper may itself call the host symbol.
2. **Real host symbol via trampoline** — resolved explicitly from the host's
   libSystem handle (`dlsym(hostLibSystem, name)`), *not* `RTLD_DEFAULT`
   (which could pick up the embedding app's interposed `open`/`malloc`).
   Redirect the guest stub/LSP slot to a thin thunk where ABI differs,
   or directly to the host function where it does not.
3. **Generic host `dlsym` fallback** — for libc-name symbols not in the
   first-30 table, if the signature is plainly scalar/pointer-passthrough.
4. **Stub returning 0** — §5. Never fail the load for an unresolved import.

## Trampoline vs. wrapper vs. emulate — decision rule

| Tier | Use when | Guest-pointer handling |
|---|---|---|
| **T: direct trampoline** | Signature is scalars/host-fds only, or pointers already proven host-valid; sizes/endianness/alignment identical; no guest TLS, `FILE*`, callback, varargs, or struct-by-value involved. | None beyond the check in §2 where a pointer arg exists. |
| **W: wrapper around host symbol** | Host semantics are right but the *call boundary* differs: varargs, path/string/struct args, flag translation, `FILE*` mapping, out-params, return-pointer translation. | Validate (and if not identity, copy) each pointer; translate flags/structs; convert guest `errno` ↔ host `errno`. |
| **E: full emulation** | Host symbol would mutate the wrong state or return the wrong address space: `exit`/`_exit`/`abort`, `mmap` (guest VA), `__error` (guest errno TLS), `atexit` handler list. | TL owns the guest-visible state, backed by host calls underneath. |

When in doubt, drop a tier (T→W→E). A wrapper that validates pointers and
then calls the host function is the safe default for anything taking a
`char*` or struct pointer.

## Guest-pointer identity check

Guest pointer **equals** host pointer **iff** all of these hold — check,
never assume:

1. The range `[ptr, ptr+len)` lies inside a registered guest mapping
   (loader segments `__TEXT`/`__DATA`/`__LINKEDIT`, guest heap arena,
   guest `mmap` reservations) recorded in TL's region registry.
2. That mapping is in fact identity-mapped in the host process
   (host VA == guest VA, page-aligned), confirmed from the registry,
   not inferred from numeric equality with some host allocation.
3. Permissions suffice: readable for in-params, writable for out-params.
4. Alignment matches the pointee type; `len` never crosses an unmapped
   page. For C strings, scan bounded by the containing mapping's end,
   not unbounded `strlen` on an unchecked pointer.
5. Struct layout compatibility is verified separately: identity of
   address does **not** imply `stat`/`timespec`/`timeval` layouts,
   `off_t`/`time_t` widths, or padding match host headers, esp. for a
   32-bit guest. Copy field-by-field when layouts differ.

If any check fails: copy in, call host, copy out (for out-params/results),
and free/return guest-memory appropriately. `malloc`'d return values
likewise only pass through untouched under tiers T† below.

## First 30 symbols to support

Priority order for bring-up (a working hello-world + file I/O + allocation
needs roughly the top two-thirds; the rest unblock real apps). `T†` =
trampoline only while guest and host share one heap (see note under table).

| # | Symbol | Tier | Notes |
|---:|---|---|---|
| 1 | `_exit` | E | Flush TL/guest state, then host `_exit(status)`. |
| 2 | `exit` | E | Run guest `atexit` handlers LIFO, flush guest streams, then as `_exit`. Host `exit` would run host handlers and flush host stdio only. |
| 3 | `abort` | E | Flush, raise `SIGABRT` on host. |
| 4 | `atexit` | E/W | Register handler in TL's guest list (handler is guest code; don't blindly hand it to host `atexit` unless execution is native same-ABI). |
| 5 | `write` | W* | Validate buf range; fd is host fd (shared fd space). |
| 6 | `read` | W* | Validate buf writable before call. |
| 7 | `open` | W | Path pointer check; flags translation; 3rd `mode` arg present iff `O_CREAT` — varargs, so never direct-trampoline. |
| 8 | `close` | T | Scalar fd. |
| 9 | `lseek` | T/W | T only if guest `off_t` == host `off_t`; else W with widen/narrow. |
| 10 | `malloc` | T† | Host allocator while heap is shared. |
| 11 | `free` | T† | Must pair with #10; guard against freeing non-heap pointers. |
| 12 | `realloc` | T†/W | Same heap caveat; NULL/zero-size semantics pinned to host. |
| 13 | `calloc` | T† | Overflow check (`nmemb*size`) before delegating. |
| 14 | `memcpy` | T* | Identity/range check both buffers; overlap is UB (guest may still do it — `memmove` fallback). |
| 15 | `memmove` | T* | As #14, overlap legal. |
| 16 | `memset` | T* | Range check dst. |
| 17 | `strlen` | T* | Bounded scan to mapping end; fault → return up to fault as TL error, not crash. |
| 18 | `strcpy` | W* | Src bounded scan; dst writability; no length known — validate dst mapping generously. |
| 19 | `strcmp` | T* | Bounded compare within both mappings. |
| 20 | `printf` | W | Varargs: format-string check, guest `va_list` promotion per guest ABI, `%s` args are guest pointers. Forward via host `vfprintf(stdout)`. |
| 21 | `fprintf` | W | Map guest `FILE*` → host `FILE*` (table; `stdin/stdout/stderr` pre-seeded). |
| 22 | `sprintf` | W | Dst pointer check + `%s`/varargs as #20. |
| 23 | `snprintf` | W | Dst check, truncation semantics from host, return value as-is. |
| 24 | `puts` | W* | String check, then host `puts`. |
| 25 | `mmap` | E/W | Requested guest addr must be honoured from the guest reservation: `MAP_FIXED_NOREPLACE` at guest VA when identity-mapped, else guest arena + record region. Never return a bare host-chosen VA as a guest pointer. |
| 26 | `munmap` | W | Address must be a recorded guest mapping; deregister on success. |
| 27 | `getpid` | T | Scalar, same process ⇒ identical result. |
| 28 | `getenv` | W | Host result is a *host* pointer into `environ`: pass through only under identity mapping; otherwise copy into guest memory and return guest pointer. Lifetime differs — note it. |
| 29 | `__error` | E | Return pointer to **guest** per-thread errno cell; sync guest↔host `errno` at every trampoline/wrapper boundary. Host `__error` alone would give guest code the host TLS cell. |
| 30 | `perror` | W | String check + guest errno → message via host `fprintf(stderr,…)`. |

`*` = trampoline only after the §2 identity check passes; otherwise
copy-in/copy-out wrapper. Next batch after these 30: `fopen/fclose/fread/
fwrite/fputs/fgets`, `strncpy/strcat/strncmp/memchr`, `clock_gettime/time`,
`stat/fstat/lstat`, `isatty`, `dup/dup2`, `pipe`.

### Group notes

- **malloc family (10–13):** trampolining to the host allocator is correct
  *only* while guest and host share address space and heap — which is
  exactly the identity-mapped case. If the guest ever gets its own arena,
  these become E (TL guest heap over a reserved `mmap` region) and #25's
  bookkeeping must know about it. Mixing guest-arena pointers with host
  `free` is the classic corruption bug here; T† is a deliberate, flagged
  shortcut, not an oversight.
- **printf family (20–24):** the three hazards are varargs layout, `%s`
  guest pointers, and guest `FILE*` identity — all boundary problems, so
  all are W even when the underlying format engine is the host's.
- **`open` (7):** flag *values* differ across BSD variants — translate
  bit-by-bit, don't pass through; `mode` only consumed when `O_CREAT`.
- **Errno (29):** every wrapper translates `errno` after the host call and
  every entry syncs it in, so guest code reading `errno` sees its own cell.

## Fallback stub + `TL_TRACE_IMPORTS`

Unresolved non-weak imports get a generated stub so loading never aborts
on a missing symbol:

- Zero the integer return register/class (`rax`/`x0`), zero vector return
  (`xmm0`/`v0`) where the presumed signature returns a double/float, and
  zero the hidden `sret` buffer if the call site passes one. `return 0` is
  the contract; pointer/struct-returning stubs therefore return NULL-ish 0 —
  acceptable for a stub, and the trace (below) is how it gets found.
- **Weak imports are exempt from warning:** resolving to 0 is their
  defined behaviour (`__LINKEDIT` weak-bind), not a missing feature.
- `TL_TRACE_IMPORTS` gating (parsed once at startup):
  - unset or `0`: silent stubbing; per-symbol call counts still kept.
  - `1`: one warning per symbol, first call only:
    `[TL][import-missing] libSystem symbol 'foo' stubbed -> 0 (bind site 0x…, calls so far N)`
    to stderr. Rate-limiting by symbol keeps hot loops readable.
  - `2`: warn on every call (debugging a specific callsite; can be very
    noisy — combine with a guest-PC filter if counts explode).
- Stubs stay installed even after a later fix lands in the table without a
  loader restart only if resolution is re-run; normally resolution happens
  once at load, so new support requires rebind/restart. Cache the resolved
  pointer per stub slot and make resolution thread-safe (lazy binding can
  race).

## Smoke checks (acceptance for this layer)

1. Hello world: `printf`/`puts` output byte-identical to host run.
2. `write`/`read` round-trip on a temp file via `open`/`lseek`/`close`.
3. `malloc`/`realloc`/`calloc`/`free` churn incl. `realloc` growth;
   `memcpy`/`memset`/`strlen`/`strcpy` on buffers at mapping edges
   (last byte of a page) — no host crash, correct TL error instead.
4. `snprintf` truncation return value; `fprintf(stderr,…)` lands on stderr.
5. Guest `exit(3)` runs guest `atexit` handler, flushes output, exit code 3.
6. Unknown import: runs, returns 0, prints exactly one warning with
   `TL_TRACE_IMPORTS=1` and none with it unset.
