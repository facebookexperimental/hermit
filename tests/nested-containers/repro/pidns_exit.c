/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// pidns_exit.c -- an exiting process whose teardown must wait for ANOTHER
// guest process. After unshare(CLONE_NEWPID), P's next child I is PID 1 of
// the new PID namespace, and P's second child Z is PID 2 there with P (outside
// the namespace) as its parent. Z exits at once and stays a zombie. When I
// exits, Linux's zap_pid_ns_processes (kernel/pid_namespace.c), inside
// exit_notify and before I's exit is published, waits until every task of the
// namespace is gone, so I's teardown waits until P reaps Z. P reaps Z only
// after a short sleep, so I is already in its teardown when P reaps.
// usage: pidns_exit [sigchld=catch|default|ignore] [p_sleep_ms=50]
#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t got_chld = 0;
static void on_chld(int s) { (void)s; got_chld++; }
static void sleep_ms(int ms) {
  struct timespec ts = {ms / 1000, (ms % 1000) * 1000000L};
  while (nanosleep(&ts, &ts) && errno == EINTR) {}
}

int main(int argc, char **argv) {
  const char *mode = argc > 1 ? argv[1] : "catch";
  int p_sleep = argc > 2 ? atoi(argv[2]) : 50;
  setvbuf(stdout, NULL, _IONBF, 0);
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sigemptyset(&sa.sa_mask);
  sa.sa_handler = !strcmp(mode, "catch") ? on_chld : !strcmp(mode, "ignore") ? SIG_IGN : SIG_DFL;
  sigaction(SIGCHLD, &sa, NULL);
  printf("P: sigchld=%s p_sleep_ms=%d\n", mode, p_sleep);
  if (unshare(CLONE_NEWPID)) { printf("P: unshare(CLONE_NEWPID) failed: %s\n", strerror(errno)); return 1; }
  pid_t i = fork();
  if (i == 0) { // PID 1 of the new namespace
    printf("I: pid in namespace %d; exiting after 10 ms\n", (int)getpid());
    sleep_ms(10);
    _exit(7); // exit_group: teardown waits until P reaps Z
  }
  pid_t z = fork();
  if (z == 0) { // PID 2 of the new namespace, parent P outside it
    _exit(3);
  }
  printf("P: forked I (pid %d) and Z (pid %d)\n", (int)i, (int)z);
  sleep_ms(p_sleep);
  int st = 0;
  pid_t w;
  while ((w = waitpid(z, &st, 0)) < 0 && errno == EINTR) {}
  printf("P: reaped Z: %s status=0x%x\n", w == z ? "ok" : strerror(errno), st);
  while ((w = waitpid(i, &st, 0)) < 0 && errno == EINTR) {}
  printf("P: reaped I: %s status=0x%x chld=%d\n", w == i ? "ok" : strerror(errno), st, (int)got_chld);
  return 0;
}
