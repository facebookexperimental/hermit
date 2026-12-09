/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A descriptor for the run's /proc, opened before the process moves to a
// mount namespace whose /proc is another procfs instance, as crun keeps one
// across its exec's setns: files reached through the descriptor are the
// first instance's, though the process's mount table no longer lists it.
//
// Usage: procfs_fd_across_namespace DIRECTORY
//   Opens /proc with O_PATH, then, in a mount namespace of its own, pivots
//   into DIRECTORY/newroot as crun does, with a new procfs mounted at its
//   proc, detaching the old root and the run's /proc with it; then reads
//   self/status
//   through the old descriptor and through the new /proc, and prints each
//   one's Name line and whether the two files are one (they are not: two
//   instances).
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static void first_line(int fd, const char* what) {
  char buf[256];
  ssize_t n = read(fd, buf, sizeof buf - 1);
  if (n <= 0) {
    printf("%s: read %s\n", what, n < 0 ? strerrorname_np(errno) : "nothing");
    return;
  }
  buf[n] = '\0';
  char* end = strchr(buf, '\n');
  if (end) {
    *end = '\0';
  }
  printf("%s: %s\n", what, buf);
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s DIRECTORY\n", argv[0]);
    return 2;
  }
  char newroot[1024], newproc[1100];
  snprintf(newroot, sizeof newroot, "%s/newroot", argv[1]);
  snprintf(newproc, sizeof newproc, "%s/proc", newroot);
  if ((mkdir(argv[1], 0755) != 0 && errno != EEXIST) || (mkdir(newroot, 0755) != 0 && errno != EEXIST) ||
      (mkdir(newproc, 0755) != 0 && errno != EEXIST)) {
    perror("mkdir");
    return 1;
  }
  int old_proc = open("/proc", O_PATH | O_DIRECTORY | O_CLOEXEC);
  if (old_proc < 0) {
    perror("open /proc");
    return 1;
  }
  // crun's order: a new procfs in the new root, while the run's /proc still
  // shows (mount_too_revealing), then its pivot (libcrun/linux.c do_pivot):
  // the old root, the run's /proc with it, leaves the namespace's table.
  if (unshare(CLONE_NEWNS) != 0 || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0 ||
      mount(newroot, newroot, NULL, MS_BIND | MS_REC, NULL) != 0 ||
      mount("proc", newproc, "proc", 0, NULL) != 0) {
    perror("private mount namespace");
    return 1;
  }
  int old_root = open("/", O_DIRECTORY | O_PATH | O_CLOEXEC);
  int new_root = open(newroot, O_DIRECTORY | O_RDONLY | O_CLOEXEC);
  if (old_root < 0 || new_root < 0 || fchdir(new_root) != 0 ||
      syscall(SYS_pivot_root, ".", ".") != 0 || fchdir(old_root) != 0 ||
      mount("", ".", "", MS_SLAVE | MS_REC, "") != 0 || umount2(".", MNT_DETACH) != 0 ||
      chdir("/") != 0) {
    perror("pivot");
    return 1;
  }
  int through_old = openat(old_proc, "self/status", O_RDONLY | O_CLOEXEC);
  int through_new = open("/proc/self/status", O_RDONLY | O_CLOEXEC);
  if (through_old < 0 || through_new < 0) {
    perror("open self/status");
    return 1;
  }
  struct stat old_stat, new_stat;
  if (fstat(through_old, &old_stat) != 0 || fstat(through_new, &new_stat) != 0) {
    perror("fstat");
    return 1;
  }
  first_line(through_old, "through the old /proc");
  first_line(through_new, "through the new /proc");
  printf("one file: %s\n",
         old_stat.st_dev == new_stat.st_dev && old_stat.st_ino == new_stat.st_ino ? "yes" : "no");
  return 0;
}
