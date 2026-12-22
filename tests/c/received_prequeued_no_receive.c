/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// Chosen fresh-prequeue attribution control (Diff 1 baseline): uses
// the same harness-prequeued receiver as received_prequeued_no_room,
// proves that descriptor is the datagram socket without consuming
// the queued message, then clones. This is its own binary so the
// no-consume property holds by construction; it contains no send.

#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static int count_open_fds(void) {
  int count = 0;
  for (int fd = 0; fd < 256; fd++) {
    if (fcntl(fd, F_GETFD) >= 0) {
      count++;
    }
  }
  return count;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s <receiver-fd>\n", argv[0]);
    return 2;
  }
  int receiver = atoi(argv[1]);
  int before = count_open_fds();
  int socktype = -1;
  socklen_t socktype_len = sizeof(socktype);
  int sockopt_ret =
      getsockopt(receiver, SOL_SOCKET, SO_TYPE, &socktype, &socktype_len);
  int saved_errno = errno;
  int after = count_open_fds();
  printf("prequeued no-receive fd=%d type=%d errno=%d fds-before=%d fds-after=%d\n",
         receiver, socktype, sockopt_ret < 0 ? saved_errno : 0, before,
         after);
  fflush(stdout);
  if (sockopt_ret < 0 || socktype != SOCK_DGRAM || after != before) {
    return 1;
  }
  pid_t child = fork();
  if (child == 0) {
    _exit(0);
  }
  if (child < 0) {
    printf("fork errno=%d\n", errno);
    return 1;
  }
  int status = 0;
  if (waitpid(child, &status, 0) != child) {
    printf("waitpid errno=%d\n", errno);
    return 1;
  }
  printf("clone child=%d self=%d\ndone\n", (int)child, (int)getpid());
  return 0;
}
