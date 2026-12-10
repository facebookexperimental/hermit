/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Exec the supplied FIFO or ELF-with-FIFO-interpreter. Linux refuses EACCES;
 * the parallel input authenticator must refuse before opening FIFO data.
 */
#include <stddef.h>
#if !defined(__x86_64__)
#error x86_64 only
#endif
static long call3(long n,long a,long b,long c) {
    long r;
    __asm__ volatile("syscall":"=a"(r):"a"(n),"D"(a),"S"(b),"d"(c):"rcx","r11","memory");
    return r;
}
__attribute__((used,noreturn)) static void run(long *stack) {
    long argc=stack[0]; char **argv=(char **)(stack+1);
    char **env=argv+argc+1;
    long status=70;
    if(argc==2) {
        char *args[]={argv[1],NULL};
        if(call3(59,(long)argv[1],(long)args,(long)env)==-13) status=0;
    }
    call3(60,status,0,0); __builtin_unreachable();
}
__attribute__((naked,noreturn)) void _start(void) {
    __asm__ volatile("mov %rsp,%rdi\n\tand $-16,%rsp\n\tcall run\n\tud2");
}
