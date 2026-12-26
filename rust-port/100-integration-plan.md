# Slice 100 — Integration plan: porting Amdora `tl` from C to Rust

Status: plan only. It touches no code. The assembler (whoever lands the
Rust crate) follows §4 step by step and gates each step on §5.

Inputs read for this plan: `README.md`, `Makefile.am`, `configure.ac`,
`src/tl.h`, and the structure of `src/memory.c` (181 lines),
`src/loader.c` (631), `src/interp.c` (1160), `src/hostcall.c` (2219),
`src/main.c` (221), `src/host_call.s` (142), plus the slice headers in
`rust-port/NN-*.rs` as they land.

## 0. Ground rules for assembly

1. **The 99 slices are not linked in directly.** Every slice in
   `rust-port/` is a standalone `.rs` file with its own local copies of
   the shared types (`Cpu`, `LoaderSnap`, Mach-O structs), helpers
   (`get_reg`/`set_reg`, `sext`, lane accessors), `extern "C"` blocks
   for everything it does not own, and sometimes `#[cfg(test)]` tests.
   Integration is copy-and-adapt into one crate (§1), deleting the
   local duplicates. Nothing may `include!` the slice files.
2. **Numbering is not a registry.** Slices are numbered by the
   parallel workers (interp ≈ 01–36, loader ≈ 37–50, memory ≈ 51–57,
   hostcall ≈ 58–87, objc ≈ 88–95, build ≈ 96, main ≈ 97–99 by the
   observed pattern), but titles for not-yet-landed numbers must not
   be guessed. The reliable index is each landed slice's header
   comment ("C sources ported: …"), which names exact C files/lines.
   Assembly step 0 is an inventory: `grep -l "C sources ported"
   rust-port/*.rs`, extract the anchor lines from every header, and
   place each file by its anchors, not by its number.
3. **C stays alive as the oracle until parity passes** (§5). Do not
   edit `src/*.c`, `tests-src/`, or `tests/run-tests.sh` during
   assembly. The Rust crate is assembled in a scratch crate directory
   (proposed: `rust-port/crate/`, §3) and promoted over `src/` only
   after the full test script passes unchanged.
4. **Std-only end state** (slice 96 decision): no `cc` crate, no
   `libc` crate. All FFI is hand-declared `extern "C"` blocks with
   `#[repr(C)]` layouts. Accept the cost: every hand-declared Darwin
   struct (`sigaction`, `siginfo_t`, `sigjmp_buf`, `pthread_mutex_t`
   if ever exposed) needs a size/offset assert verified against the C
   build on x86_64 (see §6.2).
5. **Preserve C semantics by default.** Slices repeatedly note "do
   not fix" quirks (exit codes 124/126/139/2, diagnostics on stderr,
   wrapping arithmetic, shallow snapshots). The exceptions are the
   five deliberate non-ports in §5 (numbered B1–B5 there) — fix only
   those, loudly where C was silent.

## 1. Crate and module map

One package, per slice 96 (already decided; do not re-litigate):

- Package `amdora`, version `0.5.0` (from `configure.ac:2`),
  edition 2021, `publish = false`.
- `[lib] name = "amdora_tl"`, path `src/lib.rs` — everything testable.
- `[[bin]] name = "tl"`, path `src/main.rs` — one binary, argv0
  dispatch like `src/main.c:197-221` (slice 96 `resolve_mode`).
- `[profile.release] opt-level = 2, debug = true` (the `AM_CFLAGS`
  `-O2 -g` of `Makefile.am:1`, minus C-only warning flags; no LTO,
  as in the C build).
- Host target pinned in `.cargo/config.toml`:
  `[build] target = "x86_64-apple-darwin"` — the translator binary
  itself must be x86_64 (it calls real host libSystem/libobjc), even
  under Rosetta on Apple Silicon (slice 96 TODO).
- `build.rs` assembles `src/host_call.s` with clang via
  `std::process::Command` and links the object with
  `cargo:rustc-link-arg` (§3, §6.1).

`src/macho.h`, `src/vm.h`, `src/trampoline.h` are spec artifacts
(README "Layout"); `Makefile.am:4` compiles only
`memory.c loader.c interp.c hostcall.c main.c` + `tl.h`. Do not
create modules for the three headers; Mach-O layouts come from the
system `<mach-o/*>` values as verified by slice 45's size asserts
(`mach_header_64` 32 B, `segment_command_64` 72 B, `section_64` 80 B).

### Module map (slice → target file)

| Target module | Landed slices (examples) | C anchor | Contents |
|---|---|---|---|
| `src/types.rs` | local defs in 01, 03–04, 06–09, 14–18, 20, 24–25, 28–29, 37, 45, 49, 52, 54, 61, 65, 67, 91 | `tl.h:34-35,45-47,61,67-69,73,100`; `loader.c:395-405`; `hostcall.c:324,902` | The *single* definitions: `Cpu` (`#[repr(C)]`, size-asserted), `Region`, `Import`, `GuestSym`, `TlvDesc`, `LoaderSnap` + Mach-O structs, `ObjCType`, `TlImpCtx`, `align_up`, `sext`. |
| `src/state.rs` | globals declared in nearly every slice | `tl.h:38-44,62-63,70-77,93-97,101-102,105-117,124-127`; storage in `memory.c:5-29,151,165`, `loader.c:1-18`, `interp.c:4`, `hostcall.c:5,23-30` | Process-global state: trace flags, `g_max_steps`, region registry handle, import/guest-sym tables, loader globals (or one `LoaderState` struct, slice 37's pattern), TLS descriptor table, lib handles. One owner per global — see §2 step 1. |
| `src/memory/mod.rs` | — | `memory.c` whole | Re-exports; fault TLS lives here (§6.2). |
| `src/memory/regions.rs` | 51, 56 (merge: 56 is the cap/tombstone subset of 51 — include once) | `memory.c:25-145`, `tl.h:45-53` | `RegionRegistry`, `add_region`/`remove_region_range`/`in_regions`, `MAX_REGIONS 65536`, loud `exit(126)` on genuine overflow. |
| `src/memory/access.rs` | 52 | `memory.c:153-177`, fault machinery `memory.c:11-21` | `rd_mem`/`wr_mem` (sizes 1/2/4/8 only), `g_store_gen` bump-first semantics, guarded-copy path. |
| `src/memory/pac.rs` | 54 | `memory.c:181`, `tl.h:56-58` | `strip_pac_impl` (`in_regions` test on masked addr). |
| `src/memory/stacks.rs` | 55 | `main.c:131-136`, `hostcall.c:1399-1416,2195-2218`, `hostcall.c:463-501` | 8 MiB guarded guest stacks, handler scratch stack, IMP nested-call cursor stack. |
| `src/memory/store_gen.rs` | 57 (or fold into `access.rs`) | `memory.c:165`, `interp.c:821,857-864` | Atomic `g_store_gen`, LL/SC monitor reads. |
| `src/loader/mod.rs` | — | — | Re-exports `load_file`, `map_guest`, `apply_image_binds`, `load_guest_deps`, `guest_load_image_at_runtime`. |
| `src/loader/load_file.rs` | slice porting `loader.c:27-115` (in-flight) | `loader.c:19-25,27-115` | Fat/thin parse, segments/sections/libs/rpaths/symtab/chained/bind stream offsets; `sym_name`, `prot_of`. |
| `src/loader/map.rs` | 37 | `loader.c:253-278` | `map_guest`: reservation, slide, `MAP_FIXED` per segment, protections, `__PAGEZERO`. |
| `src/loader/binds.rs` | slices porting `loader.c:116-252` (incl. landed 40) | `loader.c:116-252` | `uleb`/`sleb`, classic bind/rebase streams, chained fixups (formats 1/2/6/9/12), indirect fallback (40). |
| `src/loader/exports.rs` | slice porting `loader.c:281-345` (in-flight) | `loader.c:281-345` | Export trie walk, re-export deferral/resolution, `register_exports_current`. |
| `src/loader/snapshot.rs` | 45 | `loader.c:395-486` | `LoaderSnap`, `snap_save`/`snap_restore`, `dep_phase1`/`dep_phase2`. |
| `src/loader/findlib.rs` | 44 | `loader.c:487-535` | `is_system_libname`, recursive basename search, `find_guest_lib` (`@rpath` expansion). |
| `src/loader/deps.rs` | slice porting `loader.c:536-580` (in-flight; owns `path_dirname` `loader.c:506-509` per slice 44's note) | `loader.c:536-580` | `load_guest_deps` BFS queue, `dep_snaps`/`loaded` — **B1/B2 fixes land here**. |
| `src/loader/runtime.rs` | 49 | `loader.c:582-631` | `rt_recurse`, `guest_load_image_at_runtime` (dlopen path), `g_dl_capture` arming. |
| `src/loader/tlv_scan.rs` | scan half of 70 / `loader.c:354-381` owner (dedupe with hostcall TLS) | `loader.c:354-381`, `tl.h:100-102` | `scan_tlv_image`, descriptor table fill. Decide one home; do not port twice. |
| `src/interp/mod.rs` | 01 | `interp.c:69-1160` (head/tail), helpers `interp.c:5-68` | `run_interp` fetch loop, sigaction install, `pc==0` exit, region/import dispatch, trace, `TL_MAX_STEPS`, FP catcher, `undef:` tail, `x0 & 0xFF` return. Decode blocks plug into the loop (§2 step 4). |
| `src/interp/regs.rs` | helpers duplicated in 03–04, 06–09, 14–18, 20, 24–25, 28–29 | `interp.c:5-40,55-68`, `tl.h:35` | `get_reg`/`set_reg`/`mask_sz`/`set_nz`/`do_add`, `cond_true`, `get_v128`/`set_v128`/`get_elem`/`set_elem`, `gv_s/gv_d/sv_s/sv_d`, `fp_to_int`. Keep `&mut Cpu` signatures most slices already use. |
| `src/interp/blocks/*.rs` | 02–36 range (landed: 03, 04, 06, 07, 08, 09, 11, 14, 15, 16, 18, 20, 24, 25, 28, 29) | the decode blocks of `run_interp` | One file per slice, named by slice number/title. Each returns a unified outcome enum (`Continue`/`Undefined`/exit) consumed by `mod.rs`; the C `continue`/`goto undef` becomes that enum. |
| `src/hostcall/mod.rs` | — | — | Re-exports `resolve_symbol`, `host_call_dispatch`, `guest_thread_entry`, `run_guest_fn2`, `drain_*`. |
| `src/hostcall/imports.rs` | parts of 59/60/61 not elsewhere | `hostcall.c:5-17,137-145` | `g_imports`, `variadic_fixed` table (or keep in dispatch per slice 61), `import_name_for_pc`. |
| `src/hostcall/resolve.rs` | 59 | `hostcall.c:71-136` | `resolve_symbol`: one-leading-underscore strip, libSystem/`RTLD_DEFAULT` `dlsym` search. |
| `src/hostcall/guestsyms.rs` | 60 | `hostcall.c:25,31-70` | Guest symbol table, FNV-1a hash + linear probe, `guest_sym_add`/`guest_sym_lookup`, `g_dl_capture` hook. |
| `src/hostcall/dispatch.rs` | 61 (skeleton + ordering + generic path) | `hostcall.c:146-219,1635-2194` | `host_call_dispatch` spine: intercept checks **in C order**, FP-math path, `try_printf_fp`, generic `tl_host_call` fallthrough. Intercept bodies are handler functions called from the spine in order. |
| `src/hostcall/libm.rs` | 63 | `hostcall.c:146-154`, dispatch `:2087-2097` | `math_fp_nargs` classification + FP branch (merge with 61's copy). |
| `src/hostcall/strings.rs` | 64, 65 | `hostcall.c:1565-1608,2133-2173` | libc++ `basic_string` classic↔alternate layout, sret table, member wrapper, `str_sanity` gates. |
| `src/hostcall/fs.rs` | 66 | `hostcall.c:2099-2132` (+ `stat$INODE64` remaps in resolve) | `std::filesystem::path` conversion block. |
| `src/hostcall/sysctl.rs` | 67 | `hostcall.c:1708-1728` | `sysctlbyname` arm64-identity synthesis; honest `ENOENT` elsewhere. |
| `src/hostcall/pthread.rs` | 68 | `hostcall.c:220-231,1839-1878,2195-2218` | `ThreadCtx` registry, pthread intercepts, `guest_thread_entry`. |
| `src/hostcall/tls.rs` | 70 | `hostcall.c:26-30,1441-1479` | `_tlv_bootstrap`, descriptor drain, `tl_tcb_ptr` (TPIDR_EL0), lazy TCB alloc. |
| `src/hostcall/atexit.rs` | 71 | `hostcall.c:1394-1433` | Guest atexit/`__cxa_atexit` list, handler-stack execution, `drain_atexit_filtered`. |
| `src/hostcall/dl.rs` | slices porting `hostcall.c:1480-1564` (in-flight) | `hostcall.c:1480-1564` | Guest `dlopen`/`dlsym` intercepts, arm64-probe, path resolution. |
| `src/hostcall/blocks.rs` | slice porting `hostcall.c:1609-1634` (in-flight) | `hostcall.c:1609-1634` | Guest block invoke, `tl_block_trampoline`, dispatch-once resolvers. |
| `src/hostcall/mmap.rs` | 74 | `hostcall.c:1792-1838` | `mmap`/`mprotect`/`munmap` intercepts with region-registry updates. |
| `src/hostcall/errno.rs` | 75 | `hostcall.c:1635+` excerpts, `interp.c:45-54` | errno/time/random pass-through; `svc_emulate` — **one** definition, shared by interp (slice 09) and hostcall. |
| `src/hostcall/guestcall.rs` | 77 | `hostcall.c:463-509,1399-1417` | `run_guest_fn2`, `guest_call_imp_regs`/`guest_call_imp` (save/restore whole `Cpu`, `x30=0` sentinel). |
| `src/objc/…` (submodule of hostcall or top-level; pick top-level `src/objc/`) | | | |
| `src/objc/rt.rs` | 91 | `hostcall.c:232-267,277-313` | `objc_rt_init`, the 19-entry `p_*_fn` table (`dlopen` libobjc + CoreFoundation). |
| `src/objc/classreg.rs` | 88 | `hostcall.c:351-383`, scans `loader.c:455-465`, `main.c:118-128` | Guest class/category registries + section scans (one core scan, two call sites, as slice 88 already factored). |
| `src/objc/encoding.rs` | slice porting `hostcall.c:314-353` (in-flight) | `hostcall.c:314-353` | `objc_skip_quals/digits`, `objc_type_end`, `objc_classify` → `ObjCType` (incl. `is_fp_hfa` flags). |
| `src/objc/guest_lookup.rs` | slice porting `hostcall.c:384-511` (in-flight) | `hostcall.c:384-511` | Guest method-list scan/lookup, `guest_call_imp` glue lives in `guestcall.rs`. |
| `src/objc/mirror.rs` | slice porting `hostcall.c:519-732` (in-flight) | `hostcall.c:519-732` | Proxy class, mirror classes (`tl_mirror_class_for`), corrected instance size — **B3 dummy-ivar fix lands here**. |
| `src/objc/trampoline.rs` | slice porting `hostcall.c:902-1122` (in-flight) | `hostcall.c:902-1122`, asm `host_call.s:108-142` | `tl_trampoline_handler` (`#[no_mangle] extern "C"`, `TlImpCtx` layout-asserted), method collection. |
| `src/objc/msgsend.rs` | slice porting `hostcall.c:1123-1394` (in-flight) | `hostcall.c:1123-1394` | `try_msgsend` marshaling — **B4/B5 fixes land here and in `encoding.rs`**. |
| `src/gate.rs` | declarations in 01, 52, 61, 63, 65, 77, 91 (dedupe) | `tl.h:28-32`, `host_call.s:1-142` | `extern "C"` declarations of `_tl_host_call`, `_tl_host_call_fp`, `_tl_imp_trampoline` with exact signatures (§6.1). No logic. |
| `src/sdk.rs` | 96 | `configure.ac:5` | Shared `macos_sdk_path()` via `#[path]` from both lib and `build.rs` (slice 96 pattern). |
| `src/cli/mod.rs` | 96 (`resolve_mode`) + main slice (in-flight) | `main.c:197-221` | argv0/subcommand dispatch, usage exit 2. |
| `src/cli/info.rs` | 48 | `main.c:4-28,212-217` | `info`/`imports` modes. |
| `src/cli/appbundle.rs` | 47 | `main.c:31-99` | `.app` resolution, XML+binary plist `CFBundleExecutable`. |
| `src/cli/run.rs` | slice porting `main.c:103-193` (in-flight) | `main.c:103-193` | Guest stack/argv/envp layout, ObjC section scans (via `objc::classreg`), initializer runs, `drain_atexit_filtered`/`drain_tlv_dtors`, exit-code return. |
| `src/main.rs` | 96 template | `main.c:197-221` | `fn main() -> ExitCode { cli::main() }` only. |

Interim crate location: assemble under `rust-port/crate/` (its own
`src/`), so the C tree stays buildable for A/B parity (§5). Promotion
("move `rust-port/crate/{Cargo.toml,build.rs,src}` to repo root,
delete `src/*.c`") is the last step, after the full suite passes.

## 2. Dependency order for assembly

Assemble in this order; the crate must compile at each step (stub
unlanded slices behind `extern "C"` declarations or `todo!()`-free
unreachable stubs that return the C error codes — never silently
succeed). Types first, then memory/loader, then interpreter, then
hostcall, then objc, then main — but note `run_guest_fn2` (hostcall)
is needed by loader runtime loading, so its *declaration* lands in
step 1 and its body in step 5.

**Step 0 — Inventory.** Build the §1 table from landed slice
headers. Flag duplicates (51 vs 56; 61 vs 63 `math_fp_nargs`;
52 vs 01 fault declarations; 70 vs loader `scan_tlv_image`) and
decide the single owner for each before copying anything.

**Step 1 — Types and global state.** `src/types.rs` + `src/state.rs`
+ `src/gate.rs` declarations + `src/sdk.rs` (96). Single `Cpu`
definition with layout asserts (mirror slice 45's assert style);
decide storage now, because every later slice touches it:

- `Cpu`: one `thread_local!` in `state.rs` (plain POD, no
  `Drop`/`Vec` fields — see §6.3). Slices that took `&mut Cpu`
  keep that shape; the loop acquires the raw pointer per use.
- Loader globals: one `LoaderState` struct (slice 37's pattern)
  behind `OnceLock<Mutex<…>>` *or* kept as `static mut` fields
  mirroring `LoaderSnap`. Pick one; snap_save/restore (45) is a
  clone of this struct. Loose `static mut g_segs` copies in slices
  37/45/49 must not survive as second sources of truth.
- Tables (`g_imports`, `g_guest_syms`, region registry): process-wide,
  `Sync`. Use `std` `Mutex`/`RwLock` in the final crate (std-only,
  §0.4); during mixed C/Rust linking, the C `pthread_mutex_t`
  statics stay C-owned and are locked via hand FFI. `in_regions`
  reads the registry lock-free in C (`memory.c:125-145`) — do not
  wrap it in a `RefCell` (borrow panic across reentrant guest/host
  calls); an `RwLock` read per fetch is the safe default, optimize
  only with measurements.
- `extern "C"` surface: declare (not yet define) every `tl.h`
  function the slices reference, with C names, so steps 2–7 can
  compile against them.

**Step 2 — Memory.** `regions.rs` (51+56 merged), `access.rs` (52),
`pac.rs` (54), `store_gen.rs` (57), `stacks.rs` (55). Fault handling:
slice 52's Rust `fault_handler` + hand-FFI `sigsetjmp` replaces
`memory.c:11-21` only after §6.2's layout checks on x86_64; until
then keep C `memory.c` linked for the fault core and port the TLS
globals behind it. Gate: slice unit tests (region merge/tombstone/
split cases from 51/56, rd/wr zero-extend cases from 52) under
`cargo test`.

**Step 3 — Loader.** In C call order: `load_file` → `map.rs` (37) →
`binds.rs` (incl. 40) → `exports.rs` → `snapshot.rs` (45) →
`findlib.rs` (44) → `deps.rs` (**B1/B2**) → `runtime.rs` (49) →
`tlv_scan.rs`. Bind/export slices may reference the guest-sym table
(step 5) — declare its C ABI in step 1 and stub-store into a
temporary `Vec` if needed. Gate: `cli/info.rs` (48) + `appbundle.rs`
(47) already landed — wire a minimal `main` so `tl info`/
`tl imports` work end-to-end (loader-only; no interp needed) and
diff against the C binary (§5).

**Step 4 — Interpreter.** Start from slice 01's loop skeleton
(sigaction install, `pc==0` break, import dispatch, trace lines,
`undef:` tail) and plug decode blocks in **C `run_interp` order**,
not numeric order — masks overlap, so order is semantics:
helpers (`regs.rs`) → hint/MRS/SVC (09) → ADR/ADRP → branch (08) →
DP shifted/extended (03), DP-2, DP-1 (04) → MOV-wide/FMOV transfers
(18) → DP-3 (06) → bitfield (07) → ld/st single → GP ld/st pair
(11) → NEON ld/st (19/20) → scalar FP DP1/DP2/DP3 + conversions
(14–16) → FMOV GPR↔SIMD (18) → NEON three-same / three-different
(24) / by-element (25) / shift-by-imm / DUP-INS-UMOV-SMOV / MOVI /
reductions → vector FP + conversions (28, 29) → scalar NEON →
atomics (with 57's monitor) → FP-class catcher + `undef:` (01).
Unify all slice outcome enums into one `Step` result interpreted by
the loop; `host_call_dispatch` and `svc_emulate` are called through
step-1 declarations until step 5. Gate: nostdlib `hello`/`fib`
guests (§5) — they exercise fetch + branches + `svc #0x80` only.

**Step 5 — Hostcall core.** `guestsyms.rs` (60), `resolve.rs` (59),
`imports.rs`, `guestcall.rs` (77 — `run_guest_fn2` body now real;
loader runtime and objc depend on it), `dispatch.rs` spine (61)
with intercept handlers added **in dispatch order** as slices land:
libm (63), ranges in `host_call_dispatch` order (fs 66 before sret
65 before generic tail, per slice 61's ordering note), sysctl (67),
pthread + `guest_thread_entry` (68), TLS (70), atexit (71), dl
(in-flight), blocks (in-flight), mmap (74), errno/svc (75 shared
with interp step 4 via one `svc_emulate`). Gate: full
`run-tests.sh` (§5) — `thread_test` inside it covers `pthread.rs`.

**Step 6 — ObjC.** `rt.rs` (91: function table first — everything
else calls through it), `classreg.rs` (88), `encoding.rs`
(`objc_classify`), `guest_lookup.rs`, `mirror.rs` (**B3**),
`trampoline.rs` (`TlImpCtx` + handler; the asm side is §6.1),
`msgsend.rs` (**B4/B5**). No automated guest exercises guest-defined
classes (README: messages to guest objects historically return
nil; mirror classes exist for AppKit guests) — gate is the manual
MiniApp smoke test (§5), plus unit tests for `objc_classify` from
the slice tests.

**Step 7 — Main/CLI.** `cli/run.rs` (guest stack layout,
initializers, drains), `cli/mod.rs` dispatch (96 `resolve_mode`
precedence: argv0 `tl-info` > `tl-list` > `tl-run` substrings, then
subcommand, then bare-path = run; usage exit 2), `src/main.rs`.
Args via `std::env::args_os` (guest argv must pass non-UTF8 bytes
through; guest `argv[0]` is the path as typed, `main.c:218-220`).
Remove step-3's temporary minimal main.

**Step 8 — Build wiring** (§3) and promotion. Gate: §5 in full,
from a clean Automake builddir.

## 3. Build wiring: Cargo + Automake delegation, asm gate

Interim (while C `src/` remains the oracle): **Automake stays the
outer driver; Cargo is invoked from it.** This keeps
`make`/`make check`/Homebrew (`Formula/`, `configure.ac`) working
with one binary name, and keeps `tests/run-tests.sh` unmodified
(it already takes `SRCDIR`/`BUILDDIR` from `TESTS_ENVIRONMENT`,
`Makefile.am:21`).

- `configure.ac`: keep as-is except optionally probe
  `AC_PATH_PROG([CARGO],[cargo],[cargo])` and fail configure with a
  clear message if absent when the Rust build is selected. Keep
  the `SDK` subst (`configure.ac:5-6`): `Makefile.am` guest/app
  recipes still need it (slice 96's `sdk.rs` is for the Rust side).
- `Makefile.am` sketch (replace `tl_SOURCES`/`tl_LDADD`/`host_call.o`
  rules when the Rust build becomes the default; keep a
  `--with-c-port` fallback switch during transition if desired):

  ```make
  CARGO_TARGET_DIR ?= $(abs_builddir)/cargo-target
  RUST_MANIFEST := $(srcdir)/rust-port/crate/Cargo.toml

  tl$(EXEEXT): FORCE
  	CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) cargo build \
  	  --manifest-path $(RUST_MANIFEST) \
  	  --target x86_64-apple-darwin --release --locked
  	@a=$(CARGO_TARGET_DIR)/x86_64-apple-darwin/release/tl$(EXEEXT); \
  	if [ "$$a" -nt $@ ] || [ ! -f $@ ]; then cp $$a $@.tmp && mv $@.tmp $@; fi
  FORCE:
  .PHONY: FORCE
  ```

  `FORCE` makes make always ask Cargo (Cargo itself no-ops when
  fresh); the `-nt` copy avoids mtime churn/relinks. Drop
  `--locked` until a `Cargo.lock` is committed. `clean-local` gains
  `rm -rf $(CARGO_TARGET_DIR)`. Out-of-tree builds work because the
  target dir is under `$(abs_builddir)`.
- `all-local` / `install-exec-hook` (`Makefile.am:10-16`) stay
  unchanged: copy the one `tl` binary to `tl-run`/`tl-info`/
  `tl-list-imports`. The copies are load-bearing, not cosmetic —
  argv0 dispatch selects the mode (`main.c:198-204`), and
  `tests/run-tests.sh:12-13` uses both spellings. (Symlinks would
  also work; copies match current install behavior.)
- `TESTS = tests/run-tests.sh` and `TESTS_ENVIRONMENT` unchanged.
  `cargo test` is *additional* (slice unit tests), run in step
  gates, not a replacement: the shell script is the parity oracle.
- `guests:`/`app:` targets (`Makefile.am:27-37`) unchanged during
  transition. End state (slice 96): an `xtask` owns them; never
  `build.rs` (no fixture builds as a compile side effect).

Asm gate strategy (decided in slice 96; restated because §6.1's
risks hang on it): **`src/host_call.s` stays byte-identical and is
assembled by `build.rs`** invoking clang with the
`Makefile.am:8` arguments (`-arch x86_64`, optional `-isysroot`
from `sdk.rs`), output `$OUT_DIR/host_call.o`, linked via
`cargo:rustc-link-arg`, with `cargo:rerun-if-changed` on the `.s`.
No `core::arch::global_asm!` clone — it would fork the asm into a
string literal and change Mach-O section handling. The gate's
three symbols (`_tl_host_call`, `_tl_host_call_fp`,
`_tl_imp_trampoline`) are declared once in `src/gate.rs` (§6.1 for
exact signatures). Verify with `nm` that all three symbols are
present and undefined-reference-free in the final binary (the
link-arg object must not be dropped as unreferenced — it won't be,
all three are called).

## 4. Test parity plan

Existing tests must pass **unchanged**. The suite is one script,
`tests/run-tests.sh` (23 lines), wired as Automake `TESTS` with
`SRCDIR`/`BUILDDIR` in the environment. It:

1. recomputes the SDK itself (`xcrun`, line 3),
2. cross-compiles every `tests-src/*.c` (args, fib, float_test,
   hello, malloc_test, neon_test, thread_test) for
   `arm64-apple-macosx13.0` into `$BUILDDIR/testdata/*.arm64`,
   plus nostdlib/static `hello`/`fib`/`args` variants,
3. runs `$BUILDDIR/tl info` (output to `/dev/null`), then ten
   `$BUILDDIR/tl-run` invocations, `set -e` throughout, ending
   with `echo OK`.

Caveat that shapes the plan: **the script asserts exit status
only** (via `set -e`), never stdout content. "Passes unchanged"
therefore means two checks: (a) the script exits 0 printing `OK`
against the Rust binary, and (b) each guest's stdout + exit code
match a C-binary baseline captured beforehand. (b) is the real
parity gate; (a) alone would pass a binary that prints garbage
and exits 0.

Run against the Rust binary — out-of-tree Automake builddir, no
script edits:

```sh
mkdir -p build-rust && cd build-rust
../configure
make -j            # delegates to Cargo (§3); creates tl + argv0 copies
SRCDIR=$PWD/.. BUILDDIR=$PWD make check   # or: sh ../tests/run-tests.sh with env set
```

(`make check` already exports `SRCDIR`/`BUILDDIR` per
`Makefile.am:21`; run the script directly with those set to
iterate faster.)

Baseline capture (once, with the C binary, on the Intel host):

```sh
for g in hello fib args malloc_test float_test neon_test thread_test; do
  ./tl-run testdata/$g.arm64 one "two three" > base/$g.out 2> base/$g.err; echo $? > base/$g.code
done
# nostdlib variants + tl info / tl imports on hello.arm64 likewise
```

Then diff Rust vs baseline per guest: stdout byte-for-byte, exit
code equal. Stderr: compare `tl info`/`tl imports` output
byte-for-byte (deterministic, file-derived); for run guests only
check stderr is empty on success (trace modes embed live
addresses — `TL_TRACE=1` output is never diffed, only spot-checked
for the `pc=%#llx insn=%08x …` format from `interp.c:106-107`).

Step gates (from §2): after step 3 — `tl info`/`tl imports` diffs
clean; after step 4 — `hello.nostdlib`/`fib.nostdlib` stdout+code
clean; after step 5 — full script + all baseline diffs clean.
Env-knob parity checks: `TL_MAX_STEPS` small → exit 124
(`interp.c:105` region); unsupported/bad-pc path → exit 126;
guest fault → exit 139 (§6.2); usage → exit 2. Manual-only
smokes (not automated in C either, do not block): `make app` +
`./tl-run build/MiniApp.app`, and the README bottle checks
(GNU hello) — these are the only exercisers of step 6 (objc).

## 5. Known C bugs NOT to port faithfully

Fix exactly these five during assembly; everything else preserves
C behavior (§0.5). "Slice reference" = the landed slice that owns
the area, or the C anchor for in-flight slices.

**B1 — `dep_snaps[64]` silent drop.** `src/loader.c:541,561`
(`load_guest_deps`): deps past the 64th snapshot are `free()`d and
their `dep_phase2` binds/initializers never run — but the image
stays mapped and its exports stay registered (slice 45 semantics),
so the process continues with a half-loaded dependency and no
diagnostic. Slice reference: the `load_guest_deps` slice porting
`loader.c:536-580` (uses 45's `dep_phase1/2`; runtime analogue with
`snaps[32]`/`visited[32]`/depth cap is slice 49, `loader.c:583-631`).
Rust fix: `Vec<Box<LoaderSnap>>`, unbounded; allocation failure is
a loud exit 126, never free-and-continue. Same treatment for
49's `snaps[32]`/`visited[32]` (`loader.c:612-613`) if the
assembler touches that path — grow the vecs, keep the depth>6
recursion guard (that one is a deliberate cycle bound, keep it).

**B2 — `loaded[128]` dedup cap.** `src/loader.c:542,550,557`: past
128 entries, install names and realpaths stop being recorded, so
dedup silently stops working — the same library can be loaded and
mapped twice (duplicate slide images, duplicate initializers).
Slice reference: same `load_guest_deps` slice as B1 (consumes
slice 44's `find_guest_lib`). Rust fix: `HashSet<String>` (or
`Vec<String>` contains — insertion-order irrelevant, lookups are
per-dep) holding *both* keys C records: install name and
canonicalized candidate path. No cap.

**B3 — Mirror-class sizing: `extraBytes` already broken, dummy ivar
is the fix — do not regress.** `src/hostcall.c:610-613`
(`tl_mirror_class_for`): modern libobjc ignores the
`extraBytes` parameter of `objc_allocateClassPair` (verified in C:
`extra=333` still yields a 16-byte instance). C already works
around it: allocate with `extra=0`, then
`class_addIvar(cls, "tl_space", extra, 3, "@")` when the corrected
guest size exceeds the superclass size. Slice reference: the
mirror slice porting `hostcall.c:519-732` (`tl_corrected_size`
`hostcall.c:666-731` computes `extra` from the guest `ro`).
Rust fix: port the dummy-ivar version verbatim (alignment `3` =
8-byte, type `"@"`, only when `extra > 0`); do not "simplify" back
to passing `extra` to `allocateClassPair`, and do not confuse it
with the proxy class's separate `tl_guest` ivar
(`hostcall.c:526`). This is a porting trap, not a C bug to keep
fixing — flag it in the assembled `mirror.rs` doc comment.

**B4 — `isKindOfClass` mixed-domain chain walk.** `src/hostcall.c:268-277`
(`tl_class_is_kind`): one loop walks guest superclass pointers
(`rd_mem(k+8,8)` while `in_regions(k,40)`) and then, without a
domain boundary, host `class_getSuperclass` once the pointer
leaves guest regions; equality `k == want` is tested against
either domain's representation; 256 hops then silent `false`.
Callers: proxy IMP `tl_proxy_isKindOfClass` (`hostcall.c:795-800`,
`want` is a host class, starting node is the *guest* klass) and
the `try_msgsend` fast path (`hostcall.c:1199-1200`, both guest).
Slice reference: sits between slice 91's typedef block
(`hostcall.c:232-267`) and the msgsend slice (`hostcall.c:1123+`);
the fix lands in whichever objc slice owns `tl_class_is_kind`,
with the call-site split in `mirror.rs`/`msgsend.rs`.
Rust fix: two explicit walks — guest chain via `rd_mem(k+8)` with
a visited-set (cycle-safe; hop cap becomes a diagnosed `false`,
not silent), host chain via `class_getSuperclass` — translating
at the boundary through `tl_mirror_guest_super`
(`hostcall.c:573-582`): guest-want compares in the guest walk,
host-want compares in the host walk after translation. Never
deref a host class pointer as guest memory or vice versa.

**B5 — HFA struct copies truncated/duplicated in `try_msgsend`.**
`src/hostcall.c:1289-1323`: for FP/HFA struct args, C packs leaves
into `unsigned char srcb[256]` and truncates at 256 bytes
(`cpsz = min(size,256)`), caps register slots at 2×16 bytes, and
*mirrors* a copy onto the stack arg area (deliberate — AppKit
geometry IMPs read both, per the C comment at `:1304-1314`; keep
the double-store). The return path similarly truncates
`sret_tmp[512]` copies (`hostcall.c:1279,1370-1390`). Slice
reference: the `try_msgsend` slice (`hostcall.c:1123-1394`) using
the `objc_classify` slice's `ObjCType` (`hostcall.c:325-353`);
adjacent but distinct from slice 65 (std::string sret).
Rust fix: one source buffer sized `ti.size` (no 256/512 truncation;
size beyond a sane bound is a loud exit 126), leaf extraction
unified (C's float path advances `fp_src` inside the loop while
the double path indexes — port one correct advance), SysV xmm
slot assignment from the packed buffer, stack mirror of exactly
`size` bytes 8-aligned. Keep the regs+stack double-store — that
part is ABI, not bug.

Same-class caps to audit while in these files (fix only if the
assembler is already editing the site; otherwise preserve and
note): `g_libs[32]`/`g_libhandles[32]` (`tl.h:93-94`),
`g_rpaths[16]` (`tl.h:116`), `g_dep_inits[512]` (`tl.h:117`, also
capped again in `main.c:167-180`), `g_segs[64]`/`g_sections[1024]`
(`tl.h:108,114` — Mach-O-derived, leave), `MAX_IMPORTS`/
`MAX_GUEST_SYMS` (200000, `tl.h:67-68` — leave).

## 6. Risks

### 6.1 `host_call.s` gate ABI

Three asm entry points (`src/host_call.s`), declared in `tl.h:28-32`
and `hostcall.c:547,903`. Signatures are load-bearing and easy to
get subtly wrong in Rust:

- `tl_host_call(fn, a0..a5, stack_args, n_stack) -> long`:
  SysV `rdi=fn, rsi..r9=a0..a4`, `a5`+ptr+n on the stack; copies
  `n_stack` qwords to a fresh 16-aligned outgoing stack, sets
  `rax=0` (variadic: no FP vector count), calls `fn`. Returns
  `rax`. It preserves `r12/r13` by pushing them — Rust wrappers
  must still treat the gate as an ordinary `extern "C"` call
  (callee-saved discipline is the asm's job, not the caller's).
- `tl_host_call_fp(fn, gp0..gp5, fp_bits, nfp, stack_args, n_stack, fp_out)`:
  loads xmm0–7 with `movups` from `fp_bits[0..8]` — **always**
  128 bytes, regardless of `nfp` — and stores xmm0 (16 bytes) to
  `*fp_out` if non-NULL. Rust side: `fp_bits` must be a
  `#[repr(C)] [u128; 8]` (align 16 via `u128`), always fully
  initialized (zero-filled) even when `nfp < 8`, exactly as C
  callers do (`unsigned __int128 fp[8]={0}`). `rax = nfp` (not
  0) — this is the variadic-with-FP path (`printf("%f")`, libm).
  Mixing up the two gates' `rax` values is the classic break.
- `tl_imp_trampoline`: called *by host code* as an ObjC IMP
  (SysV: `rdi=self, rsi=_cmd, rdx/rcx/r8/r9` GP, xmm0–7 FP, stack
  args above the return address, `rax` = vector count). Saves a
  192-byte `TlImpCtx` on its own stack frame: `gp[6]` @0,
  `fp[8]` @48, `stack_args` @176 (= `lea 16(%rbp)` — points into
  the *caller's* stack), `al` @184; calls `tl_trampoline_handler(ctx)`;
  returns `gp[0]→rax`, `gp[1]→rdx`, `fp[0]→xmm0`. Rust side:
  `tl_trampoline_handler` must be `#[no_mangle] pub extern "C" fn`
  taking `*mut TlImpCtx` with `#[repr(C)]` layout asserts at
  offsets 0/48/176/184 (mirror slice 45's assert style). The
  ctx/stack_args pointers are valid only during the handler call —
  any guest IMP invoked from it must copy stack args before
  returning (slice 77's `guest_call_imp_regs` discipline).
  Mirror methods are registered with the *asm function pointer
  itself* (`hostcall.c:634+`), never a Rust closure.

Mitigations: keep `host_call.s` byte-identical, assembled by clang
from `build.rs` (§3) — no `global_asm!` rewrite, no Rust
reimplementation of the gate. Declare the three symbols once in
`gate.rs`; slices' local `extern` copies (01, 52, 61, 63, 65, 77,
91) are replaced by `crate::gate::…`. Mach-O leading underscore:
Rust symbol `tl_host_call` *is* `_tl_host_call` on Darwin — do not
add underscores by hand. Test the gate early: step 4's nostdlib
`hello` needs only `svc`, *not* the gate; the first gate exercise
is step 5's `hello.arm64` (`printf`). Smoke it with a unit test
calling a known host fn (e.g. `strlen`/`sqrt`) through both gates
before wiring dispatch.

### 6.2 Signal handling and the fault path

Current design (`memory.c:11-21,153-177`; `interp.c:71-72`):
`run_interp` reinstalls `sigaction(SIGSEGV/SIGBUS, fault_handler,
SA_SIGINFO|SA_ONSTACK)` on *every* entry (results ignored, old
handler never saved/restored — preserve or improve deliberately,
not accidentally). `SA_ONSTACK` is currently a no-op (no
`sigaltstack` is ever installed; grep finds none) — do not
"fix" this by installing an altstack without re-testing; faulting
on a nearly-exhausted host stack is a known sharp edge either way.
`fault_handler` is async-signal-context code: if the thread's
armed flag is set, record `si_addr` and `siglongjmp`; else
`_exit(128+sig)`. The guarded path in `rd_mem`/`wr_mem` is:
`sigsetjmp(jb,1)` → arm → `memcpy` → disarm; on jump, print the
C diagnostic (`reading/writing %#llx at pc=%#llx`, fault addr +
`g_cur_pc`) and `exit(139)`. The in-regions fast path is unguarded
(a registered-but-unmapped range faults *disarmed* → silent
`_exit(128+sig)`, exactly as C).

Rust risks, in order:

1. **`sigjmp_buf` layout.** Std-only means hand FFI. Slice 52
   over-allocates opaque storage "for Darwin arm64 (196 bytes)" —
   the host is **x86_64**, whose `sigjmp_buf`/`siginfo_t`
   (`si_addr` offset) differ. Verify sizes/offsets on x86_64
   against a compiled C probe during assembly (or over-allocate
   generously, align 16, and assert with a probe *test*); never
   hardcode arm64 numbers. Struct locals modified between
   `sigsetjmp` and the copy must not be live across the jump
   (POSIX indeterminate-value rule; slice 52 TODO 5).
2. **Handler must touch only pre-initialized TLS.** A Rust
   `thread_local!` `Cell` lazily initializes on first access —
   the handler must never be the first access. Pre-touch all
   fault TLS on each thread that enters `run_interp` (main,
   `guest_thread_entry`, `run_guest_fn2` re-entry) inside
   `install_fault_handlers` (slice 01), before arming. No
   allocation, no `RefCell`, no locks in the handler — read the
   armed flag, write addr, `siglongjmp`, `_exit`. `_exit`, not
   `process::exit` (no destructors in signal context) and not a
   Rust panic (unwind through a signal frame is UB; also
   §6.3 panic note).
3. **Nested `run_interp`.** Initializers (`main.c:182-188`),
   `run_guest_fn2` (77), and the IMP trampoline re-enter the
   loop on the same thread with the *same* thread-local jump
   buffer — C semantics: inner armed copies work, and Cpu
   save/restore is wholesale. Keep the single per-thread buffer;
   do not stack buffers.
4. **Interim option:** keep C `memory.c`'s fault core linked
   (slice 52's own D-note says `fault_handler` + TLS must not be
   linked twice — 01 and 52 declare overlapping copies) until
   the x86_64 layout asserts pass, then swap. Either way there
   is exactly one `fault_handler` definition in the binary.

### 6.3 TLS and lifetimes

Thread-locals in C (`tl.h:40-43,62-63`; storage `memory.c:11-13,151`,
`interp.c:4`, `hostcall.c:30,1398`): `cpu`, `tl_tcb_ptr`,
`g_fault_jb`/`g_fault_armed`/`g_fault_addr`, `g_cur_pc`,
`g_handler_stack`, plus function-local LL/SC monitor state
(`interp.c:821`, slice 57) and the IMP-stack cursor (slice 77).
Guest threads are *real host threads* (`pthread_create(
guest_thread_entry)`, slice 68), so Rust `thread_local!` semantics
apply per host thread: first-touch init on the guest thread is
normal, destruction at host-thread exit must be trivial — hence
`Cpu` and friends are POD `#[repr(C)]` arrays of `u64` (no
`String`/`Vec`/`Box`), and `tl_tcb_ptr` stays a raw pointer cell.

Lifetime rules the assembled code must obey (all are "raw pointer"
discipline, since guest pointers are `u64` addresses, never
references):

- **Never hold `&mut Cpu` across a host/guest call.** Host calls
  can re-enter guest code (`run_guest_fn2`, IMP trampoline,
  blocks), which zeroes/restores the whole `Cpu` (slice 77).
  Acquire the thread-local raw pointer, use it for the marshaling
  itself, re-acquire after any `tl_host_call*`/dispatch/IMP call.
  The same applies to `&LoaderState`: `dep_phase1/2` swaps all
  loader globals mid-operation (`loader.c:406-486`, slice 45) —
  copy owned data (lib names, `inits` vec) out before the swap;
  the C pattern of re-reading `ds->libs` after restore
  (`loader.c:563-568`) is deliberate, keep it.
- **No borrowed slices into guest/file memory across calls.**
  `g_file`/`g_hdr`/`g_segs` are raw pointers into a never-freed
  file buffer (shallow snapshots; runtime path leaks snapshots by
  design, `loader.c:623` comment). Slice access
  (`from_raw_parts`) only inside a single function with no
  intervening `load_file`/`map_guest`. Guest strings copied at
  boundaries into owned `String`/`CString` before storage in
  `g_imports`/`g_guest_syms` (C `strdup`s at registration —
  `hostcall.c:42-70`); host `SEL`/class pointers stored as
  `*mut c_void`/`usize` with explicit `unsafe impl Send/Sync`
  justified by the table mutexes, never as Rust references.
- **Static tables are `Sync` or they are bugs.** Region, import,
  and guest-sym tables are read/written from multiple guest
  threads. `static mut` + hand-rolled locking works but every
  access is `unsafe` and auditable; `OnceLock<Mutex<…>>` is
  safer and std-only. Pick per-table in step 1 and be consistent.
  Note `g_store_gen` is atomic-relaxed fetch-add before the
  region check (`memory.c:169`, slice 57) — `AtomicU64` with
  `Relaxed`, `fetch_add` at `wr_mem` entry, faults included.
- **Panics must not cross `extern "C"`.** Guest/host frames are
  not Rust frames: an unwind through `tl_host_call`, a host IMP,
  or a guest-thread entry is UB (and aborts on modern Rust at the
  `extern "C"` boundary). Prefer `wrapping_*` arithmetic and
  checked conversions at every site slices ported from wrapping
  C `uint64_t` code; consider `panic = "abort"` in
  `[profile.release]` as belt-and-braces (deviation from slice
  96's template — decide explicitly, record in `Cargo.toml`).
- **Leaks are load-bearing.** Mapped guest images, file buffers,
  and (runtime path) snapshots persist for process life. Slice
  45 returns `Box<LoaderSnap>`; the integrating code drops the
  box only after `dep_phase2` on the static path and
  `Box::leak`/`mem::forget`s it on the runtime path. Do not
  "fix" these into tidy drops — unmapping/invalidating pointers
  guest code still holds is worse.
- **`environ`/`argv` bytes.** Guest argv/envp are built by
  copying host strings onto the guest stack (`main.c:137-164`).
  Use `args_os`; copy bytes, don't assume UTF-8. The C caps
  (env ≤200, argv arrays `[256]`) are format-ish limits — keep
  or guard with loud errors, don't silently truncate.

## 7. Assembly checklist (summary)

1. Inventory slices by header anchors; assign §1 homes; dedupe
   `Cpu`/helpers/`math_fp_nargs`/fault declarations.
2. Land types/state/gate declarations; crate compiles empty.
3. Memory (51+56, 52, 54, 57, 55) → `cargo test` green.
4. Loader (37, binds, exports, 45, 44, deps with **B1/B2**, 49)
   → `tl info`/`tl imports` diff clean vs C.
5. Interp loop (01) + blocks in C order → nostdlib guests clean.
6. Hostcall (60, 59, 77, 61 spine, intercepts in order) →
   full `run-tests.sh` + stdout/exit baseline diffs clean.
7. ObjC (91, 88, encoding, lookup, mirror with **B3**, trampoline,
   msgsend with **B4/B5**) → MiniApp manual smoke.
8. CLI/run-mode + `main.rs`; Automake delegation (§3); clean
   out-of-tree `make check` green; promote crate to repo root.
