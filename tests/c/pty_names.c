/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * The names of the pseudo-terminals a process opens through /dev/ptmx, the
 * name of the terminal on its standard input, and what /dev/pts lists. One
 * line each:
 *
 *   first /dev/pts/N
 *   second /dev/pts/M
 *   stdin /dev/pts/K            (or "stdin not a terminal")
 *   /dev/pts: <names, sorted>
 *
 * In a container with a devpts of its own the first two are numbered from 0
 * (skipping an inherited terminal's index), and the listing shows them, the
 * inherited terminal's node if any, and ptmx.
 */

#define _GNU_SOURCE
#include <dirent.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int by_name(const void* a, const void* b) {
  return strcmp(*(char* const*)a, *(char* const*)b);
}

int main(void) {
  int first = posix_openpt(O_RDWR | O_NOCTTY);
  int second = posix_openpt(O_RDWR | O_NOCTTY);
  if (first < 0 || second < 0) {
    perror("posix_openpt");
    return 2;
  }
  printf("first %s\n", ptsname(first));
  printf("second %s\n", ptsname(second));
  char* tty = ttyname(0);
  if (tty) {
    printf("stdin %s\n", tty);
  } else {
    printf("stdin not a terminal\n");
  }
  DIR* pts = opendir("/dev/pts");
  if (!pts) {
    perror("opendir");
    return 2;
  }
  char* names[256];
  size_t count = 0;
  struct dirent* entry;
  while ((entry = readdir(pts)) && count < 256) {
    if (strcmp(entry->d_name, ".") && strcmp(entry->d_name, "..")) {
      names[count++] = strdup(entry->d_name);
    }
  }
  closedir(pts);
  qsort(names, count, sizeof names[0], by_name);
  printf("/dev/pts:");
  for (size_t i = 0; i < count; i++) printf(" %s", names[i]);
  printf("\n");
  return 0;
}
