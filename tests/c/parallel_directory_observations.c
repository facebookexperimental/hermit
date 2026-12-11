/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 * Raw x86-64 directory observations with one unjoined fresh-file lease.
 */
#include <stddef.h>
#include <stdint.h>
#include <sys/stat.h>
#include <linux/stat.h>
#if !defined(__x86_64__)
#error "x86-64 Linux only"
#endif
static long call6(long nr, long a, long b, long c, long d, long e, long f) {
    register long d4 __asm__("r10") = d, d5 __asm__("r8") = e, d6 __asm__("r9") = f;
    long r;
    __asm__ volatile("syscall" : "=a"(r) : "a"(nr), "D"(a), "S"(b), "d"(c),
                     "r"(d4), "r"(d5), "r"(d6) : "rcx", "r11", "memory");
    return r;
}
#define call4(n,a,b,c,d) call6(n,(long)(a),(long)(b),(long)(c),(long)(d),0,0)
__attribute__((noreturn)) static void finish(int code) {
    call4(60, code, 0, 0, 0); __builtin_unreachable();
}
static void expect(long got, long want, int code) { if (got != want) finish(code); }
static void directory(const struct stat *s) {
    if ((s->st_mode & S_IFMT) != S_IFDIR) finish(81);
}
static void observe(const char *name, char route, long fd) {
    struct stat st;
    struct statx sx;
    if (route == 's' || route == 'a') {
        expect(call4(4, name, &st, 0, 0), 0, 82); directory(&st);
    }
    if (route == 'l' || route == 'a') {
        expect(call4(6, name, &st, 0, 0), 0, 83); directory(&st);
    }
    if (route == 'n' || route == 'a') {
        expect(call4(262, -100, name, &st, 0), 0, 84); directory(&st);
    }
    if (route == 'x' || route == 'a') {
        expect(call6(332, -100, (long)name, 0, 0x7ff, (long)&sx, 0), 0, 85);
        if ((sx.stx_mode & S_IFMT) != S_IFDIR) finish(86);
    }
    if (fd >= 0) {
        expect(call4(5, fd, &st, 0, 0), 0, 87); directory(&st);
        expect(call4(262, fd, "", &st, 0x1000), 0, 88); directory(&st);
        expect(call4(262, fd, ".", &st, 0), 0, 89); directory(&st);
        expect(call6(332, fd, (long)"", 0x1000, 0x7ff, (long)&sx, 0), 0, 90);
        if ((sx.stx_mode & S_IFMT) != S_IFDIR) finish(91);
        for (unsigned mode = 0; mode < 8; mode++) {
            expect(call4(269, fd, ".", mode, 0), 0, 92);
            expect(call4(439, fd, "", mode, 0x1000), 0, 93);
        }
    }
}
int fixture_entry(const unsigned long *stack) {
    const char *const *argv = (const char *const *)(stack + 1);
    if (stack[0] != 4 || argv[1][0] != '/' || argv[2][0] != '/' || argv[3][1]) return 64;
    char route = argv[3][0];
    if (route!='n' && route!='x' && route!='s' && route!='l' && route!='a' && route!='o' && route!='b'
        && route!='c' && route!='r' && route!='p' && route!='v' && route!='g' && route!='d'
        && route!='f' && route!='u' && route!='e' && route!='h' && route!='k' && route!='q' && route!='i') return 65;
    char name[4096]; size_t n = 0;
    const char *p = argv[1];
    while (*p && n < 4080) name[n++] = *p++;
    if (*p) return 66;
    p = "/created"; while (*p) name[n++] = *p++; name[n] = 0;
    int channel[2] = {-1,-1};
    if (route == 'c' || (route == 'k' || route == 'i')) expect(call4(293, channel, 0, 0, 0), 0, 97);
    long child = call4(57, 0, 0, 0, 0); if (child < 0) return 67;
    if (!child) {
        long dir = -1;
        if (route == 'b') {
            dir = call4(257, -100, argv[2], 0x10000, 0);
            if (dir < 0) finish(94);
        }
        long output = call4(257, -100, name, 1|64|128, 0600);
        if (output < 0) finish(68);
        expect(call4(1, output, "x", 1, 0), 1, 69);
        if (route == 'o' || route=='r' || route=='p' || route=='v' || route=='g'
            || route=='d' || route=='f' || route=='u' || route=='e' || route=='h' || route=='q') {
            dir = route=='h' ? call4(2, argv[2], 0x10000, 0, 0)
                : call4(257, -100, argv[2], route=='u' ? 0 : 0x10000, 0);
            if (route == 'e') { expect(dir, -20, 98); finish(0); }
            if (dir < 0) finish(95);
        }
        if ((route == 'k' || route == 'i')) {
            observe(argv[2], 'n', -1);
            long ignored_dirfd = output + 1;
            dir = call4(257, route == 'i' ? ignored_dirfd : -100, argv[2], 0x10000, 0);
            if (dir < 0) finish(113);
            if (route == 'i') expect(dir, ignored_dirfd, 132);
            name[n-1] = '2';
            long next = call4(257, -100, name, 1|64|128, 0600);
            if (next < 0) finish(114);
            long numbers[] = {output, dir, next};
            expect(call4(1,channel[1],numbers,sizeof(numbers),0),sizeof(numbers),115);
            expect(call4(3,next,0,0,0),0,116);
        }
        if (route == 'q') {
            struct stat st;
            struct statx sx;
            expect(call4(262,dir,"child",&st,0),0,121); directory(&st);
            expect(call6(332,dir,(long)"child",0,0x7ff,(long)&sx,0),0,122);
            if ((sx.stx_mode&S_IFMT)!=S_IFDIR) finish(123);
            expect(call4(262,dir,"input.dat",&st,0),0,124);
            if ((st.st_mode&S_IFMT)!=S_IFREG) finish(125);
            expect(call4(269,dir,"input.dat",4,0),0,126);
            expect(call4(439,dir,"missing",0,0),-2,127);
            expect(call4(439,dir,"input.dat/child",0,0),-20,128);
            expect(call4(269,dir,"child",1,0),0,129);
            long sub=call4(257,dir,"child",0x10000,0);
            if (sub<0) finish(130);
            expect(call4(3,sub,0,0,0),0,131);
        }
        char buffer[4096];
        if (route=='r') { expect(call4(0,dir,buffer,1,0),-21,99); finish(0); }
        if (route=='p') { expect(call4(17,dir,buffer,1,0),-21,100); finish(0); }
        if (route=='v') { expect(call6(9,0,4096,1,2,dir,0),-19,101); finish(0); }
        if (route=='g') { if (call4(217,dir,buffer,sizeof(buffer),0) <= 0) finish(102); finish(0); }
        if (route=='d') { if (call4(32,dir,0,0,0) < 0) finish(103); finish(0); }
        if (route=='f') { expect(call4(81,dir,0,0,0),0,104); finish(0); }
        if (route=='u') finish(0);
        if (route=='c') {
            struct stat st;
            struct statx sx;
            expect(call4(262,-100,argv[2],&st,0),0,105); directory(&st);
            expect(call6(332,-100,(long)argv[2],0,0xfff,(long)&sx,0),0,106);
            if (st.st_mode != sx.stx_mode || st.st_uid != sx.stx_uid || st.st_gid != sx.stx_gid
                || st.st_nlink != sx.stx_nlink || st.st_size != (long)sx.stx_size
                || st.st_ino != sx.stx_ino || st.st_mtim.tv_sec != sx.stx_mtime.tv_sec
                || st.st_mtim.tv_nsec != sx.stx_mtime.tv_nsec) finish(107);
            uint64_t fields[] = {st.st_mode,st.st_uid,st.st_gid,st.st_nlink,st.st_size,st.st_blksize,
                st.st_blocks,st.st_atim.tv_sec,st.st_atim.tv_nsec,st.st_mtim.tv_sec,st.st_mtim.tv_nsec,
                st.st_ctim.tv_sec,st.st_ctim.tv_nsec,st.st_ino,st.st_dev,st.st_rdev,
                sx.stx_btime.tv_sec,sx.stx_btime.tv_nsec,sx.stx_mask,sx.stx_attributes,sx.stx_attributes_mask};
            expect(call4(1,channel[1],fields,sizeof(fields),0),sizeof(fields),108);
        } else {
            observe(argv[2], route, dir);
        }
        if (dir >= 0) expect(call4(3, dir, 0, 0, 0), 0, 96);
        expect(call4(3, output, 0, 0, 0), 0, 70);
        finish(0);
    }
    int status = -1; long waited;
    do { waited = call4(61, child, &status, 0, 0); } while (waited == -4);
    if (waited != child || status) return 71;
    if ((route == 'k' || route == 'i')) {
        long numbers[3];
        expect(call4(0,channel[0],numbers,sizeof(numbers),0),sizeof(numbers),117);
        expect(call4(3,channel[0],0,0,0),0,118);
        expect(call4(3,channel[1],0,0,0),0,119);
        return call4(1,1,numbers,sizeof(numbers),0)==sizeof(numbers) ? 0 : 120;
    }
    if (route=='c') {
        uint64_t fields[21];
        expect(call4(0,channel[0],fields,sizeof(fields),0),sizeof(fields),109);
        expect(call4(3,channel[0],0,0,0),0,110);
        expect(call4(3,channel[1],0,0,0),0,111);
        return call4(1,1,fields,sizeof(fields),0)==sizeof(fields) ? 0 : 112;
    }
    static const char ok[] = "directory observations complete\n";
    return call4(1, 1, ok, sizeof(ok)-1, 0) == sizeof(ok)-1 ? 0 : 72;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
