/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * The order one call releases several descriptors in, as an epoll shows it.
 * A child holds the only write ends of three pipes, whose read ends the
 * parent's epoll watches, and closes them all with one call: its exit, a
 * close_range(2) (also one that starts at descriptor 0, holding pipe 0's
 * write end there), or an exec that closes them as close-on-exec (also with
 * pipe 0's write end at descriptor 0). Each last close makes its pipe's read
 * end ready (end of file), and the epoll lists ready items in the order they
 * became ready.
 *
 * Linux closes the descriptors upwards (close_files at exit, __range_close,
 * do_close_on_exec), but queues each final fput as task work, which runs
 * last in, first out once the closes are done (fs/file_table.c fput,
 * kernel/task_work.c task_work_run): the highest descriptor's pipe is
 * released first and descriptor 0's last. The parent closes its own write
 * ends before it lets the child go, so the child's call drops every last
 * reference whatever the schedule. Linux prints:
 *   exit: ready 2 1 0
 *   close_range: ready 2 1 0
 *   close_range from 0: ready 2 1 0
 *   exec: ready 2 1 0
 *   exec closing 0: ready 2 1 0
 */

#define _GNU_SOURCE

#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define PIPES 3

enum mode { EXIT, CLOSE_RANGE, CLOSE_RANGE_FROM_0, EXEC, EXEC_CLOSING_0, MODES };

static const char* const NAMES[MODES] = {
    "exit",
    "close_range",
    "close_range from 0",
    "exec",
    "exec closing 0",
};

/* The image the exec modes start: it tells the parent the exec is done, and
 * so are its closes, then waits for the parent to finish. */
static int exec_target(const char* go_fd, const char* done_fd) {
  char byte = 'e';
  if (write(atoi(go_fd), &byte, 1) != 1) {
    return 1;
  }
  return read(atoi(done_fd), &byte, 1) < 0;
}

/* The child's part. Its standard streams may be closed, so it reports
 * failure by its exit status alone. */
static void child(
    enum mode mode,
    const char* self,
    int pipes[PIPES][2],
    int start,
    int go,
    int done) {
  char byte;
  if (read(start, &byte, 1) != 1) {
    _exit(10);
  }
  close(start);
  if (mode == CLOSE_RANGE_FROM_0 || mode == EXEC_CLOSING_0) {
    /* Pipe 0's write end moves to descriptor 0, close-on-exec for exec. */
    int moved = mode == EXEC_CLOSING_0 ? dup3(pipes[0][1], 0, O_CLOEXEC)
                                       : dup2(pipes[0][1], 0);
    if (moved != 0 || close(pipes[0][1]) != 0) {
      _exit(11);
    }
  }
  switch (mode) {
    case EXIT:
      _exit(0);
    case CLOSE_RANGE:
    case CLOSE_RANGE_FROM_0: {
      unsigned first = mode == CLOSE_RANGE ? (unsigned)pipes[0][1] : 0;
      if (syscall(SYS_close_range, first, (unsigned)pipes[PIPES - 1][1], 0) !=
          0) {
        _exit(12);
      }
      byte = 'c';
      if (write(go, &byte, 1) != 1 || read(done, &byte, 1) < 0) {
        _exit(13);
      }
      _exit(0);
    }
    default: {
      char go_fd[16];
      char done_fd[16];
      snprintf(go_fd, sizeof go_fd, "%d", go);
      snprintf(done_fd, sizeof done_fd, "%d", done);
      execl(self, self, "exec-target", go_fd, done_fd, (char*)NULL);
      _exit(14);
    }
  }
}

static int run(enum mode mode, const char* self) {
  int exec = mode == EXEC || mode == EXEC_CLOSING_0;
  int epoll = epoll_create1(EPOLL_CLOEXEC);
  if (epoll < 0) {
    perror("epoll_create1");
    return 1;
  }
  int pipes[PIPES][2];
  for (int k = 0; k < PIPES; k++) {
    if (pipe2(pipes[k], exec ? O_CLOEXEC : 0) != 0) {
      perror("pipe2");
      return 1;
    }
    struct epoll_event event = {
        .events = EPOLLIN, .data = {.u32 = (unsigned)k}};
    if (epoll_ctl(epoll, EPOLL_CTL_ADD, pipes[k][0], &event) != 0) {
      perror("epoll_ctl");
      return 1;
    }
  }
  /* Made after the three pipes, so above the range the child closes. */
  int start[2];
  int go[2];
  int done[2];
  if (pipe(start) != 0 || pipe(go) != 0 || pipe(done) != 0) {
    perror("pipe");
    return 1;
  }
  fflush(stdout);
  pid_t pid = fork();
  if (pid < 0) {
    perror("fork");
    return 1;
  }
  if (pid == 0) {
    for (int k = 0; k < PIPES; k++) {
      close(pipes[k][0]);
    }
    close(start[1]);
    close(go[0]);
    close(done[1]);
    child(mode, self, pipes, start[0], go[1], done[0]);
  }
  for (int k = 0; k < PIPES; k++) {
    close(pipes[k][1]);
  }
  close(start[0]);
  close(go[1]);
  close(done[0]);
  /* The child holds the only write ends now: let it close them. */
  char byte = 's';
  if (write(start[1], &byte, 1) != 1) {
    perror("write start");
    return 1;
  }
  close(start[1]);
  int status;
  if (mode == EXIT) {
    if (waitpid(pid, &status, 0) != pid) {
      perror("waitpid");
      return 1;
    }
  } else if (read(go[0], &byte, 1) != 1) {
    fprintf(stderr, "%s: the child never reported its closes\n", NAMES[mode]);
    return 1;
  }
  struct epoll_event ready[PIPES];
  int count = epoll_wait(epoll, ready, PIPES, 0);
  if (count < 0) {
    perror("epoll_wait");
    return 1;
  }
  printf("%s: ready", NAMES[mode]);
  for (int i = 0; i < count; i++) {
    printf(" %u", ready[i].data.u32);
  }
  printf("\n");
  fflush(stdout);
  close(done[1]);
  if (mode != EXIT && waitpid(pid, &status, 0) != pid) {
    perror("waitpid");
    return 1;
  }
  if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
    fprintf(stderr, "%s: child status %#x\n", NAMES[mode], status);
    return 1;
  }
  close(go[0]);
  for (int k = 0; k < PIPES; k++) {
    close(pipes[k][0]);
  }
  close(epoll);
  return 0;
}

int main(int argc, char** argv) {
  if (argc == 4 && strcmp(argv[1], "exec-target") == 0) {
    return exec_target(argv[2], argv[3]);
  }
  int failed = 0;
  for (int mode = EXIT; mode < MODES; mode++) {
    failed |= run((enum mode)mode, argv[0]);
  }
  return failed;
}
