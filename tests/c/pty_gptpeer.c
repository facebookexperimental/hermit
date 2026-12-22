/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */


/* pty_gptpeer.c: cc -O1 -Wall -Wextra -Werror -std=c11 pty_gptpeer.c -o pty_gptpeer
 *
 * The pty slave returned by ioctl(master, TIOCGPTPEER, ...) is a new
 * descriptor the guest did not open: its first read, write, fcntl and
 * close must succeed, not answer EBADF
 * (https://github.com/rrnewton/hermit/issues/555). Like a slave opened
 * by path it is a stream: a blocking read returns the bytes available
 * now, and pread answers ESPIPE (issue #556). */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <termios.h>
#include <unistd.h>

#ifndef TIOCGPTPEER
#define TIOCGPTPEER 0x5441
#endif

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  int master = posix_openpt(O_RDWR | O_NOCTTY);
  if (master < 0 || grantpt(master) != 0 || unlockpt(master) != 0) {
    perror("openpt");
    return 1;
  }
  int peer = ioctl(master, TIOCGPTPEER, O_RDWR | O_NOCTTY | O_CLOEXEC);
  if (peer < 0) {
    perror("TIOCGPTPEER");
    return 1;
  }
  errno = 0;
  int fd_flags = fcntl(peer, F_GETFD);
  if (fd_flags < 0 || (fd_flags & FD_CLOEXEC) == 0) {
    printf("pty-gptpeer-cloexec-bad flags=%d errno=%s\n", fd_flags, strerror(errno));
    return 1;
  }
  errno = 0;
  int status = fcntl(peer, F_GETFL);
  if (status < 0 || (status & O_ACCMODE) != O_RDWR) {
    printf("pty-gptpeer-status-bad flags=%d errno=%s\n", status, strerror(errno));
    return 1;
  }
  struct termios t;
  if (tcgetattr(peer, &t) != 0) return 1;
  cfmakeraw(&t);
  if (tcsetattr(peer, TCSANOW, &t) != 0) return 1;
  if (write(master, "abc", 3) != 3) return 1;
  char buf[64];
  memset(buf, 0, sizeof buf);
  ssize_t n = read(peer, buf, sizeof buf);
  if (n != 3 || memcmp(buf, "abc", 3) != 0) {
    printf("pty-gptpeer-read-bad n=%zd\n", n);
    return 1;
  }
  char byte;
  errno = 0;
  if (pread(peer, &byte, 1, 0) != -1 || errno != ESPIPE) {
    printf("pty-gptpeer-pread-bad errno=%d\n", errno);
    return 1;
  }
  if (write(peer, "Q", 1) != 1) return 1;
  memset(buf, 0, sizeof buf);
  n = read(master, buf, sizeof buf);
  if (n != 1 || buf[0] != 'Q') {
    printf("pty-gptpeer-master-read-bad n=%zd\n", n);
    return 1;
  }
  /* TIOCGPTPEER on the slave itself is not a master: EIO, and the guest
   * must see that errno, not a spurious descriptor or EBADF. */
  errno = 0;
  if (ioctl(peer, TIOCGPTPEER, O_RDWR | O_NOCTTY) != -1 || errno != EIO) {
    printf("pty-gptpeer-on-peer-bad errno=%d\n", errno);
    return 1;
  }
  /* Linux reads an ioctl request as unsigned int, so high bits in the
   * register still name TIOCGPTPEER: that peer must work too, read and
   * written like the first. */
  long spelled = (long)(0x100000000UL | (unsigned long)TIOCGPTPEER);
  int high = (int)syscall(SYS_ioctl, master, spelled, O_RDWR | O_NOCTTY);
  if (high < 0) {
    printf("pty-gptpeer-high-bits-open-bad errno=%s\n", strerror(errno));
    return 1;
  }
  if (write(master, "hi", 2) != 2) return 1;
  memset(buf, 0, sizeof buf);
  errno = 0;
  n = read(high, buf, sizeof buf);
  if (n != 2 || memcmp(buf, "hi", 2) != 0) {
    printf("pty-gptpeer-high-bits-read-bad n=%zd errno=%s\n", n, strerror(errno));
    return 1;
  }
  if (close(high) != 0) return 1;
  if (close(peer) != 0 || close(master) != 0) return 1;
  printf("pty-gptpeer-ok\n");
  return 0;
}
