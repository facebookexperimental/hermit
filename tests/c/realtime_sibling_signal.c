/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Thread A sends real-time and standard signals with tgkill(2) to thread B
 * of its own process while B blocks them: SIGRTMIN+2, then SIGRTMIN+1 twice,
 * then SIGUSR1. When B unblocks them, Linux delivers every queued real-time
 * instance on its own, standard signals before real-time ones, and real-time
 * signals in ascending order (next_signal), so B's SA_SIGINFO handler runs
 * for SIGUSR1, SIGRTMIN+1 twice, then SIGRTMIN+2. Each real-time instance
 * carries the SI_TKILL siginfo tgkill gives: si_code SI_TKILL, the sender's
 * pid and its real uid. Prints the order and the siginfo check.
 */

#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

#define MAX_TAKEN 8

static volatile sig_atomic_t taken[MAX_TAKEN];
static volatile sig_atomic_t taken_count;
static volatile sig_atomic_t siginfo_ok = 1;
static int ready_pipe[2];
static int go_pipe[2];

static void handler(int signal, siginfo_t *info, void *context) {
  (void)context;
  if (taken_count < MAX_TAKEN) {
    taken[taken_count] = signal;
    taken_count = taken_count + 1;
  }
  if (signal >= SIGRTMIN &&
      (info->si_code != SI_TKILL || info->si_pid != getpid() ||
       info->si_uid != getuid())) {
    siginfo_ok = 0;
  }
}

static void block_all_sent(sigset_t *set) {
  sigemptyset(set);
  sigaddset(set, SIGRTMIN + 1);
  sigaddset(set, SIGRTMIN + 2);
  sigaddset(set, SIGUSR1);
}

static void *receiver(void *argument) {
  (void)argument;
  sigset_t sent;
  block_all_sent(&sent);
  if (pthread_sigmask(SIG_BLOCK, &sent, NULL) != 0) {
    _exit(10);
  }
  pid_t tid = (pid_t)syscall(SYS_gettid);
  if (write(ready_pipe[1], &tid, sizeof tid) != sizeof tid) {
    _exit(11);
  }
  char go;
  if (read(go_pipe[0], &go, 1) != 1) {
    _exit(12);
  }
  /* Every pending instance is delivered as the mask opens. */
  if (pthread_sigmask(SIG_UNBLOCK, &sent, NULL) != 0) {
    _exit(13);
  }
  return NULL;
}

static const char *name(int signal) {
  static char buffer[16];
  if (signal == SIGUSR1) {
    return "USR1";
  }
  snprintf(buffer, sizeof buffer, "RT+%d", signal - SIGRTMIN);
  return buffer;
}

int main(void) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_sigaction = handler;
  action.sa_flags = SA_SIGINFO;
  sigemptyset(&action.sa_mask);
  /* The handler runs with every sent signal blocked, one at a time. */
  sigaddset(&action.sa_mask, SIGRTMIN + 1);
  sigaddset(&action.sa_mask, SIGRTMIN + 2);
  sigaddset(&action.sa_mask, SIGUSR1);
  if (sigaction(SIGRTMIN + 1, &action, NULL) != 0 ||
      sigaction(SIGRTMIN + 2, &action, NULL) != 0 ||
      sigaction(SIGUSR1, &action, NULL) != 0) {
    perror("sigaction");
    return 1;
  }
  /* The sender keeps them blocked: none of them is for it. */
  sigset_t sent;
  block_all_sent(&sent);
  if (pthread_sigmask(SIG_BLOCK, &sent, NULL) != 0) {
    return 2;
  }
  if (pipe(ready_pipe) != 0 || pipe(go_pipe) != 0) {
    perror("pipe");
    return 3;
  }
  pthread_t thread;
  if (pthread_create(&thread, NULL, receiver, NULL) != 0) {
    return 4;
  }
  pid_t tid;
  if (read(ready_pipe[0], &tid, sizeof tid) != sizeof tid) {
    return 5;
  }
  int signals[] = {SIGRTMIN + 2, SIGRTMIN + 1, SIGRTMIN + 1, SIGUSR1};
  for (size_t i = 0; i < sizeof signals / sizeof signals[0]; i++) {
    if (syscall(SYS_tgkill, getpid(), tid, signals[i]) != 0) {
      perror("tgkill");
      return 6;
    }
  }
  if (write(go_pipe[1], "g", 1) != 1) {
    return 7;
  }
  if (pthread_join(thread, NULL) != 0) {
    return 8;
  }
  printf("order:");
  for (int i = 0; i < taken_count; i++) {
    printf(" %s", name(taken[i]));
  }
  printf("\n");
  printf("rt siginfo: %s\n", siginfo_ok ? "SI_TKILL from own pid and uid" : "WRONG");
  return 0;
}
