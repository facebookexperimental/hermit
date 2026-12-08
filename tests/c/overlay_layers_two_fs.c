/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// An overlay whose lower layer and upper layer are two file systems, with
// xino off: overlayfs shows the lower layer's files on an anonymous device of
// their own (ovl_map_dev_ino, fs/overlayfs/inode.c), neither the overlay's
// nor the lower file system's, allocated at the mount and freed at unmount.
//
// Usage: overlay_layers_two_fs DIRECTORY
//   In a mount namespace of its own: mounts one tmpfs for the lower layer and
//   one for the upper and work directories below DIRECTORY, a file in the
//   lower, and the overlay; prints whether the mount succeeded and whether
//   the file, seen through the overlay, is on the overlay's device.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

static int dir(const char* base, const char* name, char* out, size_t size) {
  snprintf(out, size, "%s/%s", base, name);
  return mkdir(out, 0755) == 0 || errno == EEXIST ? 0 : -1;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s DIRECTORY\n", argv[0]);
    return 2;
  }
  const char* base = argv[1];
  char lower[1024], upper[1024], merged[1024], up[1024], work[1024], file[2048];
  if (unshare(CLONE_NEWNS) != 0 || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) {
    perror("private mount namespace");
    return 1;
  }
  if ((mkdir(base, 0755) != 0 && errno != EEXIST) || dir(base, "lower", lower, sizeof lower) ||
      dir(base, "upper", upper, sizeof upper) || dir(base, "merged", merged, sizeof merged)) {
    perror("mkdir");
    return 1;
  }
  if (mount("lower", lower, "tmpfs", 0, NULL) != 0 ||
      mount("upper", upper, "tmpfs", 0, NULL) != 0 || dir(upper, "u", up, sizeof up) ||
      dir(upper, "w", work, sizeof work)) {
    perror("layers");
    return 1;
  }
  snprintf(file, sizeof file, "%s/f", lower);
  int fd = open(file, O_CREAT | O_WRONLY, 0644);
  if (fd < 0 || close(fd) != 0) {
    perror("lower file");
    return 1;
  }
  char data[16384];
  snprintf(data, sizeof data, "lowerdir=%s,upperdir=%s,workdir=%s,xino=off", lower, up, work);
  if (mount("overlay", merged, "overlay", 0, data) != 0) {
    printf("overlay: %s\n", strerrorname_np(errno));
    return 0;
  }
  printf("overlay: 0\n");
  struct stat overlay_root, through;
  snprintf(file, sizeof file, "%s/f", merged);
  if (stat(merged, &overlay_root) != 0 || stat(file, &through) != 0) {
    perror("stat through the overlay");
    return 1;
  }
  printf("lower file on the overlay's device: %s\n",
         through.st_dev == overlay_root.st_dev ? "yes" : "no");
  return 0;
}
