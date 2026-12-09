/* Raw Linux controls for review F1/F2/F6. Native mode must succeed; the
 * logical-owned-files profile must refuse at the named attempted operation.
 * No libc startup, handlers, sleeps, forged descriptors, or product hooks. */
#include <stdint.h>
#include <stddef.h>
#include <sys/stat.h>

#if !defined(__x86_64__)
#error "x86-64 Linux only"
#endif

static long call4(long n, long a, long b, long c, long d) {
    register long fourth __asm__("r10") = d;
    long r;
    __asm__ volatile("syscall" : "=a"(r)
                     : "a"(n), "D"(a), "S"(b), "d"(c), "r"(fourth)
                     : "rcx", "r11", "memory");
    return r;
}

__attribute__((noreturn)) static void finish(int status) {
    call4(60, status, 0, 0, 0);
    __builtin_unreachable();
}

static int same(const char *a, const char *b) {
    while (*a && *a == *b) { ++a; ++b; }
    return *a == *b;
}

static long create(const char *path) {
    return call4(257, -100, (long)path, 1 | 64 | 128, 0600);
}

__attribute__((noreturn)) static void owner(int metadata, const char *path,
                                           const char *link) {
    const long fd = create(path);
    if (fd < 0) finish(101);
    const unsigned char byte = 0xa5;
    if (call4(1, fd, (long)&byte, 1, 0) != 1) finish(102);
    if (metadata) {
        struct stat st;
        if (call4(5, fd, (long)&st, 0, 0) != 0) finish(103);
        if ((st.st_mode & S_IFMT) != S_IFREG || st.st_nlink != 1 || st.st_size != 1)
            finish(104);
    } else {
        char result[32];
        const char expected[] = "owned.bin";
        const long got = call4(89, (long)link, (long)result, sizeof(result), 0);
        if (got != (long)sizeof(expected) - 1) finish(105);
        for (long i = 0; i < got; ++i) if (result[i] != expected[i]) finish(106);
    }
    if (call4(3, fd, 0, 0, 0) != 0) finish(107);
    finish(0);
}

int fixture_entry(const unsigned long *stack) {
    const unsigned long argc = stack[0];
    const char *const *argv = (const char *const *)(stack + 1);
    if (argc != 4) return 64;
    if (same(argv[1], "proc-input")) {
        const long fd = call4(257, -100, (long)"/proc/self/status", 0, 0);
        if (fd < 0) return 110;
        unsigned char byte;
        if (call4(0, fd, (long)&byte, 1, 0) != 1) return 111;
        if (byte != 'N') return 112; /* Linux /proc/<pid>/status starts Name:. */
        return call4(3, fd, 0, 0, 0) == 0 ? 0 : 113;
    }
    if (same(argv[1], "inherited-input")) {
        unsigned char byte = 0;
        /* fd0 comes from the outer harness. The guest never opens/replaces it. */
        if (call4(0, 0, (long)&byte, 1, 0) != 1 || byte != 'S') return 114;
        if (call4(0, 0, (long)&byte, 1, 0) != 0) return 115;
        return 0;
    }
    if (same(argv[1], "root-create")) {
        /* Deliberately no fork: root eligibility must be checked before open. */
        const long fd = create(argv[2]);
        if (fd < 0) return 116;
        return call4(3, fd, 0, 0, 0) == 0 ? 0 : 117;
    }
    const int metadata = same(argv[1], "lease-fstat");
    if (!metadata && !same(argv[1], "lease-readlink")) return 64;
    const long child = call4(57, 0, 0, 0, 0);
    if (child < 0) return 118;
    if (!child) owner(metadata, argv[2], argv[3]);
    int status = -1;
    /* No timer/signal-driven retry control is needed for this native fixture. */
    if (call4(61, child, (long)&status, 0, 0) != child || status != 0) return 119;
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
