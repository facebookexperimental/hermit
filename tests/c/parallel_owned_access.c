/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Raw x86-64 Linux access/faccessat/faccessat2 controls.
 * Usage: positive|outside|closed-fd|alias ABSOLUTE_DIRECTORY, or
 *        untracked ABSOLUTE_0600_FILE.
 * DIRECTORY is an empty fixture-owned directory. Each child creates one file;
 * the parent joins it before checking exact mode, empty contents and EOF.
 * All eight access modes and all eight faccessat2 flag combinations are checked.
 */
#include <stddef.h>
#include <stdint.h>
#include <sys/stat.h>

#if !defined(__x86_64__)
#error "x86-64 Linux only"
#endif

static long call6(long nr, long a, long b, long c, long d, long e, long f) {
    register long fourth __asm__("r10") = d;
    register long fifth __asm__("r8") = e;
    register long sixth __asm__("r9") = f;
    long result;
    __asm__ volatile("syscall" : "=a"(result)
                     : "a"(nr), "D"(a), "S"(b), "d"(c), "r"(fourth),
                       "r"(fifth), "r"(sixth)
                     : "rcx", "r11", "memory");
    return result;
}

static long call4(long nr, long a, long b, long c, long d) {
    return call6(nr, a, b, c, d, 0, 0);
}

__attribute__((noreturn)) static void finish(int status) {
    call4(60, status, 0, 0, 0);
    __builtin_unreachable();
}

static int same(const char *a, const char *b) {
    while (*a && *a == *b) { ++a; ++b; }
    return *a == *b;
}

static void path(char out[4096], const char *directory, const char *name) {
    size_t n = 0;
    while (*directory) {
        if (n == 4094) finish(65);
        out[n++] = *directory++;
    }
    out[n++] = '/';
    while (*name) {
        if (n == 4095) finish(65);
        out[n++] = *name++;
    }
    out[n] = 0;
}

static void close_fd(long fd) {
    if (call4(3, fd, 0, 0, 0) != 0) finish(101); /* Never retry close. */
}

static void joined(long child) {
    int status = -1;
    long result;
    do { result = call4(61, child, (long)&status, 0, 0); } while (result == -4);
    if (result != child || status != 0) finish(107);
}


static void expect(long result, long wanted, int check) {
    if (result != wanted) finish(check);
}

/* Deliberately unbuffered raw calls: libc cannot emulate faccessat or change
 * the syscall family/flag handling being tested. */
static void queries(const char *name, long fd, int executable) {
    static const char empty[] = "";
    for (unsigned mode = 0; mode != 8; ++mode) {
        const long answer = !executable && (mode & 1) ? -13 : 0;
        expect(call4(21, (long)name, mode, 0, 0), answer, 20 + mode);
        /* Fourth register is ignored by the raw faccessat ABI. */
        expect(call4(269, -100, (long)name, mode, -1), answer, 30 + mode);
        for (unsigned combination = 0; combination != 8; ++combination) {
            const unsigned flags = ((combination & 1) ? 0x200 : 0)
                | ((combination & 2) ? 0x100 : 0)
                | ((combination & 4) ? 0x1000 : 0);
            /* Absolute pathname ignores the invalid dirfd. */
            expect(call4(439, -123, (long)name, mode, flags), answer, 40 + mode);
            expect(call4(439, fd, (long)empty, mode, flags),
                   (flags & 0x1000) ? answer : -2, 50 + mode);
        }
    }
    /* Mode/flag EINVAL comes before decoding the invalid NULL pathname. */
    expect(call4(21, 0, 8, 0, 0), -22, 60);
    expect(call4(269, -100, 0, -1, -1), -22, 61);
    expect(call4(439, -100, 0, 0, 1), -22, 62);
    expect(call4(439, -100, 0, 8, 0x1300), -22, 63);
    char below[4096];
    path(below, name, "not-a-directory");
    expect(call4(21, (long)below, 0, 0, 0), -20, 66);
}

static void child_case(const char *name, int access, int executable,
                       const char *scenario) {
    long fd = call4(257, -100, (long)name, access | 64 | 128,
                    executable ? 0700 : 0600);
    if (fd < 0) finish(67);
    if (same(scenario, "positive")) queries(name, fd, executable);
    else if (same(scenario, "outside")) {
        expect(call4(21, (long)"/", 0, 0, 0), 0, 68);
    } else if (same(scenario, "closed-fd")) {
        close_fd(fd);
        expect(call4(439, fd, (long)"", 0, 0x1000), -9, 69);
        return;
    } else if (same(scenario, "alias")) {
        /* The caller passes /directory/./created; Linux accepts the alias,
         * while the logical profile must not invent a second lookup proof. */
        char alias[4096];
        size_t i=0;
        while (name[i]) { alias[i]=name[i]; ++i; }
        if (i+2 >= sizeof(alias)) finish(70);
        while (i && alias[i-1]!='/') --i;
        const char *tail=name+i;
        alias[i++]='.'; alias[i++]='/';
        while (*tail) alias[i++]=*tail++;
        alias[i]=0;
        expect(call4(21, (long)alias, 0, 0, 0), 0, 71);
    } else finish(64);
    close_fd(fd);
}

int fixture_entry(const unsigned long *stack) {
    const unsigned long argc=stack[0];
    const char *const *argv=(const char *const *)(stack+1);
    if (argc!=3 || argv[2][0]!='/') return 64;
    const char *scenario=argv[1];
    if (same(scenario,"untracked")) {
        /* A frozen, ordinary 0600 input file: no creator lease or new-directory
         * authority is involved. The legacy access path must still query Linux. */
        for (unsigned mode=0;mode!=8;++mode)
            expect(call4(21,(long)argv[2],mode,0,0),mode&1 ? -13:0,80+mode);
        char below[4096];
        path(below,argv[2],"not-a-directory");
        expect(call4(21,(long)below,0,0,0),-20,88);
        static const char message[]="untracked-access complete\n";
        return call4(1,1,(long)message,sizeof(message)-1,0)==sizeof(message)-1 ? 0:89;
    }
    char name[4096];
    static const char *const names[]={
        "ro-600","wo-600","rw-600","ro-700","wo-700","rw-700"
    };
    const int count=same(scenario,"positive") ? 6 : 1;
    for (int n=0;n<count;++n) {
        path(name,argv[2],names[n]);
        long child=call4(57,0,0,0,0);
        if (child<0) return 72;
        if (!child) { child_case(name,n%3,n>=3,scenario); finish(0); }
        joined(child);
        /* No lease remains after the actual join. Check creation metadata
         * and empty contents against the same native oracle. */
        long fd=call4(257,-100,(long)name,0,0);
        if(fd<0) return 73;
        struct stat st;
        expect(call4(5,fd,(long)&st,0,0),0,74);
        if((st.st_mode&0777)!=(n>=3?0700:0600) || st.st_size!=0) return 75;
        char byte;
        expect(call4(0,fd,(long)&byte,1,0),0,76);
        close_fd(fd);
    }
    static const char success[]="access-query complete\n";
    return call4(1,1,(long)success,sizeof(success)-1,0)==sizeof(success)-1 ? 0:77;
}
__asm__(".global _start\n"
        ".type _start,@function\n"
        "_start:\n"
        "xor %rbp,%rbp\n"
        "mov %rsp,%rdi\n"
        "andq $-16,%rsp\n"
        "call fixture_entry\n"
        "mov %eax,%edi\n"
        "mov $60,%eax\n"
        "syscall\n"
        "ud2\n");
