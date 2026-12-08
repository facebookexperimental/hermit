/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A thread's blocking read of a FIFO its process opened O_RDWR returns the
 * bytes another thread writes 100 ms later
 * (https://github.com/facebookexperimental/hermit/issues/585). On Linux an
 * O_RDWR open of a FIFO never waits for a peer (fs/pipe.c fifo_open), and the
 * read waits on the pipe until the write fills it (pipe_read, pipe_write).
 *
 * Usage: fifo_rdwr_read PATH, where PATH names no file yet, in a directory
 * private to the caller. Prints "read 4".
 */

#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static int fd;

static void *reader(void *unused) {
  (void)unused;
  char buffer[8];
  long got = read(fd, buffer, sizeof(buffer));
  printf("read %ld\n", got);
  return NULL;
}

int main(int argc, char **argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s PATH\n", argv[0]);
    return 2;
  }
  if (mkfifo(argv[1], 0600) != 0) {
    perror("mkfifo");
    return 3;
  }
  fd = open(argv[1], O_RDWR);
  if (fd < 0) {
    perror("open");
    return 4;
  }
  pthread_t thread;
  pthread_create(&thread, NULL, reader, NULL);
  struct timespec wait = {0, 100000000};
  nanosleep(&wait, NULL);
  if (write(fd, "abcd", 4) != 4) {
    perror("write");
    return 5;
  }
  pthread_join(thread, NULL);
  unlink(argv[1]);
  return 0;
}
