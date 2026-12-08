/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Prints the signal dispositions this process started with, one character per
 * signal 1..64: '.' for SIG_DFL, 'I' for SIG_IGN, 'C' for a handler, '?' for a
 * signal rt_sigaction refused. The raw system call reads glibc's reserved
 * signals 32 and 33 too, which sigaction(3) refuses.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

int main(void) {
  char line[65];
  for (int signal = 1; signal <= 64; signal++) {
    unsigned long action[4];
    memset(action, 0, sizeof action);
    long rc = syscall(SYS_rt_sigaction, signal, NULL, action, 8);
    line[signal - 1] = rc != 0 ? '?' : action[0] == 0 ? '.' : action[0] == 1 ? 'I' : 'C';
  }
  line[64] = '\0';
  printf("%s\n", line);
  return 0;
}
