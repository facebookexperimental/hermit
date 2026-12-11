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
static long report_fd=1;
static void number(char *out,size_t *used,long value) {
    char reverse[24]; size_t count=0;
    if(value<0) { out[(*used)++]='-'; value=-value; }
    do { reverse[count++]=(char)('0'+value%10); value/=10; } while(value);
    while(count) out[(*used)++]=reverse[--count];
}
static void row_result(int row,long fd,long mode) {
    char out[128]; size_t used=0; const char *p=mode==1 ? "noctty ":"noctty-bytes ";
    while(*p) out[used++]=*p++;
    number(out,&used,row); out[used++]=' ';
    number(out,&used,fd);
    if(mode==1) {
        out[used++]=' ';
        long status=call4(72,fd,3,0,0), cloexec=call4(72,fd,1,0,0);
        if(status<0 || cloexec<0) finish(89);
        number(out,&used,status); out[used++]=' ';
        number(out,&used,cloexec);
    }
    out[used++]='\n';
    expect(call4(1,report_fd,out,used,0),(long)used,90);
}
static void inputs(const char *name,long noctty) {
    for(int row=0;row<(noctty ? 8:2);row++) {
        long flags=noctty ? 0x100 | ((row&1) ? 0x80000:0) |
            ((row&2) ? 0x20000:0) | ((row&4) ? 0x8000:0) :
            (row ? 0x80000:0);
        long fd=call4(257,-100,name,flags,0); if(fd<0) finish(80);
        char bytes[8]={0};
        expect(call4(0,fd,bytes,4,0),4,81);
        if(bytes[0]!='a'||bytes[1]!='b'||bytes[2]!='c'||bytes[3]!='d') finish(82);
        expect(call4(17,fd,bytes,4,4),4,83);
        if(bytes[0]!='e'||bytes[1]!='f'||bytes[2]!='g'||bytes[3]!='h') finish(84);
        long ptr=call6(9,0,4096,1,2,fd,0); if(ptr<0 && ptr>=-4095) finish(85);
        const volatile char *mapped=(const volatile char*)ptr;
        if(mapped[0]!='a'||mapped[7]!='h') finish(86);
        expect(call4(11,ptr,4096,0,0),0,87);
        if(noctty) row_result(row,fd,noctty);
        expect(call4(3,fd,0,0,0),0,88);
    }
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv=(const char *const *)(stack+1);
    if((stack[0]!=3 && stack[0]!=4) || argv[1][0]!='/' || argv[2][0]!='/') return 64;
    if(stack[0]==4 && ((argv[3][0]!='n' && argv[3][0]!='b' && argv[3][0]!='p') || argv[3][1])) return 64;
    char name[4096]; size_t n=0;
    const char *p=argv[1];
    while(*p && n<4080) name[n++]=*p++;
    if(*p) return 65;
    p="/created"; while(*p) name[n++]=*p++; name[n]=0;
    long input=stack[0]==4 ? (argv[3][0]=='n' ? 1:(argv[3][0]=='b' ? 2:3)):0;
    int reports[2]={-1,-1};
    if(input==3) {
        expect(call4(22,reports,0,0,0),0,91);
        report_fd=reports[1];
    }
    long child=call4(57,0,0,0,0); if(child<0) return 67;
    if(!child) {
        long fd=call4(257,-100,name,1|64|128,0600); if(fd<0) finish(68);
        expect(call4(1,fd,"x",1,0),1,69);
        inputs(argv[2],input);
        expect(call4(3,fd,0,0,0),0,70);
        finish(0);
    }
    if(input==3) expect(call4(3,reports[1],0,0,0),0,92);
    int status=-1; long waited;
    do { waited=call4(61,child,&status,0,0); } while(waited==-4);
    if(waited!=child || status) return 72;
    if(input==3) {
        char report[512]; size_t used=0;
        for(;;) {
            long got=call4(0,reports[0],report+used,sizeof(report)-used,0);
            if(got<0) return 93;
            if(got==0) break;
            used+=(size_t)got;
            if(used==sizeof(report)) return 94;
        }
        expect(call4(3,reports[0],0,0,0),0,95);
        size_t lines=0; for(size_t i=0;i<used;i++) if(report[i]=='\n') lines++;
        expect((long)lines,8,96);
        expect(call4(1,1,report,used,0),(long)used,97);
    }
    static const char ok[]="retained input complete\n";
    return call4(1,1,ok,sizeof(ok)-1,0)==sizeof(ok)-1 ? 0:74;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
