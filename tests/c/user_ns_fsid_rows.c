/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// user_ns_fsid_rows.c: in a user namespace the guest makes and maps (uid 7,
// gid 8, as rr's unshare test maps them), setfsuid and setfsgid return the
// previous filesystem id, Linux's answer there. No privilege is needed.
#define _GNU_SOURCE
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

static void must(int ok, const char* what) {
  if (!ok) {
    perror(what);
    exit(1);
  }
}

static void write_file(const char* path, const char* text) {
  int fd = open(path, O_WRONLY);
  must(fd >= 0, path);
  must(write(fd, text, strlen(text)) == (ssize_t)strlen(text), path);
  must(close(fd) == 0, path);
}

int main(void) {
  char map[64];
  uid_t uid = getuid();
  gid_t gid = getgid();
  must(unshare(CLONE_NEWUSER) == 0, "unshare");
  snprintf(map, sizeof map, "7 %d 1\n", (int)uid);
  write_file("/proc/self/uid_map", map);
  write_file("/proc/self/setgroups", "deny");
  snprintf(map, sizeof map, "8 %d 1\n", (int)gid);
  write_file("/proc/self/gid_map", map);
  printf("getuid: %ld, getgid: %ld\n", syscall(SYS_getuid), syscall(SYS_getgid));
  printf("setfsuid(7): %ld\n", syscall(SYS_setfsuid, 7));
  printf("setfsgid(8): %ld\n", syscall(SYS_setfsgid, 8));
  printf("setfsuid(-1): %ld\n", syscall(SYS_setfsuid, -1));
  printf("done\n");
  return 0;
}
