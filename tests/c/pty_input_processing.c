/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Input written to a pseudo-terminal master that the slave's line discipline
 * acts on (drivers/tty/n_tty.c): its kernel worker echoes it, turns a
 * signal character into a signal, or stops and starts the slave's output.
 * Usage: pty_input_processing MODE, one line out:
 *
 *   echo        the slave's default settings (canonical, ECHO): "hi" written
 *               to the master comes back on the master: "echo read hi".
 *   isig        ECHO off, ISIG on: a child in its own session makes the slave
 *               its controlling terminal and waits for SIGINT; ^C written to
 *               the master sends it: "isig child got SIGINT".
 *   ixon        ECHO off, IXON on: ^S written to the master stops the slave's
 *               output, so a nonblocking write to the slave fails with EAGAIN,
 *               and ^Q restarts it: "ixon stopped EAGAIN restarted 1".
 *   plain       ECHO and ICANON off, ISIG and IXON on (a shell's raw mode):
 *               "abc", which holds no special character, is read from the
 *               slave as written: "plain read abc".
 *   two-writes  raw: "a" and "b" in two writes to the master, then one read
 *               of the slave: "two-writes read ab".
 *
 * The native waits that let the worker act (100 ms) bound nothing but the
 * timing of a native run.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static void sleep_ms(long ms) {
  struct timespec t = {ms / 1000, (ms % 1000) * 1000 * 1000};
  while (nanosleep(&t, &t) != 0) {
  }
}

static void put(int fd, const char* bytes) {
  size_t length = strlen(bytes);
  if (write(fd, bytes, length) != (ssize_t)length) {
    perror("write");
    exit(3);
  }
}

static volatile sig_atomic_t interrupted;
static void on_sigint(int signal) {
  (void)signal;
  interrupted = 1;
}

/*
 * A pseudo-terminal master from a devpts instance of this process's own, in a
 * mount namespace of its own, where it may mount one (as root in Hermit's
 * container, or natively under unshare -Urm): its slaves are then numbered
 * from 0 whatever other ptys the host has, so the slave's name a run logs
 * (/dev/pts/N) is the same in every run. Elsewhere, the host's /dev/ptmx.
 */
static int open_master(void) {
  if (unshare(CLONE_NEWNS) == 0 && mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) == 0 &&
      mount("devpts", "/dev/pts", "devpts", MS_NOSUID | MS_NOEXEC, "newinstance,ptmxmode=0666") ==
          0) {
    return open("/dev/pts/ptmx", O_RDWR | O_NOCTTY);
  }
  return posix_openpt(O_RDWR | O_NOCTTY);
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s echo|isig|ixon|plain|two-writes\n", argv[0]);
    return 2;
  }
  const char* mode = argv[1];
  int master = open_master();
  if (master < 0 || grantpt(master) || unlockpt(master)) {
    perror("pty");
    return 2;
  }
  char slave_path[64];
  snprintf(slave_path, sizeof slave_path, "%s", ptsname(master));
  int slave = open(slave_path, O_RDWR | O_NOCTTY);
  struct termios settings;
  if (slave < 0 || tcgetattr(slave, &settings)) {
    perror("slave");
    return 2;
  }
  if (!strcmp(mode, "echo")) {
    /* The defaults: canonical, with ECHO. */
  } else if (!strcmp(mode, "isig")) {
    settings.c_lflag &= ~(ECHO | ICANON);
    settings.c_lflag |= ISIG;
  } else if (!strcmp(mode, "ixon")) {
    cfmakeraw(&settings);
    settings.c_iflag |= IXON;
  } else if (!strcmp(mode, "plain")) {
    settings.c_lflag &= ~(ECHO | ICANON);
    settings.c_lflag |= ISIG;
    settings.c_iflag |= IXON;
    settings.c_cc[VMIN] = 1;
    settings.c_cc[VTIME] = 0;
  } else if (!strcmp(mode, "two-writes")) {
    cfmakeraw(&settings);
  } else {
    fprintf(stderr, "unknown mode %s\n", mode);
    return 2;
  }
  if (tcsetattr(slave, TCSANOW, &settings)) {
    perror("tcsetattr");
    return 2;
  }
  char buf[16] = {0};
  if (!strcmp(mode, "echo")) {
    put(master, "hi");
    ssize_t n = read(master, buf, sizeof buf - 1);
    if (n < 0) {
      perror("read");
      return 1;
    }
    buf[n] = 0;
    printf("echo read %s\n", buf);
  } else if (!strcmp(mode, "isig")) {
    int ready[2];
    if (pipe(ready)) {
      perror("pipe");
      return 2;
    }
    pid_t child = fork();
    if (child == 0) {
      struct sigaction action = {0};
      action.sa_handler = on_sigint;
      sigaction(SIGINT, &action, NULL);
      sigset_t blocked, old;
      sigemptyset(&blocked);
      sigaddset(&blocked, SIGINT);
      sigprocmask(SIG_BLOCK, &blocked, &old);
      if (setsid() < 0 || ioctl(slave, TIOCSCTTY, 0) < 0) _exit(4);
      if (write(ready[1], "r", 1) != 1) _exit(5);
      while (!interrupted) sigsuspend(&old);
      _exit(0);
    }
    char byte;
    if (read(ready[0], &byte, 1) != 1) {
      perror("ready");
      return 2;
    }
    put(master, "\x03");
    int status;
    waitpid(child, &status, 0);
    printf("isig child %s\n",
           WIFEXITED(status) && WEXITSTATUS(status) == 0 ? "got SIGINT" : "did not get SIGINT");
  } else if (!strcmp(mode, "ixon")) {
    if (fcntl(slave, F_SETFL, fcntl(slave, F_GETFL) | O_NONBLOCK)) {
      perror("fcntl");
      return 2;
    }
    put(master, "\x13");
    sleep_ms(100);
    ssize_t stopped = write(slave, "x", 1);
    int stopped_errno = errno;
    put(master, "\x11");
    sleep_ms(100);
    ssize_t restarted = write(slave, "x", 1);
    printf("ixon stopped %s restarted %zd\n",
           stopped < 0 && stopped_errno == EAGAIN ? "EAGAIN" : "not stopped", restarted);
  } else if (!strcmp(mode, "plain")) {
    put(master, "abc");
    sleep_ms(100);
    ssize_t n = read(slave, buf, sizeof buf - 1);
    if (n < 0) {
      perror("read");
      return 1;
    }
    buf[n] = 0;
    printf("plain read %s\n", buf);
  } else {
    put(master, "a");
    put(master, "b");
    ssize_t n = read(slave, buf, sizeof buf - 1);
    if (n < 0) {
      perror("read");
      return 1;
    }
    buf[n] = 0;
    printf("two-writes read %s\n", buf);
  }
  return 0;
}
