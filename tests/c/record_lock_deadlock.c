/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// record_lock_deadlock.c DIR: cycles of waiting record locks (fcntl F_SETLKW,
// F_OFD_SETLKW) on a file in DIR. Each case prints one line, the same on
// Linux whatever the timing:
//  1. Two processes, each holding one byte and waiting on the other's: the
//     second request closes the cycle and fails with EDEADLK
//     (posix_locks_deadlock, fs/locks.c); once that process lets its byte
//     go, the first waiter takes it.
//  2. Three processes in a ring: only the third request, which closes the
//     ring, fails with EDEADLK; the other two then take their locks in turn.
//  3. The same two-process cycle with OFD locks: Linux never checks an OFD
//     request for a cycle, so both wait, until a timer's SIGALRM, whose
//     handler lacks SA_RESTART, ends the parent's wait with EINTR.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static char path[4096];
static volatile sig_atomic_t alarms;

static void on_alarm(int sig) {
  (void)sig;
  alarms++;
}

static void must(int ok, const char* what) {
  if (!ok) {
    perror(what);
    exit(1);
  }
}

static int open_file(void) {
  int fd = open(path, O_RDWR);
  must(fd >= 0, "open");
  return fd;
}

// One byte at `start`, with `type`, through `cmd`.
static int set_byte(int fd, int cmd, short type, off_t start) {
  struct flock fl;
  memset(&fl, 0, sizeof fl);
  fl.l_type = type;
  fl.l_whence = SEEK_SET;
  fl.l_start = start;
  fl.l_len = 1;
  return fcntl(fd, cmd, &fl);
}

static void sleep_ms(long ms) {
  struct timespec ts = {ms / 1000, (ms % 1000) * 1000000L};
  while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {
  }
}

static int wait_child(pid_t pid) {
  int status = 0;
  must(waitpid(pid, &status, 0) == pid, "waitpid");
  return status;
}

static const char* outcome(int r, int e) {
  return r == 0 ? "took the lock" : strerror(e);
}

// A child that takes byte `hold` with `cmd_set`, reports on `ready`, then
// waits for byte `want` with `cmd_wait`, and reports the outcome on `done`.
// It exits holding both bytes, if it got the second; its exit releases them.
static pid_t locker(
    int cmd_set,
    int cmd_wait,
    off_t hold,
    off_t want,
    int ready,
    int done) {
  pid_t pid = fork();
  must(pid >= 0, "fork");
  if (pid != 0) {
    return pid;
  }
  int fd = open_file();
  must(set_byte(fd, cmd_set, F_WRLCK, hold) == 0, "child hold");
  char c = 'H';
  must(write(ready, &c, 1) == 1, "write ready");
  int r = set_byte(fd, cmd_wait, F_WRLCK, want);
  c = r == 0 ? 'T' : (errno == EDEADLK ? 'D' : 'F');
  must(write(done, &c, 1) == 1, "write done");
  _exit(0);
}

static const char* child_outcome(char c) {
  switch (c) {
    case 'T':
      return "took the lock";
    case 'D':
      return strerror(EDEADLK);
    default:
      return "failed";
  }
}

static void two_process_cycle(void) {
  int fd = open_file();
  must(set_byte(fd, F_SETLK, F_WRLCK, 0) == 0, "parent hold");
  int ready[2], done[2];
  must(pipe(ready) == 0 && pipe(done) == 0, "pipe");
  pid_t pid = locker(F_SETLK, F_SETLKW, 1, 0, ready[1], done[1]);
  char c = 0;
  must(read(ready[0], &c, 1) == 1, "read ready");
  // The child waits on byte 0 by now; this request closes the cycle.
  sleep_ms(200);
  int r = set_byte(fd, F_SETLKW, F_WRLCK, 1);
  int e = errno;
  must(set_byte(fd, F_SETLK, F_UNLCK, 0) == 0, "parent release");
  must(read(done[0], &c, 1) == 1, "read done");
  int status = wait_child(pid);
  printf(
      "1 two-process cycle: parent %s, child %s, status 0x%x\n",
      outcome(r, e),
      child_outcome(c),
      status);
  fflush(stdout);
  close(fd);
  close(ready[0]);
  close(ready[1]);
  close(done[0]);
  close(done[1]);
}

static void three_process_cycle(void) {
  int fd = open_file();
  must(set_byte(fd, F_SETLK, F_WRLCK, 0) == 0, "parent hold");
  int ready[2], done1[2], done2[2];
  must(pipe(ready) == 0 && pipe(done1) == 0 && pipe(done2) == 0, "pipe");
  // The first child holds byte 1 and waits on the parent's byte 0.
  pid_t first = locker(F_SETLK, F_SETLKW, 1, 0, ready[1], done1[1]);
  char c = 0;
  must(read(ready[0], &c, 1) == 1, "read ready");
  // The second holds byte 2 and waits on the first's byte 1.
  pid_t second = locker(F_SETLK, F_SETLKW, 2, 1, ready[1], done2[1]);
  must(read(ready[0], &c, 1) == 1, "read ready");
  sleep_ms(200);
  // Byte 2 is the second child's: this request closes the ring.
  int r = set_byte(fd, F_SETLKW, F_WRLCK, 2);
  int e = errno;
  must(set_byte(fd, F_SETLK, F_UNLCK, 0) == 0, "parent release");
  char c1 = 0, c2 = 0;
  must(read(done1[0], &c1, 1) == 1, "read done1");
  int status1 = wait_child(first);
  must(read(done2[0], &c2, 1) == 1, "read done2");
  int status2 = wait_child(second);
  printf(
      "2 three-process cycle: parent %s, first child %s, second child %s, "
      "status 0x%x 0x%x\n",
      outcome(r, e),
      child_outcome(c1),
      child_outcome(c2),
      status1,
      status2);
  fflush(stdout);
  close(fd);
  close(ready[0]);
  close(ready[1]);
  close(done1[0]);
  close(done1[1]);
  close(done2[0]);
  close(done2[1]);
}

static void ofd_cycle(void) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_alarm;
  sigemptyset(&sa.sa_mask);
  must(sigaction(SIGALRM, &sa, NULL) == 0, "sigaction");
  int fd = open_file();
  must(set_byte(fd, F_OFD_SETLK, F_WRLCK, 0) == 0, "parent hold");
  int ready[2], done[2];
  must(pipe(ready) == 0 && pipe(done) == 0, "pipe");
  pid_t pid = locker(F_OFD_SETLK, F_OFD_SETLKW, 1, 0, ready[1], done[1]);
  char c = 0;
  must(read(ready[0], &c, 1) == 1, "read ready");
  sleep_ms(200);
  struct itimerval timer = {{0, 0}, {0, 300000}};
  must(setitimer(ITIMER_REAL, &timer, NULL) == 0, "setitimer");
  // An OFD request is never checked for a cycle: it waits for the timer.
  int r = set_byte(fd, F_OFD_SETLKW, F_WRLCK, 1);
  int e = errno;
  must(set_byte(fd, F_OFD_SETLK, F_UNLCK, 0) == 0, "parent release");
  must(read(done[0], &c, 1) == 1, "read done");
  int status = wait_child(pid);
  printf(
      "3 OFD cycle: parent %s, %d alarm(s), child %s, status 0x%x\n",
      outcome(r, e),
      (int)alarms,
      child_outcome(c),
      status);
  fflush(stdout);
  close(fd);
  close(ready[0]);
  close(ready[1]);
  close(done[0]);
  close(done[1]);
}

int main(int argc, char** argv) {
  const char* dir = argc > 1 ? argv[1] : "/tmp";
  snprintf(path, sizeof path, "%s/record_lock_deadlock.lock", dir);
  int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  must(fd >= 0, "create");
  close(fd);
  two_process_cycle();
  three_process_cycle();
  ofd_cycle();
  unlink(path);
  printf("done\n");
  return 0;
}
