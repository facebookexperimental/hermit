/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Reads the process's own /proc/self/limits and writes and reads back its
 * /proc/self/oom_score_adj: the two operations whose recorded stream changed
 * at RECORD_VERSION 0x1b9, when Detcore began to render `limits` from the
 * guest's virtual resource limits (387401dc) and to keep `oom_score_adj` in
 * its own record, with no kernel write (74ae693a, 60919cb1). Prints the
 * first line of `limits` (its header, the same natively and under Hermit) and
 * the value read back.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(void) {
  char buffer[4096];
  int fd = open("/proc/self/limits", O_RDONLY);
  if (fd < 0) {
    printf("open /proc/self/limits: %s\n", strerror(errno));
    return 1;
  }
  ssize_t got = read(fd, buffer, sizeof buffer - 1);
  close(fd);
  if (got <= 0) {
    printf("read /proc/self/limits: %s\n", got < 0 ? strerror(errno) : "empty");
    return 1;
  }
  buffer[got] = '\0';
  buffer[strcspn(buffer, "\n")] = '\0';
  printf("limits: %s\n", buffer);
  fd = open("/proc/self/oom_score_adj", O_RDWR);
  if (fd < 0 || write(fd, "500", 3) != 3) {
    printf("write /proc/self/oom_score_adj: %s\n", strerror(errno));
    return 1;
  }
  close(fd);
  fd = open("/proc/self/oom_score_adj", O_RDONLY);
  got = fd < 0 ? -1 : read(fd, buffer, sizeof buffer - 1);
  if (got <= 0) {
    printf("read /proc/self/oom_score_adj: %s\n", strerror(errno));
    return 1;
  }
  close(fd);
  buffer[got] = '\0';
  buffer[strcspn(buffer, "\n")] = '\0';
  printf("oom_score_adj: %s\n", buffer);
  return 0;
}
