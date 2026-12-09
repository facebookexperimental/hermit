/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * mount_call SOURCE TARGET FSTYPE: one mount(2) of SOURCE on TARGET as
 * FSTYPE, with no flags and no data: the call `mount -t FSTYPE SOURCE
 * TARGET` makes where mount(8) uses the classic system call. A util-linux
 * built with the new mount API (the pinned validation root's 2.42) calls
 * fsopen(2) and fsmount(2) instead, so the guest makes the call itself.
 * Prints "mount: ok", or "mount: " and the error's text, and exits 0.
 */

#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>

int main(int argc, char** argv) {
  if (argc != 4) {
    fprintf(stderr, "usage: %s SOURCE TARGET FSTYPE\n", argv[0]);
    return 2;
  }
  if (mount(argv[1], argv[2], argv[3], 0, NULL) == 0) {
    printf("mount: ok\n");
  } else {
    printf("mount: %s\n", strerror(errno));
  }
  return 0;
}
