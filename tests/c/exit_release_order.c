/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * The order an exit releases a process's descriptors in, as an epoll shows
 * it: a child holds the write ends of three pipes, whose read ends a parent's
 * epoll watches, and exits. Each last close makes its pipe's read end ready
 * (end of file), and the epoll lists ready items in the order they became
 * ready.
 *
 * Linux's exit closes the descriptors upwards (close_files), but queues each
 * final fput as task work, which runs last in, first out after the closes
 * (fs/file_table.c, kernel/task_work.c): the highest descriptor's pipe is
 * released first. The parent closes its own write ends before it lets the
 * child exit (the `go` pipe), so the child's exit drops every last reference
 * whatever the schedule: were the child to exit first, the parent's own
 * closes, one call each, upwards, would release the pipes. Linux prints:
 *   exit: ready 2 1 0
 */

#define _GNU_SOURCE

#include <stdio.h>
#include <sys/epoll.h>
#include <sys/wait.h>
#include <unistd.h>

#define PIPES 3

int main(void) {
  int epoll = epoll_create1(EPOLL_CLOEXEC);
  if (epoll < 0) {
    perror("epoll_create1");
    return 1;
  }
  int pipes[PIPES][2];
  for (int k = 0; k < PIPES; k++) {
    if (pipe(pipes[k]) != 0) {
      perror("pipe");
      return 1;
    }
    struct epoll_event event = {.events = EPOLLIN, .data = {.u32 = (unsigned)k}};
    if (epoll_ctl(epoll, EPOLL_CTL_ADD, pipes[k][0], &event) != 0) {
      perror("epoll_ctl");
      return 1;
    }
  }
  int go[2];
  if (pipe(go) != 0) {
    perror("pipe");
    return 1;
  }
  pid_t child = fork();
  if (child < 0) {
    perror("fork");
    return 1;
  }
  if (child == 0) {
    close(go[1]);
    for (int k = 0; k < PIPES; k++) {
      close(pipes[k][0]);
    }
    /* Wait until the parent holds no write end, then exit holding them. */
    char byte;
    if (read(go[0], &byte, 1) < 0) {
      _exit(1);
    }
    _exit(0);
  }
  close(go[0]);
  for (int k = 0; k < PIPES; k++) {
    close(pipes[k][1]);
  }
  /* The child may exit now: end of file on `go`. */
  close(go[1]);
  if (waitpid(child, NULL, 0) != child) {
    perror("waitpid");
    return 1;
  }
  struct epoll_event ready[PIPES];
  int count = epoll_wait(epoll, ready, PIPES, -1);
  printf("exit: ready");
  for (int i = 0; i < count; i++) {
    printf(" %u", ready[i].data.u32);
  }
  printf("\n");
  return 0;
}
