/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/* What a program inherits for one signal's disposition across exec, and what
 * follows from it. argv[1] picks the signal:
 *   usr1    the disposition of SIGUSR1 and its bit in this process's SigIgn;
 *           then it sends itself SIGUSR1 and prints "survived SIGUSR1".
 *   stkflt  the bit of SIGSTKFLT in SigIgn only: Hermit reports the
 *           disposition of SIGSTKFLT as SIG_DFL to every guest, because
 *           Reverie keeps that signal for its own timer, so the disposition
 *           is not compared.
 *   chld    the disposition of SIGCHLD and its bit in SigIgn; then it forks a
 *           child that exits with 3 and waits for it. An ignored SIGCHLD reaps
 *           the child automatically, so the wait fails with ECHILD; otherwise
 *           it returns the child and its status.
 *   pipe    the disposition of SIGPIPE and its bit in SigIgn; then, only if
 *           SIGPIPE is ignored, it writes into a pipe with no reader and prints
 *           the error, EPIPE, where the default action would have killed it.
 * It prints facts about that one signal only, so a runner's other ignores do
 * not change the transcript. */

#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

/* Bit `signal - 1` of this process's SigIgn line, or -1 if unreadable. */
static int sigign_bit(int signal) {
  FILE* status = fopen("/proc/self/status", "r");
  if (!status) {
    return -1;
  }
  char line[256];
  int bit = -1;
  while (fgets(line, sizeof line, status)) {
    if (strncmp(line, "SigIgn:", 7) == 0) {
      unsigned long long mask = strtoull(line + 7, NULL, 16);
      bit = (int)((mask >> (signal - 1)) & 1);
      break;
    }
  }
  fclose(status);
  return bit;
}

static const char* disposition(int signal) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  if (sigaction(signal, NULL, &action) != 0) {
    return "unreadable";
  }
  if (action.sa_handler == SIG_IGN) {
    return "SIG_IGN";
  }
  if (action.sa_handler == SIG_DFL) {
    return "SIG_DFL";
  }
  return "a handler";
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s usr1|stkflt|chld|pipe\n", argv[0]);
    return 2;
  }
  int signal;
  const char* name;
  if (strcmp(argv[1], "usr1") == 0) {
    signal = SIGUSR1;
    name = "SIGUSR1";
  } else if (strcmp(argv[1], "stkflt") == 0) {
    signal = SIGSTKFLT;
    name = "SIGSTKFLT";
  } else if (strcmp(argv[1], "chld") == 0) {
    signal = SIGCHLD;
    name = "SIGCHLD";
  } else if (strcmp(argv[1], "pipe") == 0) {
    signal = SIGPIPE;
    name = "SIGPIPE";
  } else {
    fprintf(stderr, "unknown signal %s\n", argv[1]);
    return 2;
  }
  if (signal == SIGSTKFLT) {
    printf("%s: SigIgn bit %d\n", name, sigign_bit(signal));
  } else {
    printf("%s: %s, SigIgn bit %d\n", name, disposition(signal), sigign_bit(signal));
  }
  fflush(stdout);
  if (signal == SIGUSR1) {
    kill(getpid(), SIGUSR1);
    printf("survived SIGUSR1\n");
  }
  if (signal == SIGCHLD) {
    pid_t child = fork();
    if (child < 0) {
      printf("fork: -1 %s\n", strerror(errno));
      return 1;
    }
    if (child == 0) {
      _exit(3);
    }
    int status = 0;
    pid_t waited = waitpid(child, &status, 0);
    if (waited < 0) {
      printf("waitpid: -1 %s\n", errno == ECHILD ? "ECHILD" : strerror(errno));
    } else {
      printf("waitpid: the child, exit status %d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);
    }
  }
  if (signal == SIGPIPE && strcmp(disposition(SIGPIPE), "SIG_IGN") == 0) {
    int ends[2];
    if (pipe(ends) != 0) {
      printf("pipe: -1 %s\n", strerror(errno));
      return 1;
    }
    close(ends[0]);
    ssize_t written = write(ends[1], "x", 1);
    if (written < 0) {
      printf("write: -1 %s\n", errno == EPIPE ? "EPIPE" : strerror(errno));
    } else {
      printf("write: %zd\n", written);
    }
  }
  return 0;
}
