/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// Private directories must list as one exact, sorted stream, including
// through a descriptor that was opened before an exec.
//
// The guest creates 20 and 2,000 names in reverse order under a fresh
// mkdtemp root. The large directory spans several getdents buffers. For each
// listing, the guest itself checks the exact name at every position and the
// exact count, so a consistently reversed Detcore sort fails even though two
// verify runs would agree with each other. It also prints one labelled hash
// of the names, inode numbers, offsets and types; strict verification then
// catches any of those changing between runs without thousands of lines of
// output.
//
// readdir_order_identity.c already covers creation-order independence for a
// direct listing. This program exists for the cases that follow: the same
// listing behind an exec of the guest, and through a descriptor opened
// before that exec. Those cases sit behind DIRECTORY_EXEC_CASES until
// attach-around-exec is on master.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

// A recording keeps the host's directory order and replay reproduces it, so
// the replay cell runs with --report-order: counts and errors still bite, and
// the hash is what replay fidelity compares.
static int report_order;

static uint64_t mix(uint64_t h, const void* p, size_t n) {
  const unsigned char* b = p;
  for (size_t i = 0; i < n; i++) {
    h ^= b[i];
    h *= 1099511628211ULL;
  }
  return h;
}

static int list_fd(int fd, const char* label, long files) {
  if (fd < 0) {
    perror("open directory");
    return 2;
  }
  DIR* d = fdopendir(fd);
  if (!d) {
    perror("fdopendir");
    return 2;
  }
  uint64_t h = 1469598103934665603ULL;
  long n = 0;
  for (;;) {
    errno = 0;
    struct dirent* e = readdir(d);
    if (!e) {
      if (errno) {
        perror("readdir");
        return 2;
      }
      break;
    }
    char expected[32];
    if (n == 0)
      snprintf(expected, sizeof expected, ".");
    else if (n == 1)
      snprintf(expected, sizeof expected, "..");
    else
      snprintf(expected, sizeof expected, "f%04ld", n - 2);
    if (!report_order && strcmp(e->d_name, expected)) {
      fprintf(
          stderr,
          "%s entry %ld is %s, want %s (exact byte order)\n",
          label,
          n,
          e->d_name,
          expected);
      return 2;
    }
    h = mix(h, e->d_name, strlen(e->d_name) + 1);
    h = mix(h, &e->d_ino, sizeof e->d_ino);
    h = mix(h, &e->d_off, sizeof e->d_off);
    h = mix(h, &e->d_type, sizeof e->d_type);
    n++;
  }
  if (n != files + 2) {
    fprintf(stderr, "%s count %ld want %ld\n", label, n, files + 2);
    return 2;
  }
  printf("%s count=%ld hash=%016llx\n", label, n, (unsigned long long)h);
  fflush(stdout);
  closedir(d);
  return 0;
}

static void make_dir(const char* path, int count) {
  if (mkdir(path, 0755)) {
    perror("mkdir");
    exit(2);
  }
  // Reverse creation order, so the host filesystem's own order isn't the
  // sorted order the guest requires.
  for (int i = count - 1; i >= 0; i--) {
    char p[512];
    snprintf(p, sizeof p, "%s/f%04d", path, i);
    int fd = open(p, O_WRONLY | O_CREAT | O_EXCL, 0644);
    if (fd < 0) {
      perror("create");
      exit(2);
    }
    close(fd);
  }
}

#ifdef DIRECTORY_EXEC_CASES
static int wait_child(pid_t pid, const char* label) {
  int status;
  if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
      WEXITSTATUS(status)) {
    fprintf(stderr, "%s child failed with status %d\n", label, status);
    return 2;
  }
  return 0;
}

// One child execs this program and lists the big directory by path. The
// other opens it first, then execs with that descriptor still open, so the
// listing depends on the descriptor's tracking surviving the handoff.
static int exec_cases(void) {
  fflush(stdout);
  pid_t pid = fork();
  if (pid == 0) {
    execl(
        "/proc/self/exe",
        "guest",
        "--list",
        "exec-big",
        "2000",
        "dir-big",
        (char*)0);
    _exit(3);
  }
  if (pid < 0 || wait_child(pid, "exec-big"))
    return 2;
  pid = fork();
  if (pid == 0) {
    int fd = open("dir-big", O_RDONLY | O_DIRECTORY);
    if (fd < 0)
      _exit(3);
    char b[16];
    snprintf(b, sizeof b, "%d", fd);
    execl(
        "/proc/self/exe",
        "guest",
        "--list-fd",
        "inherit-big",
        "2000",
        b,
        (char*)0);
    _exit(3);
  }
  if (pid < 0 || wait_child(pid, "inherit-big"))
    return 2;
  return 0;
}
#endif

int main(int argc, char** argv) {
  if (argc == 5 && !strcmp(argv[1], "--list"))
    return list_fd(
        open(argv[4], O_RDONLY | O_DIRECTORY), argv[2], atol(argv[3]));
  if (argc == 5 && !strcmp(argv[1], "--list-fd"))
    return list_fd(atoi(argv[4]), argv[2], atol(argv[3]));
  if (argc == 2 && !strcmp(argv[1], "--report-order"))
    report_order = 1;
  else if (argc != 1) {
    fprintf(stderr, "unknown arguments\n");
    return 2;
  }
  char root[] = "/tmp/directory_exec_inherit_XXXXXX";
  if (!mkdtemp(root) || chdir(root)) {
    perror("mkdtemp/chdir");
    return 2;
  }
  make_dir("dir-small", 20);
  make_dir("dir-big", 2000);
  if (list_fd(
          open("dir-small", O_RDONLY | O_DIRECTORY), "direct-small", 20) ||
      list_fd(open("dir-big", O_RDONLY | O_DIRECTORY), "direct-big", 2000))
    return 2;
#ifdef DIRECTORY_EXEC_CASES
  return exec_cases();
#else
  return 0;
#endif
}
