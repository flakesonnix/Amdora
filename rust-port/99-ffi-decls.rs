#![allow(non_snake_case, dead_code)]
//! Slice 99 — consolidated `extern "C"` declarations for the modules in
//! `src/hostcall.c`, `src/loader.c`, `src/memory.c` and `src/main.c`
//! (headers they pull in via `src/tl.h:4-27`).
//!
//! Declarations and opaque/layout types only — no wrappers, no crates;
//! `core::ffi` types throughout. Every other slice's local
//! `extern "C"` block is expected to be replaced by this one at
//! integration (dedupe TODO below).
//!
//! Coverage — DIRECT host calls (called host-side in the four files):
//! - dlfcn (`dlopen`/`dlsym`): `hostcall.c:82-126,289-310,531,643,1628-1630,2027`.
//! - sys/mman: `mmap` (`hostcall.c:468,1402,1458,2198`; `loader.c:258,269`;
//!   `main.c:132`), `mprotect` (`hostcall.c:2200`; `loader.c:272,384,392`;
//!   `main.c:134`), `munmap` (`hostcall.c:2214`); `MAP_FAILED` comparisons.
//! - pthread: `pthread_mutex_lock`/`pthread_mutex_unlock` (all four files),
//!   `pthread_create`/`pthread_join`/`pthread_detach`/`pthread_self`/
//!   `pthread_exit` (`hostcall.c:1846,1854,1868,1876,1878`), plus
//!   `PTHREAD_MUTEX_INITIALIZER` statics and `pthread_t`/`pthread_mutex_t`.
//! - signal/setjmp: `sigsetjmp` (`hostcall.c:159,743`; `memory.c:159,173`),
//!   `siglongjmp` (`memory.c:17`, in `fault_handler`).
//! - stdio: `fopen`/`fclose`/`fread`/`fseek`/`ftell` (`loader.c:28-30`,
//!   `hostcall.c:1484-1500`, `main.c:32-35`), `fprintf`/`printf`/`snprintf`,
//!   `perror` (`loader.c:259`, `main.c:133`), `fflush` (`hostcall.c:1832`),
//!   `stderr`/`stdout`.
//! - stdlib/string/ctype/unistd/fs: `malloc`/`calloc`/`realloc`/`free`/`strdup`,
//!   `strlen`/`strcmp`/`strncmp`/`strchr`/`strrchr`/`strstr`/`strcpy`,
//!   `memcpy`/`memmove`/`memset`/`memcmp`, `strerror`, `strtoull`, `getenv`,
//!   `exit` (`memory.c:73,159,173`), `_exit` (`memory.c:19`, `hostcall.c:1833`),
//!   `abort` (`hostcall.c:1604`), host `qsort` (`hostcall.c:1778`),
//!   `realpath`, `access`, `getpid`, `isdigit`, `opendir`/`readdir`/`closedir`,
//!   `stat`, `environ`, and `errno` via `__error` (`hostcall.c:1719,1722,1808`;
//!   `loader.c:28,270` read it through `strerror(errno)`).
//! - libkern byte order: `OSSwapInt32` (`loader.c:34,38,39`) — a macro, see TODOs.
//! - libobjc, resolved with `dlsym` in `objc_rt_init` (`hostcall.c:287-313`):
//!   `sel_registerName`, `sel_getName`, `object_getClass`, `class_getInstanceMethod`,
//!   `class_getClassMethod`, `method_getTypeEncoding`, `objc_getClass`,
//!   `class_addMethod`, `class_addIvar`, `objc_allocateClassPair`,
//!   `objc_registerClassPair`, `class_createInstance`, `object_setIvar`,
//!   `object_getIvar`, `objc_msgSend`, `objc_msgSend_stret`,
//!   `class_getInstanceSize`, `class_isMetaClass`, `class_getSuperclass`;
//!   plus ad-hoc `dlsym`s `class_getInstanceVariable` (`hostcall.c:531`, proxy
//!   setup) and `object_getClassName` (`hostcall.c:643`, trace only).
//! - CoreFoundation, `dlsym`ed in `objc_rt_init` (`hostcall.c:295-296`):
//!   `NSGetSizeAndAlignment`.
//! - libdispatch, `dlopen`ed in `tl_resolve_dispatch_f` (`hostcall.c:1625-1633`):
//!   `dispatch_async_f`, `dispatch_sync_f`, `dispatch_once_f`, `dispatch_after_f`.
//! - Project bridge (not a system library, but the surface every generic host
//!   call crosses): `tl_host_call`/`tl_host_call_fp` (`src/tl.h:28-32`, defined
//!   in `src/host_call.s`) and `tl_imp_trampoline` (address only, `hostcall.c:547`).
//!
//! Coverage — GUEST-GATED names (matched by `strcmp` in `host_call_dispatch`,
//! `hostcall.c:1635-2194`, and handled manually, translated, or fallen through
//! to a generic host call; declared below and marked GUEST-GATED at each site):
//! `sysctlbyname` (`:1708`, synthetic answers for known keys, else fallthrough),
//! `NSGetExecutablePath` + `dyld_get_image_name`/`dyld_get_image_header`/
//! `dyld_get_image_vmaddr_slide`/`dyld_image_count` + `proc_pidpath`
//! (`:1676-1707`, synthetic), `_Block_copy`/`_Block_release` (`:1639`),
//! block forms `dispatch_async`/`dispatch_sync`/`dispatch_once`/`dispatch_after`
//! (`:1645-1674`, translated to the `_f` forms above), `pthread_once`
//! (`:1756`, manual shadow state — host `pthread_once` is never called),
//! `pthread_equal` (`:1877`, raw compare), `pthread_jit_write_protect_np`
//! (`:1823`, synthetic `1`), `bsearch` (`:1781`, manual binary search),
//! `dlclose`/`dlerror` (`:2059,:2064`, guest-image refcount/error buffer),
//! `objc_msgSendSuper`/`objc_msgSendSuper_stret` (`:1836`, not `dlsym`ed),
//! `objc_alloc`/`objc_alloc_init`/`object_create`/`class_createInstance`
//! (`:1983,:2005`, guest classes allocated manually, host classes fall through),
//! the `objc_setProperty`/`objc_getProperty` prefix family (`:1913`), and the
//! retain/release/storeStrong/weak family (`:1936-1982`). Guest `mmap`/
//! `mprotect`/`munmap`/`readdir` translations (`:1792,:1814,:1818,:1879`) reuse
//! the DIRECT declarations. Guest `atexit`/`__cxa_atexit`/`__cxa_finalize`/
//! `exit` are drained manually (`:1826-1834`) — no host `atexit` is declared.
//!
//! TODOs / symbols that could not be classified cleanly:
//! - `mach_vm_*`: ZERO hits in the four scoped files (whole `src/` has only a
//!   comment at `vm.h:40`). The `mach_vm_allocate`/`mach_vm_protect`/
//!   `mach_vm_deallocate` group below is declared, explicitly marked ABSENT,
//!   only because the slice brief named `mach_vm_*`; delete it if unused.
//!   `mach_task_self` is a macro for the `mach_task_self_` variable (SDK
//!   `mach/mach_init.h:80-81`), declared as a static, not a function.
//! - `sigaction`: no call in the four scoped files. Its only call site is
//!   `src/interp.c:71-72` (installs `fault_handler` from `memory.c:15` for
//!   SIGSEGV/SIGBUS with SA_SIGINFO|SA_ONSTACK) — declared here to complete
//!   the `fault_handler`/`sigsetjmp` contract, marked accordingly.
//! - `__atomic_fetch_add` (`memory.c:169`) is a compiler builtin with no
//!   extern symbol — deliberately not declared; port it with core atomics.
//! - `stat`: the SDK aliases it to `stat$INODE64` (`__DARWIN_INODE64`,
//!   `sys/cdefs.h:768`) and `resolve_symbol` remaps guest `stat`/`fstat`/…
//!   to the `$INODE64` spellings (`hostcall.c:105-110`). Declared with that
//!   `link_name`; verify on the target triple (plain `stat` may also link
//!   via the libSystem stub). Guest remap names (`fstat`, `lstat`, `fstatat`,
//!   `statfs`, …) are never called host-side here, so not declared.
//! - `OSSwapInt32` is a macro for `_OSSwapInt32` (SDK `libkern/_OSByteOrder.h:69-70`,
//!   plus a constant-folded builtin path) — the real symbol is declared.
//! - Variadic/FP guest-name tables (`variadic_fixed` `hostcall.c:7-17`,
//!   `math_fp_nargs` `:146-154`) name guest imports only — `scanf`/`fscanf`/
//!   `sscanf`/`dprintf`/`sprintf`/`syslog`/`open`/`openat`/`execl`/`execle`/
//!   `execlp`/`fcntl`/`ioctl`/`err`/`warn`/`errx`/`warnx`/`wprintf`/
//!   `fwprintf`/`swprintf`/`printf_chk`/`__printf_chk`, and the libm
//!   `fabs`…`tgamma`/`fma` families — reached via `tl_host_call_fp`, never
//!   called directly in the scoped files, so not declared individually.
//!   Time/random/errno pass-through names (`time`, `clock_gettime`,
//!   `getentropy`, `arc4random`, …; see slice 75) are likewise undeclared.
//! - C typedef deviations preserved as comments at the objc/dispatch decls:
//!   `NSGetSizeAndAlignment` returns BOOL (C typedef says `const char*`,
//!   `hostcall.c:237`, return ignored at `:328,:870`); `class_addMethod`
//!   returns BOOL (C typedef `int`, `:244`); `class_addIvar` returns void
//!   (C typedef `int`, `:245`); `objc_msgSend`/`_stret` are variadic with
//!   method-dependent returns (C typedefs them all `long (*)(void*,void*,...)`,
//!   `:251-262`, and casts per call site `:766-768,:791,:827,:892`).
//! - Struct sizes/offsets below were measured from the macOS SDK headers
//!   (clang `-arch x86_64` and `-arch arm64`): `PthreadMutex` 64B,
//!   `SigAction` 16B, `SigInfo` 104B (`si_addr`@24), `Stat` 144B
//!   (`st_mode`@4), `Dirent` 1048B (`d_name`@21) — identical on both archs;
//!   `SigJmpBuf` differs (152B x86_64 / 196B arm64) and is cfg-sized.
//!   `Dirent::d_name` is the libc layout; the guest `readdir` translation
//!   (`hostcall.c:1880-1909`) parses a possible kernel raw layout (`d_name`@8)
//!   and must keep doing byte-level parsing, not use this accessor.
//! - `File`/`Dir`/`Pthread`/`PthreadAttr`/`DispatchQueue`/`MachHeader` are
//!   zero-sized opaque types: only pointers to them cross the FFI.
//! - `pthread_jit_write_protect_np` returns `void` in the SDK
//!   (`pthread.h:588`); the guest gate synthesizes return `1` in guest `x0`
//!   (`hostcall.c:1824`) — that trick belongs to the gate slice, not here.
//! - Dedupe at integration: other slices currently define their own copies
//!   of `mmap`/`mprotect`/`munmap`, `calloc`, `__error`, `exit`, `Cpu`-adjacent
//!   helpers etc. Keep exactly one copy of each declaration/type from here.

use core::ffi::{c_char, c_int, c_long, c_uchar, c_uint, c_void};

// ===========================================================================
// Opaque / layout types (Darwin LP64; sizes measured, see header TODOs)
// ===========================================================================

/// `FILE` (`<stdio.h>`). Only `*mut File` crosses the FFI (`fopen` result,
/// `stderr`/`stdout`).
#[repr(C)]
pub struct File {
    _data: [u8; 0],
}

/// `DIR` (`<dirent.h>`), returned by `opendir`.
#[repr(C)]
pub struct Dir {
    _data: [u8; 0],
}

/// `struct dirent` (1048B on Darwin x86_64 and arm64): `d_ino` u64 @0,
/// `d_seekoff` u64 @8, `d_reclen` u16 @16, `d_namlen` u16 @18, `d_type` u8 @20,
/// `d_name` char[1024] @21. The scoped files only read `d_name`
/// (`loader.c:495-500`, `hostcall.c:1506-1511`).
#[repr(C, align(8))]
pub struct Dirent {
    _bytes: [u8; 1048],
}

impl Dirent {
    /// `d_reclen` (@16, native-endian u16 on both Darwin hosts).
    pub fn d_reclen(&self) -> u16 {
        u16::from_ne_bytes([self._bytes[16], self._bytes[17]])
    }
    /// `d_name` (@21) as a NUL-terminated C string pointer into `self`.
    /// Libc layout only — see the guest-`readdir` TODO in the header.
    pub fn d_name(&self) -> *const c_char {
        self._bytes.as_ptr().wrapping_add(21) as *const c_char
    }
}

/// `S_IFMT`/`S_IFDIR`/`S_IFREG` (`<sys/stat.h>`), for the `S_ISREG`/`S_ISDIR`
/// tests the scoped files apply to `st.st_mode`.
pub const S_IFMT: u16 = 0o170000;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFREG: u16 = 0o100000;

/// `struct stat` (144B on Darwin x86_64 and arm64). Only `st_mode` is read
/// (`loader.c:499-501`, `hostcall.c:1509-1511`, `main.c:82`); the remaining
/// fields (`st_dev`@0, `st_mode`@4, `st_nlink`@6, `st_ino`@8, `st_uid`@16,
/// `st_gid`@20, `st_rdev`@24, timespecs @32/48/64, `st_size`@96,
/// `st_blocks`@104, `st_blksize`@112, `st_flags`@116, `st_gen`@120) are
/// kept as opaque bytes so a Rust-allocated `Stat` is large enough for the
/// kernel/libSystem to fill.
#[repr(C, align(8))]
pub struct Stat {
    _bytes: [u8; 144],
}

impl Stat {
    /// `st_mode` (@4, native-endian u16).
    pub fn st_mode(&self) -> u16 {
        u16::from_ne_bytes([self._bytes[4], self._bytes[5]])
    }
    /// C `S_ISDIR(st.st_mode)`.
    pub fn is_dir(&self) -> bool {
        self.st_mode() & S_IFMT == S_IFDIR
    }
    /// C `S_ISREG(st.st_mode)`.
    pub fn is_reg(&self) -> bool {
        self.st_mode() & S_IFMT == S_IFREG
    }
}

/// `pthread_t`: `struct __pthread *` on Darwin — an opaque pointer.
#[repr(C)]
pub struct Pthread {
    _data: [u8; 0],
}
pub type PthreadT = *mut Pthread;

/// `pthread_attr_t` (struct `__pthread_attr_s *`). The guest `pthread_create`
/// gate ignores the guest attr and passes NULL (`hostcall.c:1841,1846`), so
/// this is only ever a null/opaque pointer here.
#[repr(C)]
pub struct PthreadAttr {
    _data: [u8; 0],
}

/// `pthread_mutex_t` (64B, align 8, on Darwin x86_64 and arm64).
/// `PTHREAD_MUTEX_INITIALIZER` statics are all-zero on Darwin.
#[repr(C, align(8))]
pub struct PthreadMutex {
    _bytes: [u8; 64],
}

impl PthreadMutex {
    /// Equivalent of C `PTHREAD_MUTEX_INITIALIZER` (`hostcall.c:18,227,1393,
    /// 1437,1478,1892`; `memory.c:29`): a zeroed mutex, ready to lock.
    pub const INITIALIZER: Self = Self { _bytes: [0; 64] };
}

/// `sigset_t`/`__sigset_t` on Darwin: one 32-bit mask word.
pub type SigSet = u32;

/// `sigjmp_buf` size: 152B on x86_64, 196B on arm64 (measured; the scoped
/// files only pass `&g_fault_jb`, `memory.c:11`, to `sigsetjmp`/`siglongjmp`).
#[cfg(target_arch = "aarch64")]
pub const SIGJMP_BUF_SIZE: usize = 196;
#[cfg(target_arch = "x86_64")]
pub const SIGJMP_BUF_SIZE: usize = 152;
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
pub const SIGJMP_BUF_SIZE: usize = 256; // over-allocated fallback; verify per-arch

/// `sigjmp_buf`, opaque bytes (callee-written; over-aligned to 8).
#[repr(C, align(8))]
pub struct SigJmpBuf {
    _bytes: [u8; SIGJMP_BUF_SIZE],
}

/// `siginfo_t` (104B). The scoped files only read `si_addr`
/// (`memory.c:17`, in `fault_handler`); `si_signo` is @0.
#[repr(C, align(8))]
pub struct SigInfo {
    _bytes: [u8; 104],
}

impl SigInfo {
    /// `si_signo` (@0).
    pub fn si_signo(&self) -> c_int {
        let b = &self._bytes;
        c_int::from_ne_bytes([b[0], b[1], b[2], b[3]])
    }
    /// `si_addr` (@24): faulting address, as `fault_handler` stores it into
    /// `g_fault_addr` (`memory.c:17`).
    pub fn si_addr(&self) -> *mut c_void {
        // SAFETY: offset 24 is the `si_addr` pointer field within the
        // 104-byte Darwin `siginfo_t`; reading it unaligned is exact.
        unsafe { core::ptr::read_unaligned(self._bytes.as_ptr().add(24) as *const *mut c_void) }
    }
}

/// `sa_sigaction` handler signature: `void (*)(int, siginfo_t *, void *)`.
/// Matches `fault_handler` (`memory.c:15`). `SA_HANDLER` (`sa_handler`)
/// aliases the same slot — the C install site uses `sa_sigaction`.
pub type SigActionFn = Option<unsafe extern "C" fn(c_int, *mut SigInfo, *mut c_void)>;

/// `struct sigaction` (16B on Darwin): `sa_sigaction` @0 (8B),
/// `sa_mask` @8 (u32), `sa_flags` @12.
#[repr(C)]
pub struct SigAction {
    pub sa_sigaction: SigActionFn,
    pub sa_mask: SigSet,
    pub sa_flags: c_int,
}

pub const SA_ONSTACK: c_int = 0x0001;
pub const SA_SIGINFO: c_int = 0x0040;
pub const SIGBUS: c_int = 10;
pub const SIGSEGV: c_int = 11;

/// `struct objc_super` (`<objc/objc.h>`): `{ id receiver; Class super_class; }`.
/// The guest-superclass walk reads both words (`hostcall.c:1149-1151`).
#[repr(C)]
pub struct ObjcSuper {
    pub receiver: *mut c_void,
    pub super_class: *mut c_void,
}

/// ObjC `BOOL` on Darwin: `signed char`.
pub type ObjcBool = i8;

/// ObjC `IMP`: `id (*)(id, SEL, ...)`.
pub type ObjcImp = Option<unsafe extern "C" fn(*mut c_void, *mut c_void, ...) -> *mut c_void>;

/// `dispatch_queue_t`: `struct dispatch_object_s *` on Darwin.
#[repr(C)]
pub struct DispatchQueue {
    _data: [u8; 0],
}
pub type DispatchQueueT = *mut DispatchQueue;

/// `dispatch_function_t`: `void (*)(void *)`.
pub type DispatchFunction = Option<unsafe extern "C" fn(*mut c_void)>;

/// `dispatch_once_t`: `long` (Darwin `intptr_t` predicate word).
pub type DispatchOnceT = c_long;

/// `dispatch_time_t`: `uint64_t`.
pub type DispatchTimeT = u64;

/// `struct mach_header` (returned by GUEST-GATED `dyld_get_image_header`).
#[repr(C)]
pub struct MachHeader {
    _data: [u8; 0],
}

/// qsort/bsearch comparator: `int (*)(const void *, const void *)`.
pub type ComparFn = unsafe extern "C" fn(*const c_void, *const c_void) -> c_int;

// ===========================================================================
// Project bridge — `src/tl.h:28-32`, defined in `src/host_call.s`
// (not a system library; every generic host call crosses this)
// ===========================================================================

extern "C" {
    /// `long tl_host_call(void *fn, long a0..a5, uint64_t *stack_args, long n_stack)`.
    pub fn tl_host_call(
        func: *mut c_void,
        a0: c_long,
        a1: c_long,
        a2: c_long,
        a3: c_long,
        a4: c_long,
        a5: c_long,
        stack_args: *mut u64,
        n_stack: c_long,
    ) -> c_long;
    /// `long tl_host_call_fp(void *fn, long a0..a5, unsigned __int128 *fp_bits,
    /// long nfp, uint64_t *stack_args, long n_stack, unsigned __int128 *fp_out)`.
    /// `u128` appears only behind pointers, matching the C signature.
    pub fn tl_host_call_fp(
        func: *mut c_void,
        a0: c_long,
        a1: c_long,
        a2: c_long,
        a3: c_long,
        a4: c_long,
        a5: c_long,
        fp_bits: *mut u128,
        nfp: c_long,
        stack_args: *mut u64,
        n_stack: c_long,
        fp_out: *mut u128,
    ) -> c_long;
    /// `extern void tl_imp_trampoline(void)` (`hostcall.c:547,903`): only its
    /// address is taken (as a mirror-class IMP); never called directly.
    pub fn tl_imp_trampoline();
}

// ===========================================================================
// dlfcn.h — dlopen/dlsym (DIRECT); dlclose/dlerror GUEST-GATED
// ===========================================================================

/// `RTLD_NOW`/`RTLD_GLOBAL` (`<dlfcn.h>`, Darwin values); every scoped
/// `dlopen` passes `RTLD_NOW|RTLD_GLOBAL`.
pub const RTLD_NOW: c_int = 2;
pub const RTLD_GLOBAL: c_int = 8;
/// `RTLD_DEFAULT`: `((void *)-2)`.
pub const RTLD_DEFAULT: *mut c_void = (usize::MAX - 1) as *mut c_void;

extern "C" {
    pub fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    pub fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    /// GUEST-GATED (`hostcall.c:2059`): guest images are refcounted manually
    /// and never unmapped; host `dlclose` is reached only by generic fallthrough.
    pub fn dlclose(handle: *mut c_void) -> c_int;
    /// GUEST-GATED (`hostcall.c:2064`): returns the internal guest error
    /// buffer when set, else falls through to the host `dlerror`.
    pub fn dlerror() -> *mut c_char;
}

// ===========================================================================
// sys/mman.h — mmap/mprotect/munmap (DIRECT; guest names reuse these)
// ===========================================================================

pub const PROT_NONE: c_int = 0;
pub const PROT_READ: c_int = 1;
pub const PROT_WRITE: c_int = 2;
pub const PROT_EXEC: c_int = 4;
pub const MAP_SHARED: c_int = 1;
pub const MAP_PRIVATE: c_int = 2;
pub const MAP_FIXED: c_int = 0x10;
/// Darwin `MAP_ANON` (0x1000; the Linux value 0x20 differs).
pub const MAP_ANON: c_int = 0x1000;
/// `MAP_FAILED`: `(void *)-1`, compared at every scoped `mmap` site.
pub const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

extern "C" {
    pub fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64, // off_t
    ) -> *mut c_void;
    pub fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
    pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
}

// ===========================================================================
// pthread.h — mutex/thread primitives (DIRECT); three GUEST-GATED names
// ===========================================================================

/// Start routine: `void *(*)(void *)` (`guest_thread_entry`, `hostcall.c:2195`).
pub type PthreadStartRoutine = Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>;

extern "C" {
    pub fn pthread_mutex_lock(mutex: *mut PthreadMutex) -> c_int;
    pub fn pthread_mutex_unlock(mutex: *mut PthreadMutex) -> c_int;
    pub fn pthread_create(
        thread: *mut PthreadT,
        attr: *const PthreadAttr,
        start_routine: PthreadStartRoutine,
        arg: *mut c_void,
    ) -> c_int;
    pub fn pthread_join(thread: PthreadT, retval: *mut *mut c_void) -> c_int;
    pub fn pthread_detach(thread: PthreadT) -> c_int;
    pub fn pthread_self() -> PthreadT;
    pub fn pthread_exit(retval: *mut c_void) -> !;
    /// GUEST-GATED (`hostcall.c:1756`): implemented with manual shadow state;
    /// the host `pthread_once` is never called. `pthread_once_t` is an
    /// 8-byte `long` word on Darwin, hence `*mut c_long`.
    pub fn pthread_once(
        once_control: *mut c_long,
        init_routine: Option<unsafe extern "C" fn()>,
    ) -> c_int;
    /// GUEST-GATED (`hostcall.c:1877`): the gate compares the raw guest words
    /// itself; this host form is declared for completeness.
    pub fn pthread_equal(t1: PthreadT, t2: PthreadT) -> c_int;
    /// GUEST-GATED (`hostcall.c:1823`): never called; the gate returns 1 in
    /// guest `x0`. SDK signature returns `void` (`pthread.h:588`).
    pub fn pthread_jit_write_protect_np(enabled: c_int);
}

// ===========================================================================
// signal.h / setjmp.h — sigsetjmp/siglongjmp (DIRECT);
// sigaction declared for the interp.c install site (see header TODOs)
// ===========================================================================

extern "C" {
    pub fn sigsetjmp(env: *mut SigJmpBuf, savesigs: c_int) -> c_int;
    /// Noreturn in the SDK headers; `fault_handler` jumps back with it
    /// (`memory.c:17`).
    pub fn siglongjmp(env: *mut SigJmpBuf, val: c_int) -> !;
    /// ABSENT from the four scoped files; installed at `src/interp.c:71-72`
    /// for `fault_handler` (`memory.c:15`). Declared to complete that contract.
    pub fn sigaction(
        sig: c_int,
        act: *const SigAction,
        oact: *mut SigAction,
    ) -> c_int;
}

// ===========================================================================
// stdio.h — fopen/fclose/fread/fseek/ftell, variadic output, perror/fflush
// ===========================================================================

pub const SEEK_SET: c_int = 0;
pub const SEEK_END: c_int = 2;

extern "C" {
    pub static mut stderr: *mut File;
    pub static mut stdout: *mut File;
    pub fn fopen(path: *const c_char, mode: *const c_char) -> *mut File;
    pub fn fclose(stream: *mut File) -> c_int;
    /// Returns `size_t` items read (checked against the request at
    /// `loader.c:30` and `hostcall.c:1486-1493`).
    pub fn fread(
        ptr: *mut c_void,
        size: usize,
        count: usize,
        stream: *mut File,
    ) -> usize;
    pub fn fseek(stream: *mut File, offset: c_long, whence: c_int) -> c_int;
    pub fn ftell(stream: *mut File) -> c_long;
    pub fn printf(format: *const c_char, ...) -> c_int;
    pub fn fprintf(stream: *mut File, format: *const c_char, ...) -> c_int;
    pub fn snprintf(str: *mut c_char, size: usize, format: *const c_char, ...) -> c_int;
    pub fn perror(s: *const c_char);
    /// Called with NULL for "flush all" in the guest `exit` gate
    /// (`hostcall.c:1832`).
    pub fn fflush(stream: *mut File) -> c_int;
}

// ===========================================================================
// stdlib.h — allocation, process exit, getenv, host qsort, realpath, __error
// ===========================================================================

extern "C" {
    pub fn malloc(size: usize) -> *mut c_void;
    pub fn calloc(nmemb: usize, size: usize) -> *mut c_void;
    pub fn realloc(ptr: *mut c_void, size: usize) -> *mut c_void;
    pub fn free(ptr: *mut c_void);
    pub fn exit(status: c_int) -> !;
    pub fn abort() -> !;
    pub fn getenv(name: *const c_char) -> *mut c_char;
    /// `unsigned long long strtoull(...)` (`main.c:106`); LP64 `u64` here.
    pub fn strtoull(
        nptr: *const c_char,
        endptr: *mut *mut c_char,
        base: c_int,
    ) -> u64;
    pub fn qsort(
        base: *mut c_void,
        nmemb: usize,
        size: usize,
        compar: ComparFn,
    );
    /// GUEST-GATED (`hostcall.c:1781`): the gate hand-rolls the search; the
    /// host `bsearch` is never called from the scoped files.
    pub fn bsearch(
        key: *const c_void,
        base: *const c_void,
        nmemb: usize,
        size: usize,
        compar: ComparFn,
    ) -> *mut c_void;
    /// C `errno` is `(*__error())` on Darwin; the scoped files read it
    /// (`loader.c:28,270`) and write synthetic failures through it
    /// (`hostcall.c:1719,1722,1808`).
    pub fn __error() -> *mut c_int;
    /// With a non-null `resolved` buffer (`char[4096]` at every scoped site)
    /// this returns that buffer; with NULL it mallocs `PATH_MAX` bytes.
    pub fn realpath(path: *const c_char, resolved: *mut c_char) -> *mut c_char;
}

// ===========================================================================
// string.h / ctype.h
// ===========================================================================

extern "C" {
    pub fn memset(s: *mut c_void, c: c_int, n: usize) -> *mut c_void;
    pub fn memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void;
    pub fn memmove(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void;
    pub fn memcmp(s1: *const c_void, s2: *const c_void, n: usize) -> c_int;
    pub fn strlen(s: *const c_char) -> usize;
    pub fn strcmp(s1: *const c_char, s2: *const c_char) -> c_int;
    pub fn strncmp(s1: *const c_char, s2: *const c_char, n: usize) -> c_int;
    pub fn strcpy(dst: *mut c_char, src: *const c_char) -> *mut c_char;
    pub fn strdup(s: *const c_char) -> *mut c_char;
    pub fn strchr(s: *const c_char, c: c_int) -> *mut c_char;
    pub fn strrchr(s: *const c_char, c: c_int) -> *mut c_char;
    pub fn strstr(haystack: *const c_char, needle: *const c_char) -> *mut c_char;
    pub fn strerror(errnum: c_int) -> *mut c_char;
    /// The only ctype call in the four files (`hostcall.c:178,180,200,315`).
    pub fn isdigit(c: c_int) -> c_int;
}

// ===========================================================================
// unistd.h / sys/stat.h / dirent.h — _exit, getpid, access, stat, environ,
// opendir/readdir/closedir; libkern OSSwapInt32 underneath
// ===========================================================================

/// `F_OK` (`<unistd.h>`): the only access mode the scoped files test
/// (`loader.c:513`, `hostcall.c:1524`, `main.c:96`).
pub const F_OK: c_int = 0;

extern "C" {
    /// `extern char **environ` (`src/tl.h:27`, read at `main.c:138,143`).
    pub static mut environ: *mut *mut c_char;
    pub fn _exit(status: c_int) -> !;
    pub fn getpid() -> c_int;
    pub fn access(path: *const c_char, mode: c_int) -> c_int;
    /// SDK-aliased to `stat$INODE64` (`__DARWIN_INODE64`); see header TODO.
    #[link_name = "stat$INODE64"]
    pub fn stat(path: *const c_char, buf: *mut Stat) -> c_int;
    pub fn opendir(name: *const c_char) -> *mut Dir;
    pub fn readdir(dir: *mut Dir) -> *mut Dirent;
    pub fn closedir(dir: *mut Dir) -> c_int;
    /// Real symbol behind the C macro `OSSwapInt32(x)` (`loader.c:34,38,39`;
    /// SDK `libkern/_OSByteOrder.h:69-70`). Equivalent to `u32::swap_bytes`
    /// for non-constant input.
    pub fn _OSSwapInt32(x: u32) -> u32;
}

// ===========================================================================
// libobjc (runtime) — every DIRECT entry is `dlsym`ed in `objc_rt_init`
// (`hostcall.c:287-313`) or ad-hoc (`:531,:643`) rather than linked
// statically in C; declared here as the plain symbols. GUEST-GATED
// additions (matched by name in the host gate) follow in the same block.
// Signatures follow `<objc/objc-runtime.h>`; C-typedef deviations are
// noted in the header TODOs and at each affected item.
// ===========================================================================

extern "C" {
    // -- DIRECT (dlsym-resolved) --
    pub fn sel_registerName(name: *const c_char) -> *mut c_void;
    pub fn sel_getName(sel: *mut c_void) -> *const c_char;
    pub fn object_getClass(obj: *mut c_void) -> *mut c_void;
    /// Ad-hoc `dlsym` for trace text only (`hostcall.c:643`).
    pub fn object_getClassName(obj: *mut c_void) -> *const c_char;
    pub fn class_getInstanceMethod(cls: *mut c_void, name: *mut c_void) -> *mut c_void;
    pub fn class_getClassMethod(cls: *mut c_void, name: *mut c_void) -> *mut c_void;
    pub fn method_getTypeEncoding(method: *mut c_void) -> *const c_char;
    /// Returns BOOL (C typedef `int (*)(...)`, `hostcall.c:244`).
    pub fn class_addMethod(
        cls: *mut c_void,
        name: *mut c_void,
        imp: ObjcImp,
        types: *const c_char,
    ) -> ObjcBool;
    /// Returns void (C typedef `int (*)(...)`, `hostcall.c:245`). The offset
    /// arg is `size_t` and alignment `uint8_t`, as in the C typedef.
    pub fn class_addIvar(
        cls: *mut c_void,
        name: *const c_char,
        offset: usize,
        alignment: c_uchar,
        types: *const c_char,
    );
    pub fn objc_allocateClassPair(
        superclass: *mut c_void,
        name: *const c_char,
        extra_bytes: usize,
    ) -> *mut c_void;
    pub fn objc_registerClassPair(cls: *mut c_void);
    pub fn class_createInstance(cls: *mut c_void, extra_bytes: usize) -> *mut c_void;
    pub fn object_setIvar(obj: *mut c_void, ivar: *mut c_void, value: *mut c_void);
    pub fn object_getIvar(obj: *mut c_void, ivar: *mut c_void) -> *mut c_void;
    /// Ad-hoc `dlsym` to fetch the `tl_guest` ivar handle (`hostcall.c:531`).
    pub fn class_getInstanceVariable(cls: *mut c_void, name: *const c_char) -> *mut c_void;
    pub fn class_getInstanceSize(cls: *mut c_void) -> usize;
    pub fn class_isMetaClass(cls: *mut c_void) -> ObjcBool;
    pub fn class_getSuperclass(cls: *mut c_void) -> *mut c_void;
    pub fn objc_getClass(name: *const c_char) -> *mut c_void;
    /// Variadic; the real return type is method-dependent (C casts the
    /// `long (*)(void*,void*,...)` typedef per call site — see header TODO).
    pub fn objc_msgSend(recv: *mut c_void, op: *mut c_void, ...) -> *mut c_void;
    /// Hidden sret buffer first; returns void (C typedefs it like msgSend).
    pub fn objc_msgSend_stret(
        buffer: *mut c_void,
        recv: *mut c_void,
        op: *mut c_void,
        ...
    );
    /// CoreFoundation (not libobjc), `dlsym`ed from the CoreFoundation
    /// framework in `objc_rt_init` (`hostcall.c:295-296`). Returns BOOL.
    pub fn NSGetSizeAndAlignment(
        type_ptr: *const c_char,
        sizep: *mut usize,
        alignp: *mut usize,
    ) -> ObjcBool;

    // -- GUEST-GATED (name-matched in `host_call_dispatch`; host form reached
    //    only by generic fallthrough, or not at all for guest receivers) --
    /// `hostcall.c:1836` (with `_stret`); NOT `dlsym`ed by `objc_rt_init`.
    pub fn objc_msgSendSuper(super_: *mut ObjcSuper, op: *mut c_void, ...) -> *mut c_void;
    pub fn objc_msgSendSuper_stret(
        buffer: *mut c_void,
        super_: *mut ObjcSuper,
        op: *mut c_void,
        ...
    );
    /// `hostcall.c:1983` (`objc_alloc`/`objc_alloc_init`): guest classes are
    /// allocated by `guest_alloc_instance`; host classes fall through.
    pub fn objc_alloc(cls: *mut c_void) -> *mut c_void;
    pub fn objc_alloc_init(cls: *mut c_void) -> *mut c_void;
    /// `hostcall.c:2005` (`object_create`/`class_createInstance` names):
    /// `class_createInstance` is declared above; `object_create` is the
    /// pre-modern-runtime spelling — TODO: confirm it is still exported by
    /// `libobjc.A.dylib`, since the scoped files never `dlsym` it.
    pub fn object_create(cls: *mut c_void, extra_bytes: usize) -> *mut c_void;
    /// Property accessors, `hostcall.c:1913-1935`: the gate matches the
    /// `objc_setProperty`/`objc_getProperty` prefixes (incl. `_nonatomic`,
    /// `_copy`, `_atomic` variants) and reads the ivar offset from a
    /// name-dependent guest argument slot. Only the base signatures are
    /// declared; the variant spellings share them modulo that offset slot.
    pub fn objc_setProperty(
        recv: *mut c_void,
        _cmd: *mut c_void,
        new_value: *mut c_void,
        offset: isize, // ptrdiff_t
        atomic: ObjcBool,
        copy: ObjcBool,
        mutable_copy: ObjcBool,
    );
    pub fn objc_getProperty(
        recv: *mut c_void,
        _cmd: *mut c_void,
        offset: isize,
        atomic: ObjcBool,
        mutable_copy: ObjcBool,
    ) -> *mut c_void;
    /// Retain/release family, `hostcall.c:1936-1948`: guest objects take the
    /// leak-model fast path; host objects fall through to these.
    pub fn objc_retain(obj: *mut c_void) -> *mut c_void;
    pub fn objc_release(obj: *mut c_void);
    pub fn objc_autorelease(obj: *mut c_void) -> *mut c_void;
    pub fn objc_retainAutoreleaseReturnValue(obj: *mut c_void) -> *mut c_void;
    pub fn objc_retainAutoreleasedReturnValue(obj: *mut c_void) -> *mut c_void;
    pub fn objc_autoreleaseReturnValue(obj: *mut c_void) -> *mut c_void;
    pub fn objc_claimAutoreleasedReturnValue(obj: *mut c_void) -> *mut c_void;
    /// `hostcall.c:1949-1953` (`objc_storeStrong`).
    pub fn objc_storeStrong(location: *mut *mut c_void, obj: *mut c_void) -> *mut c_void;
    /// Weak references, `hostcall.c:1954-1981` (plain-pointer slots for
    /// guest objects; host objects fall through).
    pub fn objc_initWeak(location: *mut *mut c_void, obj: *mut c_void) -> *mut c_void;
    pub fn objc_storeWeak(location: *mut *mut c_void, obj: *mut c_void) -> *mut c_void;
    pub fn objc_loadWeak(location: *const *mut c_void) -> *mut c_void;
    pub fn objc_loadWeakRetained(location: *const *mut c_void) -> *mut c_void;
    pub fn objc_destroyWeak(location: *mut *mut c_void);
    pub fn objc_copyWeak(dest: *mut *mut c_void, src: *mut *mut c_void) -> *mut c_void;
    pub fn objc_moveWeak(dest: *mut *mut c_void, src: *mut *mut c_void) -> *mut c_void;
}

// ===========================================================================
// libdispatch — `_f` forms DIRECT (`dlopen`ed in `tl_resolve_dispatch_f`,
// `hostcall.c:1625-1633`; the C code calls them through `tl_host_call` and
// mostly discards the result); block forms GUEST-GATED (`:1645-1674`, guest
// blocks are translated to the `_f` forms with a host trampoline)
// ===========================================================================

extern "C" {
    pub fn dispatch_async_f(
        queue: DispatchQueueT,
        context: *mut c_void,
        work: DispatchFunction,
    );
    pub fn dispatch_sync_f(
        queue: DispatchQueueT,
        context: *mut c_void,
        work: DispatchFunction,
    );
    pub fn dispatch_once_f(
        predicate: *mut DispatchOnceT,
        context: *mut c_void,
        work: DispatchFunction,
    );
    pub fn dispatch_after_f(
        when: DispatchTimeT,
        queue: DispatchQueueT,
        context: *mut c_void,
        work: DispatchFunction,
    );
    // GUEST-GATED block-taking forms: never called with a guest block.
    pub fn dispatch_async(queue: DispatchQueueT, block: *const c_void);
    pub fn dispatch_sync(queue: DispatchQueueT, block: *const c_void);
    pub fn dispatch_once(predicate: *mut DispatchOnceT, block: *const c_void);
    pub fn dispatch_after(when: DispatchTimeT, queue: DispatchQueueT, block: *const c_void);
}

// ===========================================================================
// sys/sysctl.h + dyld + proc + Blocks — all GUEST-GATED (`hostcall.c:1639-1728`):
// known names are answered synthetically; others fall through to the generic
// host call, which is why the host prototypes are declared here.
// ===========================================================================

extern "C" {
    /// `:1708`: synthetic `hw.*` answers (`arm64`, HN64 capable, cputype…);
    /// unknown/short-buffer paths set host `errno`; the rest fall through.
    pub fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *mut c_void,
        newlen: usize,
    ) -> c_int;
    /// `:1699`: synthetic guest path when `pid == getpid()`, else fallthrough.
    pub fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    /// `:1676`: synthetic guest executable path.
    pub fn NSGetExecutablePath(buffer: *mut c_char, bufsize: *mut u32) -> c_int;
    /// `:1695`: synthetic `1 + g_dep_images_count`.
    pub fn dyld_image_count() -> u32;
    /// `:1683`: synthetic (index 0 → guest path, else NULL).
    pub fn dyld_get_image_name(image_index: u32) -> *const c_char;
    /// `:1687`: synthetic (index 0 → guest image base, else NULL).
    pub fn dyld_get_image_header(image_index: u32) -> *const MachHeader;
    /// `:1691`: synthetic (index 0 → `g_slide`, else 0).
    pub fn dyld_get_image_vmaddr_slide(image_index: u32) -> isize;
    /// `:1639`: guest blocks take the identity/no-op fast path (leaked);
    /// host blocks fall through to the real runtime functions.
    pub fn _Block_copy(block: *const c_void) -> *mut c_void;
    pub fn _Block_release(block: *const c_void);
}

// ===========================================================================
// mach — ABSENT from the four scoped files (see header TODOs); declared
// only because the slice brief named `mach_vm_*`. Signatures per SDK
// `mach/mach_vm.h:79-112` (`vm_map_t`/`mach_port_t` are the same handle).
// ===========================================================================

pub type MachPortT = u32;
pub type KernReturnT = c_int;
pub type VmAddress = usize;
pub type VmSize = usize;
pub type VmProtT = c_int;

pub const VM_PROT_READ: VmProtT = 0x1;
pub const VM_PROT_WRITE: VmProtT = 0x2;
pub const VM_PROT_EXECUTE: VmProtT = 0x4;
pub const VM_FLAGS_ANYWHERE: c_int = 0x0001;

extern "C" {
    /// Variable behind the `mach_task_self()` macro (SDK `mach/mach_init.h:80`).
    pub static mut mach_task_self_: MachPortT;
    pub fn mach_vm_allocate(
        target: MachPortT,
        address: *mut VmAddress,
        size: VmSize,
        flags: c_int,
    ) -> KernReturnT;
    pub fn mach_vm_deallocate(
        target: MachPortT,
        address: VmAddress,
        size: VmSize,
    ) -> KernReturnT;
    /// `boolean_t set_maximum` is `unsigned int` in the SDK headers.
    pub fn mach_vm_protect(
        target: MachPortT,
        address: VmAddress,
        size: VmSize,
        set_maximum: c_uint,
        new_protection: VmProtT,
    ) -> KernReturnT;
}
