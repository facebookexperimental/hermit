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
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

/*
 * The newest x86-64 syscall numbers, plus one number no kernel wires. The
 * libc headers on the build host may not name the newest of these yet, so
 * they are spelled as raw numbers with #ifndef fallbacks, like the
 * copy_file_range probe: 462 mseal, 463 setxattrat, 464 getxattrat,
 * 465 listxattrat, 466 removexattrat, 467 open_tree_attr, 468 file_getattr,
 * 469 file_setattr, 470 listns.
 *
 * They don't all answer the same way under Hermit, and this program's
 * all-ENOSYS expectation below is why it stays undeclared and failing.
 * Hermit's pinned table ends at 469 (file_setattr), so only listns and 999
 * are unknown numbers, which answer ENOSYS without a lookup. The six
 * attribute calls (463-466, 468, 469) are in the table and take a fixed
 * ENOSYS in every configuration, before any argument is looked at, since
 * each one looks a pathname up and Detcore doesn't model it.
 * open_tree_attr is in the table too and takes the mount family's EPERM.
 * mseal is Unsupported instead: it takes only an address range, so a
 * fail-closed run stops on it and --allow-unsupported-syscalls forwards it
 * to the host. Natively this program is only a probe and simply reports
 * what the host kernel does with each number.
 */
#ifndef SYS_mseal
#define SYS_mseal 462
#endif
#ifndef SYS_setxattrat
#define SYS_setxattrat 463
#endif
#ifndef SYS_getxattrat
#define SYS_getxattrat 464
#endif
#ifndef SYS_listxattrat
#define SYS_listxattrat 465
#endif
#ifndef SYS_removexattrat
#define SYS_removexattrat 466
#endif
#ifndef SYS_open_tree_attr
#define SYS_open_tree_attr 467
#endif
#ifndef SYS_file_getattr
#define SYS_file_getattr 468
#endif
#ifndef SYS_file_setattr
#define SYS_file_setattr 469
#endif
#ifndef SYS_listns
#define SYS_listns 470
#endif

int main(void) {
  const long numbers[] = {
      SYS_mseal,     SYS_setxattrat,  SYS_getxattrat,   SYS_listxattrat,
      SYS_removexattrat, SYS_open_tree_attr, SYS_file_getattr, SYS_file_setattr,
      SYS_listns,    999,
  };
  int all_enosys = 1;
  for (size_t i = 0; i < sizeof(numbers) / sizeof(numbers[0]); i++) {
    errno = 0;
    long result = syscall(numbers[i], 0, 0, 0, 0, 0, 0);
    int seen = errno;
    printf("nr %ld ret %ld errno %d (%s)\n", numbers[i], result, seen,
           strerror(seen));
    if (result != -1 || seen != ENOSYS) {
      all_enosys = 0;
    }
  }
  if (!all_enosys) {
    fprintf(stderr, "some unknown syscall did not return ENOSYS\n");
    return 1;
  }
  puts("unknown-syscall-enosys-ok");
  return 0;
}
