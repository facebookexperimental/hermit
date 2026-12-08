/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// One guest whose every guest-visible result must be the same under every log
// configuration (hermit-cli/tests/random_determinism.rs,
// a_guests_results_do_not_depend_on_the_log_configuration). It drives the
// paths whose observation logging switches on and off: vectored reads of a
// random device, one of them overwriting the iovec array it was given and one
// cut short by an unmapped page; pipe and file vectored reads, short ones and
// one overwriting its own iovec array; getrandom; and, beside them, brk, a
// futex handoff between two threads and an alarm ending a pause.
//
// Standard output carries what Linux defines (counts, errnos, canaries, copied
// bytes), the same on Linux and under Hermit. `observed.txt`, written under
// argv[1] with `report.txt` (standard output again) and `data.bin`, carries
// what Hermit chooses deterministically: digests of the random bytes and the
// futex wake count. One line goes to standard error.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/random.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>

struct text {
  char bytes[4096];
  size_t len;
};

static struct text report;
static struct text observed;

static void append(struct text *text, const char *format, ...) {
  va_list args;
  va_start(args, format);
  int n = vsnprintf(text->bytes + text->len, sizeof(text->bytes) - text->len,
                    format, args);
  va_end(args);
  if (n < 0 || (size_t)n >= sizeof(text->bytes) - text->len) {
    fprintf(stderr, "text overflow\n");
    exit(90);
  }
  text->len += (size_t)n;
}

static void fail(const char *what) {
  fprintf(stderr, "%s: %s\n", what, strerror(errno));
  exit(91);
}

static uint64_t fnv1a(const void *data, size_t len) {
  const unsigned char *bytes = data;
  uint64_t hash = 1469598103934665603ULL;
  for (size_t i = 0; i < len; i++) {
    hash ^= bytes[i];
    hash *= 1099511628211ULL;
  }
  return hash;
}

static const char *errno_name(ssize_t result) {
  if (result >= 0) {
    return "-";
  }
  switch (errno) {
  case EFAULT:
    return "EFAULT";
  case EINTR:
    return "EINTR";
  case EAGAIN:
    return "EAGAIN";
  default: {
    static char other[32];
    snprintf(other, sizeof(other), "errno %d", errno);
    return other;
  }
  }
}

// The second entry lies inside the first entry's destination, so the output
// overwrites the array; the kernel imported it first, so the second part of
// the output still goes to `tail`.
static struct iovec overwritten[2] __attribute__((aligned(16)));
static unsigned char tail[8];

static void rng_readv_over_its_iovecs(int rng) {
  memset(tail, 0xa5, sizeof(tail));
  overwritten[0].iov_base = &overwritten[1];
  overwritten[0].iov_len = sizeof(overwritten[1]);
  overwritten[1].iov_base = tail;
  overwritten[1].iov_len = 4;
  ssize_t n = readv(rng, overwritten, 2);
  append(&report, "rng readv over its iovecs: %zd %s, canary %02x\n", n,
         errno_name(n), tail[4]);
  append(&observed, "rng readv over its iovecs: %016llx %016llx\n",
         (unsigned long long)fnv1a(&overwritten[1], sizeof(overwritten[1])),
         (unsigned long long)fnv1a(tail, 4));
}

static void rng_readv_cut_short(int rng, unsigned char *page, long page_size) {
  struct iovec iov[2] = {{page + page_size - 16, 16}, {page + page_size, 16}};
  ssize_t n = readv(rng, iov, 2);
  append(&report, "rng readv cut short by an unmapped page: %zd %s\n", n,
         errno_name(n));
  append(&observed, "rng readv cut short: %016llx\n",
         (unsigned long long)fnv1a(page + page_size - 16, 16));
  struct iovec unmapped[1] = {{page + page_size, 16}};
  n = readv(rng, unmapped, 1);
  append(&report, "rng readv into an unmapped page: %zd %s\n", n,
         errno_name(n));
}

static void rng_preadv(int rng) {
  unsigned char a[5], b[11];
  struct iovec iov[2] = {{a, sizeof(a)}, {b, sizeof(b)}};
  ssize_t n = preadv(rng, iov, 2, 19);
  append(&report, "rng preadv at 19: %zd %s\n", n, errno_name(n));
  append(&observed, "rng preadv at 19: %016llx %016llx\n",
         (unsigned long long)fnv1a(a, sizeof(a)),
         (unsigned long long)fnv1a(b, sizeof(b)));
  n = preadv2(rng, iov, 2, -1, 0);
  append(&report, "rng preadv2 at the cursor: %zd %s\n", n, errno_name(n));
  append(&observed, "rng preadv2 at the cursor: %016llx %016llx\n",
         (unsigned long long)fnv1a(a, sizeof(a)),
         (unsigned long long)fnv1a(b, sizeof(b)));
}

static void rng_getrandom(void) {
  unsigned char bytes[32];
  ssize_t n = getrandom(bytes, sizeof(bytes), 0);
  append(&report, "getrandom: %zd %s\n", n, errno_name(n));
  append(&observed, "getrandom: %016llx\n",
         (unsigned long long)fnv1a(bytes, sizeof(bytes)));
}

static void pipe_readv(void) {
  int fds[2];
  if (pipe(fds) != 0) {
    fail("pipe");
  }
  unsigned char data[20];
  for (size_t i = 0; i < sizeof(data); i++) {
    data[i] = (unsigned char)('A' + i);
  }
  if (write(fds[1], data, sizeof(data)) != (ssize_t)sizeof(data)) {
    fail("pipe write");
  }
  // 24 bytes asked for and 20 there: a short read whose first 16 bytes
  // overwrite the second entry of the array.
  memset(tail, 0xa5, sizeof(tail));
  overwritten[0].iov_base = &overwritten[1];
  overwritten[0].iov_len = sizeof(overwritten[1]);
  overwritten[1].iov_base = tail;
  overwritten[1].iov_len = 8;
  ssize_t n = readv(fds[0], overwritten, 2);
  append(&report, "pipe readv over its iovecs: %zd %s, %.16s|%.4s canary %02x\n",
         n, errno_name(n), (const char *)&overwritten[1], (const char *)tail,
         tail[4]);
  if (write(fds[1], "hello", 5) != 5) {
    fail("pipe write");
  }
  char a[3], b[8];
  memset(b, '.', sizeof(b));
  struct iovec two[2] = {{a, sizeof(a)}, {b, sizeof(b)}};
  n = readv(fds[0], two, 2);
  append(&report, "pipe readv short: %zd %s, %.3s|%.3s\n", n, errno_name(n), a,
         b);
  close(fds[0]);
  close(fds[1]);
}

static void file_preadv(const char *directory) {
  char path[4096];
  snprintf(path, sizeof(path), "%s/data.bin", directory);
  int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
  if (fd < 0) {
    fail("open data.bin");
  }
  if (write(fd, "0123456789", 10) != 10) {
    fail("write data.bin");
  }
  char a[8], b[8];
  memset(a, '.', sizeof(a));
  memset(b, '.', sizeof(b));
  struct iovec iov[2] = {{a, sizeof(a)}, {b, sizeof(b)}};
  ssize_t n = preadv(fd, iov, 2, 6);
  append(&report, "file preadv at 6 of 10: %zd %s, %.8s|%.8s\n", n,
         errno_name(n), a, b);
  close(fd);
}

static void brk_grow_and_shrink(void) {
  const intptr_t size = 1 << 20;
  char *before = sbrk(0);
  char *grown = sbrk(size);
  int ok = grown == before;
  if (ok) {
    memset(before, 1, (size_t)size);
    ok = sbrk(-size) != (void *)-1 && sbrk(0) == before;
  }
  append(&report, "brk grow and shrink: %s\n", ok ? "ok" : "failed");
}

static uint32_t futex_word;

static void *futex_waiter(void *unused) {
  (void)unused;
  while (__atomic_load_n(&futex_word, __ATOMIC_ACQUIRE) == 0) {
    long r = syscall(SYS_futex, &futex_word, FUTEX_WAIT_PRIVATE, 0, NULL, NULL, 0);
    if (r != 0 && errno != EAGAIN && errno != EINTR) {
      fail("futex wait");
    }
  }
  return NULL;
}

static void futex_handoff(void) {
  pthread_t waiter;
  if (pthread_create(&waiter, NULL, futex_waiter, NULL) != 0) {
    fail("pthread_create");
  }
  // Give the waiter turns to reach its wait; how many it took is Hermit's
  // choice, so the wake count goes to observed.txt only.
  for (int i = 0; i < 4; i++) {
    sched_yield();
  }
  __atomic_store_n(&futex_word, 1, __ATOMIC_RELEASE);
  long woken = syscall(SYS_futex, &futex_word, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
  if (pthread_join(waiter, NULL) != 0) {
    fail("pthread_join");
  }
  append(&report, "futex handoff: joined\n");
  append(&observed, "futex wake count: %ld\n", woken);
}

static volatile sig_atomic_t alarms;

static void on_alarm(int signal) {
  (void)signal;
  alarms++;
}

static void alarm_ends_pause(void) {
  struct sigaction action;
  memset(&action, 0, sizeof(action));
  action.sa_handler = on_alarm;
  sigemptyset(&action.sa_mask);
  if (sigaction(SIGALRM, &action, NULL) != 0) {
    fail("sigaction");
  }
  alarm(1);
  int r = pause();
  append(&report, "alarm ends pause: %d %s, handled %d\n", r, errno_name(r),
         (int)alarms);
}

static void write_file(const char *directory, const char *name,
                       const struct text *text) {
  char path[4096];
  snprintf(path, sizeof(path), "%s/%s", directory, name);
  int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
  if (fd < 0) {
    fail(name);
  }
  if (write(fd, text->bytes, text->len) != (ssize_t)text->len) {
    fail(name);
  }
  close(fd);
}

int main(int argc, char **argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s DIRECTORY\n", argv[0]);
    return 2;
  }
  long page_size = sysconf(_SC_PAGESIZE);
  unsigned char *pages = mmap(NULL, 2 * (size_t)page_size, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (pages == MAP_FAILED) {
    fail("mmap");
  }
  if (munmap(pages + page_size, (size_t)page_size) != 0) {
    fail("munmap");
  }
  int rng = open("/dev/urandom", O_RDONLY);
  if (rng < 0) {
    fail("open /dev/urandom");
  }
  rng_readv_over_its_iovecs(rng);
  rng_readv_cut_short(rng, pages, page_size);
  rng_preadv(rng);
  rng_getrandom();
  pipe_readv();
  file_preadv(argv[1]);
  brk_grow_and_shrink();
  futex_handoff();
  alarm_ends_pause();

  fwrite(report.bytes, 1, report.len, stdout);
  fflush(stdout);
  write_file(argv[1], "report.txt", &report);
  write_file(argv[1], "observed.txt", &observed);
  fprintf(stderr, "guest stderr: %zu report bytes, %zu observed bytes\n",
          report.len, observed.len);
  return 0;
}
