/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// Records one determinism loss, then ends as MODE says: for the tests of how
// Hermit reports a run that recorded a loss (a plain --strict run refused by
// name; a run that times out or deadlocks keeps that status and names the
// loss; a lossy run is never compared).
//
// The loss: a stat of a procfs path whose result buffer holds the path.
// Linux copies the path in before it writes the result (fs/stat.c: newfstatat
// calls vfs_fstatat, which copies it with getname_flags, and then cp_new_stat
// writes the result), so the stat succeeds; Detcore names a procfs entry
// by opening its path again after the stat, which the result has overwritten
// by then, so it records a determinism loss ("procfs inode numbers: the
// call's result overwrote the guest's path") rather than pass the host's
// inode number on.
//
// Usage: determinism_loss_then exit|spin|wait
//   exit: prints the stat's result and exits 0.
//   spin: then spins forever, so only a bound such as --timeout ends the run.
//   wait: then waits on a futex nobody wakes: a deadlock under Hermit's model.
#define _GNU_SOURCE
#include <fcntl.h>
#include <linux/futex.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

int main(int argc, char** argv) {
  if (argc != 2 || (strcmp(argv[1], "exit") && strcmp(argv[1], "spin") && strcmp(argv[1], "wait"))) {
    fprintf(stderr, "usage: %s exit|spin|wait\n", argv[0]);
    return 2;
  }
  union {
    struct stat result;
    char path[sizeof(struct stat)];
  } buffer;
  strcpy(buffer.path, "/proc/self/status");
  long rc = syscall(SYS_newfstatat, AT_FDCWD, buffer.path, &buffer.result, AT_SYMLINK_NOFOLLOW);
  printf("stat=%ld regular=%d\n", rc, rc == 0 && S_ISREG(buffer.result.st_mode));
  fflush(stdout);
  if (!strcmp(argv[1], "spin")) {
    for (volatile unsigned long n = 0;; n++) {
    }
  }
  if (!strcmp(argv[1], "wait")) {
    static int never;
    for (;;) {
      syscall(SYS_futex, &never, FUTEX_WAIT, 0, NULL, NULL, 0);
    }
  }
  return 0;
}
