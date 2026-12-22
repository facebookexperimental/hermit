/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// The JVM hsperfdata shape: a non-leader thread changes into a perf directory,
// creates and closes its file by a bare relative path, then reopens that same
// bare path read-only and flocks it. Replay must resolve both opens against
// the directory the opening thread changed into, not the leader's state at the
// later flock. The harness creates ./perf before it starts this guest.
//
// A C guest makes these calls without an interpreter: a Python guest also
// mapped its locale archive, which the recorder inlines into the event stream.

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <unistd.h>

static void fail(const char* what, int err) {
  fprintf(stderr, "%s: %s\n", what, strerror(err));
  exit(1);
}

static void* worker(void* arg) {
  (void)arg;
  if (chdir("perf") != 0) {
    fail("chdir perf", errno);
  }
  int created = open("9", O_RDWR | O_CREAT | O_NOFOLLOW, 0600);
  if (created < 0) {
    fail("open 9 to create it", errno);
  }
  if (close(created) != 0) {
    fail("close 9", errno);
  }
  int fd = open("9", O_RDONLY | O_CLOEXEC);
  if (fd < 0) {
    fail("reopen 9 read-only", errno);
  }
  if (flock(fd, LOCK_EX | LOCK_NB) != 0) {
    fail("flock 9", errno);
  }
  printf("locked-thread-reopen-9\n");
  fflush(stdout);
  return NULL;
}

int main(void) {
  pthread_t thread;
  int err = pthread_create(&thread, NULL, worker, NULL);
  if (err != 0) {
    fail("pthread_create", err);
  }
  err = pthread_join(thread, NULL);
  if (err != 0) {
    fail("pthread_join", err);
  }
  return 0;
}
