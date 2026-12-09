/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * What a process finds of the terminals on its standard streams. One line
 * for each of descriptors 0, 1 and 2:
 *
 *   fd N: /dev/pts/K                  ttyname(N) named it, and the name's
 *                                     stat is the descriptor's fstat (device,
 *                                     inode, mode and rdev: glibc's is_mytty)
 *   fd N: /dev/pts/K, another file    ttyname(N) named a path whose stat is
 *                                     not the descriptor's
 *   fd N: not a terminal (ERRNO)      ttyname(N) failed with ERRNO
 *
 * Each of these arguments adds to the output:
 *
 * "fdinfo": a named terminal's line ends ", fdinfo another inode" where
 * /proc/self/fdinfo/N shows another inode than the descriptor's fstat.
 *
 * "numbers": each named terminal's line is followed by the device and inode
 * its descriptor's fstat presents:
 *
 *   fd N: dev D ino I
 *
 * "listing": each named terminal's line is followed by whether the directory
 * that holds the name lists it with the descriptor's inode, as a directory
 * lists a node no mount covers ("fd N: listed as itself", "fd N: listed as
 * another file" or "fd N: not listed").
 *
 * Then, where two or more of the descriptors are terminals, whether their
 * fstats present one file ("terminals: one file" or "terminals: N files").
 */

#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <libgen.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static const char* errno_name(int error) {
  switch (error) {
    case ENOTTY:
      return "ENOTTY";
    case ENODEV:
      return "ENODEV";
    case EBADF:
      return "EBADF";
    case ENOENT:
      return "ENOENT";
    default:
      return "another errno";
  }
}

/* Whether /proc/self/fdinfo/FD shows the inode `ino`. */
static int fdinfo_shows(int fd, ino_t ino) {
  char path[64];
  snprintf(path, sizeof path, "/proc/self/fdinfo/%d", fd);
  FILE* file = fopen(path, "r");
  if (!file) {
    return 0;
  }
  char line[256];
  int shows = 0;
  while (fgets(line, sizeof line, file)) {
    unsigned long long shown;
    if (sscanf(line, "ino: %llu", &shown) == 1) {
      shows = shown == (unsigned long long)ino;
      break;
    }
  }
  fclose(file);
  return shows;
}

/* How the directory that holds `name` lists it, against the inode `ino`. */
static const char* listed(const char* name, ino_t ino) {
  char directory[4096];
  char base[4096];
  snprintf(directory, sizeof directory, "%s", name);
  snprintf(base, sizeof base, "%s", name);
  DIR* dir = opendir(dirname(directory));
  if (!dir) {
    return "not listed";
  }
  const char* found = "not listed";
  const char* entry_name = basename(base);
  struct dirent* entry;
  while ((entry = readdir(dir))) {
    if (strcmp(entry->d_name, entry_name) == 0) {
      found = entry->d_ino == ino ? "listed as itself" : "listed as another file";
      break;
    }
  }
  closedir(dir);
  return found;
}

int main(int argc, char** argv) {
  int fdinfo = 0;
  int numbers = 0;
  int listing = 0;
  for (int i = 1; i < argc; i++) {
    fdinfo |= strcmp(argv[i], "fdinfo") == 0;
    numbers |= strcmp(argv[i], "numbers") == 0;
    listing |= strcmp(argv[i], "listing") == 0;
  }
  struct stat terminals[3];
  int count = 0;
  for (int fd = 0; fd <= 2; fd++) {
    errno = 0;
    char* name = ttyname(fd);
    if (!name) {
      printf("fd %d: not a terminal (%s)\n", fd, errno_name(errno));
      continue;
    }
    struct stat by_fd;
    struct stat by_name;
    if (fstat(fd, &by_fd) != 0 || stat(name, &by_name) != 0) {
      perror("stat");
      return 2;
    }
    int same = by_fd.st_dev == by_name.st_dev &&
        by_fd.st_ino == by_name.st_ino && by_fd.st_rdev == by_name.st_rdev &&
        S_ISCHR(by_name.st_mode);
    printf(
        "fd %d: %s%s%s\n",
        fd,
        name,
        same ? "" : ", another file",
        !fdinfo || fdinfo_shows(fd, by_fd.st_ino) ? "" : ", fdinfo another inode");
    if (numbers) {
      printf(
          "fd %d: dev %llu ino %llu\n",
          fd,
          (unsigned long long)by_fd.st_dev,
          (unsigned long long)by_fd.st_ino);
    }
    if (listing) {
      printf("fd %d: %s\n", fd, listed(name, by_fd.st_ino));
    }
    terminals[count++] = by_fd;
  }
  if (count > 1) {
    int files = 1;
    for (int i = 1; i < count; i++) {
      int seen = 0;
      for (int j = 0; j < i; j++) {
        if (terminals[i].st_dev == terminals[j].st_dev &&
            terminals[i].st_ino == terminals[j].st_ino) {
          seen = 1;
        }
      }
      files += !seen;
    }
    if (files == 1) {
      printf("terminals: one file\n");
    } else {
      printf("terminals: %d files\n", files);
    }
  }
  fflush(stdout);
  return 0;
}
