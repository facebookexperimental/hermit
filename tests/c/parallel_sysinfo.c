/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * x86-64 raw-syscall control. Two private children retain distinct fresh files
 * while querying sysinfo. MODEL_BYTES=0 selects the native ABI/error oracle;
 * otherwise all 112 modeled output bytes and logical clock bounds are checked.
 * This does not expect Linux host memory/load/uptime to equal Hermit's model.
 */
#include <stddef.h>
#if !defined(__x86_64__)
#error "x86-64 Linux only"
#endif
static long call6(long nr,long a,long b,long c,long d,long e,long f) {
    register long d4 __asm__("r10")=d,d5 __asm__("r8")=e,d6 __asm__("r9")=f;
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
static unsigned long number(const char *s) {
    unsigned long n=0;
    if(!*s) finish(65);
    for(;*s;s++) { if(*s<'0'||*s>'9') finish(65); n=n*10+(*s-'0'); }
    return n;
}
static unsigned long word(const unsigned char *p,int n) {
    unsigned long v=0;
    for(int i=0;i<n;i++) v|=(unsigned long)p[i]<<(8*i);
    return v;
}
static unsigned long realtime(void) {
    long t[2]={-1,-1};
    expect(call4(228,0,t,0,0),0,78);
    if(t[0]<0||t[1]<0||t[1]>=1000000000) finish(79);
    return (unsigned long)t[0]*1000000000UL+(unsigned long)t[1];
}
static unsigned long ceil_seconds(unsigned long t) {
    const unsigned long epoch=1767225600000000000UL; /* 2026-01-01 UTC */
    if(t<epoch) finish(80);
    t-=epoch;
    return t/1000000000UL+(t%1000000000UL!=0);
}
static void observe(unsigned long memory,unsigned long offset) {
    unsigned long previous_uptime=0,previous_clock=0;
    for(int row=0;row<3;row++) {
        unsigned char info[112];
        for(int i=0;i<112;i++) info[i]=0xa5;
        unsigned long before=realtime();
        expect(call4(99,info,0,0,0),0,81);
        unsigned long after=realtime();
        if(after<before || (row && before<=previous_clock)) finish(82);
        if(memory) {
            unsigned long uptime=word(info,8);
            if(uptime<offset+ceil_seconds(before) ||
               uptime>offset+ceil_seconds(after) ||
               (row && uptime<previous_uptime)) finish(83);
            for(int i=8;i<32;i+=8) if(word(info+i,8)!=1) finish(84);
            if(word(info+32,8)!=memory || word(info+40,8)!=memory) finish(85);
            for(int i=48;i<80;i+=8) if(word(info+i,8)!=0) finish(86);
            if(word(info+80,2)!=1 || word(info+88,8)!=0 ||
               word(info+96,8)!=0 || word(info+104,4)!=1) finish(87);
            for(int i=82;i<88;i++) if(info[i]) finish(88);
            for(int i=108;i<112;i++) if(info[i]) finish(89);
            previous_uptime=uptime;
        }
        previous_clock=after;
        expect(call4(99,0,0,0,0),-14,90);
        expect(call4(99,1,0,0,0),-14,91);
    }
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv=(const char *const *)(stack+1);
    if(stack[0]!=4 || argv[1][0]!='/') return 64;
    unsigned long memory=number(argv[2]),offset=number(argv[3]);
    char name[4096]; size_t n=0;
    const char *p=argv[1];
    while(*p && n<4080) name[n++]=*p++;
    if(*p) return 66;
    name[n++]='/'; name[n++]='a'; name[n]=0;
    long children[2];
    for(int i=0;i<2;i++) {
        children[i]=call4(57,0,0,0,0);
        if(children[i]<0) return 67;
        if(!children[i]) {
            name[n-1]=(char)('a'+i);
            long fd=call4(257,-100,name,1|64|128,0600);
            if(fd<0) finish(68);
            expect(call4(1,fd,"x",1,0),1,69);
            observe(memory,offset);
            expect(call4(3,fd,0,0,0),0,70);
            finish(0);
        }
    }
    for(int i=0;i<2;i++) {
        int status=-1; long waited;
        do { waited=call4(61,children[i],&status,0,0); } while(waited==-4);
        if(waited!=children[i] || status) return 72;
    }
    static const char ok[]="sysinfo model control complete\n";
    return call4(1,1,ok,sizeof(ok)-1,0)==sizeof(ok)-1 ? 0:74;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
