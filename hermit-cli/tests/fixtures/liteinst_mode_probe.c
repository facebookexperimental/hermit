/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Reports whether the runtime of this process image patched a syscall site in
 * this image's own text. It copies the bytes of probe_site, makes the syscall
 * through that site three times, and copies the bytes again. A runtime that
 * patches syscall sites rewrites a site when it first traps there; with site
 * patching off, nothing in this image's text changes. It prints
 * "TAG patched" or "TAG unpatched", and exits 0 only when every call returned
 * this process's pid.
 *
 * probe_site carries unwind information (.cfi_startproc and .cfi_endproc), as
 * compiled code does. LiteInst patches a syscall site only inside a function
 * that the object's unwind table lists, and only when no known entry lies
 * strictly inside the bytes a patch displaces; a hand-written site with no
 * unwind entry is refused, because no listed function contains it.
 */
#include <stdio.h>
#include <string.h>
#include <unistd.h>

long probe_site(void);

__asm__(
    ".text\n"
    ".globl probe_site\n"
    ".type probe_site, @function\n"
    "probe_site:\n"
    "    .cfi_startproc\n"
    "    mov $39, %eax\n" /* getpid */
    "    syscall\n"
    "    ret\n"
    "    .fill 16, 1, 0x90\n"
    "    .cfi_endproc\n"
    ".size probe_site, . - probe_site\n");

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: liteinst_mode_probe TAG\n");
    return 2;
  }
  unsigned char before[24];
  unsigned char after[24];
  memcpy(before, (const void*)probe_site, sizeof before);
  long first = probe_site();
  long second = probe_site();
  long third = probe_site();
  memcpy(after, (const void*)probe_site, sizeof after);
  int patched = memcmp(before, after, sizeof before) != 0;
  printf("%s %s\n", argv[1], patched ? "patched" : "unpatched");
  return first == (long)getpid() && second == first && third == first ? 0 : 3;
}
