/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A thread named "barrier-waiter" sleeps in sigsuspend with SIGUSR1
// unblocked. Once it is asleep, the main thread sends it SIGUSR1 with tgkill:
// Linux ends the wait, runs the handler on the waiting thread, and
// sigsuspend returns -1 with EINTR. Under Hermit the send arms the waiting
// thread for the release barrier, which commits no turn until the thread's
// own continuation is posted; a test holds that continuation with a race
// probe and reads the named thread's host task state meanwhile.

#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t handled;
static atomic_int waiter;
static int waited;
static int wait_error;

static void on_usr1(int sig) {
  (void)sig;
  handled++;
}

static void* wait_for_usr1(void* arg) {
  (void)arg;
  prctl(PR_SET_NAME, "barrier-waiter", 0, 0, 0);
  sigset_t empty;
  sigemptyset(&empty);
  atomic_store(&waiter, (int)syscall(SYS_gettid));
  waited = sigsuspend(&empty);
  wait_error = errno;
  return NULL;
}

int main(void) {
  struct sigaction action;
  memset(&action, 0, sizeof(action));
  action.sa_handler = on_usr1;
  sigemptyset(&action.sa_mask);
  sigaction(SIGUSR1, &action, NULL);
  sigset_t usr1;
  sigemptyset(&usr1);
  sigaddset(&usr1, SIGUSR1);
  sigprocmask(SIG_BLOCK, &usr1, NULL);
  pthread_t thread;
  pthread_create(&thread, NULL, wait_for_usr1, NULL);
  while (atomic_load(&waiter) == 0) {
    sched_yield();
  }
  // The waiting thread goes on to sigsuspend while this one sleeps; under
  // Hermit it runs, and its sigsuspend leaves the run queue, before this
  // sleep ends.
  struct timespec pause = {0, 100 * 1000 * 1000};
  nanosleep(&pause, NULL);
  syscall(SYS_tgkill, getpid(), atomic_load(&waiter), SIGUSR1);
  pthread_join(thread, NULL);
  printf("sigsuspend: %d (%s), handled: %d\n", waited, strerror(wait_error), (int)handled);
  return waited == -1 && wait_error == EINTR && handled == 1 ? 0 : 1;
}
