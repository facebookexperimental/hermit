/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A tmpfs mounted where another tmpfs was, once that one is unmounted, is a
// new file system whose root is a fresh directory. Linux gives the new
// superblock the anonymous device number the old one freed, and its root the
// same inode number (1), so the two roots share a host (st_dev, st_ino) pair;
// the new root still has none of the old root's metadata.
//
// Usage: tmpfs_remount_identity DIRECTORY
//   In a mount namespace of its own: mounts a tmpfs on DIRECTORY, makes a
//   directory in it (which moves the root's mtime), unmounts it, mounts a
//   second tmpfs there and compares the second root with the first. Sleeps
//   between the steps so that Linux's coarse file times tell them apart.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static void pause_briefly(void) {
  struct timespec delay = {0, 50 * 1000 * 1000};
  nanosleep(&delay, NULL);
}

static int same_time(const struct timespec* a, const struct timespec* b) {
  return a->tv_sec == b->tv_sec && a->tv_nsec == b->tv_nsec;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s DIRECTORY\n", argv[0]);
    return 2;
  }
  const char* dir = argv[1];
  char sub[4096];
  snprintf(sub, sizeof sub, "%s/d", dir);
  if (unshare(CLONE_NEWNS) != 0 || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) {
    perror("private mount namespace");
    return 1;
  }
  if (mkdir(dir, 0755) != 0 && errno != EEXIST) {
    perror("mkdir DIRECTORY");
    return 1;
  }
  struct stat before, after, second;
  if (mount("first", dir, "tmpfs", 0, "mode=755") != 0 || stat(dir, &before) != 0) {
    perror("first tmpfs");
    return 1;
  }
  pause_briefly();
  if (mkdir(sub, 0755) != 0 || stat(dir, &after) != 0) {
    perror("mkdir in the first tmpfs");
    return 1;
  }
  printf("first: mkdir moved the root's mtime: %s\n",
         same_time(&before.st_mtim, &after.st_mtim) ? "no" : "yes");
  if (umount(dir) != 0) {
    perror("umount");
    return 1;
  }
  pause_briefly();
  if (mount("second", dir, "tmpfs", 0, "mode=755") != 0 || stat(dir, &second) != 0) {
    perror("second tmpfs");
    return 1;
  }
  int entries = 0;
  DIR* listing = opendir(dir);
  for (struct dirent* entry; listing && (entry = readdir(listing));) {
    entries += strcmp(entry->d_name, ".") != 0 && strcmp(entry->d_name, "..") != 0;
  }
  if (listing) {
    closedir(listing);
  }
  printf("second: entries %d\n", entries);
  printf("second: root has the first root's mtime: %s\n",
         same_time(&second.st_mtim, &after.st_mtim) ? "yes" : "no");
  umount(dir);
  return 0;
}
