/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * System V message queues between a process and its child (msgget(2),
 * msgsnd(2), msgrcv(2), msgctl(2)). Usage: sysv_msg MODE, lines out:
 *
 *   exchange  the child's blocking msgrcv waits for the parent's msgsnd 100 ms
 *             later; then IPC_STAT shows an empty queue, the parent as the
 *             last sender and the child as the last receiver, and times that
 *             are the clock's own; IPC_RMID removes it.
 *   eintr     a blocking msgrcv on an empty queue, and a blocking msgsnd on a
 *             full one, each interrupted by a SIGUSR1 whose handler has
 *             SA_RESTART, fail with EINTR: signal(7) lists both among the
 *             calls never restarted after a handler.
 *   nowait    IPC_NOWAIT: msgrcv on an empty queue fails with ENOMSG, msgsnd
 *             on a full one with EAGAIN.
 *   removed   a child waiting in msgrcv when the queue is removed: EIDRM
 *             (freeque, ipc/msg.c); a msgrcv on an id no queue has: EINVAL.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/msg.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

struct message {
  long type;
  char text[64];
};

static void sleep_ms(long ms) {
  struct timespec t = {ms / 1000, (ms % 1000) * 1000 * 1000};
  while (nanosleep(&t, &t) != 0) {
  }
}

static const char* name(int error) {
  return error == EINTR ? "EINTR" : error == ENOMSG ? "ENOMSG" : error == EAGAIN ? "EAGAIN"
         : error == EINVAL ? "EINVAL" : error == EIDRM ? "EIDRM" : strerror(error);
}

static void on_usr1(int signal) {
  (void)signal;
}

/* A queue that holds one 16-byte message and no more. */
static int small_queue(void) {
  int id = msgget(IPC_PRIVATE, IPC_CREAT | 0600);
  struct msqid_ds status;
  if (id < 0 || msgctl(id, IPC_STAT, &status)) return -1;
  status.msg_qbytes = 16;
  if (msgctl(id, IPC_SET, &status)) return -1;
  struct message full = {1, "0123456789abcde"};
  if (msgsnd(id, &full, 16, IPC_NOWAIT)) return -1;
  return id;
}

static int within_a_second(time_t a, time_t b) {
  return a - b <= 1 && b - a <= 1;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s exchange|eintr|nowait|removed\n", argv[0]);
    return 2;
  }
  const char* mode = argv[1];
  if (!strcmp(mode, "exchange")) {
    time_t made = time(NULL);
    int id = msgget(IPC_PRIVATE, IPC_CREAT | 0600);
    if (id < 0) {
      printf("msgget: %s\n", name(errno));
      return 1;
    }
    pid_t child = fork();
    if (child == 0) {
      struct message got = {0};
      ssize_t n = msgrcv(id, &got, sizeof got.text, 0, 0);
      printf("child received %zd bytes: %s (type %ld)\n", n, got.text, got.type);
      fflush(stdout);
      _exit(n == 6 ? 0 : 1);
    }
    sleep_ms(100);
    struct message hello = {7, "hello"};
    if (msgsnd(id, &hello, 6, 0)) {
      printf("msgsnd: %s\n", name(errno));
      return 1;
    }
    int status;
    waitpid(child, &status, 0);
    time_t after = time(NULL);
    struct msqid_ds queue;
    if (msgctl(id, IPC_STAT, &queue)) {
      printf("IPC_STAT: %s\n", name(errno));
      return 1;
    }
    printf("queue holds %lu messages\n", (unsigned long)queue.msg_qnum);
    printf("last sender is the parent: %s\n", queue.msg_lspid == getpid() ? "yes" : "no");
    printf("last receiver is the child: %s\n", queue.msg_lrpid == child ? "yes" : "no");
    printf("times are the clock's: %s\n",
           within_a_second(queue.msg_ctime, made) && within_a_second(queue.msg_stime, after) &&
                   within_a_second(queue.msg_rtime, after) && queue.msg_ctime <= queue.msg_stime &&
                   queue.msg_stime <= queue.msg_rtime
               ? "yes"
               : "no");
    printf("IPC_RMID: %d\n", msgctl(id, IPC_RMID, NULL));
    printf("IPC_STAT after IPC_RMID: %s\n",
           msgctl(id, IPC_STAT, &queue) ? name(errno) : "no error");
  } else if (!strcmp(mode, "eintr")) {
    for (int sending = 0; sending <= 1; sending++) {
      int id = sending ? small_queue() : msgget(IPC_PRIVATE, IPC_CREAT | 0600);
      if (id < 0) {
        printf("setup: %s\n", name(errno));
        return 1;
      }
      pid_t child = fork();
      if (child == 0) {
        struct sigaction action = {0};
        action.sa_handler = on_usr1;
        action.sa_flags = SA_RESTART;
        sigaction(SIGUSR1, &action, NULL);
        struct message message = {1, "x"};
        int result = sending ? msgsnd(id, &message, 2, 0)
                             : (int)msgrcv(id, &message, sizeof message.text, 0, 0);
        printf("%s: %s despite SA_RESTART\n", sending ? "msgsnd" : "msgrcv",
               result < 0 ? name(errno) : "no error");
        fflush(stdout);
        _exit(0);
      }
      sleep_ms(100);
      kill(child, SIGUSR1);
      waitpid(child, NULL, 0);
      msgctl(id, IPC_RMID, NULL);
    }
  } else if (!strcmp(mode, "nowait")) {
    int empty = msgget(IPC_PRIVATE, IPC_CREAT | 0600);
    struct message message = {1, "x"};
    ssize_t got = msgrcv(empty, &message, sizeof message.text, 0, IPC_NOWAIT);
    printf("msgrcv on an empty queue: %s\n", got < 0 ? name(errno) : "no error");
    int full = small_queue();
    int sent = msgsnd(full, &message, 2, IPC_NOWAIT);
    printf("msgsnd on a full queue: %s\n", sent < 0 ? name(errno) : "no error");
    msgctl(empty, IPC_RMID, NULL);
    msgctl(full, IPC_RMID, NULL);
  } else if (!strcmp(mode, "removed")) {
    int id = msgget(IPC_PRIVATE, IPC_CREAT | 0600);
    int ready[2];
    if (id < 0 || pipe(ready)) {
      perror("setup");
      return 2;
    }
    pid_t child = fork();
    if (child == 0) {
      struct message got;
      if (write(ready[1], "r", 1) != 1) _exit(3);
      ssize_t n = msgrcv(id, &got, sizeof got.text, 0, 0);
      printf("msgrcv when the queue is removed: %s\n", n < 0 ? name(errno) : "no error");
      fflush(stdout);
      _exit(0);
    }
    char byte;
    if (read(ready[0], &byte, 1) != 1) return 2;
    sleep_ms(100);
    msgctl(id, IPC_RMID, NULL);
    waitpid(child, NULL, 0);
    struct message got;
    printf("msgrcv on an id no queue has: %s\n",
           msgrcv(id, &got, sizeof got.text, 0, IPC_NOWAIT) < 0 ? name(errno) : "no error");
  } else {
    fprintf(stderr, "unknown mode %s\n", mode);
    return 2;
  }
  return 0;
}
