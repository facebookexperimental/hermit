/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A timer's SIGCHLD reaches a thread whose wait the scheduler let go
// outside the schedule, before that wait runs. The thread's own mask
// equals the wait's empty mask, which is the case a held signal can
// stop: the tracer holds the signal rather than leaving it pending,
// so a replay that retries the wait sleeps for a wakeup nothing can
// still send. "u" is rt_sigsuspend, and "p" is the ppoll control,
// whose replay the log answers.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static volatile int n, code;
static int u, p[2];
static char m;

static void h(int s, siginfo_t *i, void *c) {
  (void)s;
  (void)c;
  code = i->si_code;
  n++;
}

static void *outside(void *a) {
  long r = -9;
  struct pollfd f = {u, POLLIN, 0};
  sigset_t e, c;
  sigemptyset(&e);
  sigemptyset(&c);
  sigaddset(&c, SIGCHLD);
  (void)a;
  pthread_sigmask(SIG_UNBLOCK, &c, 0);
  if (write(p[1], "o", 1) != 1) _exit(9);
  errno = 0;
  if (m == 'u') r = sigsuspend(&e);
  if (m == 'p') r = ppoll(&f, 1, 0, &e);
  printf("%c r=%ld errno=%d handlers=%d %s\n", m, r, errno, n,
         code == SI_TIMER ? "timer" : "other");
  return 0;
}

int main(int c, char **v) {
  m = c > 1 ? v[1][0] : 'u';
  char b;
  if (pipe(p)) return 2;
  struct sigaction a;
  memset(&a, 0, sizeof a);
  a.sa_sigaction = h;
  a.sa_flags = SA_SIGINFO;
  sigaction(SIGCHLD, &a, 0);
  sigset_t s;
  sigemptyset(&s);
  sigaddset(&s, SIGCHLD);
  pthread_sigmask(SIG_BLOCK, &s, 0);
  struct sockaddr_in in = {.sin_family = AF_INET,
                           .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
  socklen_t l = sizeof in;
  u = socket(AF_INET, SOCK_DGRAM, 0);
  if (bind(u, (void *)&in, l)) return 2;
  timer_t t;
  struct sigevent ev;
  memset(&ev, 0, sizeof ev);
  ev.sigev_notify = SIGEV_SIGNAL;
  ev.sigev_signo = SIGCHLD;
  if (timer_create(CLOCK_MONOTONIC, &ev, &t)) return 4;
  pthread_t o;
  pthread_create(&o, 0, outside, 0);
  if (read(p[0], &b, 1) != 1) return 2;
  usleep(20000);
  struct itimerspec it = {{0, 0}, {0, 1000000}};
  timer_settime(t, 0, &it, 0);
  pthread_join(o, 0);
  return 0;
}
