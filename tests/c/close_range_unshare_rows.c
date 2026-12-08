/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// close_range_unshare_rows.c: close_range(2) with CLOSE_RANGE_UNSHARE, alone
// and with CLOSE_RANGE_CLOEXEC, from a thread whose table the main thread
// shares (the close or the marking acts on the thread's copy alone) and from
// a single-threaded child (nothing to copy), and Linux's EINVAL rows. Each
// row prints Linux's answer; no privilege is needed.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef CLOSE_RANGE_UNSHARE
#define CLOSE_RANGE_UNSHARE (1U << 1)
#endif
#ifndef CLOSE_RANGE_CLOEXEC
#define CLOSE_RANGE_CLOEXEC (1U << 2)
#endif

static const char* answer(long r) {
  static __thread char buf[64];
  if (r >= 0) {
    snprintf(buf, sizeof buf, "%ld", r);
  } else {
    snprintf(buf, sizeof buf, "-1 %s", strerror(errno));
  }
  return buf;
}

static long close_range_(unsigned first, unsigned last, unsigned flags) {
  return syscall(SYS_close_range, first, last, flags);
}

static void must(int ok, const char* what) {
  if (!ok) {
    perror(what);
    exit(1);
  }
}

static int closed_fd, marked_fd;

static void* range_thread(void* arg) {
  (void)arg;
  printf(
      "thread close_range(closed, closed, UNSHARE): %s\n",
      answer(close_range_(closed_fd, closed_fd, CLOSE_RANGE_UNSHARE)));
  printf("thread fcntl(closed, F_GETFD): %s\n", answer(fcntl(closed_fd, F_GETFD)));
  printf(
      "thread close_range(marked, marked, UNSHARE|CLOEXEC): %s\n",
      answer(close_range_(marked_fd, marked_fd, CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC)));
  printf("thread fcntl(marked, F_GETFD): %s\n", answer(fcntl(marked_fd, F_GETFD)));
  return NULL;
}

int main(void) {
  setvbuf(stdout, NULL, _IOLBF, 0);
  closed_fd = open("/dev/null", O_RDONLY);
  marked_fd = open("/dev/null", O_RDONLY);
  must(closed_fd >= 0 && marked_fd >= 0, "open");

  pthread_t thread;
  must(pthread_create(&thread, NULL, range_thread, NULL) == 0, "pthread_create");
  must(pthread_join(thread, NULL) == 0, "pthread_join");
  printf("main fcntl(closed, F_GETFD): %s\n", answer(fcntl(closed_fd, F_GETFD)));
  printf("main fcntl(marked, F_GETFD): %s\n", answer(fcntl(marked_fd, F_GETFD)));

  pid_t child = fork();
  must(child >= 0, "fork");
  if (child == 0) {
    printf(
        "alone close_range(marked, marked, UNSHARE|CLOEXEC): %s\n",
        answer(close_range_(marked_fd, marked_fd, CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC)));
    printf("alone fcntl(marked, F_GETFD): %s\n", answer(fcntl(marked_fd, F_GETFD)));
    printf(
        "alone close_range(closed, closed, UNSHARE): %s\n",
        answer(close_range_(closed_fd, closed_fd, CLOSE_RANGE_UNSHARE)));
    printf("alone fcntl(closed, F_GETFD): %s\n", answer(fcntl(closed_fd, F_GETFD)));
    exit(0);
  }
  int status = 0;
  must(waitpid(child, &status, 0) == child, "waitpid");
  printf("child status: %d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);

  printf(
      "close_range(3, 3, unknown flag): %s\n",
      answer(close_range_(3, 3, 1U << 8)));
  printf(
      "close_range(9, 3, UNSHARE): %s\n",
      answer(close_range_(9, 3, CLOSE_RANGE_UNSHARE)));
  printf("done\n");
  return 0;
}
