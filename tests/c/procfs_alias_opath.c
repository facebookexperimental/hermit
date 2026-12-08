/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A procfs mounted outside /proc, in a mount namespace of the guest's own: an
// O_PATH open of a task's status through it names the file and reads nothing,
// as crun opens the files it masks under a container's procfs before
// pivot_root; a reopen of that descriptor for reading, through its descriptor
// link, then reads the file.
//
// Usage: procfs_alias_opath DIRECTORY
//   DIRECTORY is where the procfs is mounted (made if missing). The caller
//   must be able to make a mount namespace and mount procfs.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s DIRECTORY\n", argv[0]);
    return 2;
  }
  const char* directory = argv[1];
  if (unshare(CLONE_NEWNS) != 0) {
    printf("unshare: %s\n", strerror(errno));
    return 1;
  }
  if (mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) {
    printf("mount --make-rprivate /: %s\n", strerror(errno));
    return 1;
  }
  if (mkdir(directory, 0755) != 0 && errno != EEXIST) {
    printf("mkdir: %s\n", strerror(errno));
    return 1;
  }
  if (mount("proc", directory, "proc", 0, NULL) != 0) {
    printf("mount proc: %s\n", strerror(errno));
    return 1;
  }
  char path[256];
  snprintf(path, sizeof path, "%s/self/status", directory);
  int named = open(path, O_PATH | O_CLOEXEC);
  if (named < 0) {
    printf("O_PATH open: %s\n", strerror(errno));
    return 1;
  }
  struct stat st;
  if (fstat(named, &st) != 0) {
    printf("fstat: %s\n", strerror(errno));
    return 1;
  }
  printf("O_PATH open: %s\n", S_ISREG(st.st_mode) ? "a regular file" : "not a regular file");
  fflush(stdout);
  char link[64];
  snprintf(link, sizeof link, "/proc/self/fd/%d", named);
  int reopened = open(link, O_RDONLY | O_CLOEXEC);
  if (reopened < 0) {
    printf("reopen: %s\n", strerror(errno));
    return 0;
  }
  char buf[16];
  ssize_t length = read(reopened, buf, sizeof buf);
  printf("reopen: read %s\n", length > 0 ? "bytes" : "nothing");
  return 0;
}
