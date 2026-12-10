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
static void permissions(const char *name,long input) {
    (void)input;
    char missing[4096], notdir[4096]; size_t n=0;
    while(name[n] && n<4060) { missing[n]=name[n]; notdir[n]=name[n]; n++; }
    if(name[n]) finish(80);
    const char *suffix="-missing"; size_t m=n;
    while(*suffix) missing[m++]=*suffix++; missing[m]=0;
    suffix="/child"; m=n; while(*suffix) notdir[m++]=*suffix++; notdir[m]=0;
    for(unsigned mode=0;mode<8;mode++) {
        expect(call4(21,missing,mode,0,0),-2,81);
        expect(call4(21,notdir,mode,0,0),-20,82);
        expect(call4(269,-234,missing,mode,0x7fffffff),-2,83);
        expect(call4(269,-234,notdir,mode,0x7fffffff),-20,84);
        for(unsigned row=0;row<8;row++) {
            unsigned flags=(row&1?0x100:0)|(row&2?0x200:0)|(row&4?0x1000:0);
            expect(call4(439,-234,missing,mode,flags),-2,85);
            expect(call4(439,-234,notdir,mode,flags),-20,86);
        }
    }
    expect(call4(21,missing,8,0,0),-22,87);
    expect(call4(439,-100,missing,0,0x40000000),-22,88);
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv=(const char *const *)(stack+1);
    if(stack[0]!=3 || argv[1][0]!='/' || argv[2][0]!='/') return 64;
    char name[4096]; size_t n=0;
    const char *p=argv[1];
    while(*p && n<4080) name[n++]=*p++;
    if(*p) return 65;
    p="/created"; while(*p) name[n++]=*p++; name[n]=0;
    long input=call4(257,-100,argv[2],0,0); if(input<0) return 66;
    long child=call4(57,0,0,0,0); if(child<0) return 67;
    if(!child) {
        long fd=call4(257,-100,name,1|64|128,0600); if(fd<0) finish(68);
        expect(call4(1,fd,"x",1,0),1,69);
        permissions(argv[2],input);
        expect(call4(3,fd,0,0,0),0,70);
        /* Retained profile: an unjoined lease forbids closing an unrelated fd.
         * Exit closes this inherited input; the parent closes its copy after join. */
        finish(0);
    }
    int status=-1; long waited;
    do { waited=call4(61,child,&status,0,0); } while(waited==-4);
    if(waited!=child || status) return 72;
    expect(call4(3,input,0,0,0),0,73);
    static const char ok[]="missing permissions complete\n";
    return call4(1,1,ok,sizeof(ok)-1,0)==sizeof(ok)-1 ? 0:74;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
