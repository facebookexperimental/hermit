/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * execve from a two-thread process, with the other thread in each state an
 * exec can find it in.
 *
 * A successful execve kills every other thread of the process, wherever it
 * is: de_thread sends each SIGKILL, which ends its wait or its run, waits for
 * them to exit, and then the exec goes on (fs/exec.c). In the first modes
 * the main thread execs while the sibling is
 *
 *   epoll    blocked in epoll_wait on an empty epoll, with no timeout;
 *   pipe     blocked in a read from a pipe nobody writes;
 *   futex    blocked in pthread_cond_wait on a condition nobody signals;
 *   pause    blocked in pause, with no signal coming;
 *   spin     running a loop that makes no system call;
 *   syscall  running a loop of system calls that do not block (getppid and
 *            sched_yield);
 *   signal   taking a SIGUSR1 the main thread sends it just before the exec,
 *            blocked in pause with a handler for it;
 *   handler  running a loop inside its SIGUSR1 handler;
 *   zombie   exited, and never joined.
 *
 * In the last mode the threads change places:
 *
 *   worker   the sibling execs while the main thread, the group leader, is
 *            blocked in pthread_join; the exec kills the leader and makes
 *            the sibling the leader, with the process's pid as its thread id.
 *
 * The thread that execs runs this program again by its argv[0], so run it by
 * its path, as `after <mode>`, which checks that the exec left one thread,
 * the leader, and prints a second line. Linux prints, for example:
 *   epoll: exec with the sibling blocked
 *   after epoll: rc=0
 */

#define _GNU_SOURCE

#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static int ready[2];
static int never[2];
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t nobody = PTHREAD_COND_INITIALIZER;
static const char* mode;
static char* program;
static volatile unsigned long spins;
/* Never set: a loop on it takes a conditional branch at every turn, as a real
 * spin on a flag does, so a backend that preempts by counting retired
 * conditional branches can preempt it. */
static volatile int stop;

static void announce(void) {
  char byte = 'r';
  if (write(ready[1], &byte, 1) != 1) {
    _exit(3);
  }
}

static void await_announcement(void) {
  char byte;
  if (read(ready[0], &byte, 1) != 1) {
    perror("read");
    exit(1);
  }
}

static void settle(long nanoseconds) {
  struct timespec pause_for = {0, nanoseconds};
  nanosleep(&pause_for, NULL);
}

static void exec_after(const char* line) {
  printf("%s: %s\n", mode, line);
  fflush(stdout);
  char* const args[] = {program, "after", (char*)mode, NULL};
  execv(program, args);
  perror("execv");
  exit(1);
}

static void on_usr1(int signal) {
  (void)signal;
  if (strcmp(mode, "handler") == 0) {
    announce();
    while (!stop) {
      spins++;
    }
  }
}

static void* sibling(void* arg) {
  (void)arg;
  if (strcmp(mode, "epoll") == 0) {
    int epoll = epoll_create1(0);
    struct epoll_event event;
    if (epoll < 0) {
      _exit(4);
    }
    announce();
    epoll_wait(epoll, &event, 1, -1);
  } else if (strcmp(mode, "pipe") == 0) {
    char byte;
    announce();
    if (read(never[0], &byte, 1) >= 0) {
      _exit(5);
    }
  } else if (strcmp(mode, "futex") == 0) {
    pthread_mutex_lock(&lock);
    announce();
    for (;;) {
      pthread_cond_wait(&nobody, &lock);
    }
  } else if (strcmp(mode, "spin") == 0) {
    announce();
    while (!stop) {
      spins++;
    }
  } else if (strcmp(mode, "syscall") == 0) {
    announce();
    for (;;) {
      syscall(SYS_getppid);
      /* Without a yield, a loop of calls this cheap makes every unit of a
       * deterministic clock cost many scheduler turns. */
      sched_yield();
    }
  } else if (strcmp(mode, "zombie") == 0) {
    announce();
    return NULL;
  } else if (strcmp(mode, "worker") == 0) {
    announce();
    exec_after("exec from the sibling with the leader blocked");
  } else {
    /* pause, signal and handler. */
    announce();
    for (;;) {
      pause();
    }
  }
  /* The wait returned, which only the exec's kill may end. */
  _exit(6);
}

static int known_mode(const char* name) {
  static const char* const modes[] = {
      "epoll",
      "pipe",
      "futex",
      "pause",
      "spin",
      "syscall",
      "signal",
      "handler",
      "zombie",
      "worker",
  };
  for (size_t i = 0; i < sizeof(modes) / sizeof(modes[0]); i++) {
    if (strcmp(name, modes[i]) == 0) {
      return 1;
    }
  }
  return 0;
}

int main(int argc, char** argv) {
  if (argc == 3 && strcmp(argv[1], "after") == 0) {
    /* The exec left one thread, the leader. */
    pid_t pid = getpid();
    pid_t tid = (pid_t)syscall(SYS_gettid);
    if (tid != pid) {
      printf("after %s: thread %d is not the leader %d\n", argv[2], tid, pid);
      return 1;
    }
    printf("after %s: rc=0\n", argv[2]);
    return 0;
  }
  if (argc != 2 || !known_mode(argv[1])) {
    fprintf(
        stderr,
        "usage: %s "
        "epoll|pipe|futex|pause|spin|syscall|signal|handler|zombie|worker\n",
        argv[0]);
    return 2;
  }
  mode = argv[1];
  program = argv[0];
  if (pipe(ready) != 0 || pipe(never) != 0) {
    perror("pipe");
    return 1;
  }
  struct sigaction action;
  memset(&action, 0, sizeof(action));
  action.sa_handler = on_usr1;
  sigemptyset(&action.sa_mask);
  if (sigaction(SIGUSR1, &action, NULL) != 0) {
    perror("sigaction");
    return 1;
  }
  pthread_t thread;
  if (pthread_create(&thread, NULL, sibling, NULL) != 0) {
    fprintf(stderr, "pthread_create failed\n");
    return 1;
  }
  await_announcement();
  if (strcmp(mode, "worker") == 0) {
    /* Blocked here until the sibling's exec kills this thread. */
    pthread_join(thread, NULL);
    printf("worker: the sibling's exec did not kill the leader\n");
    return 1;
  }
  if (strcmp(mode, "signal") == 0) {
    /* Exec while the signal is on its way to the sibling. */
    if (pthread_kill(thread, SIGUSR1) != 0) {
      fprintf(stderr, "pthread_kill failed\n");
      return 1;
    }
    exec_after("exec with a signal on its way to the sibling");
  }
  if (strcmp(mode, "handler") == 0) {
    if (pthread_kill(thread, SIGUSR1) != 0) {
      fprintf(stderr, "pthread_kill failed\n");
      return 1;
    }
    await_announcement();
  }
  if (strcmp(mode, "spin") == 0 || strcmp(mode, "syscall") == 0 ||
      strcmp(mode, "handler") == 0) {
    /* Let the sibling run into its loop: a short pause, since a running
     * sibling makes every unit of a deterministic clock cost real work. */
    settle(100 * 1000);
    exec_after("exec with the sibling running");
  }
  /* Give the sibling the time to enter its wait, or to exit, after its
   * announcement. */
  settle(20 * 1000 * 1000);
  if (strcmp(mode, "zombie") == 0) {
    exec_after("exec with the sibling exited and not joined");
  }
  exec_after("exec with the sibling blocked");
  return 1;
}
