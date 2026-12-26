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
