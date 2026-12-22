/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// Chosen fresh-prequeue guest (Diff 1 baseline): receives one harness-
// prequeued rights-carrying message with entry-no-room geometry (null
// control pointer, nonzero capacity), then clones. This file contains
// no send of any kind by construction; the harness queues the message
// before exec and passes the receiver descriptor number as argv[1].
// Linux releases the queued rights (`MSG_CTRUNC`) and installs
// nothing; the guest prints the table counts proving it.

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
  char payload[16];
  struct iovec iov = {.iov_base = payload, .iov_len = sizeof(payload)};
  struct msghdr msg;
  memset(&msg, 0, sizeof(msg));
  msg.msg_iov = &iov;
  msg.msg_iovlen = 1;
  msg.msg_control = NULL;
  msg.msg_controllen = 128;
  ssize_t ret = recvmsg(receiver, &msg, MSG_DONTWAIT);
  int saved_errno = errno;
  int after = count_open_fds();
  printf("prequeued no-room ret=%zd errno=%d ctrunc=%d fds-before=%d fds-after=%d\n",
         ret, ret < 0 ? saved_errno : 0,
         ret >= 0 && (msg.msg_flags & MSG_CTRUNC) != 0, before, after);
  fflush(stdout);
  if (ret < 0 || after != before) {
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
