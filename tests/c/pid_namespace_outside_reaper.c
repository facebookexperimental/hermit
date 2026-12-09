/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A PID namespace's init dies while a member whose parent is outside the
// namespace is alive, as when `podman exec -d` left a process in a container
// whose init `podman rm -f` then kills. Linux kills the member
// (zap_pid_ns_processes, from the init's exit_notify) and completes the
// init's exit only once the member's parent, outside, has reaped it.
//
// The outer process P forks A; A unshares CLONE_NEWPID and forks the init I,
// which waits. P joins I's namespace with setns(/proc/<I>/ns/pid) and forks
// the member M, which waits too: M is in I's namespace, and its parent is P.
// P then sends I SIGKILL, reaps M (killed by the namespace's end), and waits
// for A, which reports how I ended once its exit completed.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static void report(const char* who, int status) {
  if (WIFSIGNALED(status)) {
    printf("%s killed by signal %d\n", who, WTERMSIG(status));
  } else {
    printf("%s exited %d\n", who, WEXITSTATUS(status));
  }
  fflush(stdout);
}

int main(void) {
  int ready[2];
  if (pipe(ready) != 0) {
    perror("pipe");
    return 1;
  }
  pid_t a = fork();
  if (a == 0) {
    if (unshare(CLONE_NEWPID) != 0) {
      perror("unshare");
      _exit(1);
    }
    pid_t init = fork();
    if (init == 0) {
      for (;;) {
        pause();
      }
    }
    // A's own view of the init's pid is the outer namespace's, as P's.
    if (write(ready[1], &init, sizeof init) != sizeof init) {
      _exit(1);
    }
    int status;
    if (waitpid(init, &status, 0) != init) {
      _exit(1);
    }
    report("init", status);
    _exit(0);
  }
  pid_t init;
  if (read(ready[0], &init, sizeof init) != sizeof init) {
    perror("read");
    return 1;
  }
  char path[64];
  snprintf(path, sizeof path, "/proc/%d/ns/pid", (int)init);
  int ns = open(path, O_RDONLY | O_CLOEXEC);
  if (ns < 0 || setns(ns, CLONE_NEWPID) != 0) {
    perror("setns");
    return 1;
  }
  pid_t member = fork();
  if (member == 0) {
    for (;;) {
      pause();
    }
  }
  printf("member forked into the namespace\n");
  fflush(stdout);
  if (kill(init, SIGKILL) != 0) {
    perror("kill");
    return 1;
  }
  int status;
  if (waitpid(member, &status, 0) != member) {
    perror("waitpid member");
    return 1;
  }
  report("member", status);
  if (waitpid(a, &status, 0) != a) {
    perror("waitpid a");
    return 1;
  }
  report("a", status);
  return 0;
}
