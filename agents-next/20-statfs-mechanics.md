# 20 — `getmntinfo` / `statfs$INODE64`: resolver remap verified, two members still broken

| | |
|---|---|
| Agent | 20/50 — statfs-family mechanics |
| Scope | `statfs`/`fstatfs`/`getfsstat`/`getmntinfo` (+`_r_np`, `*64` spellings): is the current `tl` `$INODE64` resolver remap correct, and what translation (if any) remains? Empirical verification on the host, then a spec. |
| Inputs | `agents-node/18-node-syscalls.md` §3.3/§3.5/§4.4/§8 (the `stat` trap and its proposed remap table), `src/tl.c` `resolve_symbol` (l.202–251, remap table l.220–225), `host_call_dispatch` generic path (l.1187ff.) and its `dlsym` special case (l.1169ff.) — line numbers as of writing; concurrent edits to `tl.c` may shift them |
| Host | x86_64, macOS 15.8.5 (24H350), CommandLineTools SDK 15.5, Apple clang 17.0.0. Mount table at probe time: 9 mounts, root = apfs on `/dev/disk2s4s1`. Counts/sizes of mounts will drift; layouts will not. |

**Verdict in one paragraph:** the remap already in `tl.c` for `statfs`,
`fstatfs`, `getfsstat` is **correct and sufficient** — verified three ways
(host layouts, host runtime buffer writes, and live arm64 guests under
`tl-run`). But `getmntinfo` and `getmntinfo_r_np` are **missing from the
remap table** (agent 18's proposed table in §3.3 omitted them, and the
implementation followed it), so today an arm64 guest's `_getmntinfo` binds
the x86_64 **legacy 336-byte** entry point and silently reads garbage
fields while returning a plausible count. That is a live, silent bug of
exactly the class agent 18 §3 found for `stat`. The fix is two resolver
table rows — **no struct translation, no wrapper, no `bufsize` rescaling
is needed** in tl's current in-process model (§6). The `*64` spellings
work today only by accident of host aliases (§3); add them explicitly so
they stop depending on deprecated symbols surviving.

---

## 1. Method (all claims [verified] unless marked [src]/[man])

1. **Layout probe** compiled for three targets and compared value-for-value:
   x86_64 default (`$INODE64` view), x86_64 with `-D_DARWIN_NO_64_BIT_INODE`
   (legacy view), arm64 (values read from the `__DATA,__vals` section of the
   cross-compiled binary via `otool`, since it cannot run here).
2. **Host runtime probe**: `dlsym` every spelling from libSystem, call each
   variant into `0xAA`-sentinel buffers / big buffers and decode the results
   under both layout hypotheses; check written extents, entry strides
   (entry 0 and entry 1), counts, and errno parity.
3. **Symbol inventory**: `libSystem.B.tbd` export blocks per target.
4. **Live guest probes under this repo's `tl-run`**: three throwaway arm64
   guests (linked against libSystem the way `tests-src/*.c` are) calling,
   respectively, `statfs`+`getfsstat`+`getmntinfo`; `fstatfs`+`statfs64`+
   `fstatfs64`+`getfsstat64`+`getmntinfo_r_np`; and `statvfs` (scope bound).
   Run with `TL_TRACE_IMPORTS=1` to record which host address each guest
   import actually bound.

---

## 2. Layouts [verified]

`sys/mount.h`: `struct statfs` is `__DARWIN_STRUCT_STATFS64` when
`__DARWIN_64_BIT_INO_T` (the `sys/cdefs.h` suffix machinery agent 18 §3.3
documents for `stat` applies verbatim: arm64 ⇒ `__DARWIN_ONLY_64_BIT_INO_T==1`
⇒ suffix is empty ⇒ guest imports plain `_statfs`; x86_64 modern ⇒ suffix
`$INODE64`; x86_64 legacy ⇒ plain name, 32-bit-era struct).

| field | arm64 guest = x86_64 `$INODE64` | x86_64 plain = legacy |
|---|---|---|
| `f_bsize` | u32 @0 | i64 @8 |
| `f_iosize` | i32 @4 | i64 @16 |
| `f_blocks` / `f_bfree` / `f_bavail` | u64 @8 / 16 / 24 | i64 @24 / 32 / 40 |
| `f_files` / `f_ffree` | u64 @32 / 40 | i64 @48 / 56 |
| `f_fsid` (`fsid_t` = `int32_t[2]`) | @48 | @64 |
| `f_owner` | u32 @56 | u32 @72 |
| `f_type` | u32 @60 | i16 @78 (after `f_reserved1` @76) |
| `f_flags` | u32 @64 | i64 @80 |
| `f_fssubtype` | u32 @68 | — (no such field) |
| `f_fstypename` | char[16] @72 | char[15] @104 |
| `f_mntonname` | char[1024] @88 | char[90] @119 |
| `f_mntfromname` | char[1024] @1112 | char[90] @209 |
| `f_flags_ext` / `f_reserved` | u32 @2136 / u32[7] @2140 | `f_reserved3` char @299, `f_reserved4` i64[4] @304 |
| head | — | `f_otype` i16 @0, `f_oflags` i16 @2 |
| **sizeof / align** | **2168 / 8** | **336 / 8** |

Measured identically on arm64 and x86_64-`$INODE64`, element for element
(2168, 0, 4, 8, 16, 24, 32, 40, 48, 56, 64, 72, 88, 1112, 60, 68, 2136, 2140,
profile flags 1/1) — agent 18 §3.5's numbers are confirmed exactly. Note
`MNAMELEN` is 1024 in the 64-bit view and 90 in legacy: the name truncation
in the legacy layout is lossy at the source (relevant only to the §6.4
contingency conversion).

This is a *worse* skew than `stat` (2168 vs 336, ratio 6.45×, and every
field after offset 0 at a different offset), and it is array-shaped for
`getfsstat`/`getmntinfo`: a wrong entry point corrupts not just fields but
the stride itself (§4).

## 3. Host symbol matrix [verified: `dlsym` + tbd]

| guest name (arm64 import) | host plain | host `$INODE64` | host `*64` | notes |
|---|---|---|---|---|
| `statfs` | distinct fn, legacy writes | **exists** (libsystem_kernel, x86-only tbd block) | `statfs64` **==** `statfs$INODE64` (same address) | kernel trio behaves like `stat` (agent 18 §3.3) |
| `fstatfs` | distinct, legacy | **exists** (kernel, x86-only) | `fstatfs64` **==** `fstatfs$INODE64` | |
| `getfsstat` | distinct, legacy | **exists** (kernel, x86-only) | `getfsstat64` **==** `getfsstat$INODE64` | |
| `getmntinfo` | distinct, legacy (libsystem_c) | **exists** (libsystem_c, x86-only block: `'_getmntinfo$INODE64'`, tbd l.1270) | `getmntinfo64` is a **distinct function** (different address, different static buffer) delivering the same 2168 layout [verified §4] | wrapper in libc, not a kernel alias — hence no address equality |
| `getmntinfo_r_np` | distinct, legacy | **exists** (`getmntinfo_r_np$INODE64`, same tbd block) | *no `*64` name* (`dlsym` = NULL) | |
| `statvfs`/`fstatvfs` | plain, correct | `statvfs$INODE64` = NULL | — | **not in this family**: `struct statvfs` is 64 B, byte-identical on both arches [verified §2 probe], plain symbol exported for both targets. Do not remap (§6.5). |

Two consequences:

- For the kernel trio, a guest import spelled `statfs64` resolves correctly
  on this host *even with no remap row*, because the host `statfs64` symbol
  **is** `statfs$INODE64`. Correctness by alias, not by design.
- `getmntinfo64` cannot even be linked by an arm64 guest: it appears only
  in the x86_64 tbd block, and `ld` rejects `_getmntinfo64` for arm64
  [verified]. It can still arrive via a guest `dlsym("getmntinfo64")`
  string — which tl's `dlsym` special case routes through the same
  `resolve_symbol` (`tl.c:1169ff.`), so a table row covers both paths.

Also verified absent: no `$UNIX2003`/`$NOCANCEL`/`$1050` variants of any of
these names exist in the tbd (arm64 is `ONLY_UNIX_CONFORMANCE`, so guests
never emit them for this family). No suffix-stripping is needed here; the
agent-18 §7 suggestion to strip suffixes on retry remains a general
resolver concern, not a statfs one.

## 4. Host runtime evidence [verified]

Probing `/` (apfs, `f_bsize` 4096, `f_blocks` 488327436) and `/dev`
(devfs, 512) through each variant:

- **Written extent (0xAA sentinel):** plain `statfs` never touches bytes
  ≥304 (`f_reserved4` stays `0xAA`; last written byte ≈302). `statfs$INODE64`
  (and `statfs64`, bit-identical results) overwrites exactly 2168 bytes —
  byte 2167 `0xAA→0x00`, byte 2168 untouched. Same for `fstatfs`. The right
  entry point fully initializes the guest's struct including trailing
  reserved fields; the wrong one leaves the tail as whatever the guest had.
- **Decoded sanity:** `$INODE64` decode of plain output gives `f_bsize@0=0`,
  empty `f_fstypename@72`/`f_mntonname@88` — every field garbage. Legacy
  decode of `$INODE64` output is equally meaningless. Correct-pair decodes
  agree across variants (root: `fstype='apfs' mnton='/' mntfrom='/dev/disk2s4s1'`,
  `f_type=26`, `f_flags=0x4480d001`, `f_fssubtype=1`, `f_owner=0`).
- **errno parity:** plain and `$INODE64` `statfs` on a nonexistent path both
  return −1/`ENOENT`. Entry-point choice affects only layout, not semantics.
- **`getfsstat` count/stride:** `getfsstat(NULL,0,MNT_NOWAIT)` returns 9 for
  plain, `$INODE64`, and `64` alike (signature is layout-neutral). With a
  138752-byte buffer: plain returns 9 with extent **3024 = 9×336**;
  `$INODE64` returns 9 with extent **19512 = 9×2168**. Entry 1 decodes sanely
  only at its variant's stride (devfs, `/dev`, bsize 512).
- **`getfsstat` bufsize semantics:** `$INODE64` with `bufsize=3360` returns
  **1** — i.e. `floor(bufsize/2168)` entries. The guest's `bufsize` is a
  *byte* count it computed as `n·sizeof(struct statfs)` (2168-stride); the
  `$INODE64` callee interprets the identical byte count identically. **No
  bufsize translation exists to do** once the right entry point is bound.
  (Under the plain entry point the same call returns 9, writes 3024 bytes,
  and reports success — the failure is silent, §5.)
- **`getmntinfo` stride:** plain array decodes sanely only at stride 336,
  `$INODE64` and `getmntinfo64` only at 2168 ([0]=apfs `/`, [1]=devfs `/dev`
  in both correct variants, all scalar fields equal). Repeat plain calls
  return the **same** static buffer; `$INODE64`/`64` use **different**
  static buffers, and an `$INODE64` call does not clobber the plain buffer
  (snapshot memcmp preserved) [man: `getmntinfo` "maintains ownership…
  may overwrite or free this buffer in subsequent calls"; `getmntinfo_r_np`
  allocates per call, caller frees]. Count is 9 for every variant — again
  the return value lies by omission.
- **Flags:** `MNT_WAIT=1`, `MNT_NOWAIT=2`, `MNT_DWAIT=4` (kernel constants,
  arch-invariant); `getmntinfo*` forwards them to `getfsstat` [man]. WAIT
  and NOWAIT both returned 9 in probes.

## 5. Through-`tl` verification [verified live]

Current `tl.c:220–225` remaps `statfs`, `fstatfs`, `getfsstat` to their
`$INODE64` names (tried first, plain as fallback, `tl.c:228–241`). It has
**no** row for `getmntinfo`/`getmntinfo_r_np` (agent 18 §3.3's proposed
table, l.218–222, likewise listed only `statfs/fstatfs/getfsstat/opendir`
for this family) and no `*64` rows for the statfs family. Live arm64
guests under the shipped `tl-run` (`TL_TRACE_IMPORTS=1`):

| guest import | binds to | guest-observed result | verdict |
|---|---|---|---|
| `_statfs` (guest1) | `statfs$INODE64` ✓ | r=0, bsize 4096, blocks/files correct, `apfs / /dev/disk2s4s1` | **PASS** |
| `_getfsstat` (guest1) | `getfsstat$INODE64` ✓ | `NULL,0`→9; fill→9; [1]=devfs `/dev` 512 | **PASS** |
| `_fstatfs` (guest2) | `fstatfs$INODE64` ✓ | apfs `/` 4096 | **PASS** |
| `_statfs64`, `_fstatfs64`, `_getfsstat64` (guest2) | host `*64` aliases == `$INODE64` ✓ | all correct | **PASS (by alias)** |
| `_getmntinfo` (guest1) | **plain legacy** ✗ | n=9 (plausible!), arr non-NULL, but `arr[0].f_bsize@0=0`, fstype/mnton empty | **FAIL — silent** |
| `_getmntinfo_r_np` (guest2) | **plain legacy** ✗ | n=9, `arr[0]/arr[1]` bsize 0, names empty; `free(arr)` itself fine | **FAIL — silent** |
| `_statvfs` (guest3) | plain ✓ | sizeof 64, f_bsize 1048576, f_blocks/f_files correct | **PASS** |

So the shipped remap is right where it exists, and the two missing rows
reproduce agent 18's `stat` failure mode exactly: correct return counts,
garbage fields, no crash. Affected guests are the `df`/`mount`-class tools
and any library enumerating mounts via `getmntinfo` (Node/libuv do **not**
use it — `uv_fs_statfs` calls `statfs` only, agent 18 §2 — which is why
this went unnoticed by Node-centric probing).

Adjacent observation (out of scope, one line): `opendir` from agent 18's
table is likewise absent from `tl.c`'s remap; the existing `readdir`
translator covers its symptom (agent 18 §3.6). Not pursued here.

## 6. Spec: remaining work

### 6.1 Required: two resolver rows (the whole fix)

In `resolve_symbol`'s remap table (`tl.c:220–225`), add:

```c
{"getmntinfo","getmntinfo$INODE64"},
{"getmntinfo_r_np","getmntinfo_r_np$INODE64"},
```

That is sufficient on this host: both `$INODE64` symbols exist (tbd
x86-only block, libsystem_c), both verified §4 to deliver the 2168 layout
the arm64 guest indexes by. `TL_TRACE_IMPORTS` should then show
`import _getmntinfo -> host …` at the `$INODE64` address (shared-cache
slide makes absolute addresses boot-stable here, but acceptance is by
guest-observed values, §7).

### 6.2 Recommended: explicit `*64` rows (correct today, fragile by alias)

```c
{"statfs64","statfs$INODE64"},{"fstatfs64","fstatfs$INODE64"},
{"getfsstat64","getfsstat$INODE64"},{"getmntinfo64","getmntinfo$INODE64"},
```

Today these resolve correctly through the plain name (kernel aliases) or
not at all (`getmntinfo64` unlinkable from arm64). The rows cost nothing
(the mapped name is tried first, `tl.c:229`), make the trace honest, and
remove a dependency on Apple keeping deprecated aliases. Note
`getmntinfo64→getmntinfo$INODE64` changes the *function* (distinct libc
wrappers, §3) but not layout or observed semantics [verified §4: identical
fields, count, stride]; the only difference is which static buffer backs
successive calls — both are documented overwrite-on-next-call, so no
guest-visible change.

### 6.3 Fallback hardening (spec, small)

The resolver tries mapped-name, then plain (`cands[]`, `tl.c:228–241`).
For this family the plain fallback is **never a correct answer** — it
converts "symbol missing" (loud, fixable) into silent struct corruption
(§4/§5). Spec: for whitelisted remap names, if the `$INODE64` candidate
misses on every handle, return the stub (existing unresolved path,
`tl.c:243–247`) and emit a warning under `TL_TRACE_IMPORTS`, rather than
binding plain. (A generic "never fall back" rule for all names is wrong —
only whitelist members have a layout contract at stake.)

### 6.4 Explicitly not needed (today, in-process model)

No wrapper and no field-by-field translation for any family member, once
§6.1 lands. Per call, why identity trampoline (tier **T\***, agent 18
terminology) is complete:

- `statfs(path, buf)` / `fstatfs(fd, buf)`: path string and 2168-byte buf
  are guest≡host memory in tl's shared-process design; host `$INODE64`
  writes the identical layout an arm64 callee would. Return `int` (0/−1)
  and host-TLS `errno` ride the existing generic dispatch
  (`tl.c:1187ff.`) and the agent-18 §4.2 errno caveat applies unchanged.
- `getfsstat(buf, bufsize, flags)`: `bufsize` passes through unscaled —
  guest computed it as `n·2168`, `$INODE64` callee consumes bytes at
  2168-stride (§4). `NULL,0` count-probe form passes through too.
- `getmntinfo(&arr, flags)` / `getmntinfo_r_np(&arr, flags)`: the callee
  writes a **host** pointer into the guest's variable and the array lives
  in host-owned storage (static for `getmntinfo`, malloc'd for `_r_np`).
  In-process this is readable by the guest and — for `_r_np` — freeable by
  the guest's trampolined `free` [verified guest2]. Ownership semantics
  are the native documented ones; tl must not copy, cache, or free the
  `getmntinfo` array.
- Flags (`MNT_WAIT/NOWAIT/DWAIT`) are arch-invariant ints in registers;
  no marshaling beyond the generic GP-arg path (all five functions are
  non-variadic, ≤3 GP args, SysV-compatible).

**Contingency only** (if a future host dropped `$INODE64` symbols — not a
real target; agent 18 §4.4 concurs): emulate `getmntinfo*` as
`getfsstat$INODE64`-equivalent calls into a tl-owned 2168-stride buffer
(single reused buffer for `getmntinfo` to preserve overwrite semantics;
fresh buffer + free-tracking for `_r_np`), and `statfs/fstatfs/getfsstat`
via scratch-buffer copy-out. Only if the *legacy* entry point were the
sole source would field conversion be needed, and it is lossy by
construction: `f_fssubtype`/`f_flags_ext`/`f_reserved` synthesize as 0,
names were already truncated to 90 chars at the source (unrecoverable),
`f_type` i16→u32 sign/zero-extend, `f_flags` i64→u32 truncation,
`f_fsid` moves @64→@48. Do not build this now.

**Conditional** (if tl ever leaves the in-process model — agent 08 §2):
`getmntinfo` becomes the one nontrivial member, because its result
pointer is callee-owned host storage, not guest memory. Spec then:
trampoline to `$INODE64`, copy `count·2168` bytes into a tl-owned
guest-visible buffer (reused across `getmntinfo` calls, per-call for
`_r_np` with a free-interception or guest-allocator allocation), store
that pointer. `statfs/fstatfs/getfsstat` reduce to bounded copy-out of
2168-byte units (`getfsstat`: `min(returned, bufsize/2168)·2168`). Whole-
struct copies only — layouts already agree.

### 6.5 Out of scope / no action

- `statvfs`/`fstatvfs`: verified correct via plain trampoline (§3, §5).
  No `$INODE64` symbol exists; adding a remap row would silently fall
  back to plain anyway. Leave alone.
- `statfs_ext`/`fstatfs_ext`: plain symbols exported for both targets in
  the tbd, but no `$INODE64` variant and no public SDK declaration found
  (`sys/mount.h` has none). Layout unverifiable from the SDK; Node/libuv
  don't use them. Leave unresolved→stub rather than trampolining blindly;
  revisit only if a guest is seen importing them.

## 7. Acceptance probes (after §6.1/§6.2)

Re-run equivalents of the §5 guests under `tl-run`; expected values below
are this host's, so assert shapes (nonzero bsize, known fstype/mnton
strings) rather than constants:

1. `statfs("/")`: r=0, `f_bsize@0=4096`, `f_blocks@8>0`, `f_files@32>0`,
   fstype `apfs`, mnton `/`, mntfrom `/dev/disk2s4s1`. *(Passes today.)*
2. `fstatfs(fd_of("/"))`: same fields. *(Passes today.)*
3. `getfsstat(NULL,0,MNT_NOWAIT)` then fill `n·2168` buffer: n≥1,
   [0]=apfs `/`, [1]=devfs `/dev` bsize 512. *(Passes today.)*
4. `getmntinfo(&arr,MNT_NOWAIT)`: n matches probe 3's count, [0]/[1] as
   above. **(Fails today: bsize 0, empty names — the regression test.)**
5. `getmntinfo_r_np(&arr,…)` + `free(arr)`: same fields, no crash.
   **(Fails today on fields.)**
6. Repeat `getmntinfo` twice: same array pointer (native static
   semantics preserved). `statfs("/nonexistent")` → −1/`ENOENT`.
7. Node-level: agent 18 §7's `fs.statfsSync("/")` probe
   (`f_bsize@0>0`, `f_blocks@8 ≥ f_bfree@16`) — unaffected by this change,
   included to guard against remap regressions.

## 8. Bottom line

| symbol(s) | verdict |
|---|---|
| `statfs`, `fstatfs`, `getfsstat` (+`$INODE64`) | **T\* — remap present and verified correct** (2168 B layout identical across arches; sentinel-extent, stride, and live-guest evidence all agree). |
| `getmntinfo`, `getmntinfo_r_np` (+`$INODE64`) | **T\* after §6.1 — currently broken**: binds legacy 336 B entry point; count right, every field wrong. Two resolver rows fix it; no translation layer needed. |
| `statfs64`, `fstatfs64`, `getfsstat64`, `getmntinfo64` | **PASS today by host alias/wrapper**; add explicit rows (§6.2) so correctness stops depending on deprecated symbols. |
| `statvfs`, `fstatvfs` | **T** — different struct (64 B, arch-identical), no `$INODE64` variant exists or is needed. |
| `statfs_ext`, `fstatfs_ext` | unverified layout, no SDK decl — leave stubbed (§6.5). |

The one-sentence version: **agent 18 was right that the statfs family
needs no struct translation — only the right symbol name — but its table
missed the two `getmntinfo` names, and tl implemented the table as
written; `getmntinfo`/`getmntinfo_r_np` are the remaining silent-corruption
bug, fixable in two rows.**
