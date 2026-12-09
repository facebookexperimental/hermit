/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * kcmp(pid1, pid2, KCMP_FILE, fd1, fd2) between a process and its child:
 * 0 for one open file description, and otherwise 1 or 2, an order of the
 * two descriptions that is consistent across calls (kernel/kcmp.c). The
 * order's value is arbitrary on Linux (a cookie drawn at boot), so only its
 * consistency is printed. One line per check, then "done":
 *
 *   dup: 0                   a descriptor and its dup, in the caller
 *   inherited: 0             the parent's descriptor and the child's copy
 *   pidfd_getfd: 0           the child's descriptor and the parent's copy of
 *                            it through pidfd_getfd (as LTP pidfd_getfd01)
 *   separate: consistent     two opens of one file, each way round, from the
 *                            parent's and from the child's table
 *   three: consistent        three descriptions in two tables: a total order
 *   EBADF / ESRCH            a number no table holds; a pid no task has
 *
 * With a second argument, "nested": the first child of an unshare(CLONE_NEWPID)
 * compares two opens of the file, as its namespace's pid 1, and prints
 * "nested: consistent" (or why it could not unshare).
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define KCMP_FILE 0

static long kcmp_file(pid_t a, pid_t b, int fa, int fb) {
  return syscall(SYS_kcmp, a, b, KCMP_FILE, (unsigned long)fa, (unsigned long)fb);
}

static const char* err(long result) {
  if (result >= 0) return "no error";
  return errno == EBADF ? "EBADF" : errno == ESRCH ? "ESRCH" : strerror(errno);
}

/* Whether the order a < b, read as kcmp's 1, agrees with b > a. */
static int antisymmetric(pid_t pa, int a, pid_t pb, int b) {
  long ab = kcmp_file(pa, pb, a, b), ba = kcmp_file(pb, pa, b, a);
  return (ab == 1 && ba == 2) || (ab == 2 && ba == 1);
}

int main(int argc, char** argv) {
  if (argc != 2 && !(argc == 3 && !strcmp(argv[2], "nested"))) {
    fprintf(stderr, "usage: %s DIRECTORY [nested]\n", argv[0]);
    return 2;
  }
  char path[4096];
  snprintf(path, sizeof path, "%s/kcmp-file", argv[1]);
  if (argc == 3) {
    int made = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (made < 0 || unshare(CLONE_NEWPID)) {
      printf("nested: unshare %s\n", strerror(errno));
      return 0;
    }
    pid_t first = fork();
    if (first == 0) {
      int a = open(path, O_RDONLY), b = open(path, O_RDONLY);
      printf("nested: %s\n",
             antisymmetric(getpid(), a, getpid(), b) ? "consistent" : "inconsistent");
      fflush(stdout);
      _exit(0);
    }
    waitpid(first, NULL, 0);
    return 0;
  }
  int shared = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
  int ready[2], go[2];
  if (shared < 0 || pipe(ready) || pipe(go)) {
    perror("setup");
    return 2;
  }
  pid_t self = getpid();
  int copy = dup(shared);
  printf("dup: %ld\n", kcmp_file(self, self, shared, copy));
  pid_t child = fork();
  if (child == 0) {
    /* Its own open of the same file: a separate description. */
    int own = open(path, O_RDONLY);
    if (write(ready[1], &own, sizeof own) != (ssize_t)sizeof own) _exit(3);
    char byte;
    if (read(go[0], &byte, 1) != 1) _exit(4);
    _exit(0);
  }
  int childs_own;
  if (read(ready[0], &childs_own, sizeof childs_own) != (ssize_t)sizeof childs_own) {
    perror("ready");
    return 2;
  }
  printf("inherited: %ld\n", kcmp_file(self, child, shared, shared));
  int pidfd = syscall(SYS_pidfd_open, child, 0);
  int fetched = pidfd < 0 ? -1 : syscall(SYS_pidfd_getfd, pidfd, childs_own, 0);
  if (fetched < 0) {
    perror("pidfd_getfd");
    return 2;
  }
  printf("pidfd_getfd: %ld\n", kcmp_file(self, child, fetched, childs_own));
  int second = open(path, O_RDONLY);
  printf("separate: %s\n",
         antisymmetric(self, shared, self, second) && antisymmetric(self, shared, child, childs_own)
             ? "consistent"
             : "inconsistent");
  /* shared, second and the child's own: three descriptions, named in two
     tables; their pairwise orders must form a total order. */
  long ab = kcmp_file(self, self, shared, second);
  long bc = kcmp_file(self, child, second, childs_own);
  long ac = kcmp_file(self, child, shared, childs_own);
  int lt_ab = ab == 1, lt_bc = bc == 1, lt_ac = ac == 1;
  int cyclic = (lt_ab && lt_bc && !lt_ac) || (!lt_ab && !lt_bc && lt_ac);
  printf("three: %s\n", ab > 0 && bc > 0 && ac > 0 && !cyclic ? "consistent" : "inconsistent");
  printf("%s\n", err(kcmp_file(self, child, 999, childs_own)));
  printf("%s\n", err(kcmp_file(self, 0x7fffffff, shared, shared)));
  if (write(go[1], "g", 1) != 1) return 2;
  waitpid(child, NULL, 0);
  printf("done\n");
  return 0;
}
