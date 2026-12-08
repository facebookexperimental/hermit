/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A thread blocked in a system call runs the handler of a signal another
 * thread of its process sends it with tgkill(2), and the call then goes on as
 * Linux decides: the handler has SA_RESTART, so a read(2) restarts and a
 * FUTEX_WAIT returns to its caller's loop, which waits again. For each of a
 * standard signal (SIGUSR1) and a real-time one (SIGRTMIN+1), and each of the
 * two waits (read, futex), the receiver blocks, the sender signals it and
 * waits for the handler's acknowledgement, then releases the wait. Prints one
 * line per case.
 */

#define _GNU_SOURCE
#include <linux/futex.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

static int block_pipe[2];
static int ack_pipe[2];
static int tid_pipe[2];
static int signal_number;
static int use_futex;
static volatile int futex_word;

static void handler(int signal) {
  (void)signal;
  char ack = 'h';
  if (write(ack_pipe[1], &ack, 1) != 1) {
    _exit(20);
  }
}

static void *receiver(void *argument) {
  (void)argument;
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, signal_number);
  if (pthread_sigmask(SIG_UNBLOCK, &set, NULL) != 0) {
    _exit(21);
  }
  pid_t tid = (pid_t)syscall(SYS_gettid);
  if (write(tid_pipe[1], &tid, sizeof tid) != sizeof tid) {
    _exit(22);
  }
  if (use_futex) {
    while (futex_word == 0) {
      syscall(SYS_futex, &futex_word, FUTEX_WAIT_PRIVATE, 0, NULL, NULL, 0);
    }
    return NULL;
  }
  char byte;
  if (read(block_pipe[0], &byte, 1) != 1) {
    _exit(23);
  }
  return NULL;
}

static int run_case(int signal, int futex, const char *name) {
  signal_number = signal;
  use_futex = futex;
  futex_word = 0;
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_handler = handler;
  action.sa_flags = SA_RESTART;
  sigemptyset(&action.sa_mask);
  if (sigaction(signal, &action, NULL) != 0) {
    return 1;
  }
  /* Only the receiver takes the signal. */
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, signal);
  if (pthread_sigmask(SIG_BLOCK, &set, NULL) != 0) {
    return 2;
  }
  if (pipe(block_pipe) != 0 || pipe(ack_pipe) != 0 || pipe(tid_pipe) != 0) {
    return 3;
  }
  pthread_t thread;
  if (pthread_create(&thread, NULL, receiver, NULL) != 0) {
    return 4;
  }
  pid_t tid;
  if (read(tid_pipe[0], &tid, sizeof tid) != sizeof tid) {
    return 5;
  }
  /* Give the receiver time to block in its wait. */
  usleep(1000);
  if (syscall(SYS_tgkill, getpid(), tid, signal) != 0) {
    perror("tgkill");
    return 6;
  }
  char ack;
  if (read(ack_pipe[0], &ack, 1) != 1) {
    return 7;
  }
  if (futex) {
    futex_word = 1;
    syscall(SYS_futex, &futex_word, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
  } else if (write(block_pipe[1], "x", 1) != 1) {
    return 8;
  }
  if (pthread_join(thread, NULL) != 0) {
    return 9;
  }
  close(block_pipe[0]);
  close(block_pipe[1]);
  close(ack_pipe[0]);
  close(ack_pipe[1]);
  close(tid_pipe[0]);
  close(tid_pipe[1]);
  printf("%s: handler ran, wait ended\n", name);
  fflush(stdout);
  return 0;
}

int main(void) {
  int status = run_case(SIGUSR1, 0, "SIGUSR1 in read");
  if (status == 0) {
    status = run_case(SIGUSR1, 1, "SIGUSR1 in futex");
  }
  if (status == 0) {
    status = run_case(SIGRTMIN + 1, 0, "SIGRTMIN+1 in read");
  }
  if (status == 0) {
    status = run_case(SIGRTMIN + 1, 1, "SIGRTMIN+1 in futex");
  }
  return status;
}
