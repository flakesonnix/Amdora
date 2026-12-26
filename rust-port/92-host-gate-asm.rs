// Slice 92: host-call gates `tl_host_call` and `tl_host_call_fp`.
//
// C/asm sources ported:
// - `src/host_call.s:1-44` — `tl_host_call(fn, a0,a1,a2,a3,a4,a5,
//   stack_args_ptr, n_stack_args)`: GP-only SysV gate with `rax = 0`.
// - `src/host_call.s:46-106` — `tl_host_call_fp(fn, gp0..gp5, fp_bits_ptr,
//   nfp, stack_ptr, nstack, fp_out_ptr)`: GP+FP SysV gate loading
//   xmm0..7, `rax = nfp`, optional xmm0 store to `*fp_out`.
// - `src/tl.h:28-32` — the exact C declarations mirrored by the
//   `extern "C"` block below (`long` == `c_long` on LP64 macOS x86_64;
//   `unsigned __int128 *` == `*mut/*const u128` as a pointer type).
// - Caller-side array shapes in `src/hostcall.c` (e.g. zero-initialised
//   `unsigned __int128 fp[8]` at `:192` and `:2089`, `&fpout` at `:1361`
//   and `:2094`) are cited only as the precondition evidence for the
//   unconditional 128-byte `fp_bits` loads. Dispatch logic itself belongs
//   to the hostcall slices and is not ported here.
//
// Explicitly NOT ported: `src/host_call.s:108-142`,
// `tl_imp_trampoline` — the opposite-direction (host IMP -> guest
// handler) gate — see TODOs.
//
// Delivery choice (`global_asm!` vs fallback `const &str`):
// - `global_asm!` is practical as a language matter: it is stable
//   (`std::arch::global_asm`), and these whole-function bodies take no
//   Rust operands/registers, so there is nothing for `asm!` register
//   classes to express. It is therefore the active definition in this
//   standalone, std-only slice, `cfg`-gated to `x86_64` + `macos`
//   (the only host the original `.s` targets).
// - It is nevertheless impractical as the *integrated* build route by
//   project decision: slices 96 (`96-cargo-scaffold.rs` §(c)) and 100
//   (`100-integration-plan.md` §3, §6.1) decided the canonical build
//   keeps `src/host_call.s` byte-identical, assembled by clang from
//   `build.rs` (reproducing `Makefile.am`'s `host_call.o` rule), with
//   the Rust side holding `extern "C"` declarations only — specifically
//   to avoid forking the asm into a string literal and to keep clang's
//   Mach-O `.section` handling. The identical fallback `const &str`
//   copies below exist for that external-assembly route (and for
//   toolchains/targets where `global_asm!` is unavailable).
// - Exactly ONE definition mechanism may be linked: if the `global_asm!`
//   blocks are enabled, do not also link `host_call.s` or an object
//   assembled from the fallback consts (duplicate `_tl_host_call` /
//   `_tl_host_call_fp` symbols); if the clang/`build.rs` route is
//   adopted, disable/remove the `global_asm!` blocks (and, following
//   96/100 literally, keep the original `.s` as the single source and
//   drop the consts too). See build notes under the consts.
//
// Semantics preserved (instruction stream byte-for-byte; the only
// textual changes are whitespace and omission of the originals'
// trailing C-style asm comments, which do not encode). The original
// numeric local labels are retained verbatim (`1:` in `tl_host_call`,
// `2:`/`3:` in `tl_host_call_fp`): each `global_asm!`/const block is
// self-contained (jump and target in the same contiguous block), and
// keeping the numerals also keeps the assembler's short-branch
// relaxation identical to the `.s` (named `.L*` labels were measured
// to flip the copy-guard `jz` to its long form, +4 bytes):
// - Common prologue: `push %rbp; mov %rsp,%rbp`, then callee-saved
//   registers are pushed and SysV GP/pointer args are saved to
//   rbp-relative slots before `rsp` is moved. That is what lets the
//   epilogue restore callee-saved regs from `-8(%rbp)…` and discard the
//   outgoing stack-copy area with a single `mov %rbp,%rsp`.
// - Stack-copy area sizing, both gates, verbatim:
//     rax = (n_stack << 3) + 15  (mod 2^64, unsigned wrap as in asm)
//     rax &= -16                 ; align_up(n_stack*8, 16); 0 when n==0
//     rsp -= rax;  rsp &= -16    ; destination 16-aligned regardless of
//                                ; the 7/9-push parity, so at `call` rsp
//                                ; is 16-aligned and the callee sees the
//                                ; SysV-required rsp%16==8 entry state.
//   `rep movsq` (rsi=src, rdi=rsp dest, rcx=n qwords) copies the stack
//   args, guarded by the original `test %rcx,%rcx; jz` (a zero count
//   would make `rep movsq` a no-op anyway; the branch is preserved).
//   DF is NOT cleared (`cld` absent, as in the `.s`): SysV entry
//   guarantees DF=0 and `rep movsq` does not change it.
// - Outgoing GP shuffle is from the saved slots / incoming stack slot,
//   in an order that cannot clobber a not-yet-loaded source:
//   `tl_host_call`: r9=a5 (16(%rbp)) first, then r8..rdi <- saved
//   a4..a0 from -56/-48/-40/-32/-24(%rbp); `tl_host_call_fp`: r9=gp5
//   (16(%rbp)), then r8..rdi <- gp4..gp0 from -72/-64/-56/-48/-40(%rbp).
//   Per-gate slot maps are spelled out above each gate.
// - `fn` is held in %r11 across the copy/loads/call. %r11 (and %r10 in
//   the FP gate, holding stack_ptr until the copy is set up) are
//   caller-saved scratch: deliberately not restored, exactly as any
//   SysV callee may clobber them. Every callee-saved reg the gates
//   touch (r12/r13, plus r14/r15 in the FP gate) is pushed on entry
//   and restored on exit; %rbp via `pop`. %rax (and %xmm0 in the FP
//   gate) survive the epilogue untouched.
// - GP gate sets `xor %rax,%rax` before the call: variadic AL=0 (no
//   vector registers), even though the callee is dynamically typed.
// - FP gate quirks, all preserved: xmm0..7 are loaded UNCONDITIONALLY
//   with `movups` from fp_bits+0,16,…,112 (128 bytes readable required
//   even for nfp==0; nfp never gates the loads); `mov %r15,%rax` sets
//   the full 64-bit rax=nfp (AL is the variadic vector count the callee
//   reads); after the call, `test %r14,%r14; jz` guards a single
//   `movups %xmm0,(%r14)` 16-byte store through fp_out (NULL = skip;
//   store does not alter rax/xmm0).
// - No validation anywhere, as in the `.s`: NULL `fn`, negative/huge
//   `n_stack` (wrap in `n<<3`, huge `rep movsq` count), NULL/short
//   `fp_bits`, or a stack allocation that does not fit all fault or
//   corrupt exactly as the C gate does. Callers uphold the contracts
//   documented on the `extern` declarations.
// - `.align 4` is retained verbatim: on Mach-O x86 that is a
//   power-of-two alignment = 16 bytes, NOT 4 bytes. The leading
//   underscore in `_tl_host_call`/`_tl_host_call_fp` is the Mach-O
//   spelling; Rust identifiers stay underscore-free (`tl_host_call` IS
//   `_tl_host_call` on Darwin — see 100 §6.1).
// - No `.cfi_*` directives, as in the original (see TODOs). Trailing
//   C-style asm comments from the `.s` are omitted from the asm strings
//   (no encoding effect); the explanations live in these Rust comments.
//
// TODOs (integration):
// - Pick exactly one assembly mechanism per the Delivery choice above
//   and delete the other(s), dedupe the `extern "C"` block with the
//   shared `gate.rs` declarations (100 §6.1; slices 01/52/61/63/65/77/
//   91 carry local copies), and keep the fallback consts mechanically
//   identical to the `global_asm!` bodies until one copy is removed.
// - Verification still owed at integration: no `rustc` was available in
//   the authoring environment, so the asm text was checked by assembling
//   it with clang's LLVM integrated assembler for `x86_64-apple-darwin`
//   and comparing the emitted instruction stream with `host_call.s`;
//   the Rust file itself must still be compiled with rustc/cargo for
//   `x86_64-apple-darwin` (check the cfg-gated `global_asm!` blocks
//   actually assemble under rustc's IAS invocation, and `nm` shows
//   `_tl_host_call`/`_tl_host_call_fp` defined exactly once).
// - Differential smoke tests against the C gate: n_stack ∈ {0,1,2,3,8}
//   verifying stack qwords land at outgoing rsp+8*i; GP args in
//   rdi/rsi/rdx/rcx/r8/r9; rax==0 vs rax==nfp at the callee; xmm0..7 bit
//   patterns (incl. nfp==0, which must still load); fp_out NULL vs
//   non-NULL (16-byte xmm0 store); sentinel r12-r15 values clobbered by
//   the callee are restored; rax/xmm0 returns intact.
// - Unwind info: the original gates have no CFI, so a host unwinder
//   cannot traverse them (agents-next/38, 39 §3.1 call `.cfi_offset`
//   directives for the pushed regs a prerequisite for any guarded/
//   exception-translating wrapper). Not added here — that is a separate,
//   test-backed change; CFI directives would not alter instruction bytes
//   but would add unwind tables, so they must not sneak in untested.
// - Non-macOS / non-x86_64 hosts: `global_asm!` is cfg'd out and the
//   externs will not resolve. An ELF variant needs `.text` instead of
//   `.section __TEXT,__text`, no leading underscore on the symbols, and
//   `.p2align 4` in place of Mach-O's `.align 4`; an arm64 host needs a
//   wholly different gate. tl's host is x86_64 macOS, so none is ported.
// - Hardening deliberately NOT done (semantic divergences): `cld`,
//   n_stack>=0 / fp_bits-non-NULL checks, stack probing for huge
//   allocations, gating the xmm loads on nfp.
// - `tl_imp_trampoline` (`host_call.s:108-142`) is out of scope here;
//   port it with its own slice (it calls back into Rust, so it cannot
//   be a bare `global_asm!` clone without a `#[no_mangle]` handler).

use std::ffi::c_void;
use std::os::raw::c_long;

extern "C" {
    /// C: `long tl_host_call(void *fn, long a0,long a1,long a2,long a3,
    /// long a4,long a5, uint64_t *stack_args, long n_stack)` (`tl.h:28`).
    ///
    /// Calls `fn(a0..a5, stack_args[0..n_stack-1])` under SysV with
    /// `rax = 0` (variadic, no FP registers) and returns its `%rax`.
    /// Defined by the asm below (or by `host_call.s` at integration).
    ///
    /// Caller contract (unchecked, exactly as in C): `func` is a
    /// non-NULL SysV-callable address; `n_stack >= 0`; if
    /// `n_stack > 0`, `stack_args` is readable for `n_stack` qwords;
    /// the aligned outgoing copy (`align_up(n_stack*8,16)` bytes plus
    /// alignment slack) fits the host stack; DF is clear on entry.
    pub fn tl_host_call(
        func: *const c_void,
        a0: c_long,
        a1: c_long,
        a2: c_long,
        a3: c_long,
        a4: c_long,
        a5: c_long,
        stack_args: *const u64,
        n_stack: c_long,
    ) -> c_long;

    /// C: `long tl_host_call_fp(void *fn, long a0,long a1,long a2,
    /// long a3,long a4,long a5, unsigned __int128 *fp_bits, long nfp,
    /// uint64_t *stack_args, long n_stack, unsigned __int128 *fp_out)`
    /// (`tl.h:30`).
    ///
    /// Calls `fn(gp0..gp5, stack_args[0..n_stack-1])` under SysV with
    /// xmm0..7 loaded from `fp_bits[0..8]`, `rax = nfp`, returns `%rax`,
    /// and stores the full `%xmm0` (16 bytes) to `*fp_out` when
    /// `fp_out` is non-NULL.
    ///
    /// Caller contract (unchecked, exactly as in C): as for
    /// `tl_host_call`, plus `fp_bits` must be readable for the full
    /// 128 bytes REGARDLESS of `nfp` (the loads are unconditional;
    /// C callers pass a zero-initialised `[u128; 8]`), and `fp_out`
    /// must be NULL or writable for 16 bytes.
    pub fn tl_host_call_fp(
        func: *const c_void,
        gp0: c_long,
        gp1: c_long,
        gp2: c_long,
        gp3: c_long,
        gp4: c_long,
        gp5: c_long,
        fp_bits: *const u128,
        nfp: c_long,
        stack_args: *const u64,
        n_stack: c_long,
        fp_out: *mut u128,
    ) -> c_long;
}

// ---- fallback asm source ---------------------------------------------------
// Byte-identical copies of the `global_asm!` bodies below, for the
// external-assembly route. Build notes:
// - Write `TL_HOST_CALL_ASM_SRC` and `TL_HOST_CALL_FP_ASM_SRC` (in that
//   order, matching `host_call.s`) to a `.s` file and assemble/link it
//   exactly as the C build does `host_call.o` (`Makefile.am:8`-style:
//   `clang -arch x86_64 -c host_gates.s`), then DISABLE the `global_asm!`
//   blocks so each symbol is defined once. Each const also assembles
//   standalone if only one gate is needed.
// - The text is Mach-O/x86_64 only (`.section __TEXT,__text`, leading
//   `_` symbols, Mach-O `.align 4`); see TODOs for the ELF adaptations.
//   Do not feed it to a non-x86_64 target.

/// Fallback asm source for `_tl_host_call` (see module notes). Must stay
/// identical to the `global_asm!` body below until one copy is deleted.
#[allow(dead_code)]
pub const TL_HOST_CALL_ASM_SRC: &str = r#"
.section __TEXT,__text
.globl _tl_host_call
.align 4
_tl_host_call:
	pushq %rbp
	movq %rsp,%rbp
	pushq %r12
	pushq %r13
	pushq %rsi
	pushq %rdx
	pushq %rcx
	pushq %r8
	pushq %r9
	movq %rdi,%r11
	movq 24(%rbp),%r12
	movq 32(%rbp),%r13
	movq %r13,%rax
	shlq $3,%rax
	addq $15,%rax
	andq $-16,%rax
	subq %rax,%rsp
	andq $-16,%rsp
	movq %rsp,%rdi
	movq %r12,%rsi
	movq %r13,%rcx
	testq %rcx,%rcx
	jz 1f
	rep movsq
1:
	movq 16(%rbp),%r9
	movq -56(%rbp),%r8
	movq -48(%rbp),%rcx
	movq -40(%rbp),%rdx
	movq -32(%rbp),%rsi
	movq -24(%rbp),%rdi
	xorq %rax,%rax
	call *%r11
	movq -8(%rbp),%r12
	movq -16(%rbp),%r13
	movq %rbp,%rsp
	popq %rbp
	ret
"#;

/// Fallback asm source for `_tl_host_call_fp` (see module notes). Must
/// stay identical to the `global_asm!` body below until one copy is
/// deleted.
#[allow(dead_code)]
pub const TL_HOST_CALL_FP_ASM_SRC: &str = r#"
.section __TEXT,__text
.globl _tl_host_call_fp
.align 4
_tl_host_call_fp:
	pushq %rbp
	movq %rsp,%rbp
	pushq %r12
	pushq %r13
	pushq %r14
	pushq %r15
	pushq %rsi
	pushq %rdx
	pushq %rcx
	pushq %r8
	pushq %r9
	movq %rdi,%r11
	movq 24(%rbp),%r12
	movq 48(%rbp),%r13
	movq 56(%rbp),%r14
	movq 32(%rbp),%r15
	movq 40(%rbp),%r10
	movq %r13,%rax
	shlq $3,%rax
	addq $15,%rax
	andq $-16,%rax
	subq %rax,%rsp
	andq $-16,%rsp
	movq %rsp,%rdi
	movq %r10,%rsi
	movq %r13,%rcx
	testq %rcx,%rcx
	jz 2f
	rep movsq
2:
	movups (%r12),%xmm0
	movups 16(%r12),%xmm1
	movups 32(%r12),%xmm2
	movups 48(%r12),%xmm3
	movups 64(%r12),%xmm4
	movups 80(%r12),%xmm5
	movups 96(%r12),%xmm6
	movups 112(%r12),%xmm7
	movq 16(%rbp),%r9
	movq -72(%rbp),%r8
	movq -64(%rbp),%rcx
	movq -56(%rbp),%rdx
	movq -48(%rbp),%rsi
	movq -40(%rbp),%rdi
	movq %r15,%rax
	call *%r11
	testq %r14,%r14
	jz 3f
	movups %xmm0,(%r14)
3:
	movq -8(%rbp),%r12
	movq -16(%rbp),%r13
	movq -24(%rbp),%r14
	movq -32(%rbp),%r15
	movq %rbp,%rsp
	popq %rbp
	ret
"#;

// ---- the gates (`global_asm!`, the active definition in this slice) --------
//
// `tl_host_call` slot map (offsets from %rbp after `push %rbp`):
//   incoming stack: 16=a5, 24=stack_args, 32=n_stack
//   saved: -8=r12, -16=r13, -24=a0 (rsi), -32=a1 (rdx), -40=a2 (rcx),
//          -48=a3 (r8), -56=a4 (r9)
//   outgoing: rdi/rsi/rdx/rcx/r8/r9 = a0..a5, stack copy at %rsp, rax=0.
#[cfg(all(target_arch = "x86_64", target_os = "macos"))]
std::arch::global_asm!(
    r#"
.section __TEXT,__text
.globl _tl_host_call
.align 4
_tl_host_call:
	pushq %rbp
	movq %rsp,%rbp
	pushq %r12
	pushq %r13
	pushq %rsi
	pushq %rdx
	pushq %rcx
	pushq %r8
	pushq %r9
	movq %rdi,%r11
	movq 24(%rbp),%r12
	movq 32(%rbp),%r13
	movq %r13,%rax
	shlq $3,%rax
	addq $15,%rax
	andq $-16,%rax
	subq %rax,%rsp
	andq $-16,%rsp
	movq %rsp,%rdi
	movq %r12,%rsi
	movq %r13,%rcx
	testq %rcx,%rcx
	jz 1f
	rep movsq
1:
	movq 16(%rbp),%r9
	movq -56(%rbp),%r8
	movq -48(%rbp),%rcx
	movq -40(%rbp),%rdx
	movq -32(%rbp),%rsi
	movq -24(%rbp),%rdi
	xorq %rax,%rax
	call *%r11
	movq -8(%rbp),%r12
	movq -16(%rbp),%r13
	movq %rbp,%rsp
	popq %rbp
	ret
"#, options(att_syntax)
);

// `tl_host_call_fp` slot map (offsets from %rbp after `push %rbp`):
//   incoming stack: 16=gp5, 24=fp_bits, 32=nfp, 40=stack_args,
//                   48=n_stack, 56=fp_out
//   saved: -8=r12 (fp_bits across the copy), -16=r13 (n_stack),
//          -24=r14 (fp_out across the call), -32=r15 (nfp),
//          -40=gp0 (rsi), -48=gp1 (rdx), -56=gp2 (rcx), -64=gp3 (r8),
//          -72=gp4 (r9); stack_ptr rides %r10 until the copy is set up.
//   outgoing: rdi/rsi/rdx/rcx/r8/r9 = gp0..gp5, xmm0..7 from fp_bits,
//             rax=nfp, stack copy at %rsp; xmm0 -> *fp_out if non-NULL.
#[cfg(all(target_arch = "x86_64", target_os = "macos"))]
std::arch::global_asm!(
    r#"
.section __TEXT,__text
.globl _tl_host_call_fp
.align 4
_tl_host_call_fp:
	pushq %rbp
	movq %rsp,%rbp
	pushq %r12
	pushq %r13
	pushq %r14
	pushq %r15
	pushq %rsi
	pushq %rdx
	pushq %rcx
	pushq %r8
	pushq %r9
	movq %rdi,%r11
	movq 24(%rbp),%r12
	movq 48(%rbp),%r13
	movq 56(%rbp),%r14
	movq 32(%rbp),%r15
	movq 40(%rbp),%r10
	movq %r13,%rax
	shlq $3,%rax
	addq $15,%rax
	andq $-16,%rax
	subq %rax,%rsp
	andq $-16,%rsp
	movq %rsp,%rdi
	movq %r10,%rsi
	movq %r13,%rcx
	testq %rcx,%rcx
	jz 2f
	rep movsq
2:
	movups (%r12),%xmm0
	movups 16(%r12),%xmm1
	movups 32(%r12),%xmm2
	movups 48(%r12),%xmm3
	movups 64(%r12),%xmm4
	movups 80(%r12),%xmm5
	movups 96(%r12),%xmm6
	movups 112(%r12),%xmm7
	movq 16(%rbp),%r9
	movq -72(%rbp),%r8
	movq -64(%rbp),%rcx
	movq -56(%rbp),%rdx
	movq -48(%rbp),%rsi
	movq -40(%rbp),%rdi
	movq %r15,%rax
	call *%r11
	testq %r14,%r14
	jz 3f
	movups %xmm0,(%r14)
3:
	movq -8(%rbp),%r12
	movq -16(%rbp),%r13
	movq -24(%rbp),%r14
	movq -32(%rbp),%r15
	movq %rbp,%rsp
	popq %rbp
	ret
"#, options(att_syntax)
);
