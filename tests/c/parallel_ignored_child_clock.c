/* A child exits immediately while its parent computes and reads its clocks.
 * Raw x86-64 Linux, static, no libc/vDSO/TLS/mask changes. All output is
 * after the child has been reaped. Arithmetic is the validated raw fixture's. */
#include <stddef.h>
#include <stdint.h>

#if !defined(__x86_64__)
#error "This fixture requires x86-64 Linux"
#endif

#define SAMPLES 4
#define SEED UINT64_C(0x1020304050607080)
static const uint64_t iterations[SAMPLES] = {10000000, 101, 1009, 17};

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

struct sample { uint64_t checksum, mono, real; };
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

static void clocks(struct output *out, uint64_t mono, uint64_t real) {
    text(out, " mono_ns="); number(out, mono, 10, 0);
    text(out, " real_ns="); number(out, real, 10, 0);
}

int fixture_entry(const unsigned long *initial_stack) {
    if (initial_stack[0] != 2) return 64;
    const char *const *argv = (const char *const *)(initial_stack + 1);
    if (argv[1][0] != 'r' || argv[1][1] != 'u' || argv[1][2] != 'n' || argv[1][3] != 0) return 64;
    const long child = call4(57, 0, 0, 0, 0);
    if (child < 0) return 100;
    if (child == 0) finish(0);

    struct sample samples[SAMPLES];
    uint64_t value = SEED, expected = SEED;
    for (unsigned sample = 0; sample < SAMPLES; ++sample) {
        value = compute(value, iterations[sample]);
        expected += increment(iterations[sample]);
        if (value != expected) return 101;
        samples[sample].checksum = value;
        samples[sample].mono = clock_ns(1);
        samples[sample].real = clock_ns(0);
        if (sample && (samples[sample].mono <= samples[sample - 1].mono
                       || samples[sample].real <= samples[sample - 1].real)) return 103;
    }
    int status = -1;
    long got;
    do { got = call4(61, child, (long)&status, 0, 0); } while (got == -4);
    if (got != child || status != 0) return 104;
    const uint64_t joined_mono = clock_ns(1), joined_real = clock_ns(0);
    if (joined_mono <= samples[SAMPLES - 1].mono
        || joined_real <= samples[SAMPLES - 1].real) return 105;

    struct output out;
    out.size = 0;
    for (unsigned sample = 0; sample < SAMPLES; ++sample) {
        text(&out, "a1 parent sample="); number(&out, sample, 10, 0);
        text(&out, " iterations="); number(&out, iterations[sample], 10, 0);
        text(&out, " checksum="); number(&out, samples[sample].checksum, 16, 16);
        clocks(&out, samples[sample].mono, samples[sample].real); text(&out, "\n");
    }
    text(&out, "a1 parent joined child_status=0 checksum="); number(&out, value, 16, 16);
    clocks(&out, joined_mono, joined_real); text(&out, "\n");
    size_t emitted = 0;
    while (emitted < out.size) {
        long wrote = call4(1, 1, (long)(out.bytes + emitted), out.size - emitted, 0);
        if (wrote == -4) continue;
        if (wrote <= 0) return 106;
        emitted += (size_t)wrote;
    }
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
