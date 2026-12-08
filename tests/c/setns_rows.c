/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// setns_rows.c: setns(2) through the nsfs files of namespace links, row by
// row, run as root in a container (Hermit's, or `unshare -Ur` natively),
// in namespaces it first makes for itself; also through such a file a child
// sent by SCM_RIGHTS, which names the namespace the child opened.
// Each row prints its name and Linux's answer; values that differ between
// hosts (host names, namespace inode numbers) are only compared, never
// printed.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/capability.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static const char* answer(int r) {
  static char buf[64];
  if (r == 0) {
    return "0";
  }
  snprintf(buf, sizeof buf, "-1 %s", strerror(errno));
  return buf;
}

static void must(int ok, const char* what) {
  if (!ok) {
    perror(what);
    exit(1);
  }
}

static void link_of(const char* name, char* out, size_t len) {
  char path[64];
  snprintf(path, sizeof path, "/proc/self/ns/%s", name);
  ssize_t n = readlink(path, out, len - 1);
  must(n > 0, "readlink");
  out[n] = 0;
}

static int open_ns(const char* name) {
  char path[64];
  snprintf(path, sizeof path, "/proc/self/ns/%s", name);
  int fd = open(path, O_RDONLY | O_CLOEXEC);
  must(fd >= 0, "open ns");
  return fd;
}

static void hostname_is(const char* row, const char* expected) {
  char buf[256] = {0};
  must(gethostname(buf, sizeof buf - 1) == 0, "gethostname");
  printf("%s: hostname is the namespace's own: %s\n", row, strcmp(buf, expected) == 0 ? "yes" : "no");
}

// Send `fd` over the stream socket `socket` by SCM_RIGHTS, and receive one.
static void send_fd(int socket, int fd) {
  char byte = 'n';
  struct iovec io = {.iov_base = &byte, .iov_len = 1};
  union {
    char buf[CMSG_SPACE(sizeof(int))];
    struct cmsghdr align;
  } control;
  memset(&control, 0, sizeof control);
  struct msghdr msg = {
      .msg_iov = &io, .msg_iovlen = 1, .msg_control = control.buf, .msg_controllen = sizeof control.buf};
  struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
  cmsg->cmsg_level = SOL_SOCKET;
  cmsg->cmsg_type = SCM_RIGHTS;
  cmsg->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(cmsg), &fd, sizeof fd);
  must(sendmsg(socket, &msg, 0) == 1, "sendmsg");
}

static int recv_fd(int socket) {
  char byte;
  struct iovec io = {.iov_base = &byte, .iov_len = 1};
  union {
    char buf[CMSG_SPACE(sizeof(int))];
    struct cmsghdr align;
  } control;
  struct msghdr msg = {
      .msg_iov = &io, .msg_iovlen = 1, .msg_control = control.buf, .msg_controllen = sizeof control.buf};
  must(recvmsg(socket, &msg, MSG_CMSG_CLOEXEC) == 1, "recvmsg");
  struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
  must(cmsg != NULL && cmsg->cmsg_type == SCM_RIGHTS, "SCM_RIGHTS");
  int fd;
  memcpy(&fd, CMSG_DATA(cmsg), sizeof fd);
  return fd;
}

// unshare a namespace of `name`/`flag`, then enter the first one again.
static void round_trip(const char* name, int flag) {
  char before[128], inside[128], after[128];
  link_of(name, before, sizeof before);
  int fd = open_ns(name);
  must(unshare(flag) == 0, "unshare");
  link_of(name, inside, sizeof inside);
  int r = setns(fd, flag);
  printf("setns back into the first %s namespace: %s\n", name, answer(r));
  link_of(name, after, sizeof after);
  printf(
      "  %s link: new one differs %s, after setns the first %s\n",
      name,
      strcmp(before, inside) != 0 ? "yes" : "no",
      strcmp(before, after) == 0 ? "again" : "NOT again");
  close(fd);
}

int main(void) {
  setvbuf(stdout, NULL, _IOLBF, 0);
  // Namespaces this process's user namespace owns, so that entering them
  // again needs only that namespace's CAP_SYS_ADMIN, natively as in Hermit's
  // container.
  must(unshare(CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWCGROUP | CLONE_NEWNET) == 0, "unshare");
  char first_host[256] = {0};
  must(gethostname(first_host, sizeof first_host - 1) == 0, "gethostname");

  // UTS: two namespaces, entered in turn by their descriptors.
  int uts0 = open_ns("uts");
  must(unshare(CLONE_NEWUTS) == 0, "unshare uts");
  must(sethostname("inner", 5) == 0, "sethostname");
  int uts1 = open_ns("uts");
  printf("setns(uts0, CLONE_NEWUTS): %s\n", answer(setns(uts0, CLONE_NEWUTS)));
  hostname_is("  after it", first_host);
  printf("setns(uts1, 0): %s\n", answer(setns(uts1, 0)));
  hostname_is("  after it", "inner");

  // A child enters its parent's namespace from one of its own.
  pid_t child = fork();
  must(child >= 0, "fork");
  if (child == 0) {
    must(unshare(CLONE_NEWUTS) == 0, "child unshare");
    must(sethostname("child", 5) == 0, "child sethostname");
    printf("child setns(uts0, CLONE_NEWUTS): %s\n", answer(setns(uts0, CLONE_NEWUTS)));
    hostname_is("  child after it", first_host);
    exit(76);
  }
  int status = 0;
  must(waitpid(child, &status, 0) == child, "waitpid");
  printf("child status: %d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  hostname_is("parent still", "inner");

  // A namespace file a child opened and sent by SCM_RIGHTS names the
  // child's namespace, which outlives the child.
  int pair[2];
  must(socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, pair) == 0, "socketpair");
  child = fork();
  must(child >= 0, "fork");
  if (child == 0) {
    must(unshare(CLONE_NEWUTS) == 0, "child unshare");
    must(sethostname("sent", 4) == 0, "child sethostname");
    send_fd(pair[1], open_ns("uts"));
    exit(0);
  }
  int received = recv_fd(pair[0]);
  must(waitpid(child, &status, 0) == child, "waitpid");
  printf(
      "setns(uts received by SCM_RIGHTS, CLONE_NEWUTS): %s\n",
      answer(setns(received, CLONE_NEWUTS)));
  hostname_is("  after it", "sent");
  must(setns(uts1, CLONE_NEWUTS) == 0, "setns(uts1)");
  close(received);
  close(pair[0]);
  close(pair[1]);

  // Linux's errors before any change.
  printf("setns(uts1, CLONE_NEWIPC): %s\n", answer(setns(uts1, CLONE_NEWIPC)));
  int regular = open("/proc/self/ns", O_RDONLY | O_DIRECTORY);
  must(regular >= 0, "open dir");
  printf("setns(directory, 0): %s\n", answer(setns(regular, 0)));
  close(regular);
  printf("setns(closed fd, 0): %s\n", answer(setns(999, 0)));

  // Without CAP_SYS_ADMIN: EPERM, and nothing changes.
  child = fork();
  must(child >= 0, "fork");
  if (child == 0) {
    struct __user_cap_header_struct hdr = {_LINUX_CAPABILITY_VERSION_3, 0};
    struct __user_cap_data_struct data[2];
    memset(data, 0, sizeof data);
    must(syscall(SYS_capget, &hdr, data) == 0, "capget");
    data[0].effective &= ~(1u << CAP_SYS_ADMIN);
    must(syscall(SYS_capset, &hdr, data) == 0, "capset");
    printf("without CAP_SYS_ADMIN, setns(uts0, CLONE_NEWUTS): %s\n", answer(setns(uts0, CLONE_NEWUTS)));
    hostname_is("  still", "inner");
    exit(0);
  }
  must(waitpid(child, &status, 0) == child, "waitpid");

  // The kinds the kernel holds.
  round_trip("ipc", CLONE_NEWIPC);
  round_trip("cgroup", CLONE_NEWCGROUP);
  round_trip("net", CLONE_NEWNET);
  printf("done\n");
  return 0;
}
