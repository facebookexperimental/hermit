/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * The namespaces crun's container init is cloned with:
 * clone(CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWPID | SIGCHLD). The child
 * prints its pid (1) and whether each of its UTS, IPC and PID namespace
 * links differs from the parent's, sets its host name and reads it back;
 * the parent, after waiting, reads its own host name, which the child's
 * change does not reach, and the pid clone and wait4 returned.
 */
#define _GNU_SOURCE
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

static char stack[1 << 16];
static char parent_links[3][256];
static const char *kinds[3] = {"uts", "ipc", "pid"};

static void read_link(const char *kind, char *out, size_t size) {
  char path[64];
  snprintf(path, sizeof(path), "/proc/self/ns/%s", kind);
  ssize_t n = readlink(path, out, size - 1);
  out[n < 0 ? 0 : n] = '\0';
}

static int child_main(void *arg) {
  (void)arg;
  printf("child: getpid=%ld\n", (long)getpid());
  for (int i = 0; i < 3; i++) {
    char link[256];
    read_link(kinds[i], link, sizeof(link));
    printf("child: %s %s\n", kinds[i],
           strcmp(link, parent_links[i]) == 0 ? "same" : "new");
  }
  if (sethostname("inner", 5) != 0) {
    perror("sethostname");
    return 2;
  }
  struct utsname name;
  uname(&name);
  printf("child: nodename=%s\n", name.nodename);
  fflush(stdout);
  return 0;
}

int main(void) {
  for (int i = 0; i < 3; i++) {
    read_link(kinds[i], parent_links[i], sizeof(parent_links[i]));
  }
  struct utsname before;
  uname(&before);
  pid_t child = clone(child_main, stack + sizeof(stack),
                      CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWPID | SIGCHLD,
                      NULL);
  if (child < 0) {
    perror("clone");
    return 1;
  }
  int status = 0;
  pid_t waited = waitpid(child, &status, 0);
  struct utsname after;
  uname(&after);
  printf("parent: clone=%ld waited=%ld status=%d nodename %s\n", (long)child,
         (long)waited, WIFEXITED(status) ? WEXITSTATUS(status) : -1,
         strcmp(before.nodename, after.nodename) == 0 ? "unchanged" : "changed");
  return 0;
}
