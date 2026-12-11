/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Raw x86-64 missing-path metadata with an unjoined fresh-file lease.
 * ROOT QUERY ROUTE EXPECTED BASE OPERAND:
 * ROUTE=s(stat), l(lstat), n(newfstatat), x(statx), a(all four).
 * EXPECTED=e(ENOENT), t(ENOTDIR), v(EINVAL), b(EBADF), f(EFAULT).
 * BASE=- uses cwd; ! supplies an invalid dirfd; otherwise open that directory.
 * OPERAND=n(normal), z(null output), f(invalid flags), m(reserved statx mask),
 *         s(supported NOFOLLOW|NO_AUTOMOUNT flags for the at calls).
 * The collector compares the actual syscall results and fd numbers with native.
 * Each individual route is also run separately, so a first refusal cannot
 * masquerade as coverage of the remaining routes.
 */
#include <stddef.h>
#include <stdint.h>
#if !defined(__x86_64__)
#error "x86-64 Linux only"
#endif

static long call6(long nr, long a, long b, long c, long d, long e, long f) {
    register long d4 __asm__("r10") = d, d5 __asm__("r8") = e, d6 __asm__("r9") = f;
    long result;
    __asm__ volatile("syscall" : "=a"(result) : "a"(nr), "D"(a), "S"(b), "d"(c),
                     "r"(d4), "r"(d5), "r"(d6) : "rcx", "r11", "memory");
    return result;
}
#define call4(n,a,b,c,d) call6(n,(long)(a),(long)(b),(long)(c),(long)(d),0,0)
__attribute__((noreturn)) static void finish(int code) {
    call4(60, code, 0, 0, 0);
    __builtin_unreachable();
}
static void expect(long got, long want, int code) {
    if (got != want) finish(code);
}
static char single(const char *s) { return s[0] && !s[1] ? s[0] : 0; }
static void append(char *out, size_t *n, const char *s) {
    while (*s) {
        if (*n == 4095) finish(66);
        out[(*n)++] = *s++;
    }
    out[*n] = 0;
}
struct observation {
    int64_t number;
    int64_t result;
};
struct report {
    int64_t count;
    int64_t first_fd;
    int64_t next_fd;
    struct observation calls[4];
};
static long expected_errno(char e) {
    switch (e) {
    case 'e': return -2;
    case 't': return -20;
    case 'v': return -22;
    case 'b': return -9;
    case 'f': return -14;
    case 'u': return 0; /* native success oracle for create-before-query */
    default: finish(65);
    }
}
static long query(char route, long base, const char *path, char operand) {
    union { uint64_t aligned[32]; unsigned char bytes[256]; } buffer;
    for (unsigned i = 0; i < sizeof(buffer.bytes); ++i) buffer.bytes[i] = 0xa5;
    long output = operand == 'z' ? 0 : (long)&buffer;
    long flags = operand == 'f' ? 0x40000000 : operand == 's' ? 0x900 : 0;
    long result;
    switch (route) {
    case 's': result = call4(4, path, output, 0, 0); break;
    case 'l': result = call4(6, path, output, 0, 0); break;
    case 'n': result = call4(262, base, path, output, flags); break;
    case 'x':
        result = call6(332, base, (long)path, flags,
                       operand == 'm' ? 0x80000000 : 0x7ff, output, 0);
        break;
    default: finish(65);
    }
    if (result < 0 && output) {
        for (unsigned i = 0; i < sizeof(buffer.bytes); ++i)
            if (buffer.bytes[i] != 0xa5) finish(83);
    }
    return result;
}

/* Optional peer-order modes keep the original seven-argument fixture unchanged.
 * p: query before the second creator is released; q: query after its creation.
 * The first writer remains unjoined in both orders, so p exercises a real
 * missing grant rather than the no-outstanding passthrough. No internal close
 * is used while a lease is outstanding. */
static long open_input(void) {
    return call4(257, -100, "/usr/share/doc/input.dat", 0, 0);
}
static void token_write(int fd, int code) {
    expect(call4(1, fd, "!", 1, 0), 1, code);
}
static void token_read(int fd, int code) {
    char token = 0;
    expect(call4(0, fd, &token, 1, 0), 1, code);
    expect(token, '!', code);
}
static void reap(long child, int code) {
    int status = -1;
    long got;
    do { got = call4(61, child, &status, 0, 0); } while (got == -4);
    if (got != child || status) finish(code);
}
static int peer_order(const char *const *argv, char route, char operand,
                      long wanted, char order) {
    if (single(argv[5]) != '-' || (order != 'p' && order != 'q')) return 84;
    int ready_a[2], ready_b[2], go_a[2], go_b[2];
    expect(call4(293, ready_a, 0, 0, 0), 0, 85);
    expect(call4(293, ready_b, 0, 0, 0), 0, 85);
    expect(call4(293, go_a, 0, 0, 0), 0, 85);
    expect(call4(293, go_b, 0, 0, 0), 0, 85);
    struct report result = {0};
    result.first_fd = open_input();
    if (result.first_fd < 0) return 86;
    char a[4096], b[4096];
    size_t n = 0;
    append(a, &n, argv[1]); append(a, &n, "/created");
    n = 0; append(b, &n, argv[1]); append(b, &n, "/after");
    long child_a = call4(57, 0, 0, 0, 0);
    if (child_a < 0) return 87;
    if (!child_a) {
        long fd = call4(257, -100, a, 1 | 64 | 128, 0600);
        if (fd < 0) finish(88);
        expect(call4(1, fd, "x", 1, 0), 1, 89);
        token_write(ready_a[1], 90);
        token_read(go_a[0], 91);
        finish(0);
    }
    token_read(ready_a[0], 92);
    long child_b = call4(57, 0, 0, 0, 0);
    if (child_b < 0) return 93;
    if (!child_b) {
        token_read(go_b[0], 94);
        long fd = call4(257, -100, b, 1 | 64 | 128, 0600);
        if (fd < 0) finish(95);
        expect(call4(1, fd, "x", 1, 0), 1, 96);
        token_write(ready_b[1], 97);
        token_read(go_b[0], 98);
        finish(0);
    }
    if (order == 'q') {
        token_write(go_b[1], 99);
        token_read(ready_b[0], 100);
    }
    const char routes[] = {'s', 'l', 'n', 'x'};
    const long numbers[] = {4, 6, 262, 332};
    for (unsigned i = 0; i < 4; ++i) {
        if (route != 'a' && route != routes[i]) continue;
        long observed = query(routes[i], -100, argv[2], operand);
        expect(observed, wanted, 101 + i);
        result.calls[result.count++] = (struct observation){numbers[i], observed};
    }
    result.next_fd = open_input();
    if (result.next_fd < 0) return 105;
    if (order == 'p') {
        token_write(go_b[1], 106);
        token_read(ready_b[0], 107);
    }
    token_write(go_b[1], 108);
    token_write(go_a[1], 109);
    reap(child_a, 110);
    reap(child_b, 111);
    return call4(1, 1, &result, sizeof(result), 0) == sizeof(result) ? 0 : 112;
}

int fixture_entry(const unsigned long *stack) {
    const char *const *argv = (const char *const *)(stack + 1);
    if ((stack[0] != 7 && stack[0] != 8) || argv[1][0] != '/') return 64;
    char route = single(argv[3]), expected = single(argv[4]), operand = single(argv[6]);
    if (!(route == 's' || route == 'l' || route == 'n' || route == 'x' || route == 'a'))
        return 65;
    if (!(operand == 'n' || operand == 'z' || operand == 'f' || operand == 'm' || operand == 's'))
        return 65;
    if ((operand == 'f' || operand == 's') && route != 'n' && route != 'x') return 65;
    if (operand == 'm' && route != 'x') return 65;
    if (single(argv[5]) != '-' && route != 'n' && route != 'x') return 65;
    if (expected == 'u' && stack[0] != 8) return 65;
    long wanted = expected_errno(expected);
    if (stack[0] == 8) return peer_order(argv, route, operand, wanted, single(argv[7]));
    char created[4096], after[4096];
    size_t n = 0;
    append(created, &n, argv[1]); append(created, &n, "/created");
    n = 0; append(after, &n, argv[1]); append(after, &n, "/after");
    int channel[2] = {-1, -1};
    expect(call4(293, channel, 0, 0, 0), 0, 67);
    long child = call4(57, 0, 0, 0, 0);
    if (child < 0) return 68;
    if (!child) {
        long base = -100;
        if (single(argv[5]) == '!') base = -1;
        else if (single(argv[5]) != '-') {
            base = call4(257, -100, argv[5], 0x10000, 0);
            if (base < 0) finish(69);
        }
        long output = call4(257, -100, created, 1 | 64 | 128, 0600);
        if (output < 0) finish(70);
        expect(call4(1, output, "x", 1, 0), 1, 71);
        struct report result = {0};
        result.first_fd = output;
        const char routes[] = {'s', 'l', 'n', 'x'};
        const long numbers[] = {4, 6, 262, 332};
        for (unsigned i = 0; i < 4; ++i) {
            if (route != 'a' && route != routes[i]) continue;
            long observed = query(routes[i], base, argv[2], operand);
            expect(observed, wanted, 72 + i);
            result.calls[result.count++] = (struct observation){numbers[i], observed};
        }
        result.next_fd = call4(257, -100, after, 1 | 64 | 128, 0600);
        if (result.next_fd < 0) finish(76);
        expect(call4(1, channel[1], &result, sizeof(result), 0), sizeof(result), 77);
        // Exiting closes inherited pipe fds; do not evade their retained close fence.
        finish(0);
    }
    int status = -1;
    long waited;
    do { waited = call4(61, child, &status, 0, 0); } while (waited == -4);
    if (waited != child || status) return 78;
    struct report result;
    expect(call4(0, channel[0], &result, sizeof(result), 0), sizeof(result), 79);
    expect(call4(3, channel[0], 0, 0, 0), 0, 80);
    expect(call4(3, channel[1], 0, 0, 0), 0, 81);
    return call4(1, 1, &result, sizeof(result), 0) == sizeof(result) ? 0 : 82;
}
__asm__(".global _start\n.type _start,@function\n_start:\n"
        "xor %rbp,%rbp\nmov %rsp,%rdi\nandq $-16,%rsp\n"
        "call fixture_entry\nmov %eax,%edi\nmov $60,%eax\nsyscall\nud2\n");
