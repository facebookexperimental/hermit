/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A periodic POSIX timer under record and replay, for hermit-cli/tests/cli.rs.
 *
 * The timer runs on CLOCK_MONOTONIC with a 10 ms period and notifies with
 * SIGALRM, which the guest blocks and takes with sigwaitinfo, five times.
 * After each expiration it prints the signal, the elapsed monotonic time, the
 * timer's overrun count and the remaining time timer_gettime reports. Under
 * record each of those values is what the recorded run saw, so the replay
 * must print every line exactly as the recording did; `hermit record --verify`
 * compares the two.
 */

#define _GNU_SOURCE
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

static long elapsed_ms(const struct timespec* start) {
  struct timespec now;
  clock_gettime(CLOCK_MONOTONIC, &now);
  return (now.tv_sec - start->tv_sec) * 1000 +
      (now.tv_nsec - start->tv_nsec) / 1000000;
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
  struct itimerspec period = {{0, 10 * 1000 * 1000}, {0, 10 * 1000 * 1000}};
  struct timespec start;
  clock_gettime(CLOCK_MONOTONIC, &start);
  if (timer_settime(timer, 0, &period, NULL) != 0) {
    perror("timer_settime");
    return 2;
  }
  for (int i = 0; i < 5; i++) {
    siginfo_t info;
    int signal = sigwaitinfo(&set, &info);
    struct itimerspec current;
    if (timer_gettime(timer, &current) != 0) {
      perror("timer_gettime");
      return 2;
    }
    printf(
        "firing %d: signal=%d elapsed_ms=%ld overrun=%d remaining_ns=%ld\n",
        i,
        signal,
        elapsed_ms(&start),
        timer_getoverrun(timer),
        current.it_value.tv_sec * 1000000000L + current.it_value.tv_nsec);
  }
  return 0;
}
