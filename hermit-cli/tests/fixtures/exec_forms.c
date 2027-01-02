/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * The forms of execveat: a name below a directory descriptor, in a forked
 * child; a name that doesn't exist, after which this program goes on; and an
 * open file named by an empty path, which replaces this process.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

int main(void) {
  char* environment[] = {"GUEST=1", NULL};
  char* below[] = {"echo", "below a directory descriptor", NULL};
  char* missing[] = {"no-such-program", NULL};
  char* empty[] = {"echo", "named by an empty path", NULL};
  int directory = open("/bin", O_PATH | O_DIRECTORY);
  int status = 0;
  pid_t child = fork();
  if (child == 0) {
    syscall(SYS_execveat, directory, "echo", below, environment, 0);
    _exit(99);
  }
  if (child < 0 || waitpid(child, &status, 0) != child) {
    return 2;
  }
  printf("child exit %d\n", WEXITSTATUS(status));
  long result =
      syscall(SYS_execveat, directory, "no-such-program", missing, environment, 0);
  printf("missing: %ld, errno %d\n", result, errno);
  fflush(stdout);
  int file = open("/bin/echo", O_PATH);
  syscall(SYS_execveat, file, "", empty, environment, AT_EMPTY_PATH);
  return 3;
}
