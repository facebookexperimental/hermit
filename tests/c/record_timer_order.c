/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/* Guest for the tests in hermit-cli/tests/cli.rs that race a timed wait
 * against a child's exit (record-mode timed waits on the host clock).
 *
 * usage: record_timer_order <mode>
 *   sig-immediate  parent in a 5 s rt_sigtimedwait for SIGCHLD, child
 *                  exits at once: the wait takes the signal.
 *   sig-late       child sleeps 10 s (killed after the verdict): the
 *                  5 s wait times out with EAGAIN.
 *   sleep-early    parent in a clock_nanosleep TIMER_ABSTIME wait whose
 *                  deadline is 20 s out, with a SIGCHLD handler installed
 *                  without SA_RESTART; the child sleeps 2 s and exits, so
 *                  the signal comes long after the parent is asleep and
 *                  long before the deadline: the handler runs and the
 *                  sleep returns EINTR. The line names no clock value.
 *   sleep-near     parent in a clock_nanosleep TIMER_ABSTIME wait with
 *                  absolute deadline D and a SIGCHLD handler; the child
 *                  spins reading CLOCK_MONOTONIC until a read is at or
 *                  after D, prints that read and exits.
 *   futex-near     same shape with a FUTEX_WAIT_BITSET absolute wait and
 *                  a SIGCHLD handler.
 *   sig-near       same shape with a relative rt_sigtimedwait; either
 *                  outcome is Linux-legal.
 *   multi          three waiter threads (absolute nanosleep, absolute
 *                  futex, relative sigtimedwait) with nearby deadlines
 *                  and three children spinning past a shared target past
 *                  them all.
 *
 * The spin makes the exit's commit time C sit at or after D with no
 * timing margin: the child pre-sleeps to 2 ms before its target (bounding
 * recorded clock reads under Hermit; overshoot is harmless) and then
 * reads until a read reaches it. In record the absolute waits therefore
 * time out deterministically (clock_nanosleep 0, futex ETIMEDOUT);
 * rt_sigtimedwait takes the signal or EAGAIN deterministically given the
 * log. Natively only legality is asserted. Record and replay must agree
 * exactly (checked by --verify).
 */

#define _GNU_SOURCE
#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static uint64_t monotonic_ns(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (uint64_t)ts.tv_sec * 1000000000u + (uint64_t)ts.tv_nsec;
}

static void to_abs_timespec(uint64_t ns, struct timespec* out) {
  out->tv_sec = (time_t)(ns / 1000000000u);
  out->tv_nsec = (long)(ns % 1000000000u);
}

static _Atomic int handled;

static void on_chld(int sig) {
  (void)sig;
  atomic_fetch_add(&handled, 1);
}

static void install_handler(void) {
  struct sigaction sa;
  memset(&sa, 0, sizeof(sa));
  sa.sa_handler = on_chld;
  if (sigaction(SIGCHLD, &sa, NULL) != 0) {
    perror("sigaction");
    exit(1);
  }
}

/* The child prints its clock read with one write (under PIPE_BUF, so it
 * never interleaves), then exits. Runs after fork: no stdio. It
 * pre-sleeps to just before its target and then spins reading until a
 * read reaches it, so the printed read, and the exit's commit time C,
 * are at or after the target with no margin argument. */
static void child_spin_past(uint64_t target_ns, uint64_t deadline_ns) {
  uint64_t now_ns = monotonic_ns();
  if (target_ns > now_ns + 2 * 1000 * 1000u) {
    struct timespec sleep;
    uint64_t sleep_ns = target_ns - now_ns - 2 * 1000 * 1000u;
    sleep.tv_sec = (time_t)(sleep_ns / 1000000000u);
    sleep.tv_nsec = (long)(sleep_ns % 1000000000u);
    nanosleep(&sleep, NULL);
  }
  uint64_t read_ns;
  do {
    read_ns = monotonic_ns();
  } while (read_ns < target_ns);
  char line[128];
  int len = snprintf(
      line, sizeof(line), "child_read=%llu deadline=%llu\n",
      (unsigned long long)read_ns, (unsigned long long)deadline_ns);
  if (len > 0) {
    ssize_t w = write(STDOUT_FILENO, line, (size_t)len);
    (void)w;
  }
  _exit(0);
}

static void block_sigchld(void) {
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGCHLD);
  if (pthread_sigmask(SIG_BLOCK, &set, NULL) != 0) {
    perror("pthread_sigmask");
    exit(1);
  }
}

static int run_sig_immediate(void) {
  block_sigchld();
  pid_t child = fork();
  if (child < 0) {
    perror("fork");
    return 1;
  }
  if (child == 0) {
    _exit(0);
  }
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGCHLD);
  struct timespec timeout = {5, 0};
  int signo = sigtimedwait(&set, NULL, &timeout);
  int err = signo < 0 ? errno : 0;
  if (waitpid(child, NULL, 0) != child) {
    perror("waitpid");
    return 1;
  }
  printf("mode=sig-immediate result=%d errno=%d\n", signo, err);
  return 0;
}

static int run_sig_late(void) {
  block_sigchld();
  pid_t child = fork();
  if (child < 0) {
    perror("fork");
    return 1;
  }
  if (child == 0) {
    struct timespec delay = {10, 0};
    nanosleep(&delay, NULL);
    _exit(0);
  }
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGCHLD);
  struct timespec timeout = {5, 0};
  int signo = sigtimedwait(&set, NULL, &timeout);
  int err = signo < 0 ? errno : 0;
  /* The verdict is in; reap without waiting out the 10 s sleep. */
  kill(child, SIGKILL);
  if (waitpid(child, NULL, 0) != child) {
    perror("waitpid");
    return 1;
  }
  printf("mode=sig-late result=%d errno=%d\n", signo, err);
  return 0;
}

/* The SIGCHLD-first twin of sleep-near: the child's exit comes 2 s into
 * an absolute sleep whose deadline is 20 s out. Both margins only stand
 * in for load: the parent must be asleep before the child's 2 s pass,
 * and the child must exit before the 20 s do. A handled signal ends an
 * absolute clock_nanosleep with EINTR, never a restart, whatever
 * SA_RESTART says; install_handler sets no flags. */
static int run_sleep_early(void) {
  install_handler();
  uint64_t deadline = monotonic_ns() + 20ull * 1000 * 1000 * 1000;
  pid_t child = fork();
  if (child < 0) {
    perror("fork");
    return 1;
  }
  if (child == 0) {
    struct timespec delay = {2, 0};
    nanosleep(&delay, NULL);
    _exit(0);
  }
  struct timespec target;
  to_abs_timespec(deadline, &target);
  int ret = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &target, NULL);
  int handled_at_return = atomic_load(&handled);
  pid_t reaped;
  do {
    reaped = waitpid(child, NULL, 0);
  } while (reaped < 0 && errno == EINTR);
  if (reaped != child) {
    perror("waitpid");
    return 1;
  }
  printf(
      "mode=sleep-early result=%d errno=%d handled=%d\n", ret == 0 ? 0 : -1, ret,
      handled_at_return);
  return 0;
}

/* One near-case parent: absolute deadline D 200 ms out; the child spins
 * past D, prints its read and exits. Prints the deadline and the wait's
 * outcome; the handler count shows the signal was delivered on return. */
static int run_near(const char* mode) {
  uint64_t deadline = monotonic_ns() + 200 * 1000 * 1000u;
  int with_handler = strcmp(mode, "sig-near") != 0;
  if (with_handler) {
    install_handler();
  } else {
    block_sigchld();
  }
  pid_t child = fork();
  if (child < 0) {
    perror("fork");
    return 1;
  }
  if (child == 0) {
    child_spin_past(deadline, deadline);
  }
  int result = 0;
  int err = 0;
  if (strcmp(mode, "sleep-near") == 0) {
    struct timespec target;
    to_abs_timespec(deadline, &target);
    result = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &target, NULL);
    err = result != 0 ? result : 0;
    result = result == 0 ? 0 : -1;
  } else if (strcmp(mode, "futex-near") == 0) {
    static _Atomic int word;
    struct timespec target;
    to_abs_timespec(deadline, &target);
    long ret = syscall(
        SYS_futex, &word, FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG, 0, &target, NULL,
        FUTEX_BITSET_MATCH_ANY);
    result = (int)ret;
    err = ret < 0 ? errno : 0;
  } else if (strcmp(mode, "sig-near") == 0) {
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGCHLD);
    struct timespec timeout = {0, 200 * 1000 * 1000};
    result = sigtimedwait(&set, NULL, &timeout);
    err = result < 0 ? errno : 0;
  } else {
    fprintf(stderr, "unknown near mode %s\n", mode);
    return 2;
  }
  pid_t reaped;
  do {
    reaped = waitpid(child, NULL, 0);
  } while (reaped < 0 && errno == EINTR);
  if (reaped != child) {
    perror("waitpid");
    return 1;
  }
  printf(
      "mode=%s deadline=%llu result=%d errno=%d handled=%d\n", mode,
      (unsigned long long)deadline, result, err, atomic_load(&handled));
  return 0;
}

struct waiter_arg {
  int index;
  uint64_t deadline;
  int result;
  int err;
};

static void* multi_waiter(void* arg) {
  struct waiter_arg* waiter = arg;
  if (waiter->index == 0) {
    struct timespec target;
    to_abs_timespec(waiter->deadline, &target);
    int ret = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &target, NULL);
    waiter->err = ret != 0 ? ret : 0;
    waiter->result = ret == 0 ? 0 : -1;
  } else if (waiter->index == 1) {
    static _Atomic int word;
    struct timespec target;
    to_abs_timespec(waiter->deadline, &target);
    long ret = syscall(
        SYS_futex, &word, FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG, 0, &target, NULL,
        FUTEX_BITSET_MATCH_ANY);
    waiter->result = (int)ret;
    waiter->err = ret < 0 ? errno : 0;
  } else {
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGCHLD);
    struct timespec timeout = {0, 200 * 1000 * 1000};
    waiter->result = sigtimedwait(&set, NULL, &timeout);
    waiter->err = waiter->result < 0 ? errno : 0;
  }
  return NULL;
}

static int run_multi(void) {
  /* The absolute waiters carry a SIGCHLD handler so the order is
   * observable (a signal first would interrupt); the sigtimedwait thread
   * blocks SIGCHLD and takes it directly. */
  install_handler();
  uint64_t base = monotonic_ns() + 200 * 1000 * 1000u;
  uint64_t target = base + 50 * 1000 * 1000u;
  struct waiter_arg waiters[3] = {
      {0, base, 0, 0},
      {1, base + 10 * 1000 * 1000u, 0, 0},
      {2, base + 20 * 1000 * 1000u, 0, 0},
  };
  pthread_t threads[3];
  /* The sigtimedwait thread blocks SIGCHLD; its siblings inherit the
   * process mask with the handler installed. Block here first so the new
   * thread starts blocked, then unblock for the absolute waiters. */
  block_sigchld();
  if (pthread_create(&threads[2], NULL, multi_waiter, &waiters[2]) != 0) {
    fprintf(stderr, "pthread_create failed\n");
    return 1;
  }
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGCHLD);
  if (pthread_sigmask(SIG_UNBLOCK, &set, NULL) != 0) {
    perror("pthread_sigmask");
    return 1;
  }
  for (int i = 0; i < 2; i++) {
    if (pthread_create(&threads[i], NULL, multi_waiter, &waiters[i]) != 0) {
      fprintf(stderr, "pthread_create failed\n");
      return 1;
    }
  }
  /* All three children spin past the shared target, past every deadline,
   * and print it with their reads. */
  pid_t children[3];
  for (int i = 0; i < 3; i++) {
    pid_t child = fork();
    if (child < 0) {
      perror("fork");
      return 1;
    }
    if (child == 0) {
      child_spin_past(target, target);
    }
    children[i] = child;
  }
  for (int i = 0; i < 3; i++) {
    pthread_join(threads[i], NULL);
  }
  for (int i = 0; i < 3; i++) {
    pid_t reaped;
    do {
      reaped = waitpid(children[i], NULL, 0);
    } while (reaped < 0 && errno == EINTR);
    if (reaped != children[i]) {
      perror("waitpid");
      return 1;
    }
  }
  /* The waiters' deadlines are nominal for the relative sigtimedwait
   * (index 2): its real deadline is its start plus 200 ms, within a few
   * ms of the nominal one, and either outcome is legal for it. */
  for (int i = 0; i < 3; i++) {
    printf(
        "mode=multi waiter=%d deadline=%llu result=%d errno=%d\n", i,
        (unsigned long long)waiters[i].deadline, waiters[i].result,
        waiters[i].err);
  }
  return 0;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s <mode>\n", argv[0]);
    return 2;
  }
  const char* mode = argv[1];
  if (strcmp(mode, "sig-immediate") == 0) {
    return run_sig_immediate();
  }
  if (strcmp(mode, "sig-late") == 0) {
    return run_sig_late();
  }
  if (strcmp(mode, "sleep-early") == 0) {
    return run_sleep_early();
  }
  if (
      strcmp(mode, "sleep-near") == 0 || strcmp(mode, "futex-near") == 0 ||
      strcmp(mode, "sig-near") == 0) {
    return run_near(mode);
  }
  if (strcmp(mode, "multi") == 0) {
    return run_multi();
  }
  fprintf(stderr, "unknown mode %s\n", mode);
  return 2;
}
