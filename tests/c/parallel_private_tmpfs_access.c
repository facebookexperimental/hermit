/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Private-tmpfs root permission control. The child keeps a fresh-file lease
 * while asking F_OK of the containing directory. Native Linux succeeds.
 */
#include <stddef.h>
#if !defined(__x86_64__)
#error "x86-64 Linux only"
#endif
static long raw(long n,long a,long b,long c,long d) {
    register long fourth __asm__("r10")=d; long r;
    __asm__ volatile("syscall":"=a"(r):"a"(n),"D"(a),"S"(b),"d"(c),"r"(fourth):"rcx","r11","memory");
    return r;
}
__attribute__((noreturn)) static void finish(int s) {
    raw(60,s,0,0,0); __builtin_unreachable();
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv=(const char *const *)(stack+1);
    if(stack[0]!=2 || argv[1][0]!='/') return 64;
    char name[4096]; size_t i=0;
    for(;argv[1][i];++i) {if(i>=sizeof(name)-16)return 65;name[i]=argv[1][i];}
    const char tail[]="/held-file";
    for(size_t j=0;j<sizeof(tail);++j)name[i+j]=tail[j];
    long child=raw(57,0,0,0,0);
    if(child<0)return 66;
    if(!child) {
        long fd=raw(257,-100,(long)name,1|64|128,0600);
        if(fd<0)finish(67);
        if(raw(21,(long)argv[1],0,0,0)!=0)finish(68);
        if(raw(3,fd,0,0,0)!=0)finish(69);
        finish(0);
    }
    int status=-1;long waited;
    do {waited=raw(61,child,(long)&status,0,0);}while(waited==-4);
    if(waited!=child || status!=0)return 70;
    static const char result[]="private-root access complete\n";
    return raw(1,1,(long)result,sizeof(result)-1,0)==sizeof(result)-1?0:71;
}
__asm__(".global _start\n.type _start,@function\n_start:\nxor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\ncall fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
