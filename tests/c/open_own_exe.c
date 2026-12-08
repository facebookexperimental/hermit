/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * open("/proc/self/exe") for reading, as crun and runc do to copy their own
 * program before they run a container. Linux follows the magic link to the
 * program the process runs (fs/proc/base.c: proc_exe_link) and opens it with
 * a new open file description: it reads as that ELF file, from offset 0, and
 * names the same file as the process's argv[0]. Linux prints:
 *   exe: elf=1 same=1 offset=0
 */

#define _GNU_SOURCE

#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

int main(int argc, char** argv) {
  (void)argc;
  int fd = open("/proc/self/exe", O_RDONLY | O_CLOEXEC);
  if (fd < 0) {
    perror("open /proc/self/exe");
    return 1;
  }
  char magic[4];
  int elf = read(fd, magic, sizeof(magic)) == 4 && memcmp(magic, "\177ELF", 4) == 0;
  struct stat opened, named;
  int same = fstat(fd, &opened) == 0 && stat(argv[0], &named) == 0 &&
      opened.st_size == named.st_size && opened.st_ino == named.st_ino &&
      opened.st_dev == named.st_dev;
  int second = open("/proc/self/exe", O_RDONLY | O_CLOEXEC);
  long offset = second < 0 ? -1 : (long)lseek(second, 0, SEEK_CUR);
  printf("exe: elf=%d same=%d offset=%ld\n", elf, same, offset);
  return elf && same && offset == 0 ? 0 : 1;
}
