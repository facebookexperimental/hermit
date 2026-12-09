/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A signalfd received over SCM_RIGHTS is the sender's open file description
 * (scm_detach_fds installs the sender's struct file), so it shares the
 * sender's status flags: F_GETFL shows the O_NONBLOCK the sender set or left
 * clear, and an F_SETFL through either end shows through both.
 *
 * usage: signalfd_received_flags pair|listener
 *   pair: the descriptor travels over a socketpair;
 *   listener: over a connection to a listening socket bound to a path in the
 *   working directory, which Detcore does not pair.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static void die(const char* what) {
  printf("%s: %s\n", what, strerror(errno));
  exit(1);
}

static void send_fd(int socket, int fd) {
  char byte = 'f';
  struct iovec iov = {&byte, 1};
  char control[CMSG_SPACE(sizeof(int))];
  memset(control, 0, sizeof control);
  struct msghdr message = {0};
  message.msg_iov = &iov;
  message.msg_iovlen = 1;
  message.msg_control = control;
  message.msg_controllen = sizeof control;
  struct cmsghdr* header = CMSG_FIRSTHDR(&message);
  header->cmsg_level = SOL_SOCKET;
  header->cmsg_type = SCM_RIGHTS;
  header->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(header), &fd, sizeof(int));
  if (sendmsg(socket, &message, 0) != 1) {
    die("sendmsg");
  }
}

static int receive_fd(int socket) {
  char byte;
  struct iovec iov = {&byte, 1};
  char control[CMSG_SPACE(sizeof(int))];
  struct msghdr message = {0};
  message.msg_iov = &iov;
  message.msg_iovlen = 1;
  message.msg_control = control;
  message.msg_controllen = sizeof control;
  if (recvmsg(socket, &message, 0) != 1) {
    die("recvmsg");
  }
  struct cmsghdr* header = CMSG_FIRSTHDR(&message);
  if (header == NULL || header->cmsg_type != SCM_RIGHTS) {
    printf("no descriptor received\n");
    exit(1);
  }
  int fd;
  memcpy(&fd, CMSG_DATA(header), sizeof(int));
  return fd;
}

static const char* nonblocking(int fd) {
  int flags = fcntl(fd, F_GETFL);
  if (flags < 0) {
    return strerror(errno);
  }
  return flags & O_NONBLOCK ? "O_NONBLOCK" : "blocking";
}

int main(int argc, char** argv) {
  if (argc != 2) {
    printf("usage: %s pair|listener\n", argv[0]);
    return 2;
  }
  setvbuf(stdout, NULL, _IONBF, 0);
  sigset_t mask;
  sigemptyset(&mask);
  sigaddset(&mask, SIGUSR1);
  if (sigprocmask(SIG_BLOCK, &mask, NULL) != 0) {
    die("sigprocmask");
  }
  int sender = signalfd(-1, &mask, 0);
  if (sender < 0) {
    die("signalfd");
  }
  int ends[2];
  if (strcmp(argv[1], "pair") == 0) {
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, ends) != 0) {
      die("socketpair");
    }
  } else {
    struct sockaddr_un address = {.sun_family = AF_UNIX};
    snprintf(address.sun_path, sizeof address.sun_path, "signalfd-flags-%d.sock",
             (int)getpid());
    unlink(address.sun_path);
    int listener = socket(AF_UNIX, SOCK_STREAM, 0);
    if (listener < 0 || bind(listener, (struct sockaddr*)&address, sizeof address) != 0 ||
        listen(listener, 1) != 0) {
      die("listen");
    }
    ends[0] = socket(AF_UNIX, SOCK_STREAM, 0);
    if (ends[0] < 0 || connect(ends[0], (struct sockaddr*)&address, sizeof address) != 0) {
      die("connect");
    }
    ends[1] = accept(listener, NULL, NULL);
    if (ends[1] < 0) {
      die("accept");
    }
    close(listener);
    unlink(address.sun_path);
  }
  send_fd(ends[0], sender);
  int received = receive_fd(ends[1]);
  printf("received, sender blocking: %s\n", nonblocking(received));
  if (fcntl(sender, F_SETFL, O_NONBLOCK) != 0) {
    die("F_SETFL");
  }
  printf("received, after the sender set O_NONBLOCK: %s\n", nonblocking(received));
  struct signalfd_siginfo record;
  ssize_t got = read(received, &record, sizeof record);
  printf("read through the received end with nothing queued: %s\n",
         got < 0 ? strerror(errno) : "a record");
  if (fcntl(received, F_SETFL, 0) != 0) {
    die("F_SETFL received");
  }
  printf("sender, after the received end cleared it: %s\n", nonblocking(sender));
  kill(getpid(), SIGUSR1);
  got = read(received, &record, sizeof record);
  printf("blocking read through the received end with SIGUSR1 queued: %s\n",
         got == (ssize_t)sizeof record ? (record.ssi_signo == SIGUSR1 ? "SIGUSR1" : "another")
                                       : strerror(errno));
  return 0;
}
