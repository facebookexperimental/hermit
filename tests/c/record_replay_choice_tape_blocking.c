/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * The choice sites the yielding race guest can't reach, for the record/replay
 * choice-tape test in hermit-cli/tests/record_replay.rs. The main thread
 * waits in sigsuspend, a backgrounded call, until a sibling that yields
 * around the signal wakes it; it then vforks a child that yields and waits
 * in waitpid, another backgrounded call, before forking one more. A choice
 * asked outside its thread's turn stops a controlled run by name, so this
 * recording and its replay only pass while every draw, a vfork child's
 * starting priority included, comes from its own turn under the recording
 * configuration, whose blocking paths run on real time.
 *
 * Usage: record_replay_choice_tape_blocking
 */

#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t usr1;
static pthread_t main_thread;

static void on_usr1(int sig) {
  (void)sig;
  usr1 += 1;
}

static void* sibling(void* arg) {
  (void)arg;
  for (int i = 0; i < 5; i++) {
    sched_yield();
  }
  if (pthread_kill(main_thread, SIGUSR1) != 0) {
    return (void*)1;
  }
  for (int i = 0; i < 5; i++) {
    sched_yield();
  }
  return NULL;
}

static int wait_for_child(pid_t child) {
  int status = 0;
  if (child < 0 || waitpid(child, &status, 0) != child) {
    return -1;
  }
  return WEXITSTATUS(status);
}

int main(void) {
  main_thread = pthread_self();
  struct sigaction action;
  memset(&action, 0, sizeof(action));
  action.sa_handler = on_usr1;
  sigemptyset(&action.sa_mask);
  if (sigaction(SIGUSR1, &action, NULL) != 0) {
    return 2;
  }
  sigset_t usr1_only;
  sigset_t unblocked;
  sigemptyset(&usr1_only);
  sigaddset(&usr1_only, SIGUSR1);
  if (sigprocmask(SIG_BLOCK, &usr1_only, &unblocked) != 0) {
    return 2;
  }
  pthread_t thread;
  if (pthread_create(&thread, NULL, sibling, NULL) != 0) {
    return 2;
  }
  while (!usr1) {
    sigsuspend(&unblocked);
  }
  pid_t vforked = vfork();
  if (vforked == 0) {
    for (int i = 0; i < 5; i++) {
      sched_yield();
    }
    _exit(7);
  }
  int vfork_status = wait_for_child(vforked);
  pid_t forked = fork();
  if (forked == 0) {
    for (int i = 0; i < 5; i++) {
      sched_yield();
    }
    _exit(9);
  }
  int fork_status = wait_for_child(forked);
  void* result = NULL;
  if (pthread_join(thread, &result) != 0 || result != NULL) {
    return 2;
  }
  printf(
      "usr1=%d vfork=%d fork=%d\n", (int)usr1, vfork_status, fork_status);
  return 0;
}
