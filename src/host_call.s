/* tl_host_call(fn, a0,a1,a2,a3,a4,a5, stack_args_ptr, n_stack_args)
   SysV: rdi fn, rsi a0, rdx a1, rcx a2, r8 a3, r9 a4, stack arg7=a5 arg8=sargs arg9=n
   Calls fn(a0..a5, sargs[0..n-1]) with rax=0 (variadic, no FP regs). */
	.section	__TEXT,__text
	.globl	_tl_host_call
	.align	4
_tl_host_call:
	pushq	%rbp
	movq	%rsp,%rbp
	pushq	%r12
	pushq	%r13
	pushq	%rsi
	pushq	%rdx
	pushq	%rcx
	pushq	%r8
	pushq	%r9
	movq	%rdi,%r11
	movq	24(%rbp),%r12
	movq	32(%rbp),%r13
	movq	%r13,%rax
	shlq	$3,%rax
	addq	$15,%rax
	andq	$-16,%rax
	subq	%rax,%rsp
	andq	$-16,%rsp
	movq	%rsp,%rdi
	movq	%r12,%rsi
	movq	%r13,%rcx
	testq	%rcx,%rcx
	jz	1f
	rep	movsq
1:	movq	16(%rbp),%r9
	movq	-56(%rbp),%r8
	movq	-48(%rbp),%rcx
	movq	-40(%rbp),%rdx
	movq	-32(%rbp),%rsi
	movq	-24(%rbp),%rdi
	xorq	%rax,%rax
	call	*%r11
	movq	-8(%rbp),%r12
	movq	-16(%rbp),%r13
	movq	%rbp,%rsp
	popq	%rbp
	ret

/* tl_host_call_fp(fn, gp0..gp5, fp_bits_ptr, nfp, stack_ptr, nstack, fp_out_ptr)
   SysV: rdi fn, rsi..r9 gp0..gp4, stack: gp5, fp_ptr, nfp, stack_ptr, nstack, fp_out
   Loads xmm0..7 from fp_bits[0..7], rax=nfp, stores xmm0 to *fp_out if non-NULL. */
	.globl	_tl_host_call_fp
	.align	4
_tl_host_call_fp:
	pushq	%rbp
	movq	%rsp,%rbp
	pushq	%r12
	pushq	%r13
	pushq	%r14
	pushq	%r15
	pushq	%rsi
	pushq	%rdx
	pushq	%rcx
	pushq	%r8
	pushq	%r9
	movq	%rdi,%r11
	movq	24(%rbp),%r12		/* fp_ptr */
	movq	48(%rbp),%r13		/* nstack */
	movq	56(%rbp),%r14		/* fp_out */
	movq	32(%rbp),%r15		/* nfp */
	movq	40(%rbp),%r10		/* stack_ptr */
	movq	%r13,%rax
	shlq	$3,%rax
	addq	$15,%rax
	andq	$-16,%rax
	subq	%rax,%rsp
	andq	$-16,%rsp
	movq	%rsp,%rdi
	movq	%r10,%rsi
	movq	%r13,%rcx
	testq	%rcx,%rcx
	jz	2f
	rep	movsq
2:	movups	(%r12),%xmm0
	movups	16(%r12),%xmm1
	movups	32(%r12),%xmm2
	movups	48(%r12),%xmm3
	movups	64(%r12),%xmm4
	movups	80(%r12),%xmm5
	movups	96(%r12),%xmm6
	movups	112(%r12),%xmm7
	movq	16(%rbp),%r9		/* gp5 */
	movq	-72(%rbp),%r8		/* gp4 */
	movq	-64(%rbp),%rcx		/* gp3 */
	movq	-56(%rbp),%rdx		/* gp2 */
	movq	-48(%rbp),%rsi		/* gp1 */
	movq	-40(%rbp),%rdi		/* gp0 */
	movq	%r15,%rax		/* al = nfp */
	call	*%r11
	testq	%r14,%r14
	jz	3f
	movups	%xmm0,(%r14)
3:	movq	-8(%rbp),%r12
	movq	-16(%rbp),%r13
	movq	-24(%rbp),%r14
	movq	-32(%rbp),%r15
	movq	%rbp,%rsp
	popq	%rbp
	ret
