/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// setns_refusal_rows.c: setns(2) calls, one per row, for a run with
// --allow-unsupported-syscalls, where each refusal is logged by name and the
// guest receives EPERM: setns into a user, PID, mount or time namespace
// through the nsfs file of its namespace link, through a pidfd, and through
// an nsfs file Detcore did not see opened by a namespace link (reopened
// through /proc/self/fd, or opened through a symlink to the link), which it
// cannot name. Also the rows Linux answers before any refusal: EBADF for an
// O_PATH namespace descriptor. Natively these calls succeed or fail as Linux
// decides; under Hermit the user, PID, time and pidfd rows (each into the
// caller's own namespace) are Linux's answers and the others named refusals,
// which this guest prints as each call's answer.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef CLONE_NEWTIME
#define CLONE_NEWTIME 0x00000080
#endif

static const char* answer(int r) {
  static char buf[64];
  if (r == 0) {
    return "0";
  }
  snprintf(buf, sizeof buf, "-1 %s", strerror(errno));
  return buf;
}

static int open_ns(const char* name, int flags) {
  char path[64];
  snprintf(path, sizeof path, "/proc/self/ns/%s", name);
  int fd = open(path, flags | O_CLOEXEC);
  if (fd < 0) {
    perror(path);
    exit(1);
  }
  return fd;
}

int main(void) {
  setvbuf(stdout, NULL, _IOLBF, 0);
  const struct {
    const char* name;
    int type;
  } kinds[] = {
      {"user", CLONE_NEWUSER},
      {"pid", CLONE_NEWPID},
      {"mnt", CLONE_NEWNS},
      {"time", CLONE_NEWTIME},
  };
  for (size_t i = 0; i < sizeof kinds / sizeof kinds[0]; i++) {
    int fd = open_ns(kinds[i].name, O_RDONLY);
    printf("setns(%s, its type): %s\n", kinds[i].name, answer(setns(fd, kinds[i].type)));
    close(fd);
  }
  int pidfd = (int)syscall(SYS_pidfd_open, getpid(), 0);
  printf("pidfd_open: %s\n", pidfd >= 0 ? "ok" : strerror(errno));
  if (pidfd >= 0) {
    printf("setns(pidfd, CLONE_NEWUTS): %s\n", answer(setns(pidfd, CLONE_NEWUTS)));
  }
  int path_fd = open_ns("uts", O_PATH);
  printf("setns(O_PATH uts, CLONE_NEWUTS): %s\n", answer(setns(path_fd, CLONE_NEWUTS)));
  int uts = open_ns("uts", O_RDONLY);
  char path[64];
  snprintf(path, sizeof path, "/proc/self/fd/%d", uts);
  int reopened = open(path, O_RDONLY | O_CLOEXEC);
  printf("reopen uts through /proc/self/fd: %s\n", reopened >= 0 ? "ok" : strerror(errno));
  printf(
      "setns(uts reopened through /proc/self/fd, CLONE_NEWUTS): %s\n",
      answer(setns(reopened, CLONE_NEWUTS)));
  char dir[] = "/tmp/setns-linkXXXXXX";
  if (mkdtemp(dir) == NULL) {
    perror("mkdtemp");
    exit(1);
  }
  char link[64];
  snprintf(link, sizeof link, "%s/uts", dir);
  if (symlink("/proc/self/ns/uts", link) != 0) {
    perror("symlink");
    exit(1);
  }
  int linked = open(link, O_RDONLY | O_CLOEXEC);
  printf("open uts through a symlink: %s\n", linked >= 0 ? "ok" : strerror(errno));
  printf(
      "setns(uts through a symlink, CLONE_NEWUTS): %s\n",
      answer(setns(linked, CLONE_NEWUTS)));
  unlink(link);
  rmdir(dir);
  printf("done\n");
  return 0;
}
