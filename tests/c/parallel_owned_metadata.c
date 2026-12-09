/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Raw x86-64 metadata control. One creator writes a byte, then observes its
 * original descriptor/path and a frozen unrelated ordinary input before exit.
 * The parent waits before printing. ROOT is empty; INPUT is a regular file.
 */
#include <stddef.h>
#include <stdint.h>
#include <sys/stat.h>
#include <linux/stat.h>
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
static void metadata(const char *name,long fd,long size) {
    struct stat s;
    if(fd>=0) {
        expect(call4(5,fd,&s,0,0),0,81);
        if(s.st_size!=size || (s.st_mode&S_IFMT)!=S_IFREG) finish(82);
        expect(call4(262,fd,"",&s,0x1000),0,83);
    }
    expect(call4(4,name,&s,0,0),0,84);
    expect(call4(6,name,&s,0,0),0,85);
    expect(call4(262,-100,name,&s,0),0,86);
    if(s.st_size!=size || (s.st_mode&S_IFMT)!=S_IFREG) finish(87);
    struct statx sx;
    expect(call6(332,-100,(long)name,0,0x7ff,(long)&sx,0),0,88);
    if(sx.stx_size!=(uint64_t)size || (sx.stx_mode&S_IFMT)!=S_IFREG) finish(89);
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv=(const char *const *)(stack+1);
    if(stack[0]!=3 || argv[1][0]!='/' || argv[2][0]!='/') return 64;
    char name[4096]; size_t n=0;
    const char *p=argv[1];
    while(*p && n<4080) name[n++]=*p++;
    if(*p) return 65;
    p="/created"; while(*p) name[n++]=*p++; name[n]=0;
    long child=call4(57,0,0,0,0); if(child<0) return 66;
    if(!child) {
        long fd=call4(257,-100,name,1|64|128,0600); if(fd<0) finish(67);
        expect(call4(1,fd,"x",1,0),1,68);
        metadata(name,fd,1);
        metadata(argv[2],-1,3);
        expect(call4(3,fd,0,0,0),0,69);
        finish(0);
    }
    int status=-1; long waited;
    do { waited=call4(61,child,&status,0,0); } while(waited==-4);
    if(waited!=child || status) return 70;
    static const char ok[]="metadata complete\n";
    return call4(1,1,ok,sizeof(ok)-1,0)==sizeof(ok)-1 ? 0:71;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
