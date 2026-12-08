/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * execve from a two-thread process whose other thread is blocked.
 *
 * A successful execve kills every other thread of the process, wherever it
 * is blocked: de_thread sends each SIGKILL, which ends its wait, waits for
 * them to exit, and then the exec goes on (fs/exec.c). The sibling blocks in
 *
 *   epoll  epoll_wait on an empty epoll, with no timeout;
 *   pipe   read from a pipe nobody writes;
 *   futex  pthread_cond_wait on a condition nobody signals;
 *   pause  pause, with no signal coming.
 *
 * The main thread then execs this program by its argv[0], so run it by its
 * path, as `after <mode>`, which prints a second line. Linux prints, for
 * example:
 *   epoll: exec with the sibling blocked
 *   after epoll: rc=0
 */

#define _GNU_SOURCE

#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <time.h>
#include <unistd.h>

static int ready[2];
static int never[2];
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t nobody = PTHREAD_COND_INITIALIZER;
static const char* mode;

static void announce(void) {
  char byte = 'r';
  if (write(ready[1], &byte, 1) != 1) {
    _exit(3);
  }
}

static void* sibling(void* arg) {
  (void)arg;
  if (strcmp(mode, "epoll") == 0) {
    int epoll = epoll_create1(0);
    struct epoll_event event;
    if (epoll < 0) {
      _exit(4);
    }
    announce();
    epoll_wait(epoll, &event, 1, -1);
  } else if (strcmp(mode, "pipe") == 0) {
    char byte;
    announce();
    if (read(never[0], &byte, 1) >= 0) {
      _exit(5);
    }
  } else if (strcmp(mode, "futex") == 0) {
    pthread_mutex_lock(&lock);
    announce();
    for (;;) {
      pthread_cond_wait(&nobody, &lock);
    }
  } else {
    announce();
    for (;;) {
      pause();
    }
  }
  /* The wait returned, which only the exec's kill may end. */
  _exit(6);
}

int main(int argc, char** argv) {
  if (argc == 3 && strcmp(argv[1], "after") == 0) {
    printf("after %s: rc=0\n", argv[2]);
    return 0;
  }
  if (argc != 2) {
    fprintf(stderr, "usage: %s epoll|pipe|futex|pause\n", argv[0]);
    return 2;
  }
  mode = argv[1];
  if (strcmp(mode, "epoll") != 0 && strcmp(mode, "pipe") != 0 &&
      strcmp(mode, "futex") != 0 && strcmp(mode, "pause") != 0) {
    fprintf(stderr, "unknown mode %s\n", mode);
    return 2;
  }
  if (pipe(ready) != 0 || pipe(never) != 0) {
    perror("pipe");
    return 1;
  }
  pthread_t thread;
  if (pthread_create(&thread, NULL, sibling, NULL) != 0) {
    fprintf(stderr, "pthread_create failed\n");
    return 1;
  }
  char byte;
  if (read(ready[0], &byte, 1) != 1) {
    perror("read");
    return 1;
  }
  /* Give the sibling the time to enter its wait after its announcement. */
  struct timespec settle = {0, 20 * 1000 * 1000};
  nanosleep(&settle, NULL);
  printf("%s: exec with the sibling blocked\n", mode);
  fflush(stdout);
  char* const args[] = {argv[0], "after", (char*)mode, NULL};
  execv(argv[0], args);
  perror("execv");
  return 1;
}
