/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * clone(CLONE_NEWPID): the child is the init of a new PID namespace. It
 * prints its own pid and tid there (1), its parent's (0: the parent is in
 * an ancestor namespace), then forks a child of its own, which prints its
 * pid there (2) and its parent's (1), and which the init waits for, seeing
 * pid 2. The parent prints the pid clone returned and the pid wait4 returns
 * for the init, both in the parent's namespace, and whether they agree.
 * With the argument "unshare" the init is made by unshare(CLONE_NEWPID)
 * and a plain fork instead, and the parent prints the pid fork returned.
 */
#define _GNU_SOURCE
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static char stack[1 << 16];

static int init_main(void *arg) {
  (void)arg;
  printf("init: getpid=%ld gettid=%ld getppid=%ld\n", (long)getpid(),
         (long)syscall(SYS_gettid), (long)getppid());
  fflush(stdout);
  pid_t child = fork();
  if (child < 0) {
    perror("fork");
    return 2;
  }
  if (child == 0) {
    printf("grandchild: getpid=%ld getppid=%ld\n", (long)getpid(),
           (long)getppid());
    fflush(stdout);
    _exit(0);
  }
  int status = 0;
  pid_t waited = waitpid(child, &status, 0);
  printf("init: fork=%ld waited=%ld status=%d\n", (long)child, (long)waited,
         WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  fflush(stdout);
  return 0;
}

int main(int argc, char **argv) {
  /* With "unshare", the same init is made by unshare(CLONE_NEWPID) and a
   * plain fork, whose child is the new namespace's first task. */
  int unshared = argc > 1 && strcmp(argv[1], "unshare") == 0;
  pid_t init;
  if (unshared) {
    if (unshare(CLONE_NEWPID) != 0) {
      perror("unshare(CLONE_NEWPID)");
      return 1;
    }
    fflush(stdout);
    init = fork();
    if (init == 0)
      _exit(init_main(NULL));
  } else {
    init = clone(init_main, stack + sizeof(stack), CLONE_NEWPID | SIGCHLD,
                 NULL);
  }
  if (init < 0) {
    perror(unshared ? "fork" : "clone(CLONE_NEWPID)");
    return 1;
  }
  int status = 0;
  pid_t waited = waitpid(init, &status, 0);
  printf("parent: getpid=%ld %s=%ld waited=%ld same=%d status=%d\n",
         (long)getpid(), unshared ? "fork" : "clone", (long)init,
         (long)waited, init == waited,
         WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  return 0;
}
