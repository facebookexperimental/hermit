/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 * Raw x86-64 pathname import controls; no output lease or path normalization.
 * argv: memory case, syscall (s=newfstatat,x=statx,a=access,r=readlink,o=openat),
 * expected signed Linux return. A mismatch prints the actual return then exits90.
 */
#include <stddef.h>
#if !defined(__x86_64__)
#error "x86-64 Linux only"
#endif
static long raw(long n,long a,long b,long c,long d,long e,long f) {
    register long d4 __asm__("r10")=d,d5 __asm__("r8")=e,d6 __asm__("r9")=f;
    long r;
    __asm__ volatile("syscall":"=a"(r):"a"(n),"D"(a),"S"(b),"d"(c),"r"(d4),"r"(d5),"r"(d6):"rcx","r11","memory");
    return r;
}
static long number(const char *p) {
    long s=1,n=0;
    if (*p=='-') { s=-1; ++p; }
    while (*p>='0' && *p<='9') n=n*10+*p++-'0';
    return s*n;
}
static void observed(long value) {
    char b[64],digits[24]; size_t n=0,m=0;
    const char *s="observed="; while (*s) b[n++]=*s++;
    if(value<0) { b[n++]='-'; value=-value; }
    do { digits[m++]=(char)('0'+value%10); value/=10; } while(value);
    while(m) b[n++]=digits[--m];
    b[n++]='\n'; raw(1,1,(long)b,n,0,0,0);
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv=(const char *const *)(stack+1);
    if(stack[0]!=4) return 64;
    char shape=argv[1][0],call=argv[2][0];
    long expected=number(argv[3]);
    long mapped=raw(9,0,12288,3,0x22,-1,0);
    if(mapped<0 && mapped>=-4095) return 65;
    char *base=(char *)mapped,*path=base;
    size_t length=4096;
    if(shape=='l') length=4608;
    if(shape=='e' || shape=='n') { path++; length=shape=='e'?4095:4094; }
    const char *prefix=shape=='s'?"/proc/self":shape=='f'?"/proc/self/fd":"/proc";
    size_t n=0; while(prefix[n]) { path[n]=prefix[n]; ++n; }
    while(n<length) { path[n]=(shape=='d' && (n%2)==0)?'.':'/'; ++n; }
    if(shape!='u' && shape!='e') path[length]=0;
    if(shape=='u' || shape=='e' || shape=='n') {
        if(raw(11,(long)(base+4096),8192,0,0,0,0)) return 66;
    }
    if(shape=='b') path=(char *)1;
    char out[512]; long got;
    if(call=='s') got=raw(262,-100,(long)path,(long)out,0,0,0);
    else if(call=='x') got=raw(332,-100,(long)path,0,0x7ff,(long)out,0);
    else if(call=='a') got=raw(21,(long)path,0,0,0,0,0);
    else if(call=='r') got=raw(89,(long)path,(long)out,sizeof(out),0,0,0);
    else if(call=='o') got=raw(257,-100,(long)path,0,0,0,0);
    else return 67;
    observed(got);
    return got==expected?0:90;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
