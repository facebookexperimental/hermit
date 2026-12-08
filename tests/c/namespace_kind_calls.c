/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// One namespace-making call, named by its kind: unshare(2), clone(2) or
// clone3(2) with that one CLONE_NEW* flag, and what the call returned. A
// clone's child exits at once and is waited for.
//
// Usage: namespace_kind_calls unshare|clone|clone3 KIND
//   KIND is user, mnt, time, pid, uts, ipc, net or cgroup (time only with
//   unshare or clone3: clone's low byte is the exit signal). Prints
//   "CALL KIND: ok" or "CALL KIND: <strerror>".
#define _GNU_SOURCE
#include <errno.h>
#include <linux/sched.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef CLONE_NEWTIME
#define CLONE_NEWTIME 0x00000080
#endif

static const struct {
  const char* name;
  unsigned long flag;
} KINDS[] = {
    {"user", CLONE_NEWUSER},  {"mnt", CLONE_NEWNS},   {"time", CLONE_NEWTIME},
    {"pid", CLONE_NEWPID},    {"uts", CLONE_NEWUTS},  {"ipc", CLONE_NEWIPC},
    {"net", CLONE_NEWNET},    {"cgroup", CLONE_NEWCGROUP},
};

static int usage(const char* self) {
  fprintf(stderr, "usage: %s unshare|clone|clone3 KIND\n", self);
  return 2;
}

int main(int argc, char** argv) {
  if (argc != 3) {
    return usage(argv[0]);
  }
  const char* call = argv[1];
  const char* kind = argv[2];
  unsigned long flag = 0;
  for (size_t i = 0; i < sizeof KINDS / sizeof KINDS[0]; i++) {
    if (strcmp(kind, KINDS[i].name) == 0) {
      flag = KINDS[i].flag;
    }
  }
  if (flag == 0) {
    return usage(argv[0]);
  }
  long result;
  if (strcmp(call, "unshare") == 0) {
    result = unshare((int)flag);
  } else if (strcmp(call, "clone") == 0 && flag != CLONE_NEWTIME) {
    result = syscall(SYS_clone, flag | SIGCHLD, 0, 0, 0, 0);
  } else if (strcmp(call, "clone3") == 0) {
    struct clone_args args;
    memset(&args, 0, sizeof args);
    args.flags = flag;
    args.exit_signal = SIGCHLD;
    result = syscall(SYS_clone3, &args, sizeof args);
  } else {
    return usage(argv[0]);
  }
  if (result < 0) {
    printf("%s %s: %s\n", call, kind, strerror(errno));
    return 0;
  }
  if (result == 0 && strcmp(call, "unshare") != 0) {
    _exit(0);
  }
  if (result > 0) {
    waitpid((pid_t)result, NULL, 0);
  }
  printf("%s %s: ok\n", call, kind);
  return 0;
}
