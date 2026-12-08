/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

/*
 * /proc/self/oom_score_adj and its legacy scale oom_adj, as Linux serves
 * them (fs/proc/base.c, oom_score_adj_write, oom_adj_write, __set_oom_adj).
 *
 * A process's starting value is its launcher's (natively, often a value a
 * service manager set with CAP_SYS_RESOURCE, which also set it as the
 * minimum); under Hermit it is 0. So the program never prints the starting
 * value: it prints only what it wrote and read back, and whether each write
 * succeeded, which are the same natively and under Hermit for a process
 * without CAP_SYS_RESOURCE whose minimum is above -1000.
 */

static const char* SCORE = "/proc/self/oom_score_adj";
static const char* LEGACY = "/proc/self/oom_adj";
static int failures = 0;

static void check(int ok, const char* what) {
  printf("%s: %s\n", what, ok ? "ok" : "FAILED");
  failures += !ok;
}

static long read_value(const char* path) {
  char buf[32] = {0};
  int fd = open(path, O_RDONLY);
  if (fd < 0) {
    return -100000;
  }
  ssize_t n = read(fd, buf, sizeof buf - 1);
  close(fd);
  return n > 0 ? strtol(buf, NULL, 10) : -100000;
}

/* The write's result, or minus its errno. */
static long write_text(const char* path, const char* text, size_t len) {
  int fd = open(path, O_WRONLY);
  if (fd < 0) {
    return -errno;
  }
  ssize_t n = write(fd, text, len);
  long result = n < 0 ? -errno : n;
  close(fd);
  return result;
}

static long write_value(const char* path, long value) {
  char text[32];
  int len = snprintf(text, sizeof text, "%ld\n", value);
  return write_text(path, text, (size_t)len);
}

static long legacy_of(long adj) {
  long legacy = adj == 1000 ? 15 : adj * 17 / 1000;
  return legacy > 15 ? 15 : legacy;
}

int main(int argc, char** argv) {
  setvbuf(stdout, NULL, _IONBF, 0);
  if (argc > 1 && strcmp(argv[1], "exec-child") == 0) {
    check(read_value(SCORE) == 1000, "exec child: oom_score_adj kept across execve");
    return failures != 0;
  }
  long start = read_value(SCORE);
  check(start >= -1000 && start < 1000, "oom_score_adj reads a value in range");

  long raised = start + 1;
  check(write_value(SCORE, raised) > 0, "raise by one");
  check(read_value(SCORE) == raised, "read back the raised value");
  check(read_value(LEGACY) == legacy_of(raised), "oom_adj shows it on the legacy scale");

  /* Lowering below the minimum needs CAP_SYS_RESOURCE: -1000 is below any
   * minimum but a service manager's -1000; down to the start it does not. */
  check(write_value(SCORE, -1000) == -EACCES, "lowering to -1000 is EACCES");
  check(write_value(SCORE, start) > 0, "lowering back to the start");
  check(read_value(SCORE) == start, "read back the start");

  check(write_text(SCORE, "1001\n", 5) == -EINVAL, "1001 is EINVAL");
  check(write_text(SCORE, "x\n", 2) == -EINVAL, "x is EINVAL");
  check(write_text(SCORE, "", 0) == -EINVAL, "an empty write is EINVAL");
  /* Only the first 12 bytes are read: "1000" and 8 spaces, then junk. */
  check(write_text(SCORE, "1000        junk", 16) == 12, "a long write reads 12 bytes");
  check(read_value(SCORE) == 1000, "read back 1000");
  check(read_value(LEGACY) == 15, "oom_adj shows 15");
  /* Through oom_adj, lowering is checked against the current value. */
  check(write_text(LEGACY, "0\n", 2) == -EACCES, "oom_adj lowering is EACCES");
  check(write_text(LEGACY, "15\n", 3) == 3, "oom_adj 15 writes");
  check(read_value(SCORE) == 1000, "oom_adj 15 is oom_score_adj 1000");
  check(write_text(LEGACY, "16\n", 3) == -EINVAL, "oom_adj 16 is EINVAL");

  /* writev calls .write once per segment and stops at a short one. */
  int fd = open(SCORE, O_WRONLY);
  struct iovec iov[2] = {{"1000\n", 5}, {"999\n", 4}};
  ssize_t n = writev(fd, iov, 2);
  close(fd);
  check(n == 9 && read_value(SCORE) == 999, "writev writes each segment in turn");
  check(write_value(SCORE, 1000) > 0, "back to 1000");

  pid_t child = fork();
  if (child == 0) {
    int ok = read_value(SCORE) == 1000;
    printf("fork child: inherits 1000: %s\n", ok ? "ok" : "FAILED");
    char* args[] = {argv[0], "exec-child", NULL};
    execv("/proc/self/exe", args);
    _exit(3);
  }
  int status = 0;
  waitpid(child, &status, 0);
  check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "fork and exec children kept it");
  check(write_value(SCORE, start) > 0, "back to the start");
  printf("oom_score_adj: %s\n", failures == 0 ? "all ok" : "FAILURES");
  return failures != 0;
}
