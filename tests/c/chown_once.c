/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Regression guest: one chown(argv[1], 42, 42), with its result on stdout.
 * hermit-cli/tests/chown_virtual_root_identity.rs holds the call, with the
 * ownership_target_lookup race probe, after the kernel took its effect and
 * before Detcore records the owner, removes the file from the host, and
 * requires the run to stop by name rather than tell the guest it set an
 * owner the table could not keep.
 */

#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s PATH\n", argv[0]);
    return 2;
  }
  if (chown(argv[1], 42, 42) != 0) {
    printf("chown: %s\n", strerror(errno));
    return 1;
  }
  printf("chown: success\n");
  return 0;
}
