/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A thread that never blocks, and a new thread it waits for
// (https://github.com/rrnewton/hermit/issues/4374).
//
// The main thread creates a worker that only sets a flag, then busy-waits on
// getpid until the flag is set. It prints how much CLOCK_MONOTONIC time passed
// from creating the worker to seeing the flag, in whole milliseconds:
// "worker ran after <N> ms". Under Hermit that is virtual time, so a given
// schedule always prints the same N; it measures how long the spinner kept
// the new thread waiting.
//
// x86_64 with no C library, built with -nostdlib -static: every instruction
// the guest retires, from its first, is in this file. Hermit preempts at
// counts of retired conditional branches, and under --chaos each preemption
// draws from the sched seed, so the schedule a seed gives depends on the
// guest's whole instruction stream. A C guest's stream includes its loader's
// and C library's start-up and its compiler's code, which differ between
// toolchains, and so did the schedule a seed gave. This file's text is the
// same bytes from any assembler and linker: all its state lives on the stack
// and its output text is made from immediates, so it refers to no address
// the linker chooses.

// System call numbers (arch/x86/entry/syscalls/syscall_64.tbl).
#define SYS_write 1
#define SYS_getpid 39
#define SYS_clone 56
#define SYS_exit 60
#define SYS_futex 202
#define SYS_clock_gettime 228
#define SYS_exit_group 231

#define CLOCK_MONOTONIC 1
#define FUTEX_WAIT 0

// CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD |
// CLONE_SYSVSEM | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID: a thread
// sharing everything, as pthread_create makes one, with no TLS of its own.
// The kernel stores the worker's thread ID at WORKER_TID before clone
// returns, and clears it and wakes a futex waiter there when the worker
// exits.
#define THREAD_FLAGS 0x350f00

// The main thread's frame, below the stack it starts on.
#define START_TIME 0		// struct timespec
#define END_TIME 16		// struct timespec
#define WORKER_TID 32		// int
#define FLAG 36			// int
#define LINE 48			// "worker ran after " (17 bytes), digits, " ms\n"
#define LINE_DIGITS (LINE + 17)
#define WORKER_STACK_TOP (128 + 65536)
#define FRAME WORKER_STACK_TOP

	.text
	.globl	_start
	.type	_start, @function
_start:
	sub	$FRAME, %rsp
	movl	$0, FLAG(%rsp)

	mov	$SYS_clock_gettime, %eax
	mov	$CLOCK_MONOTONIC, %edi
	lea	START_TIME(%rsp), %rsi
	syscall

	mov	$SYS_clone, %eax
	mov	$THREAD_FLAGS, %edi
	lea	WORKER_STACK_TOP(%rsp), %rsi
	lea	WORKER_TID(%rsp), %rdx
	mov	%rdx, %r10
	xor	%r8d, %r8d
	lea	FLAG(%rsp), %rbx	// for the worker, which starts on another stack
	syscall
	test	%rax, %rax
	jz	worker
	js	fail

	// The spinner: never blocks, only reads the flag and calls getpid.
spin:
	mov	FLAG(%rsp), %eax
	test	%eax, %eax
	jnz	seen
	mov	$SYS_getpid, %eax
	syscall
	jmp	spin

seen:
	mov	$SYS_clock_gettime, %eax
	mov	$CLOCK_MONOTONIC, %edi
	lea	END_TIME(%rsp), %rsi
	syscall

	// Join the worker: wait until the kernel has cleared its thread ID.
join:
	mov	WORKER_TID(%rsp), %edx
	test	%edx, %edx
	jz	joined
	mov	$SYS_futex, %eax
	lea	WORKER_TID(%rsp), %rdi
	mov	$FUTEX_WAIT, %esi
	xor	%r10d, %r10d
	syscall
	jmp	join

joined:
	// The wait in nanoseconds, then in whole milliseconds.
	mov	END_TIME(%rsp), %rax
	sub	START_TIME(%rsp), %rax
	imul	$1000000000, %rax, %rax
	add	END_TIME+8(%rsp), %rax
	sub	START_TIME+8(%rsp), %rax
	js	fail
	xor	%edx, %edx
	mov	$1000000, %ecx
	div	%rcx

	movabs	$0x722072656b726f77, %rdx	// "worker r"
	mov	%rdx, LINE(%rsp)
	movabs	$0x7265746661206e61, %rdx	// "an after"
	mov	%rdx, LINE+8(%rsp)
	movb	$0x20, LINE+16(%rsp)		// " "

	// The decimal digits: count them, then write them from the last one
	// back, then " ms\n".
	lea	LINE_DIGITS(%rsp), %rdi
	mov	%rax, %r8
	mov	$10, %ecx
1:	inc	%rdi
	xor	%edx, %edx
	div	%rcx
	test	%rax, %rax
	jnz	1b
	mov	%rdi, %r9
	mov	%r8, %rax
2:	xor	%edx, %edx
	div	%rcx
	add	$48, %dl			// '0'
	dec	%rdi
	mov	%dl, (%rdi)
	test	%rax, %rax
	jnz	2b
	movl	$0x0a736d20, (%r9)		// " ms\n"
	lea	4(%r9), %rdx
	lea	LINE(%rsp), %rsi
	sub	%rsi, %rdx
	mov	%rdx, %r12
	mov	$SYS_write, %eax
	mov	$1, %edi
	syscall
	cmp	%r12, %rax
	jne	fail

	mov	$SYS_exit_group, %eax
	xor	%edi, %edi
	syscall

fail:
	mov	$SYS_exit_group, %eax
	mov	$1, %edi
	syscall

	// The worker, on its own stack with the flag's address in rbx (a
	// thread starts with its parent's registers but rax and rsp): sets the
	// flag (a sequentially consistent store, as C's atomic_store) and exits
	// its thread.
worker:
	mov	$1, %eax
	xchg	%eax, (%rbx)
	mov	$SYS_exit, %eax
	xor	%edi, %edi
	syscall
	.size	_start, . - _start

	.section .note.GNU-stack, "", @progbits
