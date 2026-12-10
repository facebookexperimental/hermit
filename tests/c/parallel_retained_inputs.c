/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Raw x86-64 permission control: retain a fresh-file lease while querying a
 * frozen, disjoint regular file by pathname and an inherited tracked fd.
 * ROOT is empty. INPUT is a regular file owned by the invoking uid, mode 0755.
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
static void inputs(const char *name,long unused) {
    (void)unused;
    for(int row=0;row<2;row++) {
        long fd=call4(257,-100,name,row ? 0x80000:0,0); if(fd<0) finish(80);
        char bytes[8]={0};
        expect(call4(0,fd,bytes,4,0),4,81);
        if(bytes[0]!='a'||bytes[1]!='b'||bytes[2]!='c'||bytes[3]!='d') finish(82);
        expect(call4(17,fd,bytes,4,4),4,83);
        if(bytes[0]!='e'||bytes[1]!='f'||bytes[2]!='g'||bytes[3]!='h') finish(84);
        long ptr=call6(9,0,4096,1,2,fd,0); if(ptr<0 && ptr>=-4095) finish(85);
        const volatile char *mapped=(const volatile char*)ptr;
        if(mapped[0]!='a'||mapped[7]!='h') finish(86);
        expect(call4(11,ptr,4096,0,0),0,87);
        expect(call4(3,fd,0,0,0),0,88);
    }
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv=(const char *const *)(stack+1);
    if(stack[0]!=3 || argv[1][0]!='/' || argv[2][0]!='/') return 64;
    char name[4096]; size_t n=0;
    const char *p=argv[1];
    while(*p && n<4080) name[n++]=*p++;
    if(*p) return 65;
    p="/created"; while(*p) name[n++]=*p++; name[n]=0;
    long input=-1;
    long child=call4(57,0,0,0,0); if(child<0) return 67;
    if(!child) {
        long fd=call4(257,-100,name,1|64|128,0600); if(fd<0) finish(68);
        expect(call4(1,fd,"x",1,0),1,69);
        inputs(argv[2],input);
        expect(call4(3,fd,0,0,0),0,70);
        finish(0);
    }
    int status=-1; long waited;
    do { waited=call4(61,child,&status,0,0); } while(waited==-4);
    if(waited!=child || status) return 72;
    static const char ok[]="retained input complete\n";
    return call4(1,1,ok,sizeof(ok)-1,0)==sizeof(ok)-1 ? 0:74;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
