/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// getrusage's ru_maxrss for RUSAGE_SELF and RUSAGE_THREAD, printed: the
// value is the guest's own peak resident set, so two runs of one guest print
// the same, and it is positive (programs such as rr's rusage test require
// that). On KVM it was Hermit's own peak RSS, read from the host's
// /proc/<guest pid>/status, which names one of Hermit's threads there.
#define _GNU_SOURCE
#include <stdio.h>
#include <sys/resource.h>

int main(void) {
  struct rusage self;
  struct rusage thread;
  if (getrusage(RUSAGE_SELF, &self) != 0 ||
      getrusage(RUSAGE_THREAD, &thread) != 0) {
    perror("getrusage");
    return 1;
  }
  printf(
      "self maxrss %ld positive %d\nthread maxrss %ld\n",
      self.ru_maxrss,
      self.ru_maxrss > 0,
      thread.ru_maxrss);
  return 0;
}
