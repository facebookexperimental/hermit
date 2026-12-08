/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// Each credential setter, by raw system call, with ids a user namespace that
// maps only 0 (Hermit's container, `unshare -Ur`) does not map, and with 0:
// what each returned, then the caller's ids, which none of them changed.
// Linux refuses an unmapped id with EINVAL before any permission check, -1
// included for setuid and setgid (kernel/sys.c); setfsuid and setfsgid return
// the old fs-id; setgroups is EPERM where the namespace denies it, before its
// groups are checked (kernel/groups.c).
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

static void show(const char* call, long result) {
  if (result < 0) {
    printf("%s: %s\n", call, strerrorname_np(errno));
  } else {
    printf("%s: %ld\n", call, result);
  }
}

int main(void) {
  const long minus_one = (unsigned)-1;
  unsigned group = 0;
  show("setuid(99)", syscall(SYS_setuid, 99));
  show("setuid(-1)", syscall(SYS_setuid, minus_one));
  show("setuid(0)", syscall(SYS_setuid, 0));
  show("setgid(99)", syscall(SYS_setgid, 99));
  show("setgid(0)", syscall(SYS_setgid, 0));
  show("setreuid(-1, 99)", syscall(SYS_setreuid, minus_one, 99));
  show("setreuid(-1, -1)", syscall(SYS_setreuid, minus_one, minus_one));
  show("setregid(99, -1)", syscall(SYS_setregid, 99, minus_one));
  show("setresuid(-1, -1, 99)", syscall(SYS_setresuid, minus_one, minus_one, 99));
  show("setresuid(0, 0, 0)", syscall(SYS_setresuid, 0, 0, 0));
  show("setresgid(-1, 99, -1)", syscall(SYS_setresgid, minus_one, 99, minus_one));
  show("setfsuid(99)", syscall(SYS_setfsuid, 99));
  show("setfsgid(99)", syscall(SYS_setfsgid, 99));
  show("setgroups(1, [0])", syscall(SYS_setgroups, 1, &group));
  group = 99;
  show("setgroups(1, [99])", syscall(SYS_setgroups, 1, &group));
  show("setgroups(0, NULL)", syscall(SYS_setgroups, 0, NULL));
  unsigned r, e, s, gr, ge, gs;
  if (syscall(SYS_getresuid, &r, &e, &s) != 0 || syscall(SYS_getresgid, &gr, &ge, &gs) != 0) {
    perror("getres[ug]id");
    return 1;
  }
  printf(
      "ids: uid %u %u %u gid %u %u %u fsuid %ld fsgid %ld\n",
      r,
      e,
      s,
      gr,
      ge,
      gs,
      syscall(SYS_setfsuid, minus_one),
      syscall(SYS_setfsgid, minus_one));
  return 0;
}
