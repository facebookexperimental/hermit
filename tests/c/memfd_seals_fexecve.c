/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * memfd seals, then execveat of the sealed memfd, as podman's re-exec does
 * (a sealed copy of its own executable, run with fexecve).
 *
 * Linux prints:
 *   seals before: 0
 *   add: 0 seals: 15
 *   write after seal: -1 EPERM
 *   add again: -1 EPERM
 *   unsealable: add -1 EPERM seals 1
 *   bad flag: -1 EINVAL
 *   again: exe=/memfd:copy (deleted)
 */

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

extern char** environ;

static const char* name_of(int error) {
  switch (error) {
    case EPERM:
      return "EPERM";
    case EINVAL:
      return "EINVAL";
    case EBUSY:
      return "EBUSY";
    default:
      return strerror(error);
  }
}

int main(int argc, char** argv) {
  char buffer[65536];
  if (argc == 2 && strcmp(argv[1], "again") == 0) {
    ssize_t length = readlink("/proc/self/exe", buffer, sizeof(buffer) - 1);
    buffer[length < 0 ? 0 : length] = '\0';
    printf("again: exe=%s\n", buffer);
    return 0;
  }
  int memfd = memfd_create("copy", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  int self = open("/proc/self/exe", O_RDONLY | O_CLOEXEC);
  if (memfd < 0 || self < 0) {
    perror("open");
    return 1;
  }
  for (;;) {
    ssize_t n = read(self, buffer, sizeof(buffer));
    if (n < 0) {
      perror("read");
      return 1;
    }
    if (n == 0) {
      break;
    }
    if (write(memfd, buffer, (size_t)n) != n) {
      perror("write");
      return 1;
    }
  }
  close(self);
  printf("seals before: %d\n", fcntl(memfd, F_GET_SEALS));
  int added =
      fcntl(memfd, F_ADD_SEALS, F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE);
  printf("add: %d seals: %d\n", added, fcntl(memfd, F_GET_SEALS));
  ssize_t wrote = write(memfd, "x", 1);
  printf("write after seal: %zd %s\n", wrote, wrote < 0 ? name_of(errno) : "");
  int again = fcntl(memfd, F_ADD_SEALS, F_SEAL_GROW);
  printf("add again: %d %s\n", again, again < 0 ? name_of(errno) : "");
  int unsealable = memfd_create("plain", MFD_CLOEXEC);
  int refused = fcntl(unsealable, F_ADD_SEALS, F_SEAL_WRITE);
  int refused_errno = errno;
  printf(
      "unsealable: add %d %s seals %d\n",
      refused,
      refused < 0 ? name_of(refused_errno) : "",
      fcntl(unsealable, F_GET_SEALS));
  char* args[] = {"memfd_seals_fexecve", "again", NULL};
  long bad = syscall(SYS_execveat, memfd, "", args, environ, AT_EMPTY_PATH | 0x4);
  printf("bad flag: %ld %s\n", bad, bad < 0 ? name_of(errno) : "");
  fflush(stdout);
  syscall(SYS_execveat, memfd, "", args, environ, AT_EMPTY_PATH);
  perror("execveat");
  return 1;
}
