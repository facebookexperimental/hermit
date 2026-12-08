/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// The death of a PID namespace's init, and a SIGKILL Linux spares it.
// A child made with CLONE_NEWPID is the namespace's init; it forks two
// members that pause, then waits for a byte on a pipe.
//
// Usage: pid_namespace_init_kill MODE
//   outside  the parent, in the namespace above, sends SIGKILL to the init
//            (send_signal_locked forces it): the init dies of SIGKILL and its
//            exit takes the members with it (zap_pid_ns_processes);
//   inside   a member sends SIGKILL to the init, pid 1 to it: Linux discards
//            it (sig_task_ignored, SIGNAL_UNKILLABLE), kill returns 0 and the
//            init lives on; the parent then ends it from outside;
//   exits    the init exits on its own, its members still running: its exit
//            takes them with it.
// Prints what the parent observes: the init's wait status, and whether each
// member is gone afterwards.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static void must_read(int fd, void* buf, size_t len) {
  if (read(fd, buf, len) != (ssize_t)len) {
    _exit(20);
  }
}

static void must_write(int fd, const void* buf, size_t len) {
  if (write(fd, buf, len) != (ssize_t)len) {
    _exit(21);
  }
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s outside|inside|exits\n", argv[0]);
    return 2;
  }
  const char* mode = argv[1];
  int ready[2], go[2], report[2];
  if (pipe(ready) != 0 || pipe(go) != 0 || pipe(report) != 0) {
    perror("pipe");
    return 1;
  }
  pid_t init = (pid_t)syscall(SYS_clone, CLONE_NEWPID | SIGCHLD, 0, 0, 0, 0);
  if (init < 0) {
    perror("clone(CLONE_NEWPID)");
    return 1;
  }
  if (init == 0) {
    pid_t members[2];
    for (int i = 0; i < 2; i++) {
      members[i] = fork();
      if (members[i] == 0) {
        if (i == 1 && strcmp(mode, "inside") == 0) {
          char byte;
          must_read(go[0], &byte, 1);
          int result = kill(1, SIGKILL);
          int answer[2] = {result, result == 0 ? 0 : errno};
          must_write(report[1], answer, sizeof answer);
        }
        for (;;) {
          pause();
        }
      }
    }
    char byte = 'r';
    must_write(ready[1], &byte, 1);
    if (strcmp(mode, "exits") == 0) {
      must_read(go[0], &byte, 1);
      _exit(7);
    }
    for (;;) {
      pause();
    }
  }
  char byte;
  if (read(ready[0], &byte, 1) != 1) {
    return 1;
  }
  // The members, by the pids this namespace gives them: the processes whose
  // parent is the init.
  pid_t members[2] = {0, 0};
  int found = 0;
  DIR* proc = opendir("/proc");
  for (struct dirent* entry; proc && (entry = readdir(proc)) && found < 2;) {
    char path[300], line[512];
    pid_t pid = atoi(entry->d_name);
    if (pid <= 0) {
      continue;
    }
    snprintf(path, sizeof path, "/proc/%d/stat", pid);
    FILE* stat = fopen(path, "r");
    if (!stat) {
      continue;
    }
    char* close_paren = fgets(line, sizeof line, stat) ? strrchr(line, ')') : NULL;
    fclose(stat);
    int ppid = 0;
    if (close_paren && sscanf(close_paren + 2, "%*c %d", &ppid) == 1 && ppid == init) {
      members[found++] = pid;
    }
  }
  if (proc) {
    closedir(proc);
  }
  if (found != 2) {
    fprintf(stderr, "found %d members\n", found);
    return 1;
  }
  if (strcmp(mode, "inside") == 0) {
    must_write(go[1], &byte, 1);
    int answer[2];
    must_read(report[0], answer, sizeof answer);
    printf("member's kill(1, SIGKILL): %d %s\n", answer[0],
           answer[0] == 0 ? "" : strerrorname_np(answer[1]));
    printf("init alive after it: %s\n", kill(init, 0) == 0 ? "yes" : "no");
    fflush(stdout);
  }
  if (strcmp(mode, "exits") == 0) {
    must_write(go[1], &byte, 1);
  } else {
    printf("kill(init, SIGKILL): %d\n", kill(init, SIGKILL));
    fflush(stdout);
  }
  int status = 0;
  if (waitpid(init, &status, 0) != init) {
    perror("waitpid");
    return 1;
  }
  if (WIFSIGNALED(status)) {
    printf("init: killed by signal %d\n", WTERMSIG(status));
  } else {
    printf("init: exited %d\n", WEXITSTATUS(status));
  }
  for (int i = 0; i < 2; i++) {
    printf("member %d gone: %s\n", i, kill(members[i], 0) != 0 && errno == ESRCH ? "yes" : "no");
  }
  return 0;
}
