/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// setns(pidfd, flags) (setns and validate_nsset, kernel/nsproxy.c): one call
// joins several of a process's namespaces. A child made with new PID, UTS,
// IPC, mount, network and cgroup namespaces names its host "pidfd-target"
// and waits; the parent opens a pidfd for it. Flags 0 and a bit that names
// no namespace are EINVAL. Then the parent joins all six at once: it sees
// the child's host name, each namespace link matches the child's (the PID
// one for its children), and a process it forks is pid 2 in the child's PID
// namespace. Needs CAP_SYS_ADMIN in its user namespace and a PID namespace
// of its own, as Hermit's container has (natively: unshare -Urpf
// --mount-proc).
#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

static const char* outcome(long result) {
  return result == 0 ? "0" : strerrorname_np(errno);
}

static const char* same(const char* a, const char* b) {
  char x[128], y[128];
  ssize_t n = readlink(a, x, sizeof x - 1), m = readlink(b, y, sizeof y - 1);
  if (n <= 0 || m <= 0) {
    return "unreadable";
  }
  x[n] = y[m] = '\0';
  return strcmp(x, y) == 0 ? "same" : "different";
}

int main(void) {
  const unsigned long kinds = CLONE_NEWPID | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWNS |
                              CLONE_NEWNET | CLONE_NEWCGROUP;
  int ready[2], release[2];
  if (pipe(ready) != 0 || pipe(release) != 0) {
    perror("pipe");
    return 1;
  }
  pid_t target = (pid_t)syscall(SYS_clone, kinds | SIGCHLD, 0, 0, 0, 0);
  if (target < 0) {
    perror("clone");
    return 1;
  }
  if (target == 0) {
    char byte = 'r';
    if (sethostname("pidfd-target", 12) != 0 || write(ready[1], &byte, 1) != 1 ||
        read(release[0], &byte, 1) != 1) {
      _exit(3);
    }
    _exit(0);
  }
  char byte;
  if (read(ready[0], &byte, 1) != 1) {
    return 1;
  }
  int pidfd = (int)syscall(SYS_pidfd_open, target, 0);
  if (pidfd < 0) {
    perror("pidfd_open");
    return 1;
  }
  printf("setns(pidfd, 0): %s\n", outcome(syscall(SYS_setns, pidfd, 0)));
  printf("setns(pidfd, CLONE_VM): %s\n", outcome(syscall(SYS_setns, pidfd, CLONE_VM)));
  printf("setns(pidfd, pid|uts|ipc|mnt|net|cgroup): %s\n",
         outcome(syscall(SYS_setns, pidfd, kinds)));
  struct utsname name;
  uname(&name);
  printf("host name: %s\n", name.nodename);
  const char* links[] = {"uts", "ipc", "mnt", "net", "cgroup"};
  for (size_t i = 0; i < sizeof links / sizeof links[0]; i++) {
    char mine[64], theirs[64];
    snprintf(mine, sizeof mine, "/proc/self/ns/%s", links[i]);
    snprintf(theirs, sizeof theirs, "/proc/%d/ns/%s", target, links[i]);
    printf("%s: %s\n", links[i], same(mine, theirs));
  }
  char theirs[64];
  snprintf(theirs, sizeof theirs, "/proc/%d/ns/pid", target);
  printf("pid_for_children: %s\n", same("/proc/self/ns/pid_for_children", theirs));
  fflush(stdout);
  pid_t member = fork();
  if (member == 0) {
    _exit(getpid() == 2 && getppid() == 0 ? 0 : 4);
  }
  int status = 0;
  waitpid(member, &status, 0);
  printf("forked process is pid 2 with no parent in it: %s\n",
         WIFEXITED(status) && WEXITSTATUS(status) == 0 ? "yes" : "no");
  if (write(release[1], &byte, 1) != 1) {
    return 1;
  }
  waitpid(target, &status, 0);
  printf("target exited %d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  return 0;
}
