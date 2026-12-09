/* Raw x86-64 fork/exec clock continuity control: one child replaces itself,
 * one computes without exec, and the parent emits complete pipe records only
 * after joining both. No libc startup, vDSO, TLS, handlers or signal setters. */
#include <stddef.h>
#include <stdint.h>

#if !defined(__x86_64__)
#error "This fixture requires x86-64 Linux"
#endif

#define CHILDREN 2
#define SAMPLES 4
#define SEED UINT64_C(0x1020304050607080)
static const uint64_t counts[CHILDREN][SAMPLES] = {
    {1009, 101, 1009, 17},
    {100003, 101, 1009, 17},
};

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

static int equal(const char *a, const char *b) {
    while (*a && *a == *b) { ++a; ++b; }
    return *a == *b;
}

static uint64_t decimal(const char *s) {
    uint64_t value = 0;
    if (!*s) finish(110);
    while (*s) {
        if (*s < '0' || *s > '9') finish(110);
        const unsigned digit = (unsigned)(*s++ - '0');
        if (value > (UINT64_MAX - digit) / 10) finish(110);
        value = value * 10 + digit;
    }
    return value;
}

static void decimal_arg(char out[21], uint64_t value) {
    char reversed[20];
    unsigned length = 0, used = 0;
    do { reversed[length++] = (char)('0' + value % 10); value /= 10; } while (value);
    while (length) out[used++] = reversed[--length];
    out[used] = 0;
}

__attribute__((noinline)) static uint64_t compute(uint64_t initial, uint64_t count) {
    volatile uint64_t value = initial;
    for (uint64_t i = 0; i < count; ++i) {
        if (i & 1) value += 3 * i + 7;
        else value += 5 * i + 11;
    }
    return value;
}

static uint64_t increment(uint64_t count) {
    const uint64_t pairs = count / 2;
    return 8 * pairs * pairs + 13 * pairs + (count & 1) * (10 * pairs + 11);
}

static uint64_t clock_ns(long clock) {
    struct { int64_t seconds, nanos; } ts;
    if (call4(228, clock, (long)&ts, 0, 0) != 0) finish(102);
    if (ts.seconds < 0 || ts.nanos < 0 || ts.nanos >= 1000000000) finish(102);
    const uint64_t seconds = (uint64_t)ts.seconds, nanos = (uint64_t)ts.nanos;
    if (seconds > (UINT64_MAX - nanos) / 1000000000) finish(102);
    return seconds * 1000000000 + nanos;
}

static void write_exact(long fd, const void *data, size_t size) {
    const char *bytes = data;
    while (size) {
        const long n = call4(1, fd, (long)bytes, (long)size, 0);
        if (n == -4) continue;
        if (n <= 0 || (uint64_t)n > size) finish(106);
        bytes += n;
        size -= (size_t)n;
    }
}

static void read_exact(long fd, void *data, size_t size) {
    char *bytes = data;
    while (size) {
        const long n = call4(0, fd, (long)bytes, (long)size, 0);
        if (n == -4) continue;
        if (n <= 0 || (uint64_t)n > size) finish(112);
        bytes += n;
        size -= (size_t)n;
    }
}

static void close_fd(long fd) {
    if (call4(3, fd, 0, 0, 0) != 0) finish(111);
}

struct sample { uint64_t child, index, checksum, mono, real; };
_Static_assert(sizeof(struct sample) == 40, "fixed complete pipe record");

static struct sample take_sample(unsigned child, unsigned index, uint64_t initial,
                                 uint64_t previous_mono, uint64_t previous_real) {
    struct sample sample;
    sample.child = child;
    sample.index = index;
    sample.checksum = compute(initial, counts[child][index]);
    if (sample.checksum != initial + increment(counts[child][index])) finish(101);
    sample.mono = clock_ns(1);
    sample.real = clock_ns(0);
    if (index && (sample.mono <= previous_mono || sample.real <= previous_real)) finish(103);
    return sample;
}

__attribute__((noreturn)) static void after_exec(const char *const *argv) {
    const uint64_t fd = decimal(argv[2]);
    uint64_t value = decimal(argv[3]);
    uint64_t mono = decimal(argv[4]), real = decimal(argv[5]);
    if (fd > INT32_MAX || value != SEED + increment(counts[0][0])) finish(110);
    for (unsigned index = 1; index < SAMPLES; ++index) {
        const struct sample sample = take_sample(0, index, value, mono, real);
        write_exact((long)fd, &sample, sizeof(sample));
        value = sample.checksum;
        mono = sample.mono;
        real = sample.real;
    }
    close_fd((long)fd);
    finish(0);
}

__attribute__((noreturn)) static void child_main(unsigned child, int pipes[CHILDREN][2],
                                                const char *self, const char *const *envp) {
    for (unsigned i = 0; i < CHILDREN; ++i) {
        close_fd(pipes[i][0]);
        if (i != child) close_fd(pipes[i][1]);
    }
    const long fd = pipes[child][1];
    uint64_t value = SEED + child, mono = 0, real = 0;
    for (unsigned index = 0; index < SAMPLES; ++index) {
        const struct sample sample = take_sample(child, index, value, mono, real);
        write_exact(fd, &sample, sizeof(sample));
        value = sample.checksum;
        mono = sample.mono;
        real = sample.real;
        if (child == 0) {
            char fd_arg[21], checksum_arg[21], mono_arg[21], real_arg[21];
            decimal_arg(fd_arg, (uint64_t)fd);
            decimal_arg(checksum_arg, value);
            decimal_arg(mono_arg, mono);
            decimal_arg(real_arg, real);
            const char *replacement[] = {
                self, "after-exec", fd_arg, checksum_arg, mono_arg, real_arg, NULL,
            };
            call4(59, (long)self, (long)replacement, (long)envp, 0);
            finish(109); /* Successful exec never returns to this image. */
        }
    }
    close_fd(fd);
    finish(0);
}

struct output { char bytes[2048]; size_t size; };

static void text(struct output *out, const char *value) {
    while (*value) {
        if (out->size == sizeof(out->bytes)) finish(107);
        out->bytes[out->size++] = *value++;
    }
}

static void number(struct output *out, uint64_t value, unsigned base, unsigned width) {
    char reversed[32];
    unsigned length = 0;
    do { reversed[length++] = "0123456789abcdef"[value % base]; value /= base; } while (value);
    while (length < width) reversed[length++] = '0';
    while (length) {
        if (out->size == sizeof(out->bytes)) finish(107);
        out->bytes[out->size++] = reversed[--length];
    }
}

int fixture_entry(const unsigned long *initial_stack) {
    const unsigned long argc = initial_stack[0];
    const char *const *argv = (const char *const *)(initial_stack + 1);
    const char *const *envp = argv + argc + 1;
    if (argc == 6 && equal(argv[1], "after-exec")) after_exec(argv);
    if (argc != 2 || !equal(argv[1], "run")) return 64;

    int pipes[CHILDREN][2];
    for (unsigned child = 0; child < CHILDREN; ++child) {
        /* No CLOEXEC: child 0's one writer must survive its real exec. */
        if (call4(293, (long)pipes[child], 0, 0, 0) != 0) return 100;
    }
    long children[CHILDREN];
    for (unsigned child = 0; child < CHILDREN; ++child) {
        children[child] = call4(57, 0, 0, 0, 0);
        if (children[child] < 0) return 100;
        if (children[child] == 0) child_main(child, pipes, argv[0], envp);
    }
    for (unsigned child = 0; child < CHILDREN; ++child) close_fd(pipes[child][1]);
    /* Each child sends only 160 bytes, below Linux's minimum pipe capacity.
     * Join first; no diagnostic stdout or parent clock read can serialize it. */
    for (unsigned child = 0; child < CHILDREN; ++child) {
        int status = -1;
        long got;
        do { got = call4(61, children[child], (long)&status, 0, 0); } while (got == -4);
        if (got != children[child] || status != 0) return 104;
    }
    struct sample samples[CHILDREN][SAMPLES];
    for (unsigned child = 0; child < CHILDREN; ++child) {
        read_exact(pipes[child][0], samples[child], sizeof(samples[child]));
        char extra;
        long eof;
        do { eof = call4(0, pipes[child][0], (long)&extra, 1, 0); } while (eof == -4);
        if (eof != 0) return 113;
        close_fd(pipes[child][0]);
        uint64_t expected = SEED + child;
        for (unsigned index = 0; index < SAMPLES; ++index) {
            const struct sample *sample = &samples[child][index];
            expected += increment(counts[child][index]);
            if (sample->child != child || sample->index != index || sample->checksum != expected)
                return 114;
            if (index && (sample->mono <= samples[child][index - 1].mono
                          || sample->real <= samples[child][index - 1].real)) return 103;
        }
    }
    struct output out;
    out.size = 0;
    for (unsigned child = 0; child < CHILDREN; ++child) {
        for (unsigned index = 0; index < SAMPLES; ++index) {
            const struct sample *sample = &samples[child][index];
            text(&out, "exec-clock child="); number(&out, child, 10, 0);
            text(&out, " sample="); number(&out, index, 10, 0);
            text(&out, " phase="); text(&out, child ? "peer" : index ? "after" : "before");
            text(&out, " iterations="); number(&out, counts[child][index], 10, 0);
            text(&out, " checksum="); number(&out, sample->checksum, 16, 16);
            text(&out, " mono_ns="); number(&out, sample->mono, 10, 0);
            text(&out, " real_ns="); number(&out, sample->real, 10, 0);
            text(&out, "\n");
        }
    }
    text(&out, "exec-clock joined children=2 statuses=0,0 records=8 execs=1\n");
    write_exact(1, out.bytes, out.size);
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
