/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// setns(fd, CLONE_NEWPID) through a PID namespace's nsfs file
// (pidns_install, kernel/pid_namespace.c): it changes only the namespace the
// caller's children are made in. A child made with CLONE_NEWPID is the init
// (pid 1) of namespace P and waits; the parent enters P for its children,
// keeps its own pid, and forks a process that is pid 2 in P, whose parent is
// outside P (getppid 0). That process cannot enter the parent's namespace,
// an ancestor of its own (EINVAL), nor give the descriptor another kind
// (EINVAL). The parent then enters its own namespace again, and its next
// child is in it. Needs CAP_SYS_ADMIN in its user namespace (run it in one
// of its own natively, with a PID namespace of its own as Hermit's
// container has: unshare -Urpf --mount-proc).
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

static void link_of(const char* path, char* out, size_t size) {
  ssize_t n = readlink(path, out, size - 1);
  out[n < 0 ? 0 : n] = '\0';
}

static const char* same(const char* a, const char* b) {
  char x[128], y[128];
  link_of(a, x, sizeof x);
  link_of(b, y, sizeof y);
  return x[0] != '\0' && strcmp(x, y) == 0 ? "same" : "different";
}

static const char* outcome(long result) {
  return result == 0 ? "0" : strerrorname_np(errno);
}

int main(void) {
  int ready[2], release[2];
  if (pipe(ready) != 0 || pipe(release) != 0) {
    perror("pipe");
    return 1;
  }
  pid_t init = (pid_t)syscall(SYS_clone, CLONE_NEWPID | SIGCHLD, 0, 0, 0, 0);
  if (init < 0) {
    perror("clone(CLONE_NEWPID)");
    return 1;
  }
  if (init == 0) {
    char byte = 'r';
    if (write(ready[1], &byte, 1) != 1 || read(release[0], &byte, 1) != 1) {
      _exit(3);
    }
    _exit(getpid() == 1 ? 0 : 4);
  }
  char byte;
  if (read(ready[0], &byte, 1) != 1) {
    return 1;
  }
  char init_ns[64];
  snprintf(init_ns, sizeof init_ns, "/proc/%d/ns/pid", init);
  int target = open(init_ns, O_RDONLY | O_CLOEXEC);
  int own = open("/proc/self/ns/pid", O_RDONLY);
  if (target < 0 || own < 0) {
    perror("open ns/pid");
    return 1;
  }
  pid_t self = getpid();
  printf("setns(P, CLONE_NEWPID): %s\n", outcome(syscall(SYS_setns, target, CLONE_NEWPID)));
  printf("own pid kept: %s\n", getpid() == self ? "yes" : "no");
  printf("pid_for_children is P: %s\n", same("/proc/self/ns/pid_for_children", init_ns));
  printf("own pid namespace kept: %s\n",
         strcmp(same("/proc/self/ns/pid", init_ns), "different") == 0 ? "yes" : "no");
  fflush(stdout);
  int report[2];
  if (pipe(report) != 0) {
    return 1;
  }
  pid_t member = fork();
  if (member == 0) {
    char line[256];
    int n = snprintf(line, sizeof line,
                     "child in P: pid %d, ppid %d, setns(parent's, CLONE_NEWPID): %s, "
                     "setns(P, CLONE_NEWNET): %s\n",
                     getpid(), getppid(), outcome(syscall(SYS_setns, own, CLONE_NEWPID)),
                     outcome(syscall(SYS_setns, target, CLONE_NEWNET)));
    _exit(write(report[1], line, n) == n ? 0 : 5);
  }
  close(report[1]);
  char line[256];
  ssize_t n = read(report[0], line, sizeof line - 1);
  line[n < 0 ? 0 : n] = '\0';
  int status = 0;
  waitpid(member, &status, 0);
  printf("%s", line);
  printf("setns(own, CLONE_NEWPID): %s\n", outcome(syscall(SYS_setns, own, CLONE_NEWPID)));
  printf("pid_for_children is its own again: %s\n",
         same("/proc/self/ns/pid_for_children", "/proc/self/ns/pid"));
  fflush(stdout);
  pid_t outside = fork();
  if (outside == 0) {
    _exit(getppid() == self ? 0 : 6);
  }
  waitpid(outside, &status, 0);
  printf("next child sees its parent: %s\n",
         WIFEXITED(status) && WEXITSTATUS(status) == 0 ? "yes" : "no");
  if (write(release[1], &byte, 1) != 1) {
    return 1;
  }
  waitpid(init, &status, 0);
  printf("init exited %d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  return 0;
}
