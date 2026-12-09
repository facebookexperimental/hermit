/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A blocking read of a pseudo-terminal slave in non-canonical mode follows
 * VMIN and VTIME (n_tty_read, drivers/tty/n_tty.c; termios(3)), while a child
 * writes the master. Usage: pty_read_vmin_vtime MODE, one line out:
 *
 *   vmin          VMIN 4, VTIME 0: "ab", 100 ms later "cd", 2 s later "ef";
 *                 the read waits for 4 bytes: "vmin read 4 abcd".
 *   vtime         VMIN 0, VTIME 2: "late" only after 1 s; the read's 200 ms
 *                 timer ends it with nothing: "vtime read 0 after the timer".
 *   inter         VMIN 4, VTIME 10: "ab", 100 ms later "cd", inside the 1 s
 *                 inter-byte timer: "inter read 4 abcd".
 *   inter-expire  VMIN 4, VTIME 2: "ab" at 100 ms, "cd" only 2 s later; the
 *                 200 ms inter-byte timer after "ab" ends the read:
 *                 "inter-expire read 2 ab after the timer".
 *   none          VMIN 0, VTIME 0: nothing written yet; the read returns at
 *                 once: "none read 0".
 *   canon         canonical mode: "ab", 100 ms later "cd\n"; the read waits for
 *                 the line: "canon read 5".
 *   master        the slave in VMIN 0, VTIME 2; the parent reads the MASTER,
 *                 whose own termios is VMIN 1, VTIME 0, while the child writes
 *                 "xy" to the slave after 500 ms: "master read 2 xy".
 *
 * "after the timer" is printed only when the read took at least the timer's
 * length from the moment Linux starts it (lower bounds only: a loaded host
 * makes a native read later, never earlier).
 */

#define _GNU_SOURCE
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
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

static long now_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static void put(int fd, const char* bytes) {
  size_t length = strlen(bytes);
  if (write(fd, bytes, length) != (ssize_t)length) _exit(3);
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
    fprintf(stderr, "usage: %s vmin|vtime|inter|inter-expire|none|canon|master\n", argv[0]);
    return 2;
  }
  const char* mode = argv[1];
  int master = open_master();
  if (master < 0 || grantpt(master) || unlockpt(master)) {
    perror("pty");
    return 2;
  }
  int slave = open(ptsname(master), O_RDWR | O_NOCTTY);
  if (slave < 0) {
    perror("slave");
    return 2;
  }
  struct termios settings;
  if (tcgetattr(slave, &settings)) {
    perror("tcgetattr");
    return 2;
  }
  int canonical = strcmp(mode, "canon") == 0;
  if (canonical) {
    settings.c_lflag &= ~(ECHO | ECHONL);
  } else {
    cfmakeraw(&settings);
    int vmin = 0, vtime = 0;
    if (!strcmp(mode, "vmin")) vmin = 4;
    else if (!strcmp(mode, "vtime")) vtime = 2;
    else if (!strcmp(mode, "inter")) vmin = 4, vtime = 10;
    else if (!strcmp(mode, "inter-expire")) vmin = 4, vtime = 2;
    else if (!strcmp(mode, "master")) vtime = 2;
    else if (strcmp(mode, "none")) {
      fprintf(stderr, "unknown mode %s\n", mode);
      return 2;
    }
    settings.c_cc[VMIN] = vmin;
    settings.c_cc[VTIME] = vtime;
  }
  if (tcsetattr(slave, TCSANOW, &settings)) {
    perror("tcsetattr");
    return 2;
  }
  int reading_master = strcmp(mode, "master") == 0;
  long start = now_ms();
  pid_t child = fork();
  if (child < 0) {
    perror("fork");
    return 2;
  }
  if (child == 0) {
    if (!strcmp(mode, "vmin")) {
      put(master, "ab"); sleep_ms(100); put(master, "cd"); sleep_ms(2000); put(master, "ef");
    } else if (!strcmp(mode, "vtime")) {
      sleep_ms(1000); put(master, "late");
    } else if (!strcmp(mode, "inter")) {
      put(master, "ab"); sleep_ms(100); put(master, "cd");
    } else if (!strcmp(mode, "inter-expire")) {
      sleep_ms(100); put(master, "ab"); sleep_ms(2000); put(master, "cd");
    } else if (!strcmp(mode, "canon")) {
      put(master, "ab"); sleep_ms(100); put(master, "cd\n");
    } else if (reading_master) {
      sleep_ms(500); put(slave, "xy");
    }
    _exit(0);
  }
  char buf[16] = {0};
  ssize_t n = read(reading_master ? master : slave, buf, sizeof buf - 1);
  long elapsed = now_ms() - start;
  if (n < 0) {
    perror("read");
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
    return 1;
  }
  buf[n] = 0;
  long timer = !strcmp(mode, "vtime") ? 200 : !strcmp(mode, "inter-expire") ? 300 : 0;
  printf("%s read %zd%s%s%s\n", mode, n, canonical || n == 0 ? "" : " ", canonical ? "" : buf,
         timer && elapsed >= timer ? " after the timer" : "");
  kill(child, SIGKILL);
  waitpid(child, NULL, 0);
  return 0;
}
