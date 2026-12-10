/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Raw x86-64 rendered-procfs route controls. Arguments: ROOT, INPUT, QUERY,
 * mode c (fresh create in a child), s (newfstatat expects ENOENT), x (statx
 * expects success), l (readlink expects ENOENT), a (readlinkat expects ENOENT).
 * Stat and readlink run without an output lease. ROOT and INPUT are retained
 * for the common isolated fixture command shape; no content is read from them.
 */
#include <stddef.h>
#if !defined(__x86_64__)
#error "x86-64 Linux only"
#endif
static long call6(long nr,long a,long b,long c,long d,long e,long f) {
    register long d4 __asm__("r10")=d, d5 __asm__("r8")=e, d6 __asm__("r9")=f;
    long r;
    __asm__ volatile("syscall":"=a"(r):"a"(nr),"D"(a),"S"(b),"d"(c),
                     "r"(d4),"r"(d5),"r"(d6):"rcx","r11","memory");
    return r;
}
#define call4(n,a,b,c,d) call6(n,(long)(a),(long)(b),(long)(c),(long)(d),0,0)
__attribute__((noreturn)) static void finish(int code) {
    call4(60,code,0,0,0); __builtin_unreachable();
}
static void expect(long got,long want,int code) { if(got!=want) finish(code); }
static void route(const char *path, char mode) {
    unsigned char buffer[4096];
    long result;
    if (mode == 'c') {
        result=call4(257,-100,path,1|64|128,0600);
        if(result < 0) finish(91);
        expect(call4(3,result,0,0,0),0,92);
    } else if (mode == 's') {
        expect(call4(262,-100,path,buffer,0),-2,93);
    } else if (mode == 'x') {
        expect(call6(332,-100,(long)path,0,0x7ff,(long)buffer,0),0,94);
    } else if (mode == 'l') {
        expect(call4(89,path,buffer,sizeof(buffer),0),-2,95);
    } else if (mode == 'a') {
        expect(call4(267,-100,path,buffer,sizeof(buffer)),-2,96);
    } else finish(64);
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv=(const char *const *)(stack+1);
    if(stack[0]!=5 || argv[3][0]!='/') return 64;
    if(argv[4][0]=='c') {
        long child=call4(57,0,0,0,0); if(child<0) return 67;
        if(!child) { route(argv[3],argv[4][0]); finish(0); }
        int status=-1; long waited;
        do { waited=call4(61,child,&status,0,0); } while(waited==-4);
        if(waited!=child || status) return 72;
    } else route(argv[3],argv[4][0]);
    static const char ok[]="rendered routes complete\n";
    return call4(1,1,ok,sizeof(ok)-1,0)==sizeof(ok)-1 ? 0:74;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
