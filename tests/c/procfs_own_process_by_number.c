/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A process reaches its own oom_score_adj and limits by every spelling of
 * its own process in /proc, not only /proc/self (fs/proc/base.c,
 * proc_pid_lookup and proc_task_lookup): its pid, its pid's task/<tid>, a
 * thread's own tid at the top of /proc (which readdir does not list), and
 * thread-self. LTP writes "-1000" to /proc/<its pid>/oom_score_adj before
 * most tests.
 *
 * Also as Linux: a descriptor opened as /proc/self/oom_score_adj stays the
 * opener's after a fork (the inode is bound to its task at lookup), so a
 * child's write through it sets its parent's value; a process sets another
 * process's value (__set_oom_adj, the CAP_SYS_RESOURCE rule against the
 * target's minimum: raising needs nothing, lowering below the minimum needs
 * the capability), and that process reads it as its own; and a write through
 * a descriptor of a process reaped since fails with ESRCH (get_proc_task); and
 * a reopen through a descriptor's link (/proc/self/fd/N) names the same file.
 *
 * Every value written is at least 500, above any minimum a launcher leaves
 * without CAP_SYS_RESOURCE, and -1000 is below it, so the output is the same
 * natively and under Hermit, whose values start at 0.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static pid_t tid(void) {
  return (pid_t)syscall(SYS_gettid);
}

/* Writes `value` to `path`, printed as `label`. */
static void put(const char* label, const char* path, const char* value) {
  int fd = open(path, O_WRONLY);
  if (fd < 0) {
    printf("open %s: %s\n", label, strerror(errno));
    return;
  }
  ssize_t written = write(fd, value, strlen(value));
  printf(
      "write %s %s: %s\n",
      label,
      value,
      written == (ssize_t)strlen(value) ? "ok" : strerror(errno));
  close(fd);
}

/* Reads all of `path` into `buffer`; returns its length or -1. */
static ssize_t slurp(const char* path, char* buffer, size_t size) {
  int fd = open(path, O_RDONLY);
  if (fd < 0) {
    return -1;
  }
  size_t total = 0;
  for (;;) {
    ssize_t got = read(fd, buffer + total, size - 1 - total);
    if (got <= 0) {
      break;
    }
    total += (size_t)got;
  }
  close(fd);
  buffer[total] = '\0';
  return (ssize_t)total;
}

/* Prints the value `path` holds, as `label`. */
static void get(const char* label, const char* path) {
  char buffer[64];
  if (slurp(path, buffer, sizeof buffer) < 0) {
    printf("read %s: %s\n", label, strerror(errno));
    return;
  }
  buffer[strcspn(buffer, "\n")] = '\0';
  printf("read %s: %s\n", label, buffer);
}

/* Whether `path` reads as /proc/self/limits does, printed as `label`. */
static void same_limits(const char* label, const char* path) {
  static char own[4096];
  static char other[4096];
  if (slurp("/proc/self/limits", own, sizeof own) <= 0) {
    printf("read /proc/self/limits: %s\n", strerror(errno));
    return;
  }
  if (slurp(path, other, sizeof other) < 0) {
    printf("read %s: %s\n", label, strerror(errno));
    return;
  }
  printf(
      "read %s: %s\n",
      label,
      strcmp(own, other) == 0 ? "same as /proc/self/limits" : "differs");
}

static void* second_thread(void* unused) {
  (void)unused;
  char path[96];
  snprintf(path, sizeof path, "/proc/%d/oom_score_adj", (int)tid());
  put("/proc/<tid>/oom_score_adj (second thread)", path, "700");
  get("/proc/<tid>/oom_score_adj (second thread)", path);
  get("/proc/thread-self/oom_score_adj (second thread)",
      "/proc/thread-self/oom_score_adj");
  snprintf(
      path,
      sizeof path,
      "/proc/%d/task/%d/oom_score_adj",
      (int)getpid(),
      (int)tid());
  get("/proc/<pid>/task/<tid>/oom_score_adj (second thread)", path);
  snprintf(path, sizeof path, "/proc/%d/limits", (int)tid());
  same_limits("/proc/<tid>/limits (second thread)", path);
  snprintf(
      path, sizeof path, "/proc/%d/task/%d/limits", (int)getpid(), (int)tid());
  same_limits("/proc/<pid>/task/<tid>/limits (second thread)", path);
  return NULL;
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  char path[96];
  pid_t pid = getpid();

  snprintf(path, sizeof path, "/proc/%d/oom_score_adj", (int)pid);
  put("/proc/<pid>/oom_score_adj", path, "500");
  get("/proc/self/oom_score_adj", "/proc/self/oom_score_adj");
  get("/proc/<pid>/oom_score_adj", path);

  char by_task[96];
  snprintf(
      by_task,
      sizeof by_task,
      "/proc/%d/task/%d/oom_score_adj",
      (int)pid,
      (int)tid());
  put("/proc/<pid>/task/<tid>/oom_score_adj", by_task, "600");
  get("/proc/<pid>/oom_score_adj", path);

  pthread_t thread;
  if (pthread_create(&thread, NULL, second_thread, NULL) != 0) {
    printf("pthread_create failed\n");
    return 1;
  }
  pthread_join(thread, NULL);
  get("/proc/self/oom_score_adj", "/proc/self/oom_score_adj");
  snprintf(path, sizeof path, "/proc/%d/oom_adj", (int)pid);
  get("/proc/<pid>/oom_adj", path);

  snprintf(path, sizeof path, "/proc/%d/limits", (int)pid);
  same_limits("/proc/<pid>/limits", path);

  /* A descriptor opened as /proc/self/... stays the opener's. */
  int inherited = open("/proc/self/oom_score_adj", O_RDWR);
  if (inherited < 0) {
    printf("open /proc/self/oom_score_adj: %s\n", strerror(errno));
    return 1;
  }
  pid_t child = fork();
  if (child == 0) {
    ssize_t written = write(inherited, "800", 3);
    printf(
        "child: write 800 through its parent's /proc/self/oom_score_adj: %s\n",
        written == 3 ? "ok" : strerror(errno));
    get("/proc/self/oom_score_adj (child)", "/proc/self/oom_score_adj");
    _exit(0);
  }
  waitpid(child, NULL, 0);
  close(inherited);
  get("/proc/self/oom_score_adj", "/proc/self/oom_score_adj");

  /* Another process's value. */
  int ready[2];
  int go[2];
  if (pipe(ready) != 0 || pipe(go) != 0) {
    printf("pipe failed\n");
    return 1;
  }
  child = fork();
  if (child == 0) {
    char byte = 0;
    if (write(ready[1], &byte, 1) != 1 || read(go[0], &byte, 1) != 1) {
      _exit(1);
    }
    get("/proc/self/oom_score_adj (other process)", "/proc/self/oom_score_adj");
    _exit(0);
  }
  char byte = 0;
  if (read(ready[0], &byte, 1) != 1) {
    printf("the other process did not start\n");
    return 1;
  }
  snprintf(path, sizeof path, "/proc/%d/oom_score_adj", (int)child);
  put("/proc/<other>/oom_score_adj", path, "900");
  get("/proc/<other>/oom_score_adj", path);
  put("/proc/<other>/oom_score_adj", path, "-1000");
  int gone = open(path, O_WRONLY);
  if (gone < 0) {
    printf("open /proc/<other>/oom_score_adj: %s\n", strerror(errno));
    return 1;
  }
  if (write(go[1], &byte, 1) != 1) {
    printf("the other process did not go on\n");
    return 1;
  }
  waitpid(child, NULL, 0);
  ssize_t written = write(gone, "500", 3);
  printf(
      "write /proc/<other>/oom_score_adj after its reap: %s\n",
      written == 3 ? "ok" : strerror(errno));
  close(gone);
  get("/proc/self/oom_score_adj", "/proc/self/oom_score_adj");

  /* A reopen through the descriptor's link names the same file. */
  int own = open("/proc/self/oom_score_adj", O_RDONLY);
  if (own < 0) {
    printf("open /proc/self/oom_score_adj: %s\n", strerror(errno));
    return 1;
  }
  snprintf(path, sizeof path, "/proc/self/fd/%d", own);
  put("/proc/self/fd/<fd> of /proc/self/oom_score_adj", path, "550");
  close(own);
  get("/proc/self/oom_score_adj", "/proc/self/oom_score_adj");
  return 0;
}
