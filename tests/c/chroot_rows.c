/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * chroot(2), row by row, as Linux defines it (fs/open.c ksys_chroot and the
 * root fs/namei.c lookups use). Run it as `chroot_rows DIR MODE`, with DIR a
 * fresh scratch directory (it is created) and MODE one of
 *
 *   identity  chroot("/") succeeds and changes nothing;
 *   errors    ENOENT, ENOTDIR, an empty name, EFAULT, and, once the
 *             capabilities are dropped, EACCES without search permission and
 *             EPERM without CAP_SYS_CHROOT;
 *   rows      the root changes: absolute names, `..` at the root, absolute
 *             symbolic links, the working directory and a descriptor from
 *             before the chroot, getcwd, creation and removal, fork, and an
 *             exec of a dynamically linked program found, with its loader and
 *             libc, below the new root.
 *
 * Each row prints one line; Linux prints, for example:
 *   rows: marker=root
 */

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <linux/capability.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static const char* err(int value) {
  return value == 0 ? "0" : strerrorname_np(value);
}

/* The raw getcwd, which prints "(unreachable)" for a directory outside the
 * root where glibc's getcwd fails. */
static void print_cwd(const char* label) {
  char buffer[4096];
  long rc = syscall(SYS_getcwd, buffer, sizeof(buffer));
  printf("%s: getcwd=%s\n", label, rc < 0 ? err(errno) : buffer);
}

static void write_file(const char* path, const char* text) {
  int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
  if (fd < 0 || write(fd, text, strlen(text)) != (ssize_t)strlen(text)) {
    printf("setup: write %s failed: %s\n", path, err(errno));
    exit(1);
  }
  close(fd);
}

static void copy_file(const char* from, const char* to, mode_t mode) {
  int in = open(from, O_RDONLY | O_CLOEXEC);
  int out = open(to, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, mode);
  if (in < 0 || out < 0) {
    printf("setup: copy %s failed: %s\n", from, err(errno));
    exit(1);
  }
  char buffer[65536];
  ssize_t n;
  while ((n = read(in, buffer, sizeof(buffer))) > 0) {
    if (write(out, buffer, n) != n) {
      printf("setup: copy %s failed: %s\n", from, err(errno));
      exit(1);
    }
  }
  close(in);
  close(out);
}

/* The first line of `path`, or the errno name of the failure to read it. */
static const char* first_line(const char* path) {
  static char buffer[256];
  int fd = open(path, O_RDONLY | O_CLOEXEC);
  if (fd < 0) {
    return err(errno);
  }
  ssize_t n = read(fd, buffer, sizeof(buffer) - 1);
  close(fd);
  if (n < 0) {
    return err(errno);
  }
  buffer[n] = 0;
  buffer[strcspn(buffer, "\n")] = 0;
  return buffer;
}

static int set_effective_capabilities(unsigned long long keep_mask) {
  struct __user_cap_header_struct header = {_LINUX_CAPABILITY_VERSION_3, 0};
  struct __user_cap_data_struct data[2];
  if (syscall(SYS_capget, &header, data) != 0) {
    return -1;
  }
  data[0].effective &= (unsigned)keep_mask;
  data[1].effective &= (unsigned)(keep_mask >> 32);
  return (int)syscall(SYS_capset, &header, data);
}

static int identity(const char* dir) {
  char path[4096];
  snprintf(path, sizeof(path), "%s/identity", dir);
  write_file(path, "identity\n");
  int rc = chroot("/");
  printf("identity: chroot=%s\n", err(rc == 0 ? 0 : errno));
  printf("identity: same-root=%s\n", first_line(path));
  print_cwd("identity");
  return rc == 0 ? 0 : 1;
}

static int errors(const char* dir) {
  char path[4096];
  int rc = chroot("/nonexistent-chroot-rows");
  printf("errors: missing=%s\n", err(rc == 0 ? 0 : errno));
  snprintf(path, sizeof(path), "%s/file", dir);
  write_file(path, "file\n");
  rc = chroot(path);
  printf("errors: file=%s\n", err(rc == 0 ? 0 : errno));
  rc = chroot("");
  printf("errors: empty=%s\n", err(rc == 0 ? 0 : errno));
  rc = (int)syscall(SYS_chroot, (char*)8);
  printf("errors: fault=%s\n", err(rc == 0 ? 0 : errno));
  snprintf(path, sizeof(path), "%s/closed", dir);
  if (mkdir(path, 0600) != 0 && errno != EEXIST) {
    printf("setup: mkdir failed: %s\n", err(errno));
    return 1;
  }
  pid_t child = fork();
  if (child == 0) {
    /* Without CAP_DAC_OVERRIDE and CAP_DAC_READ_SEARCH, a directory that
     * grants no search permission cannot become the root. */
    unsigned long long keep = ~((1ULL << CAP_DAC_OVERRIDE) | (1ULL << CAP_DAC_READ_SEARCH));
    if (set_effective_capabilities(keep) != 0) {
      printf("errors: capset failed: %s\n", err(errno));
      _exit(1);
    }
    int closed = chroot(path);
    printf("errors: no-search=%s\n", err(closed == 0 ? 0 : errno));
    _exit(0);
  }
  waitpid(child, NULL, 0);
  child = fork();
  if (child == 0) {
    if (set_effective_capabilities(~(1ULL << CAP_SYS_CHROOT)) != 0) {
      printf("errors: capset failed: %s\n", err(errno));
      _exit(1);
    }
    int denied = chroot(dir);
    printf("errors: no-capability=%s\n", err(denied == 0 ? 0 : errno));
    _exit(0);
  }
  waitpid(child, NULL, 0);
  return 0;
}

static int inside(void) {
  /* Run by exec from below the new root, which the exec kept. */
  print_cwd("inside");
  printf("inside: marker=%s\n", first_line("/marker"));
  struct stat st;
  printf("inside: loader=%s\n", err(stat("/lib64/ld-linux-x86-64.so.2", &st) == 0 ? 0 : errno));
  return 0;
}

static int rows(const char* dir, const char* self) {
  char path[4096], outside[4096], root[4096];
  snprintf(root, sizeof(root), "%s/root", dir);
  snprintf(outside, sizeof(outside), "%s/outside", dir);
  snprintf(path, sizeof(path), "%s/root/sub", dir);
  if (mkdir(root, 0755) || mkdir(path, 0755)) {
    printf("setup: mkdir failed: %s\n", err(errno));
    return 1;
  }
  snprintf(path, sizeof(path), "%s/root/lib64", dir);
  mkdir(path, 0755);
  snprintf(path, sizeof(path), "%s/root/marker", dir);
  write_file(path, "root\n");
  write_file(outside, "outside\n");
  snprintf(path, sizeof(path), "%s/root/sub/abs", dir);
  if (symlink("/marker", path) != 0) {
    printf("setup: symlink failed: %s\n", err(errno));
    return 1;
  }
  snprintf(path, sizeof(path), "%s/root/prog", dir);
  copy_file(self, path, 0755);
  snprintf(path, sizeof(path), "%s/root/lib64/ld-linux-x86-64.so.2", dir);
  copy_file("/lib64/ld-linux-x86-64.so.2", path, 0755);
  snprintf(path, sizeof(path), "%s/root/lib64/libc.so.6", dir);
  copy_file("/lib64/libc.so.6", path, 0755);
  if (chdir(dir) != 0) {
    printf("setup: chdir failed: %s\n", err(errno));
    return 1;
  }
  int before = open(".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);

  if (chroot(root) != 0) {
    printf("rows: chroot=%s\n", err(errno));
    return 1;
  }
  printf("rows: chroot=0\n");
  printf("rows: marker=%s\n", first_line("/marker"));
  printf("rows: dotdot=%s\n", first_line("/../../marker"));
  printf("rows: absolute-link=%s\n", first_line("/sub/abs"));
  printf("rows: old-path=%s\n", first_line(outside));
  /* The working directory stays where it was, outside the new root. */
  print_cwd("rows");
  printf("rows: cwd-relative=%s\n", first_line("outside"));
  /* A descriptor from before the chroot still reaches outside it. */
  int fd = openat(before, "outside", O_RDONLY | O_CLOEXEC);
  char buffer[64] = {0};
  ssize_t n = fd < 0 ? -1 : read(fd, buffer, sizeof(buffer) - 1);
  if (n > 0) {
    buffer[strcspn(buffer, "\n")] = 0;
  }
  printf("rows: before-fd=%s\n", n > 0 ? buffer : err(errno));
  if (fd >= 0) {
    close(fd);
  }
  if (chdir("/") != 0) {
    printf("rows: chdir=%s\n", err(errno));
    return 1;
  }
  print_cwd("rows-root");
  printf("rows: relative=%s\n", first_line("sub/../marker"));
  if (chdir("..") != 0) {
    printf("rows: chdir-up=%s\n", err(errno));
  }
  print_cwd("rows-up");
  if (chdir("/sub") != 0) {
    printf("rows: chdir-sub=%s\n", err(errno));
  }
  print_cwd("rows-sub");
  printf("rows: sub-dotdot=%s\n", first_line("../../../marker"));
  /* Creation, renaming and removal stay below the root. */
  write_file("/created", "created\n");
  printf("rows: mkdir=%s\n", err(mkdir("/made", 0755) == 0 ? 0 : errno));
  printf("rows: rename=%s\n", err(rename("/created", "/made/moved") == 0 ? 0 : errno));
  printf("rows: moved=%s\n", first_line("/made/moved"));
  printf("rows: link=%s\n", err(link("/made/moved", "/linked") == 0 ? 0 : errno));
  printf("rows: unlink=%s\n", err(unlink("/linked") == 0 ? 0 : errno));
  printf("rows: unlink2=%s\n", err(unlink("/made/moved") == 0 ? 0 : errno));
  printf("rows: rmdir=%s\n", err(rmdir("/made") == 0 ? 0 : errno));
  struct stat st;
  printf("rows: stat-outside=%s\n", err(stat(outside, &st) == 0 ? 0 : errno));
  printf("rows: access=%s\n", err(access("/marker", R_OK) == 0 ? 0 : errno));
  char link_text[64] = {0};
  ssize_t length = readlink("/sub/abs", link_text, sizeof(link_text) - 1);
  printf("rows: readlink=%s\n", length < 0 ? err(errno) : link_text);
  length = readlink("/proc/self/root", link_text, sizeof(link_text) - 1);
  printf("rows: proc-root=%s\n", length < 0 ? err(errno) : link_text);
  fflush(stdout);
  pid_t child = fork();
  if (child == 0) {
    printf("rows: fork-marker=%s\n", first_line("/marker"));
    fflush(stdout);
    _exit(0);
  }
  int status = 0;
  waitpid(child, &status, 0);
  char* const args[] = {"/prog", (char*)dir, "inside", NULL};
  fflush(stdout);
  execv("/prog", args);
  printf("rows: exec=%s\n", err(errno));
  return 1;
}

int main(int argc, char** argv) {
  if (argc != 3) {
    fprintf(stderr, "usage: %s DIR identity|errors|rows\n", argv[0]);
    return 2;
  }
  setvbuf(stdout, NULL, _IONBF, 0);
  if (strcmp(argv[2], "inside") == 0) {
    return inside();
  }
  if (mkdir(argv[1], 0755) != 0 && errno != EEXIST) {
    printf("setup: mkdir %s failed: %s\n", argv[1], err(errno));
    return 1;
  }
  if (strcmp(argv[2], "identity") == 0) {
    return identity(argv[1]);
  }
  if (strcmp(argv[2], "errors") == 0) {
    return errors(argv[1]);
  }
  if (strcmp(argv[2], "rows") == 0) {
    char self[4096];
    if (realpath(argv[0], self) == NULL) {
      printf("setup: realpath failed: %s\n", err(errno));
      return 1;
    }
    return rows(argv[1], self);
  }
  fprintf(stderr, "unknown mode %s\n", argv[2]);
  return 2;
}
