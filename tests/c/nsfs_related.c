/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// NS_GET_PARENT and NS_GET_USERNS (fs/nsfs.c, ns_ioctl) on the namespace
// files of the caller and of children in a new PID or user namespace. Each
// line names the namespace a returned descriptor shows (by comparing its
// fstat inode, and its /proc/self/fd link, with the caller's own namespace
// links) or the errno, never a number, so a run in a container
// (unshare -Urmuipnf --mount-proc) prints the same text as one under Hermit.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/nsfs.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static const char* errno_name(int error) {
  switch (error) {
    case EPERM:
      return "EPERM";
    case EINVAL:
      return "EINVAL";
    case ENOTTY:
      return "ENOTTY";
    case EBADF:
      return "EBADF";
    case ENOENT:
      return "ENOENT";
    default:
      return "another errno";
  }
}

static ino_t inode_of_path(const char* path) {
  struct stat st;
  if (stat(path, &st) != 0) {
    return 0;
  }
  return st.st_ino;
}

static int same_link(const char* a, const char* b) {
  char left[64] = {0};
  char right[64] = {0};
  if (readlink(a, left, sizeof(left) - 1) <= 0 ||
      readlink(b, right, sizeof(right) - 1) <= 0) {
    return 0;
  }
  return strcmp(left, right) == 0;
}

// The name of the caller's own namespace link `ns/<kind>` whose inode `ino`
// is, among the kinds a related namespace can be.
static const char* own_namespace_named(ino_t ino) {
  static const char* kinds[] = {"user", "pid"};
  for (size_t i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
    char path[64];
    snprintf(path, sizeof(path), "/proc/self/ns/%s", kinds[i]);
    if (inode_of_path(path) == ino) {
      return kinds[i];
    }
  }
  return NULL;
}

// Ask `request` of `path`'s namespace file and print what it gave. The
// descriptor it returns is compared with the caller's own namespace links,
// through fstat and through its /proc/self/fd link, and with `other`, a
// namespace link it must differ from (or NULL).
static int ask(const char* label, const char* path, unsigned long request, const char* other) {
  int fd = open(path, O_RDONLY | O_CLOEXEC);
  if (fd < 0) {
    printf("%s: open %s\n", label, errno_name(errno));
    return -1;
  }
  int related = ioctl(fd, request);
  int error = errno;
  close(fd);
  if (related < 0) {
    printf("%s: %s\n", label, errno_name(error));
    return -1;
  }
  struct stat st;
  if (fstat(related, &st) != 0) {
    printf("%s: fstat %s\n", label, errno_name(errno));
    close(related);
    return -1;
  }
  const char* named = own_namespace_named(st.st_ino);
  char fd_link[64];
  snprintf(fd_link, sizeof(fd_link), "/proc/self/fd/%d", related);
  char own_link[64];
  snprintf(own_link, sizeof(own_link), "/proc/self/ns/%s", named ? named : "user");
  int flags = fcntl(related, F_GETFD);
  printf(
      "%s: the caller's own %s namespace, link %s, %s%s\n",
      label,
      named ? named : "(no)",
      named && same_link(fd_link, own_link) ? "agrees" : "differs",
      flags >= 0 && (flags & FD_CLOEXEC) ? "close-on-exec" : "inherited",
      other && inode_of_path(other) == st.st_ino ? ", but the same as the child's" : "");
  return related;
}

static void own_namespaces(const char* who) {
  char label[96];
  static const char* parentless[] = {"uts", "ipc", "net", "mnt", "cgroup", "time"};
  snprintf(label, sizeof(label), "%s pid NS_GET_PARENT", who);
  ask(label, "/proc/self/ns/pid", NS_GET_PARENT, NULL);
  snprintf(label, sizeof(label), "%s user NS_GET_PARENT", who);
  ask(label, "/proc/self/ns/user", NS_GET_PARENT, NULL);
  snprintf(label, sizeof(label), "%s user NS_GET_USERNS", who);
  ask(label, "/proc/self/ns/user", NS_GET_USERNS, NULL);
  for (size_t i = 0; i < sizeof(parentless) / sizeof(parentless[0]); i++) {
    char path[64];
    snprintf(path, sizeof(path), "/proc/self/ns/%s", parentless[i]);
    snprintf(label, sizeof(label), "%s %s NS_GET_PARENT", who, parentless[i]);
    ask(label, path, NS_GET_PARENT, NULL);
  }
  static const char* owned[] = {"uts", "ipc", "pid", "net", "mnt", "cgroup", "time"};
  for (size_t i = 0; i < sizeof(owned) / sizeof(owned[0]); i++) {
    char path[64];
    snprintf(path, sizeof(path), "/proc/self/ns/%s", owned[i]);
    snprintf(label, sizeof(label), "%s %s NS_GET_USERNS", who, owned[i]);
    ask(label, path, NS_GET_USERNS, NULL);
  }
}

// A child in a new namespace (`flags`) waits on `gate` while its parent asks
// about its namespace files, then asks about its own and exits.
static void child_in(unsigned long flags, const char* kind, const char* name) {
  int gate[2];
  int done[2];
  if (pipe(gate) != 0 || pipe(done) != 0) {
    perror("pipe");
    exit(1);
  }
  pid_t child = (pid_t)syscall(SYS_clone, flags | SIGCHLD, NULL, NULL, NULL, NULL);
  if (child < 0) {
    printf("%s child: clone %s\n", name, errno_name(errno));
    return;
  }
  if (child == 0) {
    char byte;
    close(gate[1]);
    close(done[0]);
    if (read(gate[0], &byte, 1) != 1) {
      _exit(1);
    }
    char who[64];
    snprintf(who, sizeof(who), "%s child's own", name);
    char label[96];
    snprintf(label, sizeof(label), "%s %s NS_GET_PARENT", who, kind);
    char path[64];
    snprintf(path, sizeof(path), "/proc/self/ns/%s", kind);
    ask(label, path, NS_GET_PARENT, NULL);
    snprintf(label, sizeof(label), "%s uts NS_GET_USERNS", who);
    ask(label, "/proc/self/ns/uts", NS_GET_USERNS, NULL);
    fflush(stdout);
    _exit(0);
  }
  close(gate[0]);
  close(done[1]);
  char path[64];
  char label[96];
  snprintf(path, sizeof(path), "/proc/%d/ns/%s", child, kind);
  snprintf(label, sizeof(label), "%s child's %s NS_GET_PARENT", name, kind);
  int parent = ask(label, path, NS_GET_PARENT, path);
  if (parent >= 0) {
    // The descriptor NS_GET_PARENT returned is itself a namespace file.
    int again = ioctl(parent, NS_GET_PARENT);
    printf(
        "%s child's %s parent's NS_GET_PARENT: %s\n",
        name,
        kind,
        again < 0 ? errno_name(errno) : "a descriptor");
    if (again >= 0) {
      close(again);
    }
    close(parent);
  }
  snprintf(label, sizeof(label), "%s child's %s NS_GET_USERNS", name, kind);
  int owner = ask(label, path, NS_GET_USERNS, path);
  if (owner >= 0) {
    close(owner);
  }
  snprintf(path, sizeof(path), "/proc/%d/ns/uts", child);
  snprintf(label, sizeof(label), "%s child's uts NS_GET_USERNS", name);
  owner = ask(label, path, NS_GET_USERNS, NULL);
  if (owner >= 0) {
    close(owner);
  }
  fflush(stdout);
  if (write(gate[1], "x", 1) != 1) {
    perror("write");
  }
  close(gate[1]);
  int status;
  if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
    printf("%s child: did not exit 0\n", name);
  }
}

// A child that moves itself into a new user namespace and a new UTS
// namespace, which that user namespace owns, asks about its own.
static void unsharing_child(void) {
  pid_t child = fork();
  if (child < 0) {
    printf("unsharing child: fork %s\n", errno_name(errno));
    return;
  }
  if (child == 0) {
    if (unshare(CLONE_NEWUSER | CLONE_NEWUTS) != 0) {
      printf("unsharing child: unshare %s\n", errno_name(errno));
      _exit(0);
    }
    ask("unsharing child's own uts NS_GET_USERNS", "/proc/self/ns/uts", NS_GET_USERNS, NULL);
    ask("unsharing child's own user NS_GET_PARENT", "/proc/self/ns/user", NS_GET_PARENT, NULL);
    _exit(0);
  }
  int status;
  if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
    printf("unsharing child: did not exit 0\n");
  }
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  own_namespaces("own");
  child_in(CLONE_NEWPID, "pid", "new-pid");
  child_in(CLONE_NEWUSER, "user", "new-user");
  unsharing_child();
  return 0;
}
