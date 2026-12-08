/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// procfs's sys/kernel/hostname, reached three ways, in a UTS namespace of the
// guest's own: by its path, relative to a /proc/sys directory descriptor, and
// through a second procfs mount. Each shows the reader's host name, and each
// shows it as it is at the read: after sethostname a read of the same
// descriptor, at the start or elsewhere, shows the new name, as Linux's
// sysctl handler formats the name at every read.
//
// Usage: uts_name_procfs DIRECTORY
//   DIRECTORY is where the second procfs is mounted (made if missing). The
//   caller must be able to make UTS and mount namespaces and mount procfs.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

static void show(const char* what, ssize_t length, const char* bytes) {
  printf("%s: %zd [", what, length);
  for (ssize_t i = 0; i < length; i++) {
    putchar(bytes[i] == '\n' ? '|' : bytes[i]);
  }
  printf("]\n");
}

static void read_at(const char* what, int fd, off_t offset) {
  char buf[64];
  ssize_t length = offset < 0 ? read(fd, buf, sizeof buf) : pread(fd, buf, sizeof buf, offset);
  if (length < 0) {
    printf("%s: %s\n", what, strerror(errno));
    return;
  }
  show(what, length, buf);
}

static int name(const char* host) {
  if (sethostname(host, strlen(host)) != 0) {
    printf("sethostname %s: %s\n", host, strerror(errno));
    return 1;
  }
  return 0;
}

int main(int argc, char** argv) {
  setvbuf(stdout, NULL, _IONBF, 0);
  if (argc != 2) {
    fprintf(stderr, "usage: uts_name_procfs DIRECTORY\n");
    return 2;
  }
  const char* directory = argv[1];
  if (unshare(CLONE_NEWUTS | CLONE_NEWNS) != 0) {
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
  if (name("before") != 0) {
    return 1;
  }
  int by_path = open("/proc/sys/kernel/hostname", O_RDONLY);
  int sys = open("/proc/sys", O_RDONLY | O_DIRECTORY);
  int relative = openat(sys, "kernel/hostname", O_RDONLY);
  char second[4096];
  snprintf(second, sizeof second, "%s/sys/kernel/hostname", directory);
  int other_mount = open(second, O_RDONLY);
  if (by_path < 0 || sys < 0 || relative < 0 || other_mount < 0) {
    printf("open: %s\n", strerror(errno));
    return 1;
  }
  read_at("path", by_path, -1);
  read_at("dirfd-relative", relative, -1);
  read_at("second procfs", other_mount, -1);
  if (name("after") != 0) {
    return 1;
  }
  read_at("path, read on", by_path, -1);
  read_at("path, pread at 0", by_path, 0);
  read_at("path, pread at 2", by_path, 2);
  lseek(relative, 0, SEEK_SET);
  read_at("dirfd-relative, read after lseek 0", relative, -1);
  read_at("second procfs, pread at 0", other_mount, 0);
  close(by_path);
  close(relative);
  close(sys);
  close(other_mount);
  if (umount(directory) != 0) {
    printf("umount: %s\n", strerror(errno));
    return 1;
  }
  return 0;
}
