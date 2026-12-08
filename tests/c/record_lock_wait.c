/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// record_lock_wait.c DIR [CASES]: waiting record locks (fcntl F_SETLKW) under
// contention, on a file in DIR. Each case prints one line, the same on Linux
// whatever the timing:
//  1. A child waits on a write lock its parent holds; the parent releases it
//     after a sleep, and the child takes it.
//  2. A parent waits on a lock its child holds; the child releases it by
//     exiting (exit_files), and the parent takes it.
//  3. A child waits with a SIGALRM handler installed without SA_RESTART; the
//     timer's signal ends the wait with EINTR.
//  4. The same with SA_RESTART: the handler runs, the wait restarts, and the
//     child takes the lock once its parent releases it.
//  5. A child waits on a lock another child holds; the parent kills the
//     holder with SIGTERM, whose default action ends it, and the waiter takes
//     the lock once the holder's exit_files has released it.
//  6. The same with SIGKILL.
//  7. A child waits on a lock its sibling holds, with a SIGCHLD handler
//     installed with SA_SIGINFO and without SA_RESTART; the exit of a child
//     of its own ends the wait with EINTR (wait_event_interruptible in
//     do_lock_file_wait, fs/locks.c, returns -ERESTARTSYS), and the handler
//     sees the exit's CLD_EXITED and status.
//  8. The same with SA_RESTART: the handler runs, the wait restarts, and the
//     child takes the lock once the holder is killed.
//  9. A timer's SIGALRM, whose handler lacks SA_RESTART, ends a wait at the
//     timer's expiry, not at a later retry: the call returns within 50 ms of
//     it.
// 10. A SIGUSR1 its parent sends, whose handler lacks SA_RESTART, ends a
//     wait when it is sent, not at a later retry: the call returns within
//     50 ms of the send (CLOCK_MONOTONIC is one clock for both processes).
// With CASES, only the first CASES cases run.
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

// The whole file, with `type`, through `cmd`.
static int set_lock(int fd, int cmd, short type) {
  struct flock fl;
  memset(&fl, 0, sizeof fl);
  fl.l_type = type;
  fl.l_whence = SEEK_SET;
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

static void holder_releases(void) {
  int fd = open_file();
  must(set_lock(fd, F_SETLK, F_WRLCK) == 0, "F_SETLK");
  int p[2];
  must(pipe(p) == 0, "pipe");
  pid_t pid = fork();
  must(pid >= 0, "fork");
  if (pid == 0) {
    close(p[0]);
    int cfd = open_file();
    char c = set_lock(cfd, F_SETLKW, F_WRLCK) == 0 ? 'T' : 'F';
    must(write(p[1], &c, 1) == 1, "write");
    _exit(0);
  }
  close(p[1]);
  sleep_ms(200);
  must(set_lock(fd, F_SETLK, F_UNLCK) == 0, "F_UNLCK");
  char c = 0;
  must(read(p[0], &c, 1) == 1, "read");
  int status = wait_child(pid);
  printf(
      "1 holder releases: child %s, status 0x%x\n",
      c == 'T' ? "took the lock" : "failed",
      status);
  fflush(stdout);
  close(p[0]);
  close(fd);
}

static void holder_exits(void) {
  int p[2];
  must(pipe(p) == 0, "pipe");
  pid_t pid = fork();
  must(pid >= 0, "fork");
  if (pid == 0) {
    close(p[0]);
    int cfd = open_file();
    must(set_lock(cfd, F_SETLK, F_WRLCK) == 0, "child F_SETLK");
    char c = 'L';
    must(write(p[1], &c, 1) == 1, "write");
    sleep_ms(200);
    _exit(0);
  }
  close(p[1]);
  char c = 0;
  must(read(p[0], &c, 1) == 1, "read");
  int fd = open_file();
  int r = set_lock(fd, F_SETLKW, F_WRLCK);
  int e = errno;
  int status = wait_child(pid);
  printf(
      "2 holder exits: parent %s, status 0x%x\n",
      r == 0 ? "took the lock" : strerror(e),
      status);
  fflush(stdout);
  must(set_lock(fd, F_SETLK, F_UNLCK) == 0, "F_UNLCK");
  close(p[0]);
  close(fd);
}

static void signal_during_wait(int restart) {
  int fd = open_file();
  must(set_lock(fd, F_SETLK, F_WRLCK) == 0, "F_SETLK");
  int p[2];
  must(pipe(p) == 0, "pipe");
  pid_t pid = fork();
  must(pid >= 0, "fork");
  if (pid == 0) {
    close(p[0]);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm;
    sa.sa_flags = restart ? SA_RESTART : 0;
    sigemptyset(&sa.sa_mask);
    must(sigaction(SIGALRM, &sa, NULL) == 0, "sigaction");
    int cfd = open_file();
    struct itimerval timer = {{0, 0}, {0, 100000}};
    must(setitimer(ITIMER_REAL, &timer, NULL) == 0, "setitimer");
    int r = set_lock(cfd, F_SETLKW, F_WRLCK);
    int e = errno;
    char msg[96];
    int n = snprintf(
        msg,
        sizeof msg,
        "%s, %d alarm(s)",
        r == 0 ? "took the lock" : strerror(e),
        (int)alarms);
    must(write(p[1], msg, n) == n, "write");
    _exit(0);
  }
  close(p[1]);
  if (restart) {
    // Well past the timer: the restarted wait goes on until this release.
    sleep_ms(400);
    must(set_lock(fd, F_SETLK, F_UNLCK) == 0, "F_UNLCK");
  }
  char msg[96] = {0};
  must(read(p[0], msg, sizeof msg - 1) > 0, "read");
  if (!restart) {
    must(set_lock(fd, F_SETLK, F_UNLCK) == 0, "F_UNLCK");
  }
  int status = wait_child(pid);
  printf(
      "%d %s: child %s, status 0x%x\n",
      restart ? 4 : 3,
      restart ? "SA_RESTART" : "no SA_RESTART",
      msg,
      status);
  fflush(stdout);
  close(p[0]);
  close(fd);
}

static void holder_killed(int sig, int number) {
  int ready[2], done[2];
  must(pipe(ready) == 0 && pipe(done) == 0, "pipe");
  pid_t holder = fork();
  must(holder >= 0, "fork");
  if (holder == 0) {
    int fd = open_file();
    must(set_lock(fd, F_SETLK, F_WRLCK) == 0, "holder F_SETLK");
    char c = 'L';
    must(write(ready[1], &c, 1) == 1, "write ready");
    sleep_ms(10000);
    _exit(0);
  }
  char c = 0;
  must(read(ready[0], &c, 1) == 1, "read ready");
  pid_t waiter = fork();
  must(waiter >= 0, "fork");
  if (waiter == 0) {
    int fd = open_file();
    char r = set_lock(fd, F_SETLKW, F_WRLCK) == 0 ? 'T' : 'F';
    must(write(done[1], &r, 1) == 1, "write done");
    _exit(0);
  }
  // The waiter waits on the holder's lock by now.
  sleep_ms(200);
  must(kill(holder, sig) == 0, "kill");
  int holder_status = wait_child(holder);
  must(read(done[0], &c, 1) == 1, "read done");
  int waiter_status = wait_child(waiter);
  printf(
      "%d holder killed by %s: waiter %s, holder status 0x%x, waiter status 0x%x\n",
      number,
      sig == SIGKILL ? "SIGKILL" : "SIGTERM",
      c == 'T' ? "took the lock" : "failed",
      holder_status,
      waiter_status);
  fflush(stdout);
  close(ready[0]);
  close(ready[1]);
  close(done[0]);
  close(done[1]);
}

static volatile sig_atomic_t chld_count;
static volatile sig_atomic_t chld_code;
static volatile sig_atomic_t chld_status;

static void on_sigchld(int sig, siginfo_t* info, void* context) {
  (void)sig;
  (void)context;
  chld_count++;
  chld_code = info->si_code;
  chld_status = info->si_status;
}

// A holder child that takes the lock, reports on `ready`, and sleeps until it
// is killed.
static pid_t lock_holder(int ready) {
  pid_t holder = fork();
  must(holder >= 0, "fork");
  if (holder == 0) {
    int fd = open_file();
    must(set_lock(fd, F_SETLK, F_WRLCK) == 0, "holder F_SETLK");
    char c = 'L';
    must(write(ready, &c, 1) == 1, "write ready");
    sleep_ms(10000);
    _exit(0);
  }
  return holder;
}

static void sigchld_during_wait(int restart) {
  int ready[2], done[2];
  must(pipe(ready) == 0 && pipe(done) == 0, "pipe");
  pid_t holder = lock_holder(ready[1]);
  char c = 0;
  must(read(ready[0], &c, 1) == 1, "read ready");
  pid_t waiter = fork();
  must(waiter >= 0, "fork");
  if (waiter == 0) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sigchld;
    sa.sa_flags = SA_SIGINFO | (restart ? SA_RESTART : 0);
    sigemptyset(&sa.sa_mask);
    must(sigaction(SIGCHLD, &sa, NULL) == 0, "sigaction");
    pid_t child = fork();
    must(child >= 0, "fork");
    if (child == 0) {
      sleep_ms(200);
      _exit(5);
    }
    int fd = open_file();
    int r = set_lock(fd, F_SETLKW, F_WRLCK);
    int e = errno;
    int status = 0;
    while (waitpid(child, &status, 0) < 0 && errno == EINTR) {
    }
    char msg[128];
    int n = snprintf(
        msg,
        sizeof msg,
        "%s, %d SIGCHLD(s) code=%s status=%d",
        r == 0 ? "took the lock" : strerror(e),
        (int)chld_count,
        chld_code == CLD_EXITED ? "CLD_EXITED" : "other",
        (int)chld_status);
    must(write(done[1], msg, n) == n, "write done");
    _exit(0);
  }
  if (restart) {
    // Well past the child's exit: the restarted wait goes on until the
    // holder dies.
    sleep_ms(600);
  }
  char msg[128] = {0};
  if (!restart) {
    must(read(done[0], msg, sizeof msg - 1) > 0, "read done");
  }
  must(kill(holder, SIGKILL) == 0, "kill");
  int holder_status = wait_child(holder);
  if (restart) {
    must(read(done[0], msg, sizeof msg - 1) > 0, "read done");
  }
  int waiter_status = wait_child(waiter);
  printf(
      "%d SIGCHLD %s: waiter %s, holder status 0x%x, waiter status 0x%x\n",
      restart ? 8 : 7,
      restart ? "with SA_RESTART" : "without SA_RESTART",
      msg,
      holder_status,
      waiter_status);
  fflush(stdout);
  close(ready[0]);
  close(ready[1]);
  close(done[0]);
  close(done[1]);
}

static long long monotonic_ms(void) {
  struct timespec ts;
  must(clock_gettime(CLOCK_MONOTONIC, &ts) == 0, "clock_gettime");
  return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void timer_ends_wait_at_expiry(void) {
  int ready[2], done[2];
  must(pipe(ready) == 0 && pipe(done) == 0, "pipe");
  pid_t holder = lock_holder(ready[1]);
  char c = 0;
  must(read(ready[0], &c, 1) == 1, "read ready");
  pid_t waiter = fork();
  must(waiter >= 0, "fork");
  if (waiter == 0) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm;
    sigemptyset(&sa.sa_mask);
    must(sigaction(SIGALRM, &sa, NULL) == 0, "sigaction");
    int fd = open_file();
    // Long enough that the wait backs off to its longest retry first.
    struct itimerval timer = {{0, 0}, {0, 750000}};
    long long start = monotonic_ms();
    must(setitimer(ITIMER_REAL, &timer, NULL) == 0, "setitimer");
    int r = set_lock(fd, F_SETLKW, F_WRLCK);
    int e = errno;
    long long late = monotonic_ms() - start - 750;
    char msg[128];
    int n = snprintf(
        msg,
        sizeof msg,
        "%s, %s",
        r == 0 ? "took the lock" : strerror(e),
        late >= 0 && late < 50 ? "within 50 ms of the timer" : "not at the timer");
    must(write(done[1], msg, n) == n, "write done");
    _exit(0);
  }
  char msg[128] = {0};
  must(read(done[0], msg, sizeof msg - 1) > 0, "read done");
  must(kill(holder, SIGKILL) == 0, "kill");
  int holder_status = wait_child(holder);
  int waiter_status = wait_child(waiter);
  printf(
      "9 timer: waiter %s, holder status 0x%x, waiter status 0x%x\n",
      msg,
      holder_status,
      waiter_status);
  fflush(stdout);
  close(ready[0]);
  close(ready[1]);
  close(done[0]);
  close(done[1]);
}

static void on_usr1(int sig) {
  (void)sig;
}

static void sent_signal_ends_wait(void) {
  int ready[2], done[2];
  must(pipe(ready) == 0 && pipe(done) == 0, "pipe");
  pid_t holder = lock_holder(ready[1]);
  char c = 0;
  must(read(ready[0], &c, 1) == 1, "read ready");
  pid_t waiter = fork();
  must(waiter >= 0, "fork");
  if (waiter == 0) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    sigemptyset(&sa.sa_mask);
    must(sigaction(SIGUSR1, &sa, NULL) == 0, "sigaction");
    int fd = open_file();
    int r = set_lock(fd, F_SETLKW, F_WRLCK);
    int e = errno;
    long long returned = monotonic_ms();
    char msg[64];
    int n = snprintf(msg, sizeof msg, "%d %lld", r == 0 ? 0 : e, returned);
    must(write(done[1], msg, n) == n, "write done");
    _exit(0);
  }
  // Long enough that the wait backs off to its longest retry first.
  sleep_ms(750);
  long long sent = monotonic_ms();
  must(kill(waiter, SIGUSR1) == 0, "kill");
  char msg[64] = {0};
  must(read(done[0], msg, sizeof msg - 1) > 0, "read done");
  int e = 0;
  long long returned = 0;
  must(sscanf(msg, "%d %lld", &e, &returned) == 2, "sscanf");
  long long late = returned - sent;
  must(kill(holder, SIGKILL) == 0, "kill holder");
  int holder_status = wait_child(holder);
  int waiter_status = wait_child(waiter);
  printf(
      "10 sent signal: waiter %s, %s, holder status 0x%x, waiter status 0x%x\n",
      e == 0 ? "took the lock" : strerror(e),
      late >= 0 && late < 50 ? "within 50 ms of the send" : "not at the send",
      holder_status,
      waiter_status);
  fflush(stdout);
  close(ready[0]);
  close(ready[1]);
  close(done[0]);
  close(done[1]);
}

int main(int argc, char** argv) {
  const char* dir = argc > 1 ? argv[1] : "/tmp";
  snprintf(path, sizeof path, "%s/record_lock_wait.lock", dir);
  int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  must(fd >= 0, "create");
  close(fd);
  /* An optional second argument runs only the first that many cases. */
  int cases = argc > 2 ? atoi(argv[2]) : 10;
  if (cases >= 1)
    holder_releases();
  if (cases >= 2)
    holder_exits();
  if (cases >= 3)
    signal_during_wait(0);
  if (cases >= 4)
    signal_during_wait(1);
  if (cases >= 5)
    holder_killed(SIGTERM, 5);
  if (cases >= 6)
    holder_killed(SIGKILL, 6);
  if (cases >= 7)
    sigchld_during_wait(0);
  if (cases >= 8)
    sigchld_during_wait(1);
  if (cases >= 9)
    timer_ends_wait_at_expiry();
  if (cases >= 10)
    sent_signal_ends_wait();
  unlink(path);
  printf("done\n");
  return 0;
}
