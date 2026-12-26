# 18 — Node startup syscalls through libSystem: trampoline vs. translation

Agent 18/20. Scope: the host functions an **arm64 Node.js** binary (Node +
statically linked V8/libuv/ICU/OpenSSL) calls through `libSystem` during
startup, and for each: does the current `tl` blind trampoline (`dlsym` the
plain name, forward registers) produce correct results, or is a
wrapper/emulation needed? The `stat` family gets a full section — it is
the one place where plain-name resolution is silently wrong.

Method (host: Intel x86_64, macOS 15.8.5, CommandLineTools SDK 15.5):

- Cross-compiled offset/size probes for both arches
  (`clang -arch x86_64|arm64 -isysroot MacOSX.sdk`, values extracted from
  a `__DATA,__vals` section via `otool -s`), including a
  `-D_DARWIN_NO_64_BIT_INODE` (legacy) build.
- Runtime experiment: `dlopen("/usr/lib/libSystem.B.dylib")` +
  `dlsym("stat")` vs `dlsym("stat$INODE64")` vs `dlsym("stat64")` on
  `/etc/hosts`, byte-compared (§3.3).
- Symbol inventory from `libSystem.B.tbd` (the `/usr/lib/*.dylib` files
  are dyld-cache stubs on this OS).
- `src/tl.c` reading: `resolve_symbol` (l.123), `variadic_fixed` (l.95),
  `host_call_dispatch` (l.817), the existing `readdir` special case
  (l.904), `svc_emulate` (l.513), `map_guest` slide (l.458).

No arm64 Node binary exists in this repo or on this host, so the Node
call sequence (§2) is reconstructed from libuv/V8/Node source behavior,
**not** from a live trace. Every layout/symbol claim below is marked
[verified] (measured on this host) or [src] (source-level knowledge).

---

## 1. Premise: what "identity-safe" means in tl today

`tl` runs the guest **in-process** on a host thread. Guest segments are
not mapped at their preferred VA — `map_guest` reserves a span and
slides the image (`g_slide = res - lo`, `tl.c:465-478`), and all guest
pointers are slid consistently. So "identity" here means:

> A guest pointer is also a valid host pointer to the same bytes
> (registered guest region, guest stack, or host `malloc` heap — one
> shared address space).

Two independent conditions must both hold for a blind trampoline:

1. **Pointer identity** — the buffer/string is host-valid memory
   (true for all Node startup calls in the current in-process design;
   would become copy-in/copy-out in any future out-of-process mode —
   see agent 08 §2).
2. **Entry-point identity** — the host symbol actually resolved expects
   the same struct layout, flag values, and semantics as the arm64
   guest expects.

Everything in §4 fails (1) never (today) and fails (2) in exactly three
places: the `stat`/`statfs`/`opendir` `$INODE64` suffix trap (§3),
arch-identifying `sysctl` OIDs (§5.2), and executable-path identity
(`_NSGetExecutablePath` & friends, §4.3). Every other startup struct is
byte-identical LP64 layout on both arches [verified, §3.4].

Tiers used below (agent 08 terminology): **T** direct trampoline,
**T\*** trampoline only after the §3 remap, **W** wrapper around the
host symbol, **E** emulate in tl.

---

## 2. Node startup call profile (chronology)

Node's `main()` runs: V8/libuv init → environment creation → internal
bootstrap JS (compiled-in, no file I/O) → user entry script via the CJS
loader (first real filesystem traffic). In order:

| # | Stage / caller | Host functions (guest import names) | Purpose |
|---|---|---|---|
| 0 | dyld/crt1 (host-side in tl) | — | tl already supplies argc/argv/envp; guest `_main` is `LC_MAIN` entry. Node's own initializers run as guest code under the interpreter. |
| 1a | V8 platform init | `sysctlbyname("hw.memsize")`, `sysconf(_SC_NPROCESSORS_ONLN/_SC_PAGESIZE)` | Heap sizing, worker count. `os.availableParallelism()` later uses the same inputs. |
| 1b | V8 CPU features | `sysctlbyname("hw.cputype"/"hw.optional.*"/"machdep.cpu.*")` | Feature flags. Guest is arm64 V8; host answers are x86 — see §5.2. |
| 1c | V8 time | `mach_absolute_time` + `mach_timebase_info`, `clock_gettime(CLOCK_MONOTONIC)` | `TimeTicks::Now()` for GC/task timing. |
| 1d | ICU / libc tz | `getenv("TZ")`, tzset internals: `open`/`openat`, `readlink` (`/etc/localtime` → `/var/db/timezone/...`), `fstatat`, `mmap`+`read` | Local timezone database. Host-libc-internal when tzset is reached via a trampolined wrapper; guest-imported when libuv/V8 code stats paths itself. |
| 2a | libuv loop init | `gettimeofday`, `clock_gettime`, `kqueue`/`kevent`, `pipe2`/`socketpair` (signal pipe) | `uv_now`, event loop fd, async signal wakeup pipe. |
| 2b | libuv threadpool | `pthread_create` (tl already special-cases it, `tl.c:864`), `sysconf(_SC_NPROCESSORS_ONLN)`, `getenv("UV_THREADPOOL_SIZE")` | Pool size = min(4, cores) per libuv; Node raises it. |
| 2c | libuv time/memory | `sysctl(CTL_KERN,KERN_BOOTTIME)`, `getrusage(RUSAGE_SELF)` | `uv_uptime()`, `uv_resident_set_memory()` / `process.memoryUsage().rss` (lazily, but linked and often probed by frameworks at startup). |
| 3a | Node exe path | **`_NSGetExecutablePath`**, fallback `proc_pidpath(getpid(),…)` | `process.execPath`; prefix/`lib/node_modules` detection is derived from it. **Must be emulated (§4.3).** |
| 3b | Node cwd/env | `getcwd`, `getenv`/`setenv` (`HOME`, `NODE_OPTIONS`, `LANG`), `getpid`/`getppid`, `gethostname` | `process.cwd()`, option parsing, homedir (`$HOME` else `getpwuid_r`). |
| 3c | homedir fallback | `getpwuid_r(getuid(), buf, …)` | Only when `HOME` is unset. |
| 4 | Crypto/TLS init (lazy) | `getentropy`/`arc4random` (internal: `open("/dev/urandom")` on old releases), cert-store `open`+`stat`+`read` on first TLS connect | Bare `node -e` does not open the cert store; flagged because probes run it. |
| 5 | CJS loader (**first user-visible fs walk**) | `uv_fs_stat/lstat` → `stat`/`lstat`; `uv_fs_fstat` → `fstat`; symlink checks → `fstatat(AT_SYMLINK_NOFOLLOW)`; `uv_fs_realpath` → `realpath`; `uv_fs_open/read/close` → `open`/`openat`+`read`+`close`; `readlink` for `fs.realpathSync` | For each candidate path (`$PREFIX/lib/node_modules`, `~/.node_modules`, `…/node_modules` walking up from cwd, `NODE_PATH`): stat → is it a dir? is it a file? realpath → read the `.js`. **This is where the §3 stat trap bites first.** |
| 6 | scandir paths (`require` dir scans, `fs.readdirSync` at startup in frameworks) | `opendir`/`readdir`, `fstatat64`-style fallback when `d_type==DT_UNKNOWN` | Module directory listing. tl already translates `readdir` (`tl.c:904`). |

Raw `svc #0x80` traps are **not** expected from Node/libuv for any of
the above — all go through imported libc/libSystem *functions*. (tl's
`svc_emulate` currently handles only `exit/read/write`, `tl.c:513-522`;
if a guest ever traps raw, it fails loudly, which is acceptable.)

### uv_fs_* → libSystem mapping (Darwin, libuv `src/unix/fs.c`) [src]

| libuv request | Guest imports | Notes |
|---|---|---|
| `uv_fs_stat` | `stat` | Result → `uv_stat_t` field-by-field (`st_ino` u64, `st_size`, timespec→ms floats…). Field offsets are the whole game (§3). |
| `uv_fs_lstat` | `lstat` | Same struct. |
| `uv_fs_fstat` | `fstat` | Same struct. |
| `uv_fs_statfs` | `statfs` | Darwin-only; lazy (`fs.statfsSync`). Same suffix trap, worse layout skew (§3.5). |
| `uv_fs_open` | `open` (variadic `mode` iff `O_CREAT`) | Flags incl. `O_CLOEXEC` pass through (§6). |
| `uv_fs_open` (dir-relative paths, newer libuv) | `openat` | `AT_FDCWD`/dirfd is a host fd — shared fd table, fine. |
| `uv_fs_read/write/pread/pwrite/close` | `read`/`write`/`pread`/`pwrite`/`close` | Buffers identity; `off_t` i64 both arches. |
| `uv_fs_scandir` | `opendir`, `readdir`, (+`fstatat` when `DT_UNKNOWN`) | `dirent`/`DIR*` — §3.6. |
| `uv_fs_access` | `faccessat`/`eaccess` | `AT_EACCESS=0x10` [verified, SDK]. |
| `uv_fs_readlink` | `readlink` | Into libuv's `PATH_MAX` buffer. |
| `uv_fs_realpath` | `realpath` | Non-NULL buffer form in libuv. |
| `uv_fs_utime/futime` | `utimes`/`utimensat`/`futimens` | `timeval`/`timespec` identical (§3.4). |
| `uv_fs_copyfile` | `openat`, `fcopyfile` (Darwin `copyfile_state_alloc` opaque ptr) | Opaque host pointer round-trips through host functions — safe only in the shared-process design (true today). |
| `uv_fs_mkdir/unlink/rmdir/rename/chmod/…` | same-named wrappers | Path strings identity; `mode_t` u16. Lazy at startup. |
| `uv_cwd` | `getcwd` | §6. |
| `uv_exepath` | `_NSGetExecutablePath` | §4.3 — **E**. |
| `uv_os_homedir` | `getenv("HOME")`, else `getpwuid_r` | §4.2. |
| `uv_uptime` | `sysctl(CTL_KERN, KERN_BOOTTIME)` | `timeval` out — §5. |
| `uv_resident_set_memory`, `uv_getrusage` | `getrusage` | `ru_maxrss` is **bytes** on Darwin (unlike Linux KB) on both arches [src]. |
| `uv_hrtime` | `mach_absolute_time` + `mach_timebase_info` | §5.3. |
| `uv_clock_gettime` | `clock_gettime` | §5.3. |
| `uv_cpu_count` / `uv_available_parallelism` | `sysconf(_SC_NPROCESSORS_ONLN)`; newer libuv: `sysctlbyname("hw.ncpu"/"hw.logicalcpu_max")` | Scalar; host core count is the correct answer for the host machine. |
| `uv_os_gethostname` | `gethostname` (KERN_HOSTNAME sysctl fallback) | String, identity. |
| `uv_os_getpid/getppid` | `getpid`/`getppid` | Same process → identical. |

---

## 3. The stat family (critical)

### 3.1 Answer to "do arm64 and x86_64 stat layouts differ?"

**The 64-bit-inode layout does not differ at all. The *names* do.**
[verified] Both arches, built with 64-bit ino, give
`sizeof(struct stat) == 144` with every field at the same offset
(table §3.2). What differs is which host symbol an arm64 guest's plain
`_stat` must bind to on x86_64 — and tl's resolver currently binds the
wrong one.

### 3.2 `struct stat` layouts [verified]

`__DARWIN_STRUCT_STAT64` (`sys/stat.h:158-174`): `st_dev` i32,
`st_mode` u16, `st_nlink` u16, `st_ino` **u64**, `st_uid`/`st_gid` u32,
`st_rdev` i32, 4× `timespec` (atime/mtime/ctime/**birthtime**),
`st_size` i64, `st_blocks` i64, `st_blksize` i32, `st_flags` u32,
`st_gen` u32, `st_lspare` i32, `st_qspare[2]` i64.

| field | arm64 guest `stat` = x86_64 `stat$INODE64` (144 B) | x86_64 plain `stat` = legacy (120 B) |
|---|---|---|
| `st_dev` | 0 | 0 |
| `st_mode` (u16) | **4** | 8 |
| `st_nlink` (u16) | **6** | 10 |
| `st_ino` | **8 (u64)** | 4 (u32) |
| `st_uid` / `st_gid` | 16 / 20 | 12 / 16 |
| `st_rdev` | 24 | 20 |
| `st_atimespec` | 32 | 24 |
| `st_mtimespec` | 48 | 40 |
| `st_ctimespec` | 64 | 56 |
| `st_birthtimespec` | **80** | — (bytes 72+ are `st_size`…) |
| `st_size` | 96 | 72 |
| `st_blocks` | 104 | 80 |
| `st_blksize` | 112 | 88 |
| `st_flags` / `st_gen` | 116 / 120 | 92 / 96 |
| `st_lspare` | 124 | 100 |
| `st_qspare[2]` | 128 | 104 |
| **size** | **144** | **120** |

Consequence of binding the wrong entry point: every field after
`st_dev` is read from the wrong offset. The guest reads `st_ino` from
bytes that the legacy writer filled with mode/nlink/uid/gid packed,
`st_mode` from the low half of the real `st_ino`, `st_size` from the
real `st_birthtime.tv_sec`, and `st_birthtimespec` from the real
`st_size`. Nothing crashes — Node's CJS loader just makes decisions
("is this a directory? a file? does it exist?") on garbage bits, and
`fs.statSync` returns plausible-looking nonsense. This is the worst
failure class: silent.

### 3.3 Why the names differ, and proof [verified]

`sys/cdefs.h:623-635,726-734,768`:

- arm64 (the `#else` branch): `__DARWIN_ONLY_64_BIT_INO_T == 1`, so
  the `__DARWIN_INODE64(sym)` asm label has **no suffix** — an arm64
  binary imports plain `_stat`, `_fstat`, `_lstat`, `_fstatat`.
- x86_64: `__DARWIN_ONLY_64_BIT_INO_T == 0`; a modern build gets
  `__DARWIN_64_BIT_INO_T == 1` and suffix **`$INODE64`**
  (`_stat$INODE64`, `_fstatat$INODE64`, …). Plain `_stat` on x86_64 is
  retained for pre-10.6 binaries and writes the **120-byte legacy**
  struct.
- `libSystem.B.tbd` confirms: `_fstat$INODE64`, `_fstatat$INODE64`,
  `_lstat$INODE64`, `_stat$INODE64` (+ `statfs/getfsstat/opendir`
  variants) are in an **x86_64-only** export block, while plain
  `_stat`/`_stat64`/`_fstatat64` are exported for both targets
  (libsystem_kernel).

Runtime proof on this host (`/etc/hosts`, buffer zeroed):

```
plain=0x7ff8025c0234  inode64=0x7ff8025b80b8  stat64=0x7ff8025b80b8
plain == inode64 : 0      plain == stat64 : 0
off   0  plain=0000507f01000008  inode64=000181a401000008   <- DIFF
off   8  plain=00000000000181a4  inode64=000000000000507f   <- DIFF (ino: legacy 0x181a4 vs INODE64 0x507f)
off  32  plain=atime-ish at 24+  inode64=tv_sec at 32      <- shifted by 8 throughout
size@96 (INODE64) = 0xd5 = 213  ✓ matches /etc/hosts
```

Note `stat64` **is** `stat$INODE64` (same address): the deprecated
`*64` names are aliases of the INODE64 entry points. So both guest
spellings converge: arm64 plain `_stat`/`_fstat`/`_lstat`/`_fstatat`
*and* explicit `_stat64`/`_fstat64`/`_lstat64`/`_fstatat64` must all
resolve to host `*$INODE64`.

tl today: `resolve_symbol` strips one leading `_` and `dlsym`s the
rest (`tl.c:125,136`) → `dlsym("stat")` → **legacy entry point**.
This is a live bug for any guest using `stat` (which is to say, Node
startup step 5), not a theoretical one. It does not affect tl's own
host-side `stat()` calls (compiled with INODE64 labels).

Fix (resolver-level, no struct copying — layouts are identical once
the right entry point is bound): before `dlsym`, normalize the family

```
stat→stat$INODE64   fstat→fstat$INODE64   lstat→lstat$INODE64
fstatat→fstatat$INODE64   stat64→stat$INODE64  fstat64→fstat$INODE64
lstat64→lstat$INODE64     fstatat64→fstatat$INODE64
statfs→statfs$INODE64    fstatfs→fstatfs$INODE64
getfsstat→getfsstat$INODE64   opendir→opendir$INODE64
```

(or equivalently: try `name$INODE64` first for this whitelist, fall
back to plain). A generic "always try `$INODE64`" rule is wrong —
most names have no such variant; `dlsym` miss → plain fallback handles
it, but keep the whitelist explicit for traceability. Also strip
`$UNIX2003`/`$NOCANCEL`/`$1050` suffixes on retry (agent 07 §5
specified this; `tl.c` does not implement it) so a suffixed guest
import can still resolve.

### 3.4 Other structs Node touches: identical [verified]

Measured `sizeof`/offsets for x86_64 vs arm64 (probe compiled for
both; x86_64 also run natively) — **all identical**:

| struct | size | key offsets | used by |
|---|---|---|---|
| `struct timespec` | 16 | `tv_sec`@0 i64, `tv_nsec`@8 i64 | `clock_gettime`, `st_*timespec`, `futimens` |
| `struct timeval` | 16 | `tv_sec`@0, `tv_usec`@8 | `gettimeofday`, `KERN_BOOTTIME`, `utimes` |
| `struct rusage` | 144 | `ru_utime`@0, `ru_stime`@16, `ru_maxrss`@32 | `getrusage` |
| `struct tm` | 56 | `tm_gmtoff`@40, `tm_zone`@48 | tzset/`localtime_r` |
| `struct passwd` | 72 | `pw_uid`@16, `pw_dir`@48 | `getpwuid_r` (homedir fallback) |
| `struct rlimit` | 16 | two u64 | `getrlimit(RLIMIT_NOFILE)` probes |
| `struct kevent` | 32 | `data`@16, `udata`@24 | `kevent` (loop) |
| `struct dirent` (INODE64 build) | 1048 | `d_reclen`@16, `d_namlen`@18, `d_type`@20, `d_name`@21 | `readdir` (§3.6) |
| `struct sigaction` | 16 | handler ptr, mask, flags | signal setup (delivery itself is agent 09's problem, not layout) |

Scalar types are LP64-identical on both: `off_t`/`time_t`/`blkcnt_t`
i64, `dev_t` i32, `mode_t`/`nlink_t` u16, `uid_t` i32, `size_t` u64.
`S_IFMT`/`S_IFREG`/`S_IFDIR`/`S_IFLNK`, `DT_*`, `O_*` flags (§6),
`AT_*`, `CLOCK_*` numbers (§5.3) are kernel-ABI constants, identical
on both arches [verified against SDK headers].

Caveat (padding): the kernel/libc writer may leave padding bytes
(e.g. stat offset 28–31 after `st_rdev`) uninitialized. Both arches
have the same padding positions, so a guest reading whole-struct
memcmp-style is equally unhappy on native arm64 — Node/libuv copy
field-by-field. Non-issue.

### 3.5 `statfs` family — same trap, bigger skew [verified]

Guest plain `_statfs`/`_fstatfs`/`_getfsstat` on arm64 expect the
INODE64 struct (2168 B: `f_blocks`@8, `f_files`@32, `f_mntonname`@88,
`f_mntfromname`@1112 [MAXPATHLEN=1024 fields]). x86_64 plain
`_statfs` expects the legacy 336 B struct (`f_bsize`@8,
`f_mntonname`@119). Same remap as §3.3 (`$INODE64` variants exist in
the x86-only tbd block). Node only reaches this via lazy
`fs.statfsSync`/`uv_fs_statfs`, but fix it with the stat table —
one rule, no per-call code.

### 3.6 `dirent` / `readdir` — already handled, mind the interaction

The user-level INODE64 `struct dirent` is identical on both arches
(1048 B, `d_name`@21) [verified]. Legacy x86_64 `opendir`/`readdir`
entries are the kernel layout (`d_name`@8). tl already special-cases
`readdir` (`tl.c:904-936`): detects kernel-layout entries and
rewrites them into a dirent64 buffer (name@21, reclen rounded to 8,
`d_type` copied from kernel byte 6 — `DT_*` values are arch-invariant).

Interaction with §3.3: if `opendir` is remapped to
`opendir$INODE64`, host `readdir` should already return dirent64 and
the translator's heuristic passes it through (`is_kernel` false).
Keep the translator as a safety net, but two residuals:

1. The translator reads only 4 bytes of `d_ino` (`tl.c:927`) —
   inodes > 2³² truncate. Node surfaces `d_ino` only via
   `withFileTypes` Dirents (JS number, lossy past 2⁵³ anyway), so
   risk is low; still worth widening to 8 bytes if the kernel entry
   in fact carries u64 ino there.
2. The translation buffer is one static per-`DIR*` (600 B, leaked,
   never freed on `closedir`). POSIX allows `readdir` storage to be
   overwritten by the next call on the same stream, and libuv copies
   the name immediately — compatible. A guest that retains the
   pointer across calls breaks on native Darwin too.

### 3.7 What must *not* go through the stat remap

- `statx_np`/`fstatx_np`/… (`filesec_t` out-param): the `filesec`
  blob is an opaque kernel struct whose layout is not the INODE64
  story; Node/libuv do not use these. Leave unresolved→stub (existing
  fallback) rather than trampoline blindly.
- tl's own internal host `stat` calls: unaffected (compiled with
  INODE64 labels).

---

## 4. Classification of Node-startup-host functions

### 4.1 T — identity trampoline (no change needed)

Guard only by the existing region check (agent 08 §2) where a pointer
arg exists. In the current in-process design these just work via
`host_call_dispatch`'s generic path (`tl.c:955-974`).

| symbol(s) | why T |
|---|---|
| `getpid`, `getppid`, `getuid/euid`, `getgid/egid`, `gethostname` | Scalars/short string; same process ⇒ same answers. |
| `getcwd(buf,size)` | Writes a string into the caller's identity buffer; host cwd *is* the guest's cwd (one process). `ERANGE` semantics identical. |
| `readlink`, `readlinkat` | Length-returning, buffer identity, no NUL guarantee on either arch. |
| `clock_gettime`, `gettimeofday`, `mach_absolute_time`, `mach_timebase_info` | §5.3 — layouts/coherence checked. (`mach_timebase_info` writes two u32s, 8 B.) |
| `getrusage` | 144 B struct identical (§3.4), `who` constants (`RUSAGE_SELF=0`, `RUSAGE_CHILDREN=-1`) arch-invariant. |
| `sysconf`, `getpagesize` | Scalars. Note: host `_SC_PAGESIZE` is 4096 (x86) vs 16384 (Apple Silicon native) — guest code queries it rather than assuming, and host mappings really are 4096-granular in tl, so 4096 is the *correct* answer here. |
| `read/write/pread/pwrite/lseek/close/dup/dup2`, `pipe/pipe2`, `fcntl` (scalar cmds), `isatty` | Shared fd table (same process); `off_t` i64. `fcntl` is variadic already in tl's table (fixed=2). |
| `umask`, `getrlimit/setrlimit` | `rlimit` 16 B identical. |
| `kqueue/kevent` | `kevent` 32 B identical; fd scalar. |
| `time`, `localtime_r/gmtime_r/mktime/timegm` | `struct tm` 56 B identical; `tm_zone` points into host libc strings — readable in shared memory, and guests must not free it. |
| `sched_yield`, `usleep/nanosleep` | `timespec` identical. |
| `access/faccessat/euidaccess` | `AT_*` values identical (§3.4). |
| `utimensat/futimens/utimes` | `timespec[2]`/`timeval[2]` identical. |
| `realpath(path,buf)` (non-NULL form, as libuv calls it) | PATH_MAX=1024 buffer identity. The NULL form returns host-`malloc` pointer — valid today (shared heap, tl trampolines guest `malloc` to host), fragile if a guest arena ever appears; prefer the buffer form (already libuv's). |
| `mkdtemp`, `link/symlink/rename/mkdir/rmdir/chmod…` | String args identity; lazy at startup. |
| `copyfile_state_alloc/fcopyfile` (via `uv_fs_copyfile`) | Opaque host state pointer round-trips host↔host. Shared-process only (true today). |

### 4.2 W — wrapper (host call is right, boundary needs care)

| symbol(s) | wrapper duty |
|---|---|
| `open`, `openat` | Variadic `mode` (only consumed under `O_CREAT`/`O_TMPFILE`). tl already tables `open` fixed=2, `openat` fixed=3 (`tl.c:98`) and Darwin-variadic marshaling puts the mode in the SysV 3rd/4th arg slot correctly (`tl.c:958-964`). Keep; add the bounded-string check on `path`. Flag *values* are arch-identical (§6) — no flag translation. |
| `sysctl`, `sysctlbyname`, `sysctlnametomib` | Validate mib/oldp/oldlenp/newp pointers; honour the size-in/out protocol (§5.1); synthesize arch-identifying OIDs (§5.2). |
| `getpwuid_r` (and `getpwuid`) | Layout identical, but the struct contains **host pointers** (`pw_name`, `pw_dir`, … point into host libc storage). Readable in shared memory — libuv copies the strings out immediately and never frees them — but a wrapper that copies the struct and re-points the string fields into guest memory is the robust form if the guest ever `free`s them. Buffer+result-pointer form (`getpwuid_r`) is identity-safe today. |
| `getenv` / `environ` | Returns host string pointers; host process env is the intended guest env. Safe in-process (POSIX forbids freeing the result; Node doesn't). If tl ever scrubs env for the guest, this becomes E. |
| `__error` (errno) | tl currently lets guest code read the **host TLS** cell via the trampoline. Works because guest thread == host thread and the host callee just set it — but any tl-internal libc call between the return and the guest's read (trace `fprintf`, `malloc`) clobbers it. Agent 08 §29 recommends a guest cell synced at boundaries; minimally, save/restore `errno` around dispatch-internal calls so the cell the guest reads is the callee's. |
| `getattrlist`/`listxattr` etc. (only if a probe hits them) | `struct attrlist` is u32s (identical), but returned attribute buffers contain `attrreference` offsets — pointer-relative, identity-safe. Not needed for bare startup. |

### 4.3 E — emulate (host answer describes tl, not the guest)

| symbol(s) | emulation |
|---|---|
| `_NSGetExecutablePath(buf,&size)` | **The big one.** libuv `uv_exepath` → `process.execPath`, and Node derives its install prefix (`../lib/node_modules`, `lib/node`) from it. Host version returns the `tl`/`tl-run` path → wrong execPath, wrong prefix, module resolution rooted at the translator's install dir. Emulate: copy the **guest binary path** (as invoked) into `buf`; if `*size` too small, set `*size` = needed (incl. NUL) and return -1 per dyld semantics [src]. tl must first *remember* the path: `run_mode` has it (`tl.c:2211`) but `load_file` doesn't save it — store a `strdup` global there. |
| `proc_pidpath(pid,buf,size)` | Same fix when `pid == getpid()` (the libuv fallback path). Other pids: real host call. |
| `_dyld_get_image_name(0)`, `_dyld_image_count`, `_dyld_get_image_header(0)` | Host dyld describes the host image list (tl, libSystem, …). Serve the guest table: image 0 = guest path/header; count ≥1 is what libuv's older fallback loops over. Anything beyond 0: return NULL/0 rather than host entries — Node's crash-handler/backtrace code tolerates missing frames better than wrong ones. |
| `sysctl` arch OIDs (§5.2) | Synthesize arm64 answers for the whitelist; trampoline everything else. |

### 4.4 T\* — trampoline only after §3.3 remap

`stat`, `fstat`, `lstat`, `fstatat` (+ all `*64` spellings), `statfs`,
`fstatfs`, `getfsstat`, `opendir` (with §3.6 note). After remap these
are plain T: 144 B (resp. 2168 B) buffers at identity addresses, host
kernel writes the identical layout. **No field-by-field struct
translation is needed or desirable** — it would only add a copy
where the entry points already agree. (Field-copy translation would
be the fallback if a future host lacked `$INODE64` symbols, e.g.
pre-10.6 — not a real target.)

### 4.5 Ω — raw traps / data symbols (note only)

- Raw `svc` from guest code: not expected in Node (§2). `svc_emulate`
  stub remains acceptable.
- Data imports Node touches at startup: `environ` (host array, §4.2),
  `__progname`/`__argv` (dyld normally provides; tl's register/stack
  setup already supplies argv — agent 04), `mach_task_self_` (host
  task port is *the* task — same process — safe).
- `faccessat64`/`fstatat64`-named imports if a libuv build emits them:
  covered by the §3.3 normalization table (`fstatat64`→`fstatat$INODE64`).

---

## 5. sysctl and clocks in detail

### 5.1 sysctl protocol (layout-safe) [src]

`sysctl(mib, namlen, oldp, oldlenp, newp, newlen)` and
`sysctlbyname(name, oldp, oldlenp, newp, newlen)`: `mib` is `int32[]`
(arch-invariant values: `CTL_KERN=1`, `CTL_HW=6`, …), `oldlenp` is
`size_t*` (8 B both arches, size-in/size-out). Payload OIDs Node/libuv/
V8 actually read are scalars or fixed-size blobs whose element types
are LP64-identical: `hw.memsize` u64, `hw.ncpu`/`hw.logicalcpu_max`
i32, `kern.boottime` `timeval` 16 B, `kern.hostname` string,
`vm.stats` i32 arrays, `hw.cpufrequency` i64. So with pointer
validation the generic trampoline is correct — *except* §5.2.

### 5.2 Arch-identifying OIDs (semantic mistranslation) [src]

The host answers describe an x86_64 CPU. Guest V8 (arm64 build) and
libuv branch on some of these:

| OID | host (x86) answer | risk | suggested synthesized guest answer |
|---|---|---|---|
| `hw.cputype` | `CPU_TYPE_X86_64` (0x01000007) | V8/libuv feature paths keyed to arm64 never taken; mostly benign, perf-only. | `CPU_TYPE_ARM64` (0x0100000c) |
| `hw.cpusubtype` | x86 subtype | same | `CPU_SUBTYPE_ARM64_ALL` (0) |
| `hw.machine` | `"x86_64"` | cosmetic + any string compare in guest deps | `"arm64"` |
| `hw.optional.arm64` / `hw.optional.neon` | ENOENT on x86 | V8 arm64 feature probes read as "absent" | 1 / 1 |
| `machdep.cpu.brand_string` | `"Intel(R) Core(TM)…"` | leaks into `os.cpus()` model — cosmetic | `"Apple Silicon"` (or host string; harmless either way) |
| `hw.memsize`, `hw.ncpu`, `kern.boottime`, `kern.maxfiles`, … | real host values | **none — these are machine facts, keep host answers** | trampoline |

Implement as a small name→typed-value table consulted in a
`sysctlbyname` wrapper (and the `sysctl` MIB form for the same OIDs,
which Node's startup calls rarely use — `sysctlbyname` is the hot
path). Honour the probe form (`oldp==NULL` → report size only) and
truncation exactly like the kernel. Do **not** synthesize for OIDs
not in the table.

### 5.3 Clocks: coherence is what matters [verified constants]

- `clock_gettime` ids are kernel numbers, same both arches:
  `CLOCK_REALTIME=0`, `CLOCK_MONOTONIC_RAW=4`,
  `CLOCK_MONOTONIC_RAW_APPROX=5`, `CLOCK_MONOTONIC=6`,
  `CLOCK_UPTIME_RAW=8`, `CLOCK_PROCESS_CPUTIME_ID=12`,
  `CLOCK_THREAD_CPUTIME_ID=16` (`_time.h:157-174`). `timespec` 16 B
  identical (§3.4). **T.**
- `mach_absolute_time()` returns opaque ticks; the *unit* differs
  (x86 TSC-based timebase vs Apple Silicon typically 1/1) but libuv/
  V8 always pair it with `mach_timebase_info` **from the same host
  call sequence**, so elapsed-time math is correct. The only failure
  mode would be mixing tick values across sources (persisted to
  disk, compared with a guest-side constant) — Node doesn't.
  `mach_timebase_info` writes `{uint32 numer, uint32 denom}` (8 B).
  **T.** (One subtlety: `mach_absolute_time` is sometimes inlined by
  headers to the commpage; libuv/V8 binaries import the symbol —
  either way the value comes from the host kernel/clock.)

---

## 6. `open`/`openat`/`getcwd`/`readlink` details (all verified constants)

- Darwin `O_*` values are arch-invariant kernel ABI:
  `O_NONBLOCK=0x4`, `O_APPEND=0x8`, `O_CREAT=0x200`, `O_TRUNC=0x400`,
  `O_EXCL=0x800`, `O_DIRECTORY=0x100000`, `O_CLOEXEC=0x1000000`
  (`sys/fcntl.h`). libuv's `O_RDONLY|O_CLOEXEC`,
  `O_WRONLY|O_CREAT|O_TRUNC` pass through bit-for-bit. No translation.
- `AT_FDCWD=-2`, `AT_SYMLINK_NOFOLLOW=0x20`, `AT_EACCESS=0x10`
  (`sys/fcntl.h:171-177`) — identical.
- Variadic `mode`: Darwin arm64 puts *all* variadic args on the stack;
  tl's `variadic_fixed` table (`open:2`, `openat:3`, `tl.c:98`) plus
  the stack-marshal in `host_call_dispatch` (`tl.c:958-964`) lands
  `mode` in SysV arg3/arg4. Correct today; the wrapper duty (§4.2) is
  just path-pointer validation.
- `getcwd(buf,size)`: returns `buf` itself on success (identity
  pointer round-trip — guest compares against its own buffer, fine in
  shared memory), `NULL`+`ERANGE` if too small. libuv allocates
  `PATH_MAX` (1024) and retries larger on `ERANGE` — host semantics
  identical.
- `readlink(path,buf,bufsiz)`: returns byte count, **no NUL
  termination** on either arch; libuv NUL-terminates at
  `buf[ret]`. A wrapper must not "helpfully" NUL-terminate inside
  `bufsiz` bounds — pass through.
- `openat` with a *relative* path and `AT_FDCWD`: resolves against the
  host process cwd = guest cwd. Correct because one process, one cwd.

---

## 7. Required changes (recommendations only — no code in this doc)

In priority order:

1. **Resolver `$INODE64` remap (§3.3 table)** in `resolve_symbol`
   (`tl.c:123-153`), before the `dlsym(name)` call: normalize
   `stat/fstat/lstat/fstatat/statfs/fstatfs/getfsstat/opendir` and
   their `*64` spellings to the `$INODE64` host names; retry with
   `$UNIX2003`/`$NOCANCEL`/`$1050` suffixes stripped. Trace under
   `TL_TRACE_IMPORTS` should show e.g.
   `import stat -> host …stat$INODE64`.
2. **Executable-path emulation (§4.3):** save the guest path in
   `load_file` (currently only a parameter); special-case in
   `host_call_dispatch`: `_NSGetExecutablePath`,
   `proc_pidpath` (pid==self), `_dyld_get_image_name(0)` (+count).
3. **`sysctlbyname` arch-OID synthesis (§5.2 table)** + pointer/size
   validation for `sysctl`/`sysctlbyname`.
4. **`opendir` remap interaction (§3.6):** after (1), re-verify the
   `readdir` translator still no-ops on dirent64 entries; widen its
   `d_ino` copy to 8 bytes.
5. **errno hygiene (§4.2):** preserve the callee's `errno` across
   dispatch-internal libc calls (or implement agent 08's guest cell).
6. Keep `statx_np` family unresolved→stub (§3.7).

Acceptance probes (arm64 guest snippets under tl):

- `stat("/etc/hosts")`: `st_ino`@8 ≠ 0, `S_ISREG(st_mode@4)`, `st_size`@96 == 213, `st_birthtimespec.tv_sec`@80 sane (0 allowed on some fs) — fails today (legacy offsets).
- `fstatat(AT_FDCWD, symlink, …, AT_SYMLINK_NOFOLLOW)`: `S_ISLNK(st_mode)` true; `stat` on same path: target type. (CJS loader's exact checks.)
- `statfs("/")`: `f_bsize`@0 > 0, `f_blocks`@8 ≥ `f_bfree`@16.
- `sysctlbyname("hw.memsize")` > 0; `hw.cputype` == `CPU_TYPE_ARM64` after (3).
- `mach_absolute_time` delta over a sleep > 0 and ≈ `clock_gettime(CLOCK_MONOTONIC)` delta (same order of magnitude); `getrusage`: `ru_maxrss`@32 > 0; `getcwd`/`readlink("/etc/localtime")` round-trip.
- `_NSGetExecutablePath` returns the **guest** path (after (2)); `node -e 'console.log(process.execPath)'` equivalent probe.
- `readdir` on a known dir: names correct, `d_type` ∈ {DT_REG=8/DT_DIR=4/DT_LNK=10} sane — already passes via `tl.c:904`, re-run after (1)/(4).

## 8. Bottom line

| family | verdict |
|---|---|
| `stat/fstat/lstat/fstatat` (+`*64` spellings) | **T\* — currently broken** (binds legacy 120 B entry point); 1-line-class resolver remap to `$INODE64` makes it fully identity-safe (144 B layouts are byte-identical across arches). |
| `statfs/fstatfs/getfsstat` | **T\*** — same remap (2168 B vs 336 B legacy). |
| `opendir/readdir` | **T\*** + existing `readdir` translator as safety net (§3.6). |
| `open/openat/readlink/getcwd/realpath/faccessat/utimensat` | **T/W** — constants identical; path validation only. `open` variadic already handled. |
| `sysctl/sysctlbyname` | **W** — layout-safe; synthesize arch OIDs (§5.2), keep machine facts real. |
| `mach_absolute_time`, `clock_gettime`, `gettimeofday`, `getrusage`, `sysconf` | **T** — pointers coherent, structs identical. |
| `_NSGetExecutablePath`, `proc_pidpath(self)`, `_dyld_get_image_name(0)` | **E** — must return guest identity, not tl's. |
| `getpwuid_r`, `getenv`, `__error` | **W** — host pointers/TLS; correct today in-process, fragile at the edges (§4.2). |
| raw `svc`, `statx_np` | stub/not expected. |

The single most important sentence in this document: **arm64 and
x86_64 `stat64` are the same 144 bytes; the bug is purely that tl's
resolver asks the host for `"stat"` and gets the legacy 120-byte
entry point that modern x86_64 code avoids via `stat$INODE64`.**
Fix the name, and Node's entire startup filesystem walk (step 5/6)
becomes a plain identity trampoline — no struct translation layer
needed anywhere in the stat path.
