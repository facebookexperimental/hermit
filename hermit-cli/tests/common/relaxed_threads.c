/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/* A guest for the runs that do not sequentialize threads
 * (--no-sequentialize-threads, which --strace-only lowers to). Detcore issues
 * no clone3 from the guest's memory there: it answers ENOSYS, as a kernel
 * without clone3 does, and names the answer in the log.
 *
 * "threads" makes its threads with pthread_create. A C library that knows
 * clone3 (glibc 2.34 and later) tries it and, on ENOSYS, calls clone, whose
 * arguments are in registers, so the guest runs to the same end as natively.
 *
 * "direct" calls clone3 itself, once, with no fallback: natively, and in a run
 * that sequentializes threads, it makes a child; where Detcore answers ENOSYS
 * the guest sees that.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <gnu/libc-version.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

enum { THREADS = 4 };

static long results[THREADS];

static void* work(void* argument) {
  long index = (long)argument;
  results[index] = index * index + 1;
  return NULL;
}

static int threads(void) {
  pthread_t ids[THREADS];
  printf("libc: %s\n", gnu_get_libc_version());
  for (long index = 0; index < THREADS; index++) {
    int error = pthread_create(&ids[index], NULL, work, (void*)index);
    if (error != 0) {
      printf("pthread_create %ld: %s\n", index, strerror(error));
      return 1;
    }
  }
  long sum = 0;
  for (long index = 0; index < THREADS; index++) {
    int error = pthread_join(ids[index], NULL);
    if (error != 0) {
      printf("pthread_join %ld: %s\n", index, strerror(error));
      return 1;
    }
    sum += results[index];
  }
  printf("threads: %ld %ld %ld %ld sum %ld\n", results[0], results[1], results[2],
         results[3], sum);
  return 0;
}

/* The first 64 bytes of struct clone_args (CLONE_ARGS_SIZE_VER0), which every
 * kernel that has clone3 takes. */
struct version0_args {
  uint64_t flags;
  uint64_t pidfd;
  uint64_t child_tid;
  uint64_t parent_tid;
  uint64_t exit_signal;
  uint64_t stack;
  uint64_t stack_size;
  uint64_t tls;
};
_Static_assert(sizeof(struct version0_args) == 64,
               "the version 0 struct is 64 bytes");

static int direct(void) {
  struct version0_args args;
  memset(&args, 0, sizeof args);
  args.exit_signal = SIGCHLD;
  long result = syscall(SYS_clone3, &args, sizeof args);
  if (result == 0) {
    _exit(7);
  }
  if (result < 0) {
    printf("direct clone3: %s\n", errno == ENOSYS ? "ENOSYS" : strerror(errno));
    return 0;
  }
  int status = 0;
  if (waitpid((pid_t)result, &status, 0) != (pid_t)result) {
    printf("direct clone3: wait failed\n");
    return 1;
  }
  printf("direct clone3: child made, exit status %d\n",
         WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  return 0;
}

int main(int argc, char** argv) {
  if (argc == 2 && strcmp(argv[1], "threads") == 0) {
    return threads();
  }
  if (argc == 2 && strcmp(argv[1], "direct") == 0) {
    return direct();
  }
  fprintf(stderr, "usage: relaxed_threads threads|direct\n");
  return 2;
}
