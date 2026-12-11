/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * The ioctls that set or read a descriptor's asynchronous-I/O owner or mode,
 * or read a terminal's line discipline, each once, printing its result. None
 * of them arms a signal producer.
 *
 * Usage: record_replay_async_ioctls [failing]
 *
 * With no argument:
 * - on one end of an AF_UNIX socketpair, FIOSETOWN and SIOCSPGRP with no
 *   owner (0, which removes it), then the owner queries FIOGETOWN and
 *   SIOCGPGRP, each into an int that starts at -1;
 * - on a pipe's read end, FIOASYNC 0 (O_ASYNC is clear already, so the
 *   kernel calls nothing);
 * - on a pseudoterminal's slave, TIOCGETD into an int that starts at -1.
 * With "failing", only calls Linux refuses: the socket-only FIOSETOWN on a
 * pipe and TIOCGETD on a pipe, both ENOTTY.
 *
 * Each line is "WHAT: rc=R errno=E" or, for a query, "WHAT: rc=R value=V".
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

#ifndef FIOSETOWN
#define FIOSETOWN 0x8901
#endif
#ifndef SIOCSPGRP
#define SIOCSPGRP 0x8902
#endif
#ifndef FIOGETOWN
#define FIOGETOWN 0x8903
#endif
#ifndef SIOCGPGRP
#define SIOCGPGRP 0x8904
#endif

static const char* errno_name(int error) {
  switch (error) {
    case 0:
      return "0";
    case ENOTTY:
      return "ENOTTY";
    case EFAULT:
      return "EFAULT";
    default:
      return strerror(error);
  }
}

static void report(const char* what, int rc) {
  printf("%s: rc=%d errno=%s\n", what, rc, errno_name(rc == 0 ? 0 : errno));
}

static void query(const char* what, int fd, unsigned long request) {
  int value = -1;
  int rc = ioctl(fd, request, &value);
  printf("%s: rc=%d value=%d\n", what, rc, value);
}

static void die(const char* what) {
  printf("setup failed: %s: %s\n", what, strerror(errno));
  exit(1);
}

int main(int argc, char** argv) {
  int pipe_fds[2];
  if (pipe(pipe_fds) != 0) {
    die("pipe");
  }
  if (argc == 2 && strcmp(argv[1], "failing") == 0) {
    int owner = getpid();
    report("FIOSETOWN(pid) on a pipe", ioctl(pipe_fds[0], FIOSETOWN, &owner));
    int discipline = -1;
    report("TIOCGETD on a pipe", ioctl(pipe_fds[0], TIOCGETD, &discipline));
    return 0;
  }
  int sockets[2];
  if (socketpair(AF_UNIX, SOCK_STREAM, 0, sockets) != 0) {
    die("socketpair");
  }
  int none = 0;
  report("FIOSETOWN(0) on a socket", ioctl(sockets[0], FIOSETOWN, &none));
  report("SIOCSPGRP(0) on a socket", ioctl(sockets[0], SIOCSPGRP, &none));
  query("FIOGETOWN on that socket", sockets[0], FIOGETOWN);
  query("SIOCGPGRP on that socket", sockets[0], SIOCGPGRP);
  int off = 0;
  report("FIOASYNC(0) on a pipe", ioctl(pipe_fds[0], FIOASYNC, &off));
  int master = posix_openpt(O_RDWR | O_NOCTTY | O_CLOEXEC);
  if (master < 0 || grantpt(master) != 0 || unlockpt(master) != 0) {
    die("posix_openpt");
  }
  const char* slave_name = ptsname(master);
  int slave = slave_name ? open(slave_name, O_RDWR | O_NOCTTY | O_CLOEXEC) : -1;
  if (slave < 0) {
    die("open the pseudoterminal slave");
  }
  query("TIOCGETD on a pseudoterminal slave", slave, TIOCGETD);
  return 0;
}
