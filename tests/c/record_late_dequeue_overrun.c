/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A periodic POSIX timer whose signal is dequeued late, for
 * hermit-cli/tests/cli.rs.
 *
 * The timer runs on CLOCK_MONOTONIC with a 10 ms period from 10 ms after it
 * is armed, and notifies with SIGALRM, which the guest blocks. The guest
 * sleeps 55 ms, so the first expiry's signal waits in the queue while later
 * expiries pass, and then takes it with sigwaitinfo. Linux counts the missed
 * expiries at that dequeue: the timer re-arms past the dequeue, and
 * timer_getoverrun and si_overrun report the whole periods from the expiry
 * that queued the signal to the dequeue (at least 4 here). The second signal
 * comes no earlier than the re-armed expiry, 10 ms * (overrun + 2) after the
 * timer was armed. The guest prints both overruns and whether that order
 * held.
 */

#define _GNU_SOURCE
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

static const long long period_ns = 10LL * 1000 * 1000;

static long long ns_since(const struct timespec* start) {
  struct timespec now;
  clock_gettime(CLOCK_MONOTONIC, &now);
  return (now.tv_sec - start->tv_sec) * 1000000000LL +
      (now.tv_nsec - start->tv_nsec);
}

int main(void) {
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGALRM);
  if (sigprocmask(SIG_BLOCK, &set, NULL) != 0) {
    perror("sigprocmask");
    return 2;
  }
  struct sigevent event;
  memset(&event, 0, sizeof(event));
  event.sigev_notify = SIGEV_SIGNAL;
  event.sigev_signo = SIGALRM;
  timer_t timer;
  if (timer_create(CLOCK_MONOTONIC, &event, &timer) != 0) {
    perror("timer_create");
    return 2;
  }
  struct itimerspec period = {{0, period_ns}, {0, period_ns}};
  struct timespec start;
  clock_gettime(CLOCK_MONOTONIC, &start);
  if (timer_settime(timer, 0, &period, NULL) != 0) {
    perror("timer_settime");
    return 2;
  }
  struct timespec late = {0, 55LL * 1000 * 1000};
  if (nanosleep(&late, NULL) != 0) {
    perror("nanosleep");
    return 2;
  }
  siginfo_t first;
  if (sigwaitinfo(&set, &first) != SIGALRM) {
    perror("sigwaitinfo");
    return 2;
  }
  int first_overrun = timer_getoverrun(timer);
  siginfo_t second;
  if (sigwaitinfo(&set, &second) != SIGALRM) {
    perror("sigwaitinfo");
    return 2;
  }
  long long second_at = ns_since(&start);
  int second_overrun = timer_getoverrun(timer);
  printf("overrun1=%d si_overrun1=%d\n", first_overrun, first.si_overrun);
  printf("overrun2=%d si_overrun2=%d\n", second_overrun, second.si_overrun);
  printf(
      "second_not_before_forwarded=%d\n",
      second_at >= period_ns * (first_overrun + 2));
  return 0;
}
