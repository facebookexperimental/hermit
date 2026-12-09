/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Raw x86-64 Linux controls for fresh-file access modes. Usage: MODE DIRECTORY.
 * The outer fixture prepares DIRECTORY/existing containing exactly 'Z' before
 * startup; every other name is absent. No guest-root creation is needed.
 * Each positive subcase forks a fresh child, closes/exits, and is fully joined
 * before the next one. The parent then checks real fstat, every byte and EOF.
 * Creator read/pread/mmap are separate native-valid negative profile controls.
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

static void check_file(const char *name, int length, unsigned char byte) {
    const long fd = call4(257, -100, (long)name, 0, 0); /* O_RDONLY */
    if (fd < 0) finish(102);
    struct stat st;
    if (call4(5, fd, (long)&st, 0, 0) != 0) finish(103);
    if ((st.st_mode & S_IFMT) != S_IFREG || st.st_nlink != 1 ||
        (st.st_mode & 0777) != 0600 || st.st_size != length) finish(104);
    unsigned char actual = 0;
    if (length && (call4(0, fd, (long)&actual, 1, 0) != 1 || actual != byte))
        finish(105);
    if (call4(0, fd, (long)&actual, 1, 0) != 0) finish(106);
    close_fd(fd);
}

static void joined(long child) {
    int status = -1;
    long result;
    do { result = call4(61, child, (long)&status, 0, 0); } while (result == -4);
    if (result != child || status != 0) finish(107);
}

/* kind: 0 empty create, 1 write, 2 EEXIST, 3 read, 4 pread, 5 mmap,
 * 6 no-EXCL create. Raw access values are Linux O_RDONLY/WRONLY/RDWR. */
static void child_operation(const char *name, int access, int kind) {
    const long flags = access | 64 | (kind == 6 ? 0 : 128);
    const long fd = call4(257, -100, (long)name, flags, 0600);
    if (kind == 2) {
        if (fd != -17) finish(108); /* Exact EEXIST, no returned descriptor. */
        /* No prior successful lease exists in this child or any peer. This
         * ordinary input read must not acquire a spurious output fence. */
        check_file(name, 1, 'Z');
        return;
    }
    if (fd < 0) finish(109);
    const unsigned char byte = 0xa5;
    if (kind == 1 || kind == 4 || kind == 5 || kind == 6) {
        if (call4(1, fd, (long)&byte, 1, 0) != 1) finish(110);
    }
    if (kind == 3) {
        unsigned char actual = 0;
        if (call4(0, fd, (long)&actual, 1, 0) != 0) finish(111);
    } else if (kind == 4) {
        unsigned char actual = 0;
        if (call4(17, fd, (long)&actual, 1, 0) != 1 || actual != byte)
            finish(112);
    } else if (kind == 5) {
        const long mapping = call6(9, 0, 4096, 1, 2, fd, 0); /* R, PRIVATE */
        if (mapping < 0 || *(volatile unsigned char *)mapping != byte)
            finish(113);
        if (call4(11, mapping, 4096, 0, 0) != 0) finish(114);
    }
    close_fd(fd);
}

static void subcase(const char *name, int access, int kind, int length,
                    unsigned char expected) {
    const long child = call4(57, 0, 0, 0, 0);
    if (child < 0) finish(115);
    if (!child) { child_operation(name, access, kind); finish(0); }
    joined(child);
    check_file(name, length, expected);
}

int fixture_entry(const unsigned long *stack) {
    const unsigned long argc = stack[0];
    const char *const *argv = (const char *const *)(stack + 1);
    if (argc != 3 || argv[2][0] != '/') return 64;
    char current[4096], existing[4096];
    path(existing, argv[2], "existing");
    check_file(existing, 1, 'Z'); /* Seed precedes every lease. */
    if (same(argv[1], "positive")) {
        static const char *const empty[] = {"ro-empty", "wo-empty", "rw-empty"};
        static const char *const written[] = {"wo-written", "rw-written"};
        for (int access = 0; access != 3; ++access) {
            path(current, argv[2], empty[access]);
            subcase(current, access, 0, 0, 0);
            if (access) {
                path(current, argv[2], written[access - 1]);
                subcase(current, access, 1, 1, 0xa5);
            }
            subcase(existing, access, 2, 1, 'Z');
        }
        static const char output[] =
            "fresh-create positive created=5 writes=2 eexist=3 joined=8\n";
        return call4(1, 1, (long)output, sizeof(output) - 1, 0) ==
                       (long)sizeof(output) - 1 ? 0 : 116;
    }
    int access = 2, kind;
    if (same(argv[1], "no-excl")) kind = 6;
    else if (same(argv[1], "creator-read")) { access = 0; kind = 3; }
    else if (same(argv[1], "creator-pread")) kind = 4;
    else if (same(argv[1], "creator-mmap")) kind = 5;
    else return 64;
    path(current, argv[2], "created");
    subcase(current, access, kind, kind == 3 ? 0 : 1, 0xa5);
    static const char output[] = "fresh-create native-op-completed\n";
    return call4(1, 1, (long)output, sizeof(output) - 1, 0) ==
                   (long)sizeof(output) - 1 ? 0 : 117;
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
