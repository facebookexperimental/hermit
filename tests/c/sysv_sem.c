/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * System V semaphores between a process and its children (semget(2),
 * semop(2), semtimedop(2), semctl(2)). Usage: sysv_sem MODE, lines out:
 *
 *   undo-ab, undo-ba  SEM_UNDO at exit, two holders in each order: a set at 2,
 *                     holders A and B each take 1 with SEM_UNDO, a waiter W
 *                     takes 1 twice; each holder's exit gives its 1 back,
 *                     which W takes. After each exit: the value and how many
 *                     wait (GETNCNT).
 *   waiters           three children wait to take 1 from a set at 0; once all
 *                     three wait (GETNCNT 3), the parent gives 1 three times
 *                     and prints which child took each. Linux promises no
 *                     order, so only Hermit's repeatability is checked.
 *   zero              a child waits for zero on a set at 1 (GETZCNT 1); taking
 *                     the 1 lets it go.
 *   eintr             a blocking semop and semtimedop, each interrupted by a
 *                     SIGUSR1 handler with SA_RESTART: EINTR, never restarted
 *                     (signal(7)); a semtimedop of 200 ms: EAGAIN after it.
 *   removed           a child waiting in semop when the set is removed: EIDRM;
 *                     a semop on an id no set has: EINVAL.
 *   times             sem_ctime and sem_otime are the clock's own.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/sem.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

union semun {
  int val;
  struct semid_ds* buf;
  unsigned short* array;
};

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
  return error == EINTR ? "EINTR" : error == EAGAIN ? "EAGAIN" : error == EIDRM ? "EIDRM"
         : error == EINVAL ? "EINVAL" : strerror(error);
}

static int add(int id, short op, short flags) {
  struct sembuf sop = {0, op, flags};
  return semop(id, &sop, 1);
}

static int value(int id) {
  return semctl(id, 0, GETVAL);
}

static void on_usr1(int signal) {
  (void)signal;
}

/* Read one byte from `fd`, as a child's report. */
static char report(int fd) {
  char byte = 0;
  if (read(fd, &byte, 1) != 1) {
    perror("report");
    exit(2);
  }
  return byte;
}

/* Wait until `count` tasks wait to take from semaphore 0 of `id`. */
static void until_waiting(int id, int count, int cmd) {
  while (semctl(id, 0, cmd) != count) sleep_ms(10);
}

static int undo(int a_first) {
  int id = semget(IPC_PRIVATE, 1, IPC_CREAT | 0600);
  union semun two = {.val = 2};
  int reports[2], go_a[2], go_b[2];
  if (id < 0 || semctl(id, 0, SETVAL, two) || pipe(reports) || pipe(go_a) || pipe(go_b)) {
    perror("setup");
    return 2;
  }
  pid_t holders[2];
  for (int h = 0; h < 2; h++) {
    int* go = h == 0 ? go_a : go_b;
    holders[h] = fork();
    if (holders[h] == 0) {
      if (add(id, -1, SEM_UNDO)) _exit(3);
      if (write(reports[1], h == 0 ? "a" : "b", 1) != 1) _exit(4);
      char byte;
      if (read(go[0], &byte, 1) != 1) _exit(5);
      _exit(0); /* the exit gives the 1 back */
    }
    report(reports[0]);
  }
  pid_t waiter = fork();
  if (waiter == 0) {
    for (int taken = 1; taken <= 2; taken++) {
      if (add(id, -1, 0)) _exit(6);
      if (write(reports[1], taken == 1 ? "1" : "2", 1) != 1) _exit(7);
    }
    _exit(0);
  }
  until_waiting(id, 1, GETNCNT);
  printf("holders took 2, value %d, waiting %d\n", value(id), semctl(id, 0, GETNCNT));
  for (int step = 0; step < 2; step++) {
    int h = (step == 0) == a_first ? 0 : 1;
    int* go = h == 0 ? go_a : go_b;
    if (write(go[1], "g", 1) != 1) return 2;
    waitpid(holders[h], NULL, 0);
    char taken = report(reports[0]);
    /* After its first take the waiter waits again for its second. */
    if (step == 0) until_waiting(id, 1, GETNCNT);
    printf("after %s's exit: the waiter took %c, value %d, waiting %d\n", h == 0 ? "A" : "B",
           taken, value(id), semctl(id, 0, GETNCNT));
  }
  waitpid(waiter, NULL, 0);
  semctl(id, 0, IPC_RMID);
  return 0;
}

static int waiters(void) {
  int id = semget(IPC_PRIVATE, 1, IPC_CREAT | 0600);
  int reports[2];
  if (id < 0 || pipe(reports)) {
    perror("setup");
    return 2;
  }
  pid_t children[3];
  for (int c = 0; c < 3; c++) {
    children[c] = fork();
    if (children[c] == 0) {
      if (add(id, -1, 0)) _exit(3);
      char me = (char)('1' + c);
      if (write(reports[1], &me, 1) != 1) _exit(4);
      _exit(0);
    }
  }
  until_waiting(id, 3, GETNCNT);
  printf("waiting %d\n", semctl(id, 0, GETNCNT));
  printf("order:");
  for (int give = 0; give < 3; give++) {
    if (add(id, 1, 0)) return 2;
    printf(" %c", report(reports[0]));
  }
  printf("\n");
  for (int c = 0; c < 3; c++) waitpid(children[c], NULL, 0);
  printf("waiting %d\n", semctl(id, 0, GETNCNT));
  semctl(id, 0, IPC_RMID);
  return 0;
}

static int zero(void) {
  int id = semget(IPC_PRIVATE, 1, IPC_CREAT | 0600);
  union semun one = {.val = 1};
  if (id < 0 || semctl(id, 0, SETVAL, one)) {
    perror("setup");
    return 2;
  }
  pid_t child = fork();
  if (child == 0) _exit(add(id, 0, 0) ? 3 : 0);
  until_waiting(id, 1, GETZCNT);
  printf("waiting for zero %d, for a decrease %d\n", semctl(id, 0, GETZCNT),
         semctl(id, 0, GETNCNT));
  add(id, -1, 0);
  int status;
  waitpid(child, &status, 0);
  printf("the waiter went on: %s, waiting for zero %d\n",
         WIFEXITED(status) && WEXITSTATUS(status) == 0 ? "yes" : "no", semctl(id, 0, GETZCNT));
  semctl(id, 0, IPC_RMID);
  return 0;
}

static int eintr(void) {
  for (int timed = 0; timed <= 1; timed++) {
    int id = semget(IPC_PRIVATE, 1, IPC_CREAT | 0600);
    pid_t child = fork();
    if (child == 0) {
      struct sigaction action = {0};
      action.sa_handler = on_usr1;
      action.sa_flags = SA_RESTART;
      sigaction(SIGUSR1, &action, NULL);
      struct sembuf take = {0, -1, 0};
      struct timespec long_wait = {60, 0};
      int result = timed ? semtimedop(id, &take, 1, &long_wait) : semop(id, &take, 1);
      printf("%s: %s despite SA_RESTART\n", timed ? "semtimedop" : "semop",
             result < 0 ? name(errno) : "no error");
      fflush(stdout);
      _exit(0);
    }
    until_waiting(id, 1, GETNCNT);
    kill(child, SIGUSR1);
    waitpid(child, NULL, 0);
    semctl(id, 0, IPC_RMID);
  }
  int id = semget(IPC_PRIVATE, 1, IPC_CREAT | 0600);
  struct sembuf take = {0, -1, 0};
  struct timespec wait = {0, 200 * 1000 * 1000};
  long start = now_ms();
  int result = semtimedop(id, &take, 1, &wait);
  long elapsed = now_ms() - start;
  printf("semtimedop of 200 ms: %s%s\n", result < 0 ? name(errno) : "no error",
         elapsed >= 200 ? " after it" : " before it");
  semctl(id, 0, IPC_RMID);
  return 0;
}

static int removed(void) {
  int id = semget(IPC_PRIVATE, 1, IPC_CREAT | 0600);
  pid_t child = fork();
  if (child == 0) {
    int result = add(id, -1, 0);
    printf("semop when the set is removed: %s\n", result < 0 ? name(errno) : "no error");
    fflush(stdout);
    _exit(0);
  }
  until_waiting(id, 1, GETNCNT);
  semctl(id, 0, IPC_RMID);
  waitpid(child, NULL, 0);
  printf("semop on an id no set has: %s\n", add(id, -1, 0) < 0 ? name(errno) : "no error");
  return 0;
}

static int within_a_second(time_t a, time_t b) {
  return a - b <= 1 && b - a <= 1;
}

static int times(void) {
  time_t made = time(NULL);
  int id = semget(IPC_PRIVATE, 1, IPC_CREAT | 0600);
  struct semid_ds status;
  union semun arg = {.buf = &status};
  if (id < 0 || semctl(id, 0, IPC_STAT, arg)) {
    perror("IPC_STAT");
    return 2;
  }
  printf("new set: ctime is the clock's %s, otime %ld\n",
         within_a_second(status.sem_ctime, made) ? "yes" : "no", (long)status.sem_otime);
  sleep_ms(1500);
  time_t later = time(NULL);
  add(id, 1, 0);
  semctl(id, 0, IPC_STAT, arg);
  printf("after a semop: otime is the clock's %s, ctime unchanged %s\n",
         within_a_second(status.sem_otime, later) ? "yes" : "no",
         within_a_second(status.sem_ctime, made) ? "yes" : "no");
  semctl(id, 0, IPC_RMID);
  return 0;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s undo-ab|undo-ba|waiters|zero|eintr|removed|times\n", argv[0]);
    return 2;
  }
  const char* mode = argv[1];
  if (!strcmp(mode, "undo-ab")) return undo(1);
  if (!strcmp(mode, "undo-ba")) return undo(0);
  if (!strcmp(mode, "waiters")) return waiters();
  if (!strcmp(mode, "zero")) return zero();
  if (!strcmp(mode, "eintr")) return eintr();
  if (!strcmp(mode, "removed")) return removed();
  if (!strcmp(mode, "times")) return times();
  fprintf(stderr, "unknown mode %s\n", mode);
  return 2;
}
