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
static const char *negative_query;
static void permissions(const char *name,long input) {
    (void)name; (void)input;
    expect(call4(257,-100,negative_query,0,0),-13,90);
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv=(const char *const *)(stack+1);
    if((stack[0]!=4 && stack[0]!=5) || argv[1][0]!='/' || argv[2][0]!='/' || argv[3][0]!='/') return 64;
    negative_query=argv[3];
    if(stack[0]==5) {
        static const char *facts[]={"/proc/self/uid_map","/proc/self/gid_map","/proc/self/status"};
        char bytes[4096];
        for(int i=0;i<3;i++) {
            long fd=call4(257,-100,facts[i],0,0); if(fd<0) return 91;
            long count=call4(0,fd,bytes,sizeof(bytes),0); if(count<=0) return 92;
            expect(call4(1,1,bytes,count,0),count,93);
            expect(call4(3,fd,0,0,0),0,94);
        }
    }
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
    static const char ok[]="denied input complete\n";
    return call4(1,1,ok,sizeof(ok)-1,0)==sizeof(ok)-1 ? 0:74;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
