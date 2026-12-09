/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 *
 * Raw x86-64 Linux control for two fresh, independently owned regular files.
 * Usage: fixture /existing/isolated/directory/a /existing/isolated/directory/b
 * Both paths must be absent. No libc startup, shell, mkdir, vDSO or handlers.
 * Each child performs one real zero-count write with a null buffer, then two
 * real 4096-byte writes, then closes/exits. No write is retried or padded.
 * Only after both real waits does the parent open/read/check every byte and EOF,
 * sample repeated monotonic/realtime clocks, and emit the checked result.
 * Files remain for the outer runner's independent complete-byte comparison.
 */
#include <stddef.h>
#include <stdint.h>

#if !defined(__x86_64__)
#error "This fixture requires x86-64 Linux"
#endif

#define CHILDREN 2
#define BYTES 8192
#define WRITE_BYTES 4096
#define SAMPLES 4
#define FNV_OFFSET UINT64_C(14695981039346656037)
#define FNV_PRIME UINT64_C(1099511628211)

static long call4(long number, long a, long b, long c, long d) {
    register long fourth __asm__("r10") = d;
    long result;
    __asm__ volatile("syscall" : "=a"(result)
                     : "a"(number), "D"(a), "S"(b), "d"(c), "r"(fourth)
                     : "rcx", "r11", "memory");
    return result;
}

__attribute__((noreturn)) static void finish(int status) {
    call4(60, status, 0, 0, 0);
    __builtin_unreachable();
}

static unsigned char expected(unsigned child, unsigned index) {
    /* Includes zero and high bytes; all arithmetic is unsigned and defined. */
    return (unsigned char)((index * 37U + child * 113U + (index >> 3)) & 255U);
}

static void close_fd(long fd) {
    /* No close retry: Linux may already have released the fd on an error. */
    if (call4(3, fd, 0, 0, 0) != 0) finish(103);
}

__attribute__((noreturn)) static void child_main(unsigned child, const char *path) {
    /* AT_FDCWD; O_WRONLY | O_CREAT | O_EXCL. Real exclusive creation only. */
    const long fd = call4(257, -100, (long)path, 1 | 64 | 128, 0600);
    if (fd < 0) finish(101);
    /* Linux accepts an empty regular-file write without reading this buffer.
     * It must still be a real syscall; a nonzero/error result fails the fixture.
     * No fstat is performed while either output lease is outstanding. */
    if (call4(1, fd, 0, 0, 0) != 0) finish(114);
    unsigned char bytes[WRITE_BYTES];
    for (unsigned offset = 0; offset < BYTES; offset += WRITE_BYTES) {
        for (unsigned index = 0; index < WRITE_BYTES; ++index)
            bytes[index] = expected(child, offset + index);
        /* Any partial/error result is retained as failure, never retried. */
        if (call4(1, fd, (long)bytes, WRITE_BYTES, 0) != WRITE_BYTES) finish(102);
    }
    close_fd(fd);
    finish(0);
}

static uint64_t clock_ns(long clock) {
    struct { int64_t seconds, nanos; } ts;
    if (call4(228, clock, (long)&ts, 0, 0) != 0) finish(104);
    if (ts.seconds < 0 || ts.nanos < 0 || ts.nanos >= 1000000000) finish(104);
    const uint64_t seconds = (uint64_t)ts.seconds, nanos = (uint64_t)ts.nanos;
    if (seconds > (UINT64_MAX - nanos) / 1000000000) finish(104);
    return seconds * 1000000000 + nanos;
}

static uint64_t check_file(unsigned child, const char *path) {
    const long fd = call4(257, -100, (long)path, 0, 0); /* O_RDONLY */
    if (fd < 0) finish(105);
    unsigned char contents[BYTES];
    size_t received = 0;
    while (received != sizeof(contents)) {
        const long n = call4(0, fd, (long)(contents + received),
                             (long)(sizeof(contents) - received), 0);
        if (n <= 0 || (uint64_t)n > sizeof(contents) - received) finish(106);
        received += (size_t)n;
    }
    unsigned char extra;
    if (call4(0, fd, (long)&extra, 1, 0) != 0) finish(107);
    close_fd(fd);
    uint64_t checksum = FNV_OFFSET;
    for (unsigned index = 0; index < BYTES; ++index) {
        if (contents[index] != expected(child, index)) finish(108);
        checksum = (checksum ^ contents[index]) * FNV_PRIME;
    }
    return checksum;
}

struct output { char bytes[2048]; size_t size; };

static void text(struct output *out, const char *value) {
    while (*value) {
        if (out->size == sizeof(out->bytes)) finish(109);
        out->bytes[out->size++] = *value++;
    }
}

static void number(struct output *out, uint64_t value, unsigned base, unsigned width) {
    char reversed[32];
    unsigned length = 0;
    do { reversed[length++] = "0123456789abcdef"[value % base]; value /= base; } while (value);
    while (length < width) reversed[length++] = '0';
    while (length) {
        if (out->size == sizeof(out->bytes)) finish(109);
        out->bytes[out->size++] = reversed[--length];
    }
}

int fixture_entry(const unsigned long *initial_stack) {
    const unsigned long argc = initial_stack[0];
    const char *const *argv = (const char *const *)(initial_stack + 1);
    if (argc != 3 || !argv[1][0] || !argv[2][0]) return 64;
    long children[CHILDREN];
    for (unsigned child = 0; child < CHILDREN; ++child) {
        children[child] = call4(57, 0, 0, 0, 0);
        if (children[child] < 0) return 100;
        if (children[child] == 0) child_main(child, argv[child + 1]);
    }
    for (unsigned child = 0; child < CHILDREN; ++child) {
        int status = -1;
        long result;
        do { result = call4(61, children[child], (long)&status, 0, 0); }
        while (result == -4); /* Authentic EINTR may require another wait. */
        if (result != children[child] || status != 0) return 110;
    }

    uint64_t checksums[CHILDREN], mono[SAMPLES], real[SAMPLES];
    volatile uint64_t arithmetic = 0;
    for (unsigned sample = 0; sample < SAMPLES; ++sample) {
        if (sample < CHILDREN) checksums[sample] = check_file(sample, argv[sample + 1]);
        for (unsigned iteration = 0; iteration < 1009; ++iteration)
            arithmetic += 3 * (uint64_t)iteration + sample + 7;
        mono[sample] = clock_ns(1);
        real[sample] = clock_ns(0);
        if (sample && (mono[sample] <= mono[sample - 1] || real[sample] <= real[sample - 1]))
            return 111;
    }
    const uint64_t n = 1009;
    const uint64_t expected_arithmetic = SAMPLES * (3 * n * (n - 1) / 2 + 7 * n)
                                         + n * SAMPLES * (SAMPLES - 1) / 2;
    if (arithmetic != expected_arithmetic) return 112;

    struct output out;
    out.size = 0;
    for (unsigned child = 0; child < CHILDREN; ++child) {
        text(&out, "owned-file child="); number(&out, child, 10, 0);
        text(&out, " bytes=8192 writes=2 zero_writes=1 checksum="); number(&out, checksums[child], 16, 16);
        text(&out, "\n");
    }
    for (unsigned sample = 0; sample < SAMPLES; ++sample) {
        text(&out, "owned-file-clock sample="); number(&out, sample, 10, 0);
        text(&out, " mono_ns="); number(&out, mono[sample], 10, 0);
        text(&out, " real_ns="); number(&out, real[sample], 10, 0);
        text(&out, "\n");
    }
    text(&out, "owned-file joined children=2 statuses=0,0 checked_bytes=16384 arithmetic=");
    number(&out, arithmetic, 10, 0);
    text(&out, "\n");
    if (call4(1, 1, (long)out.bytes, (long)out.size, 0) != (long)out.size) return 113;
    return 0;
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
