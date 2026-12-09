/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// Device identity across mounts of a keyed filesystem type, sysfs, in a
// network namespace of the program's own.
//
// Usage: superblock_device_identity keyed|reuse DIRECTORY
//   keyed: mounts a tmpfs on DIRECTORY and stats its root, unmounts it,
//     enters a network namespace of its own, mounts that namespace's sysfs on
//     DIRECTORY (a new superblock) and stats its root. Both roots are inode
//     1, and Linux usually hands the sysfs the tmpfs's freed anonymous device
//     (the lowest free one, host-wide), so whether the two share an identity
//     depends on what else the host mounted meanwhile. Prints whether they
//     do.
//   reuse: in a network namespace of its own, mounts its sysfs on
//     DIRECTORY/a, keeps a descriptor to a/kernel and stats it, then mounts
//     the same namespace's sysfs on DIRECTORY/b, which reuses the superblock
//     (get_tree_keyed), and stats b/kernel and fstats the descriptor. Linux
//     keeps the directory's identity: st_dev, st_ino and st_mtime are the
//     same three times.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

static int same(const struct stat* a, const struct stat* b) {
  return a->st_dev == b->st_dev && a->st_ino == b->st_ino && a->st_mtim.tv_sec == b->st_mtim.tv_sec &&
         a->st_mtim.tv_nsec == b->st_mtim.tv_nsec;
}

static int reuse_case(const char* dir) {
  char a[4096], b[4096], kernel_a[4200], kernel_b[4200];
  snprintf(a, sizeof a, "%s/a", dir);
  snprintf(b, sizeof b, "%s/b", dir);
  snprintf(kernel_a, sizeof kernel_a, "%s/kernel", a);
  snprintf(kernel_b, sizeof kernel_b, "%s/kernel", b);
  struct stat first, through_second, through_fd;
  if (unshare(CLONE_NEWNS | CLONE_NEWNET) != 0 || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0 ||
      mount("none", dir, "tmpfs", 0, NULL) != 0 || mkdir(a, 0755) != 0 || mkdir(b, 0755) != 0 ||
      mount("sysfs", a, "sysfs", 0, NULL) != 0) {
    perror("first sysfs");
    return 1;
  }
  int fd = open(kernel_a, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
  if (fd < 0 || stat(kernel_a, &first) != 0 || mount("sysfs", b, "sysfs", 0, NULL) != 0 ||
      stat(kernel_b, &through_second) != 0 || fstat(fd, &through_fd) != 0) {
    perror("second sysfs");
    return 1;
  }
  printf("through the second mount: %s\n", same(&first, &through_second) ? "same identity" : "changed");
  printf("through the kept descriptor: %s\n", same(&first, &through_fd) ? "same identity" : "changed");
  return 0;
}

static int keyed_case(const char* dir) {
  struct stat tmpfs_root, sysfs_root;
  if (unshare(CLONE_NEWNS) != 0 || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0 ||
      mount("none", dir, "tmpfs", 0, NULL) != 0 || stat(dir, &tmpfs_root) != 0 ||
      umount(dir) != 0) {
    perror("tmpfs");
    return 1;
  }
  if (unshare(CLONE_NEWNET) != 0 || mount("sysfs", dir, "sysfs", 0, NULL) != 0 ||
      stat(dir, &sysfs_root) != 0) {
    perror("sysfs");
    return 1;
  }
  printf("sysfs root has the gone tmpfs root's identity: %s\n",
         tmpfs_root.st_dev == sysfs_root.st_dev && tmpfs_root.st_ino == sysfs_root.st_ino ? "yes" : "no");
  return 0;
}

int main(int argc, char** argv) {
  if (argc != 3) {
    fprintf(stderr, "usage: %s keyed|reuse DIRECTORY\n", argv[0]);
    return 2;
  }
  if (mkdir(argv[2], 0755) != 0 && errno != EEXIST) {
    perror("mkdir");
    return 1;
  }
  if (!strcmp(argv[1], "reuse")) {
    return reuse_case(argv[2]);
  }
  if (!strcmp(argv[1], "keyed")) {
    return keyed_case(argv[2]);
  }
  fprintf(stderr, "unknown mode %s\n", argv[1]);
  return 2;
}
