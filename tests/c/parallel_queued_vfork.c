/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Two private creators contend for a vfork/exec window. The shared-MM child never
 * returns through a C frame or writes its parent's stack.
 */
#include <stddef.h>
#if !defined(__x86_64__)
#error x86_64 only
#endif
static __attribute__((always_inline)) inline long call6(long n,long a,long b,long c,long d,long e,long f) {
    register long r10 __asm__("r10")=d,r8 __asm__("r8")=e,r9 __asm__("r9")=f;
    long r;
    __asm__ volatile("syscall":"=a"(r):"a"(n),"D"(a),"S"(b),"d"(c),"r"(r10),"r"(r8),"r"(r9):"rcx","r11","memory");
    return r;
}
#define call4(n,a,b,c,d) call6(n,(long)(a),(long)(b),(long)(c),(long)(d),0,0)
__attribute__((noreturn)) static void finish(int c) {
    call4(60,c,0,0,0); __builtin_unreachable();
}
/* Child executes only this asm until exec/exit. No child C stack writes. */
static long spawn(long nr,const char *image,char *const *args,char *const *env,long exit_only) {
    register long mode __asm__("r8")=exit_only;
    __asm__ volatile(
        "syscall\n\t"
        "test %%rax,%%rax\n\t"
        "jnz 3f\n\t"
        "mov $100000,%%r9d\n\t"
        "5: dec %%r9d\n\t"
        "jnz 5b\n\t"
        "test %%r8,%%r8\n\t"
        "jnz 2f\n\t"
        "mov $59,%%eax\n\t"
        "syscall\n\t"
        "cmp $-2,%%rax\n\t"
        "jne 1f\n\t"
        "2: xor %%edi,%%edi\n\t"
        "jmp 4f\n\t"
        "1: mov $71,%%edi\n\t"
        "4: mov $60,%%eax\n\t"
        "syscall\n\t"
        "ud2\n\t"
        "3:"
        : "+a"(nr)
        : "D"(image),"S"(args),"d"(env),"r"(mode)
        : "rcx","r11","r9","memory","cc");
    return nr;
}
struct ts { long sec,nsec; };
static void wait_child(long child) {
    int status=-1;
    if(child<=0 || call4(61,child,&status,0,0)!=child || status!=0) finish(69);
}
__attribute__((used,noreturn)) static void run(long *stack) {
    long argc=stack[0]; char **argv=(char **)(stack+1);
    char **env=argv+argc+1;
    if(argc==2 && argv[1][0]=='c') finish(0);
    long children[2];
    for(int i=0;i<2;i++) {
        children[i]=call4(57,0,0,0,0);
        if(children[i]<0) finish(68);
        if(children[i]==0) {
            /* Let the original parent create both independent processes. */
            __asm__ volatile("mov $10000,%%ecx\n\t1: dec %%ecx\n\tjnz 1b":::"rcx","cc");
            struct ts before,after;
            if(call4(228,1,&before,0,0)) finish(67);
            char *next[]={argv[0],"child",NULL};
            wait_child(spawn(58,argv[0],next,env,0));
            if(call4(228,1,&after,0,0)) finish(70);
            if(after.sec<before.sec || (after.sec==before.sec && after.nsec<before.nsec)) finish(72);
            finish(0);
        }
    }
    wait_child(children[0]); wait_child(children[1]);
    static const char output[]="queued creation ok\n";
    if(call4(1,1,output,sizeof(output)-1,0)!=sizeof(output)-1) finish(73);
    finish(0);
}
__attribute__((naked,noreturn)) void _start(void) {
    __asm__ volatile("mov %rsp,%rdi\n\tand $-16,%rsp\n\tcall run\n\tud2");
}
