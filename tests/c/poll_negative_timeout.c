/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// dh-ng607m: a caught signal sent by another thread must end a
// poll(NULL, 0, -1) (and the unmasked ppoll form) with EINTR and run the
// handler, on every backend. On KVM the Detcore retry loop is the wait:
// without the scheduler's Interruptible wake it spins forever after the
// signal fires (gVisor PollTest.NegativeTimeout). Linux ends poll/ppoll
// with EINTR whenever a handler runs, with or without SA_RESTART
// (ERESTARTNOHAND / ERESTART_RESTARTBLOCK convert at signal return).
//
// Modes (argv[1]):
//   poll          infinite poll, handler without SA_RESTART -> EINTR
//   poll-restart  infinite poll, handler with SA_RESTART -> still EINTR
//   ppoll         infinite ppoll with a null temporary mask -> EINTR
//   poll-finite   5 s poll interrupted at ~100 ms -> EINTR, not timeout
//   poll-blocked  signal blocked in the waiter: 300 ms poll times out (0),
//                 the handler does not run
// Each mode prints one canonical line and exits 0 only on its expected
// outcome.

#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t fired = 0;
static volatile sig_atomic_t send_failed = 0;
static pid_t main_tid;

static void on_alrm(int sig) {
  (void)sig;
  fired++;
}

static void *sender(void *arg) {
  (void)arg;
  struct timespec ts = {0, 100 * 1000 * 1000};
  nanosleep(&ts, NULL);
  if (syscall(SYS_tgkill, getpid(), main_tid, SIGALRM) != 0) send_failed = 1;
  return NULL;
}

static int install_handler(int flags) {
  struct sigaction sa;
  memset(&sa, 0, sizeof(sa));
  sa.sa_handler = on_alrm;
  sigfillset(&sa.sa_mask);
  sa.sa_flags = flags;
  return sigaction(SIGALRM, &sa, NULL);
}

static int run_sender(pthread_t *th) {
  return pthread_create(th, NULL, sender, NULL);
}

int main(int argc, char **argv) {
  const char *mode = argc > 1 ? argv[1] : "poll";
  main_tid = (pid_t)syscall(SYS_gettid);
  pthread_t th;

  if (strcmp(mode, "poll-blocked") == 0) {
    if (install_handler(0) != 0) return 2;
    sigset_t block;
    sigemptyset(&block);
    sigaddset(&block, SIGALRM);
    if (pthread_sigmask(SIG_BLOCK, &block, NULL) != 0) return 2;
    if (run_sender(&th) != 0) return 3;
    errno = 0;
    int rc = poll(NULL, 0, 300);
    int e = errno;
    pthread_join(th, NULL);
    printf("mode=poll-blocked rc=%d errno=%d fired=%d\n", rc, e, (int)fired);
    return (rc == 0 && fired == 0 && !send_failed) ? 0 : 1;
  }

  int flags = strcmp(mode, "poll-restart") == 0 ? SA_RESTART : 0;
  if (install_handler(flags) != 0) return 2;
  if (run_sender(&th) != 0) return 3;

  errno = 0;
  int rc;
  if (strcmp(mode, "ppoll") == 0) {
    rc = ppoll(NULL, 0, NULL, NULL);
  } else if (strcmp(mode, "poll-finite") == 0) {
    rc = poll(NULL, 0, 5000);
  } else {
    rc = poll(NULL, 0, -1);
  }
  int e = errno;
  pthread_join(th, NULL);
  printf("mode=%s rc=%d errno=%d fired=%d\n", mode, rc, e, (int)fired);
  return (rc == -1 && e == EINTR && fired == 1 && !send_failed) ? 0 : 1;
}
