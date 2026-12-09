/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * POSIX message queues between a process and its child (mq_open(3),
 * mq_send(3), mq_receive(3), mq_timedreceive(3), mq_notify(3)). Usage:
 * posix_mq MODE, lines out:
 *
 *   exchange  the child's blocking mq_receive waits for the parent's mq_send
 *             100 ms later, and gets its bytes and priority.
 *   restart   a blocking mq_receive interrupted by a SIGUSR1 whose handler has
 *             SA_RESTART is restarted (signal(7) lists mq_receive among the
 *             calls SA_RESTART restarts) and gets the message sent after; one
 *             whose handler lacks SA_RESTART fails with EINTR.
 *   timeout   an mq_timedreceive on an empty queue, its absolute timeout 200 ms
 *             away: ETIMEDOUT, after the timeout.
 *   notify    a SIGEV_SIGNAL notification: the parent's send to the empty
 *             queue sends the child SIGUSR1 with si_code SI_MESGQ and the
 *             sender's pid.
 *   thread    a SIGEV_THREAD notification (Hermit refuses it by name).
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <mqueue.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/* The queue's name, the main process's own, so that two runs at once on one
   host never share it. */
static char NAME[64];

static void sleep_ms(long ms) {
  struct timespec t = {ms / 1000, (ms % 1000) * 1000 * 1000};
  while (nanosleep(&t, &t) != 0) {
  }
}

static long now_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static const char* name(int error) {
  return error == EINTR ? "EINTR" : error == ETIMEDOUT ? "ETIMEDOUT" : error == EAGAIN ? "EAGAIN"
                                                                                       : strerror(error);
}

static mqd_t open_queue(void) {
  mq_unlink(NAME);
  struct mq_attr attr = {0};
  attr.mq_maxmsg = 4;
  attr.mq_msgsize = 64;
  mqd_t queue = mq_open(NAME, O_CREAT | O_EXCL | O_RDWR, 0600, &attr);
  if (queue == (mqd_t)-1) {
    perror("mq_open");
    exit(2);
  }
  return queue;
}

static void on_usr1(int signal) {
  (void)signal;
}

static volatile sig_atomic_t notified_code, notified_pid;
static void on_notify(int signal, siginfo_t* info, void* context) {
  (void)signal;
  (void)context;
  notified_code = info->si_code;
  notified_pid = info->si_pid;
}

static int exchange(void) {
  mqd_t queue = open_queue();
  pid_t child = fork();
  if (child == 0) {
    char got[64] = {0};
    unsigned priority = 0;
    ssize_t n = mq_receive(queue, got, sizeof got, &priority);
    printf("child received %zd bytes: %s (priority %u)\n", n, got, priority);
    fflush(stdout);
    _exit(0);
  }
  sleep_ms(100);
  if (mq_send(queue, "hello", 6, 3)) {
    perror("mq_send");
    return 2;
  }
  waitpid(child, NULL, 0);
  struct mq_attr attr;
  mq_getattr(queue, &attr);
  printf("queue holds %ld messages\n", attr.mq_curmsgs);
  mq_close(queue);
  mq_unlink(NAME);
  return 0;
}

static int restart(void) {
  for (int restarting = 1; restarting >= 0; restarting--) {
    mqd_t queue = open_queue();
    pid_t child = fork();
    if (child == 0) {
      struct sigaction action = {0};
      action.sa_handler = on_usr1;
      action.sa_flags = restarting ? SA_RESTART : 0;
      sigaction(SIGUSR1, &action, NULL);
      char got[64] = {0};
      ssize_t n = mq_receive(queue, got, sizeof got, NULL);
      if (n < 0) {
        printf("%s: mq_receive %s\n", restarting ? "SA_RESTART" : "no SA_RESTART", name(errno));
      } else {
        printf("%s: mq_receive restarted and got %s\n",
               restarting ? "SA_RESTART" : "no SA_RESTART", got);
      }
      fflush(stdout);
      _exit(0);
    }
    sleep_ms(100);
    kill(child, SIGUSR1);
    sleep_ms(100);
    mq_send(queue, "after", 6, 0);
    waitpid(child, NULL, 0);
    mq_close(queue);
    mq_unlink(NAME);
  }
  return 0;
}

static int timeout(void) {
  mqd_t queue = open_queue();
  struct timespec at;
  clock_gettime(CLOCK_REALTIME, &at);
  at.tv_nsec += 200 * 1000 * 1000;
  if (at.tv_nsec >= 1000000000) {
    at.tv_sec++;
    at.tv_nsec -= 1000000000;
  }
  char got[64];
  long start = now_ms();
  ssize_t n = mq_timedreceive(queue, got, sizeof got, NULL, &at);
  long elapsed = now_ms() - start;
  printf("mq_timedreceive of 200 ms: %s%s\n", n < 0 ? name(errno) : "a message",
         elapsed >= 190 ? " after it" : " before it");
  mq_close(queue);
  mq_unlink(NAME);
  return 0;
}

static int notify(void) {
  mqd_t queue = open_queue();
  int ready[2];
  if (pipe(ready)) return 2;
  pid_t child = fork();
  if (child == 0) {
    struct sigaction action = {0};
    action.sa_sigaction = on_notify;
    action.sa_flags = SA_SIGINFO;
    sigaction(SIGUSR1, &action, NULL);
    sigset_t blocked, old;
    sigemptyset(&blocked);
    sigaddset(&blocked, SIGUSR1);
    sigprocmask(SIG_BLOCK, &blocked, &old);
    struct sigevent event = {0};
    event.sigev_notify = SIGEV_SIGNAL;
    event.sigev_signo = SIGUSR1;
    if (mq_notify(queue, &event)) _exit(3);
    if (write(ready[1], "r", 1) != 1) _exit(4);
    while (!notified_code) sigsuspend(&old);
    printf("notified: si_code is SI_MESGQ: %s, si_pid is the sender's: %s\n",
           notified_code == SI_MESGQ ? "yes" : "no", notified_pid == getppid() ? "yes" : "no");
    fflush(stdout);
    _exit(0);
  }
  char byte;
  if (read(ready[0], &byte, 1) != 1) return 2;
  mq_send(queue, "ping", 5, 0);
  waitpid(child, NULL, 0);
  mq_close(queue);
  mq_unlink(NAME);
  return 0;
}

static void on_thread(union sigval value) {
  (void)value;
}

static int thread(void) {
  mqd_t queue = open_queue();
  struct sigevent event = {0};
  event.sigev_notify = SIGEV_THREAD;
  event.sigev_notify_function = on_thread;
  int registered = mq_notify(queue, &event);
  printf("SIGEV_THREAD: %s\n", registered ? name(errno) : "registered");
  mq_close(queue);
  mq_unlink(NAME);
  return 0;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s exchange|restart|timeout|notify|thread\n", argv[0]);
    return 2;
  }
  const char* mode = argv[1];
  snprintf(NAME, sizeof NAME, "/hermit-posix-mq-%d", (int)getpid());
  if (!strcmp(mode, "exchange")) return exchange();
  if (!strcmp(mode, "restart")) return restart();
  if (!strcmp(mode, "timeout")) return timeout();
  if (!strcmp(mode, "notify")) return notify();
  if (!strcmp(mode, "thread")) return thread();
  fprintf(stderr, "unknown mode %s\n", mode);
  return 2;
}
