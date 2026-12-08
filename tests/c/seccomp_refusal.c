/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>

/*
 * seccomp introspection, answered as Linux answers it.
 *
 * PR_GET_SECCOMP returns the calling thread's seccomp mode, and seccomp(2)
 * SECCOMP_GET_ACTION_AVAIL confirms that SECCOMP_RET_ALLOW is supported.
 * Detcore once refused both (ENOSYS and EOPNOTSUPP); it now keeps the guest's
 * filters itself (detcore/src/guest_seccomp.rs) and answers both from its
 * record, so the native and Hermit runs agree. The fixture asserts only that
 * the mode is a valid unfiltered-or-filtered value (0, or 2 under a filter the
 * runner itself inherited), never which, so it stays byte-identical across
 * runs, hosts and backends. It exercises no signal delivery, scheduling, or
 * timing channel.
 */

#ifndef SECCOMP_GET_ACTION_AVAIL
#define SECCOMP_GET_ACTION_AVAIL 2
#endif

int main(void) {
  enum { EXPECTED_CHECKS = 2 };
  int ok = 0;

  /* PR_GET_SECCOMP: query the calling thread's seccomp mode. */
  errno = 0;
  long mode = prctl(PR_GET_SECCOMP, 0, 0, 0, 0);
  if (mode == 0 || mode == 2) {
    ok++;
  } else {
    fprintf(stderr, "PR_GET_SECCOMP gave %ld, errno %d\n", mode, errno);
    return 1;
  }

  /* seccomp(2) SECCOMP_GET_ACTION_AVAIL: query filter-action support. */
  unsigned int action = 0x7fff0000u; /* SECCOMP_RET_ALLOW */
  errno = 0;
  if (syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, &action) == 0) {
    ok++;
  } else {
    fprintf(stderr, "SECCOMP_RET_ALLOW not available: errno %d\n", errno);
    return 1;
  }

  printf("seccomp ok=%d\n", ok);
  return ok == EXPECTED_CHECKS ? EXIT_SUCCESS : EXIT_FAILURE;
}
