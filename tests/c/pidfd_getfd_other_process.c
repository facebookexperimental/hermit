/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * pidfd_getfd(2) of another process's descriptor duplicates that process's
 * open file description into the caller (pidfd_getfd, kernel/pid.c): the new
 * descriptor is close-on-exec, names the same file, and shares its offset, so
 * a read through it continues where the target's reads left off. A number the
 * target does not hold is EBADF, and a target reaped since is ESRCH.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int pidfd_open(pid_t pid) {
  return (int)syscall(SYS_pidfd_open, pid, 0);
}

static int pidfd_getfd(int pidfd, int targetfd) {
  return (int)syscall(SYS_pidfd_getfd, pidfd, targetfd, 0);
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  char path[64];
  snprintf(path, sizeof path, "pidfd-getfd-%d.txt", (int)getpid());
  int file = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
  if (file < 0 || write(file, "hello, other process\n", 21) != 21) {
    printf("create %s: %s\n", path, strerror(errno));
    return 1;
  }
  close(file);
  int ready[2], go[2];
  if (pipe(ready) != 0 || pipe(go) != 0) {
    printf("pipe: %s\n", strerror(errno));
    return 1;
  }
  pid_t child = fork();
  if (child == 0) {
    int fd = open(path, O_RDONLY);
    char skip[7];
    if (fd < 0 || read(fd, skip, sizeof skip) != (ssize_t)sizeof skip) {
      _exit(1);
    }
    if (write(ready[1], &fd, sizeof fd) != sizeof fd) {
      _exit(1);
    }
    char byte;
    if (read(go[0], &byte, 1) != 1) {
      _exit(1);
    }
    _exit(0);
  }
  int targetfd;
  if (read(ready[0], &targetfd, sizeof targetfd) != sizeof targetfd) {
    printf("the child did not start\n");
    return 1;
  }
  int pidfd = pidfd_open(child);
  if (pidfd < 0) {
    printf("pidfd_open: %s\n", strerror(errno));
    return 1;
  }
  int remote = pidfd_getfd(pidfd, targetfd);
  if (remote < 0) {
    printf("pidfd_getfd of the child's file: %s\n", strerror(errno));
    return 1;
  }
  int flags = fcntl(remote, F_GETFD);
  printf("pidfd_getfd of the child's file: ok, %s\n",
         flags >= 0 && (flags & FD_CLOEXEC) ? "close-on-exec" : "not close-on-exec");
  struct stat a, b;
  printf("names the same file: %s\n",
         fstat(remote, &a) == 0 && stat(path, &b) == 0 && a.st_ino == b.st_ino ? "yes" : "no");
  char rest[32] = {0};
  ssize_t got = read(remote, rest, sizeof rest - 1);
  printf("read through it, after the child's 7 bytes: %s",
         got > 0 ? rest : "nothing\n");
  close(remote);
  int bad = pidfd_getfd(pidfd, 1000);
  printf("pidfd_getfd of a number the child does not hold: %s\n",
         bad < 0 ? strerror(errno) : "succeeded");
  char byte = 'g';
  if (write(go[1], &byte, 1) != 1) {
    printf("the child did not go on\n");
    return 1;
  }
  waitpid(child, NULL, 0);
  int gone = pidfd_getfd(pidfd, targetfd);
  printf("pidfd_getfd after the child is reaped: %s\n",
         gone < 0 ? strerror(errno) : "succeeded");
  unlink(path);
  return 0;
}
