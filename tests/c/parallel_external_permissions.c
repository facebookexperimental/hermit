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
    /* This is the exact GCC frontier, before the exhaustive mode/flag rows. */
    expect(call4(21,name,1,0,0),0,81);
    for(unsigned mode=0;mode<8;mode++) {
        expect(call4(21,name,mode,0,0),0,82);
        expect(call4(269,-234,name,mode,0x7fffffff),0,83);
        for(unsigned row=0;row<8;row++) {
            unsigned flags=(row&1?0x100:0)|(row&2?0x200:0)|(row&4?0x1000:0);
            expect(call4(439,-234,name,mode,flags),0,84);
            expect(call4(439,input,"",mode,flags|0x1000),0,85);
        }
    }
    expect(call4(21,name,8,0,0),-22,86);
    expect(call4(439,-100,name,0,0x40000000),-22,87);
    expect(call4(269,-100,"",0,0),-2,88);
}
static void directory_permissions(const char *name) {
    long base=name[0]=='/' ? -234 : -100;
    /* Directory-only extension: the regular-file/fd assertions above stay intact. */
    expect(call4(21,name,1,0,0),0,91);
    for(unsigned mode=0;mode<8;mode++) {
        expect(call4(21,name,mode,0,0),0,92);
        expect(call4(269,base,name,mode,0x7fffffff),0,93);
        for(unsigned row=0;row<8;row++) {
            unsigned flags=(row&1?0x100:0)|(row&2?0x200:0)|(row&4?0x1000:0);
            expect(call4(439,base,name,mode,flags),0,94);
        }
    }
    expect(call4(21,name,8,0,0),-22,95);
    expect(call4(439,-100,name,0,0x40000000),-22,96);
    expect(call4(269,-100,"",0,0),-2,97);
}
static void directory_denied(const char *name) {
    /* Native must actually return EACCES: mode 000 alone is not the oracle. */
    for(unsigned mode=0;mode<8;mode++) {
        long want=mode ? -13 : 0;
        expect(call4(21,name,mode,0,0),want,101);
        expect(call4(269,-234,name,mode,0),want,102);
        for(unsigned row=0;row<8;row++) {
            unsigned flags=(row&1?0x100:0)|(row&2?0x200:0)|(row&4?0x1000:0);
            expect(call4(439,-234,name,mode,flags),want,103);
        }
    }
}
static void directory_write_denied(const char *name) {
    /* Searchable directory: only requests containing W_OK must get EACCES. */
    for(unsigned mode=0;mode<8;mode++) {
        long want=mode & 2 ? -13 : 0;
        expect(call4(21,name,mode,0,0),want,111);
        expect(call4(269,-234,name,mode,0),want,112);
        for(unsigned row=0;row<8;row++) {
            unsigned flags=(row&1?0x100:0)|(row&2?0x200:0)|(row&4?0x1000:0);
            expect(call4(439,-234,name,mode,flags),want,113);
        }
    }
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv=(const char *const *)(stack+1);
    int directory=stack[0]==4 && (argv[3][0]=='d' || argv[3][0]=='x' || argv[3][0]=='w') && argv[3][1]==0;
    if((stack[0]!=3 && !directory) || argv[1][0]!='/' || argv[2][0]!='/') return 64;
    char name[4096]; size_t n=0;
    const char *p=argv[1];
    while(*p && n<4080) name[n++]=*p++;
    if(*p) return 65;
    p="/created"; while(*p) name[n++]=*p++; name[n]=0;
    long input=directory ? -1 : call4(257,-100,argv[2],0,0);
    if(!directory && input<0) return 66;
    long child=call4(57,0,0,0,0); if(child<0) return 67;
    if(!child) {
        long fd=call4(257,-100,name,1|64|128,0600); if(fd<0) finish(68);
        expect(call4(1,fd,"x",1,0),1,69);
        if(directory && argv[3][0]=='w') directory_write_denied(argv[2]);
        else if(directory && argv[3][0]=='x') directory_denied(argv[2]);
        else if(directory) {
            directory_permissions(argv[2]);
            char alternate[4096]; size_t len=0;
            const char *part=argv[2];
            while(*part && len<4080) alternate[len++]=*part++;
            if(*part) finish(98);
            part="/.//"; while(*part) alternate[len++]=*part++; alternate[len]=0;
            directory_permissions(alternate);
            /* The launcher binds the same directory as the working directory. */
            directory_permissions(".");
        } else permissions(argv[2],input);
        expect(call4(3,fd,0,0,0),0,70);
        /* Retained profile: an unjoined lease forbids closing an unrelated fd.
         * Exit closes this inherited input; the parent closes its copy after join. */
        finish(0);
    }
    int status=-1; long waited;
    do { waited=call4(61,child,&status,0,0); } while(waited==-4);
    if(waited!=child || status) return 72;
    if(!directory) expect(call4(3,input,0,0,0),0,73);
    static const char ok[]="permissions complete\n";
    return call4(1,1,ok,sizeof(ok)-1,0)==sizeof(ok)-1 ? 0:74;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
