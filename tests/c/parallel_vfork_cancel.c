/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Cancellation control: the parent is suspended in vfork and the child
 * computes forever. A runner must cancel it; normal completion is a failure.
 * All child instructions are inline asm, with no writes to the shared stack.
 */
#if !defined(__x86_64__)
#error x86_64 only
#endif
__attribute__((naked,noreturn)) void _start(void) {
    __asm__ volatile(
        "mov $58,%eax\n\t"
        "syscall\n\t"
        "test %rax,%rax\n\t"
        "jnz 2f\n\t"
        "1: inc %r9\n\t"
        "jmp 1b\n\t"
        "2: mov $71,%edi\n\t"
        "mov $60,%eax\n\t"
        "syscall\n\t"
        "ud2");
}
