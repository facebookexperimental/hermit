/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * pivot_root into a root with no /proc, then the calls a backend may serve
 * through its own /proc: getcwd and chdir, a link that follows a symbolic
 * link, a pipe, an epoll, and an exec of a program in the new root. And a
 * bind of a TCP socket to an ephemeral port, for which Hermit reads the
 * host's /proc/sys/net/ipv4/ip_local_port_range: a host path, which the
 * guest's root must not hide where Hermit's tool runs on the guest's own
 * thread (KVM).
 *
 * Usage: pivot_root_without_proc DIR
 *
 * Builds DIR/new as a small root holding this program and every shared
 * object it loaded, its dynamic loader among them, each at the path it was
 * loaded from (dl_iterate_phdr), wherever the system keeps them: /lib64 on
 * a usual distribution, /nix/store in the pinned validation root. It makes
 * DIR/new the root with unshare(CLONE_NEWNS), a private tree, a bind of
 * DIR/new onto itself and pivot_root(".", "old"), and prints one line per
 * step. Run it as a child of a shell: a backend may refuse the
 * run's first process its own mount namespace. Linux prints:
 *   proc: absent
 *   cwd: /
 *   sub: /sub
 *   link: 0 data
 *   pipe: hi
 *   epoll: 0
 *   bind: 0 assigned
 *   after exec: cwd=/
 */

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <link.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <netinet/in.h>
#include <sys/epoll.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static void fail(const char* what) {
  printf("%s: %s\n", what, strerror(errno));
  exit(1);
}

static void copy(const char* from, const char* to, mode_t mode) {
  int in = open(from, O_RDONLY | O_CLOEXEC);
  if (in < 0) {
    fail(from);
  }
  int out = open(to, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, mode);
  if (out < 0) {
    fail(to);
  }
  char buffer[65536];
  for (;;) {
    ssize_t n = read(in, buffer, sizeof(buffer));
    if (n < 0) {
      fail("read");
    }
    if (n == 0) {
      break;
    }
    if (write(out, buffer, (size_t)n) != n) {
      fail("write");
    }
  }
  close(in);
  close(out);
}

static void path(char* out, size_t size, const char* dir, const char* name) {
  if ((size_t)snprintf(out, size, "%s/%s", dir, name) >= size) {
    errno = ENAMETOOLONG;
    fail(name);
  }
}

/* Create every directory above `file`, as mkdir -p of its parent. */
static void make_parents(const char* file) {
  char directory[1024];
  if (snprintf(directory, sizeof(directory), "%s", file) >= (int)sizeof(directory)) {
    errno = ENAMETOOLONG;
    fail(file);
  }
  for (char* at = directory + 1; *at != '\0'; at++) {
    if (*at != '/') {
      continue;
    }
    *at = '\0';
    if (mkdir(directory, 0755) != 0 && errno != EEXIST) {
      fail("mkdir");
    }
    *at = '/';
  }
}

/* dl_iterate_phdr's callback: copy one loaded shared object below the new
 * root (`data`) at the path it was loaded from. The program itself (no
 * name) and the vDSO (no path) are not files to copy. */
static int copy_loaded(struct dl_phdr_info* info, size_t size, void* data) {
  (void)size;
  const char* name = info->dlpi_name;
  if (name == NULL || name[0] != '/') {
    return 0;
  }
  char to[1024];
  if (snprintf(to, sizeof(to), "%s%s", (const char*)data, name) >= (int)sizeof(to)) {
    errno = ENAMETOOLONG;
    fail(name);
  }
  make_parents(to);
  copy(name, to, 0755);
  return 0;
}

int main(int argc, char** argv) {
  char buffer[4096];
  if (argc == 2 && strcmp(argv[1], "after-exec") == 0) {
    if (getcwd(buffer, sizeof(buffer)) == NULL) {
      fail("getcwd after exec");
    }
    printf("after exec: cwd=%s\n", buffer);
    return 0;
  }
  if (argc != 2) {
    fprintf(stderr, "usage: %s DIR\n", argv[0]);
    return 2;
  }
  char new_root[512];
  char name[600];
  path(new_root, sizeof(new_root), argv[1], "new");
  const char* directories[] = {"", "/old", "/sub"};
  if (mkdir(argv[1], 0755) != 0 && errno != EEXIST) {
    fail("mkdir");
  }
  for (size_t i = 0; i < sizeof(directories) / sizeof(directories[0]); i++) {
    snprintf(name, sizeof(name), "%s%s", new_root, directories[i]);
    if (mkdir(name, 0755) != 0 && errno != EEXIST) {
      fail("mkdir");
    }
  }
  path(name, sizeof(name), new_root, "file");
  int file = open(name, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
  if (file < 0 || write(file, "data", 4) != 4) {
    fail("file");
  }
  close(file);
  path(name, sizeof(name), new_root, "sym");
  if (symlink("file", name) != 0) {
    fail("symlink");
  }
  path(name, sizeof(name), new_root, "prog");
  copy("/proc/self/exe", name, 0755);
  dl_iterate_phdr(copy_loaded, new_root);

  if (unshare(CLONE_NEWNS) != 0) {
    fail("unshare");
  }
  if (mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) {
    fail("mount --make-rprivate /");
  }
  if (mount(new_root, new_root, NULL, MS_BIND | MS_REC, NULL) != 0) {
    fail("mount --rbind");
  }
  if (chdir(new_root) != 0) {
    fail("chdir");
  }
  if (syscall(SYS_pivot_root, ".", "old") != 0) {
    fail("pivot_root");
  }

  printf("proc: %s\n", access("/proc/self", F_OK) == 0 ? "present" : "absent");
  if (getcwd(buffer, sizeof(buffer)) == NULL) {
    fail("getcwd");
  }
  printf("cwd: %s\n", buffer);
  if (chdir("sub") != 0 || getcwd(buffer, sizeof(buffer)) == NULL) {
    fail("sub");
  }
  printf("sub: %s\n", buffer);
  if (chdir("/") != 0) {
    fail("chdir /");
  }
  int linked = linkat(AT_FDCWD, "sym", AT_FDCWD, "hard", AT_SYMLINK_FOLLOW);
  int hard = open("hard", O_RDONLY | O_CLOEXEC);
  ssize_t length = hard < 0 ? -1 : read(hard, buffer, 4);
  printf("link: %d %.*s\n", linked, length < 0 ? 0 : (int)length, buffer);
  int pipe_fds[2];
  if (pipe(pipe_fds) != 0 || write(pipe_fds[1], "hi", 2) != 2 ||
      read(pipe_fds[0], buffer, 2) != 2) {
    fail("pipe");
  }
  printf("pipe: %.2s\n", buffer);
  int epoll = epoll_create1(EPOLL_CLOEXEC);
  struct epoll_event event = {.events = EPOLLIN, .data = {.fd = pipe_fds[0]}};
  printf(
      "epoll: %d\n",
      epoll < 0 ? -1 : epoll_ctl(epoll, EPOLL_CTL_ADD, pipe_fds[0], &event));
  int tcp = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
  struct sockaddr_in address = {.sin_family = AF_INET};
  socklen_t address_length = sizeof(address);
  int bound = tcp < 0 ? -1 : bind(tcp, (struct sockaddr*)&address, sizeof(address));
  int named =
      bound < 0 ? -1 : getsockname(tcp, (struct sockaddr*)&address, &address_length);
  printf(
      "bind: %d %s\n",
      bound,
      named == 0 && address.sin_port != 0 ? "assigned" : strerror(errno));
  fflush(stdout);
  execl("/prog", "/prog", "after-exec", (char*)NULL);
  fail("execl");
  return 1;
}
