/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A process's blocking read of a pseudo-terminal master returns the bytes a
 * child writes to the slave 100 ms later, as podman's conmon reads the console
 * master crun hands it while the container's shell writes the slave. On Linux
 * the read waits in n_tty_read until the line discipline has input. Usage:
 * pty_read_beside_writer direct|received, where "received" reads a copy of the
 * master that came through SCM_RIGHTS. Prints "<mode> master read 7 bytes"
 * ("hello\n" becomes "hello\r\n" through the terminal's output processing).
 */

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int pass_fd(int fd) {
  int sv[2];
  if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv)) return -1;
  char byte = 'x', control[CMSG_SPACE(sizeof(int))];
  struct iovec iov = {&byte, 1};
  struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof control};
  struct cmsghdr* c = CMSG_FIRSTHDR(&msg);
  c->cmsg_level = SOL_SOCKET; c->cmsg_type = SCM_RIGHTS; c->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(c), &fd, sizeof(int));
  if (sendmsg(sv[0], &msg, 0) != 1) return -1;
  memset(control, 0, sizeof control);
  if (recvmsg(sv[1], &msg, 0) != 1) return -1;
  int got;
  memcpy(&got, CMSG_DATA(CMSG_FIRSTHDR(&msg)), sizeof(int));
  return got;
}

int main(int argc, char** argv) {
  int received = argc > 1 && strcmp(argv[1], "received") == 0;
  int master = posix_openpt(O_RDWR | O_NOCTTY);
  if (master < 0 || grantpt(master) || unlockpt(master)) { perror("pty"); return 2; }
  char slave_path[64];
  snprintf(slave_path, sizeof slave_path, "%s", ptsname(master));
  int fd = received ? pass_fd(master) : master;
  if (fd < 0) { perror("pass"); return 2; }
  pid_t child = fork();
  if (child == 0) {
    int slave = open(slave_path, O_RDWR | O_NOCTTY);
    struct timespec t = {0, 100 * 1000 * 1000};
    nanosleep(&t, NULL);
    if (write(slave, "hello\n", 6) != 6) _exit(3);
    _exit(0);
  }
  char buf[64];
  ssize_t n = read(fd, buf, sizeof buf);
  printf("%s master read %zd bytes\n", received ? "received" : "direct", n);
  waitpid(child, NULL, 0);
  return n > 0 ? 0 : 1;
}
