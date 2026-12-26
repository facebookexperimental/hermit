/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#define _GNU_SOURCE
#include <fcntl.h>
#include <sched.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <stdio.h>
#include <unistd.h>

static int copy_fd(int fd) {
  char buffer[4096];
  for (;;) {
    ssize_t count = read(fd, buffer, sizeof(buffer));
    if (count == 0) {
      return 0;
    }
    if (count < 0) {
      return -1;
    }
    for (ssize_t offset = 0; offset < count;) {
      ssize_t written = write(STDOUT_FILENO, buffer + offset, count - offset);
      if (written < 0) {
        return -1;
      }
      offset += written;
    }
  }
}

static int section(const char* name, int fd) {
  if (dprintf(STDOUT_FILENO, "__%s__\n", name) < 0 || copy_fd(fd) < 0 ||
      dprintf(STDOUT_FILENO, "__END_%s__\n", name) < 0) {
    return -1;
  }
  return 0;
}

// A task's own `stat`, reduced to the fields a relationship can check:
// pids aren't virtualized, so the raw bytes differ between a recording
// and its replay even when both are right.
struct stat_fields {
  long pid;
  long ppid;
  unsigned long long start;
};

static int read_stat(const char* path, struct stat_fields* out) {
  int fd = open(path, O_RDONLY);
  if (fd < 0) {
    return -1;
  }
  char buffer[1024];
  ssize_t count = read(fd, buffer, sizeof(buffer) - 1);
  close(fd);
  if (count <= 0) {
    return -1;
  }
  buffer[count] = '\0';
  char* close_paren = strrchr(buffer, ')');
  if (close_paren == NULL) {
    return -1;
  }
  out->pid = strtol(buffer, NULL, 10);
  // After the comm: state, ppid, then fields 5 to 22, whose last is the
  // start time.
  char* cursor = close_paren + 2;
  char* end = NULL;
  // The state isn't a number, so step over it.
  cursor = strchr(cursor, ' ');
  if (cursor == NULL) {
    return -1;
  }
  unsigned long long fields[19];
  for (int i = 0; i < 19; i++) {
    fields[i] = strtoull(cursor, &end, 10);
    if (end == cursor) {
      return -1;
    }
    cursor = end;
  }
  out->ppid = (long)fields[0];
  out->start = fields[18];
  return 0;
}

static long read_status_pid(const char* path) {
  int fd = open(path, O_RDONLY);
  if (fd < 0) return -1;
  char buffer[2048];
  ssize_t count = read(fd, buffer, sizeof(buffer) - 1);
  close(fd);
  if (count <= 0) return -1;
  buffer[count] = '\0';
  char* line = strstr(buffer, "\nPid:");
  return line == NULL ? -1 : strtol(line + 5, NULL, 10);
}

static const char* answer(int held) {
  return held ? "yes" : "no";
}

// The selector files, in this namespace and in a nested one. A
// clone(CLONE_NEWPID) child is pid 1 where it lives, while the procfs it
// and its parent both reach numbers it by the container's pid, so a
// `stat` bound to the wrong task, or reclassified by its link alone,
// flips a line here.
static int nested_stat(void) {
  struct stat_fields own;
  if (read_stat("/proc/self/stat", &own) < 0) {
    return -2;
  }
  if (dprintf(
          STDOUT_FILENO,
          "__NESTED_STAT__\nown stat names me: %s\nown start is set: %s\n",
          answer(own.pid == getpid()),
          answer(own.start > 0)) < 0) {
    return -1;
  }
  long child = syscall(SYS_clone, (long)(CLONE_NEWPID | SIGCHLD), 0L, 0L, 0L, 0L);
  if (child < 0) {
    return -3;
  }
  if (child == 0) {
    struct stat_fields self;
    struct stat_fields thread;
    if (read_stat("/proc/self/stat", &self) < 0) _exit(10);
    if (read_stat("/proc/thread-self/stat", &thread) < 0) _exit(11);
    long status_pid = read_status_pid("/proc/thread-self/status");
    if (status_pid < 0) _exit(12);
    // No timerslack: it lives at the standard proc level, where this
    // library recording's minimal level doesn't admit it, and its nested
    // read binding is a separate shape besides.

    int printed = dprintf(
        STDOUT_FILENO,
        "nested child is pid 1: %s\n"
        "nested stat names me: %s\n"
        "nested stat has no parent: %s\n"
        "nested thread stat names me: %s\n"
        "nested files agree on the start: %s\n"
        "nested start is no earlier than the parent's: %s\n"
        "nested status names me: %s\n",
        answer(getpid() == 1),
        answer(self.pid == getpid()),
        answer(self.ppid == 0),
        answer(thread.pid == getpid()),
        answer(thread.start == self.start),
        answer(self.start >= own.start),
        answer(status_pid == getpid()));
    _exit(printed < 0 ? 9 : 0);
  }
  int status = 0;
  if (waitpid((pid_t)child, &status, 0) < 0 || !WIFEXITED(status)) {
    return -4;
  }
  if (WEXITSTATUS(status) != 0) {
    return -WEXITSTATUS(status);
  }
  return dprintf(STDOUT_FILENO, "__END_NESTED_STAT__\n") < 0 ? -1 : 0;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    return 2;
  }

  int mounted = open(argv[1], O_RDONLY);
  int mountinfo = open("/proc/self/mountinfo", O_RDONLY);
  if (mounted < 0 || mountinfo < 0) {
    return 3;
  }

  char fdinfo_path[64];
  if (snprintf(
          fdinfo_path, sizeof(fdinfo_path), "/proc/self/fdinfo/%d", mounted) <
      0) {
    return 4;
  }
  int fdinfo = open(fdinfo_path, O_RDONLY);
  if (fdinfo < 0) {
    return 5;
  }
  int stdout_fdinfo = open("/proc/self/fdinfo/1", O_RDONLY);
  if (stdout_fdinfo < 0) {
    return 6;
  }

  if (section("MOUNTINFO", mountinfo) < 0 || section("FDINFO", fdinfo) < 0 ||
      section("STDOUT_FDINFO", stdout_fdinfo) < 0 ||
      section("MOUNTED", mounted) < 0 || section("STDIN", STDIN_FILENO) < 0 ||
      0) {
    return 7;
  }
  int nested = nested_stat();
  if (nested < 0) {
    return -nested;
  }
  return 0;
}
