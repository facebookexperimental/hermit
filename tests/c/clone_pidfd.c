/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A pidfd from clone(CLONE_PIDFD) or clone3's pidfd field
// (https://github.com/rrnewton/hermit/issues/4430). Modes:
//   clone   clone(CLONE_PIDFD): pidfd_send_signal(SIGKILL) through it, then
//           waitpid reports the kill
//   clone3  the same through clone3's pidfd field
//   clone3v0 the same with a 64-byte clone_args (its first version) that ends
//           at the end of a mapping, followed by an unmapped page
//   waitid  waitid(P_PIDFD, WNOHANG), polled, on a clone pidfd reaps the
//           child's exit status
//   flags   the pidfd is close-on-exec, and the child, told its number over
//           a pipe, does not have it
//   vfork   clone(CLONE_PIDFD | CLONE_VM | CLONE_VFORK), as glibc's pidfd_spawn
//           makes its child: the clone succeeds and the child's exit status 4
//           is reaped (Hermit does not track this pidfd yet,
//           https://github.com/rrnewton/hermit/issues/4443)
//   vfork-waitid
//           the clone Go's os/exec makes, with no exit signal, waited for in
//           the blocking form Go uses (P_PIDFD, WEXITED | __WCLONE). The
//           pidfd is untracked, so the wait has to resolve it at entry.
//   rewrite the vfork child overwrites the parent's pidfd word with 1
//           (stdout): pidfd_send_signal through 1 is EBADF, as stdout is no
//           pidfd, and the child's status 4 is reaped
//   nonblock a child sends its parent a nonblocking pidfd for itself over
//           an addressed datagram, so it stays untracked: the blocking
//           form answers EAGAIN with the zeroed fields, then a polled
//           wait reaps it
//   files   clone(CLONE_PIDFD | CLONE_FILES): the clone succeeds and the
//           child's exit status 6 is reaped
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef P_PIDFD
#define P_PIDFD 3
#endif

struct clone_args_v2 {
  uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size,
      tls, set_tid, set_tid_size, cgroup;
};

static int vfork_body(void* arg) {
  if (arg != NULL) {
    *(volatile int*)arg = 1;
  }
  syscall(SYS_exit, 4);
  return 0;
}

/* Runs `flags` through glibc's clone with a child running vfork_body(arg),
 * then reaps it; returns its exit status. */
static int spawn(int flags, void* arg, int* pidfd) {
  size_t size = 1 << 16;
  char* stack = malloc(size);
  pid_t pid = clone(vfork_body, stack + size, flags, arg, pidfd);
  if (pid < 0) {
    perror("clone");
    return -1;
  }
  int status = 0;
  if (waitpid(pid, &status, 0) != pid) {
    perror("waitpid");
    return -1;
  }
  return WEXITSTATUS(status);
}

/* Polls waitid(P_PIDFD, WNOHANG) until the child's exit is reported. */
static int wait_pidfd(int pidfd, siginfo_t* info) {
  struct timespec tick = {0, 1000 * 1000};
  for (;;) {
    memset(info, 0, sizeof(*info));
    if (syscall(SYS_waitid, P_PIDFD, pidfd, info, WEXITED | WNOHANG, NULL) != 0) {
      perror("waitid");
      return -1;
    }
    if (info->si_pid != 0) {
      return 0;
    }
    nanosleep(&tick, NULL);
  }
}

int main(int argc, char** argv) {
  const char* mode = argc > 1 ? argv[1] : "clone";
  int pidfd = -1;
  long pid;
  if (!strcmp(mode, "vfork")) {
    int status = spawn(CLONE_PIDFD | CLONE_VM | CLONE_VFORK | SIGCHLD, NULL, &pidfd);
    printf("vfork: pidfd %d, status %d\n", pidfd >= 0, status);
    return 0;
  }
  if (!strcmp(mode, "vfork-waitid")) {
    size_t size = 1 << 16;
    char* stack = malloc(size);
    // No exit signal, so this is a clone child and only __WCLONE reaps it.
    pid_t child = clone(
        vfork_body, stack + size, CLONE_PIDFD | CLONE_VM | CLONE_VFORK, NULL,
        &pidfd);
    if (child < 0 || pidfd < 0) {
      perror("clone");
      return 1;
    }
    siginfo_t info;
    memset(&info, 0xa5, sizeof(info));
    errno = 0;
    long waited = syscall(
        SYS_waitid, P_PIDFD, pidfd, &info, WEXITED | __WCLONE, NULL);
    if (waited != 0) {
      printf("vfork-waitid: wait %ld (%s)\n", waited, strerror(errno));
      return 1;
    }
    printf(
        "vfork-waitid: pid matches %d, code %d, status %d, padding %d\n",
        info.si_pid == child, info.si_code == CLD_EXITED, info.si_status,
        ((unsigned char*)&info)[12] == 0xa5);
    return close(pidfd) == 0 ? 0 : 1;
  }
  if (!strcmp(mode, "nonblock")) {
    // A clone pidfd can't be made nonblocking here: it's untracked, so
    // fcntl answers EBADF. A child can still send its parent a
    // nonblocking pidfd for itself over an addressed datagram, which
    // joins no open file description, so the parent's descriptor stays
    // untracked and the wait must keep the kernel's one-shot EAGAIN.
    int gate[2];
    int receiver = socket(AF_UNIX, SOCK_DGRAM, 0);
    struct sockaddr_un address = {.sun_family = AF_UNIX};
    int named = snprintf(
        address.sun_path + 1, sizeof(address.sun_path) - 1, "waitid-clone-pidfd-%d",
        (int)getpid());
    socklen_t length = offsetof(struct sockaddr_un, sun_path) + 1 + named;
    if (receiver < 0 || bind(receiver, (struct sockaddr*)&address, length) != 0 ||
        pipe(gate) != 0) {
      return 1;
    }
    pid_t child = fork();
    if (child == 0) {
      int fd = (int)syscall(SYS_pidfd_open, getpid(), O_NONBLOCK);
      char byte = 1;
      struct iovec io = {&byte, 1};
      char buffer[CMSG_SPACE(sizeof(int))];
      struct msghdr message = {0};
      message.msg_name = &address;
      message.msg_namelen = length;
      message.msg_iov = &io;
      message.msg_iovlen = 1;
      message.msg_control = buffer;
      message.msg_controllen = sizeof(buffer);
      struct cmsghdr* header = CMSG_FIRSTHDR(&message);
      header->cmsg_level = SOL_SOCKET;
      header->cmsg_type = SCM_RIGHTS;
      header->cmsg_len = CMSG_LEN(sizeof(int));
      memcpy(CMSG_DATA(header), &fd, sizeof(int));
      int sender = socket(AF_UNIX, SOCK_DGRAM, 0);
      if (sendmsg(sender, &message, 0) != 1 || read(gate[0], &byte, 1) != 1) {
        _exit(1);
      }
      _exit(42);
    }
    char byte;
    struct iovec io = {&byte, 1};
    char buffer[CMSG_SPACE(sizeof(int))];
    struct msghdr message = {0};
    message.msg_iov = &io;
    message.msg_iovlen = 1;
    message.msg_control = buffer;
    message.msg_controllen = sizeof(buffer);
    if (child < 0 || recvmsg(receiver, &message, 0) != 1) {
      return 1;
    }
    int fd;
    memcpy(&fd, CMSG_DATA(CMSG_FIRSTHDR(&message)), sizeof(int));
    siginfo_t info;
    memset(&info, 0xa5, sizeof(info));
    errno = 0;
    long waited = syscall(SYS_waitid, P_PIDFD, fd, &info, WEXITED, NULL);
    int error = errno;
    int zeroed = info.si_signo == 0 && info.si_errno == 0 && info.si_code == 0 &&
        info.si_pid == 0 && info.si_uid == 0 && info.si_status == 0 &&
        ((unsigned char*)&info)[12] == 0xa5;
    if (write(gate[1], "x", 1) != 1) {
      return 1;
    }
    // The nonblocking form itself reaps it, once the child has run.
    for (;;) {
      struct timespec tick = {0, 1000 * 1000};
      memset(&info, 0, sizeof(info));
      if (syscall(SYS_waitid, P_PIDFD, fd, &info, WEXITED, NULL) == 0) {
        break;
      }
      if (errno != EAGAIN) {
        return 1;
      }
      nanosleep(&tick, NULL);
    }
    printf(
        "nonblock: wait %ld, eagain %d, zeroed %d, pid matches %d, status %d\n",
        waited, error == EAGAIN, zeroed, info.si_pid == child, info.si_status);
    return 0;
  }
  if (!strcmp(mode, "rewrite")) {
    int status = spawn(CLONE_PIDFD | CLONE_VM | CLONE_VFORK | SIGCHLD, &pidfd, &pidfd);
    long sent = syscall(SYS_pidfd_send_signal, pidfd, 0, NULL, 0);
    printf("rewrite: word %d, send %ld (%s), status %d\n", pidfd, sent,
           sent == 0 ? "ok" : strerror(errno), status);
    return 0;
  }
  int report[2];
  if (pipe(report) != 0) {
    return 1;
  }
  if (!strcmp(mode, "files")) {
    pid = syscall(SYS_clone, CLONE_PIDFD | CLONE_FILES | SIGCHLD, 0, &pidfd, 0, 0);
    if (pid == 0) {
      _exit(6);
    }
    int status = 0;
    if (pid < 0 || waitpid(pid, &status, 0) != pid) {
      perror("clone");
      return 1;
    }
    printf("files: pidfd %d, status %d\n", pidfd >= 0, WEXITSTATUS(status));
    return 0;
  }
  if (!strcmp(mode, "clone3")) {
    struct clone_args_v2 args;
    memset(&args, 0, sizeof(args));
    args.flags = CLONE_PIDFD;
    args.pidfd = (uint64_t)(uintptr_t)&pidfd;
    args.exit_signal = SIGCHLD;
    pid = syscall(SYS_clone3, &args, sizeof(args));
  } else if (!strcmp(mode, "clone3v0")) {
    long page = sysconf(_SC_PAGESIZE);
    char* pages = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (pages == MAP_FAILED || munmap(pages + page, page) != 0) {
      return 1;
    }
    const size_t v0 = 64;
    struct clone_args_v2* args = (struct clone_args_v2*)(pages + page - v0);
    memset(args, 0, v0);
    args->flags = CLONE_PIDFD;
    args->pidfd = (uint64_t)(uintptr_t)&pidfd;
    args->exit_signal = SIGCHLD;
    pid = syscall(SYS_clone3, args, v0);
  } else {
    pid = syscall(SYS_clone, CLONE_PIDFD | SIGCHLD, 0, &pidfd, 0, 0);
  }
  if (pid < 0) {
    perror("clone");
    return 1;
  }
  if (pid == 0) {
    if (!strcmp(mode, "flags")) {
      // The parent sends the pidfd's number, which is not open here.
      int number = -1;
      if (read(report[0], &number, sizeof(number)) != (ssize_t)sizeof(number) || number < 0) {
        _exit(9);
      }
      _exit(fcntl(number, F_GETFD) == -1 && errno == EBADF ? 7 : 8);
    }
    if (!strcmp(mode, "waitid")) {
      _exit(5);
    }
    for (;;) {
      pause();
    }
  }
  if (!strcmp(mode, "waitid") || !strcmp(mode, "flags")) {
    siginfo_t info;
    int flags = fcntl(pidfd, F_GETFD);
    if (write(report[1], &pidfd, sizeof(pidfd)) != (ssize_t)sizeof(pidfd)) {
      return 1;
    }
    if (wait_pidfd(pidfd, &info) != 0) {
      return 1;
    }
    if (!strcmp(mode, "flags")) {
      printf("cloexec %d, child status %d\n", flags == FD_CLOEXEC, info.si_status);
    } else {
      printf("waitid: pid matches %d, code %d, status %d\n", info.si_pid == pid,
             info.si_code == CLD_EXITED, info.si_status);
    }
    return 0;
  }
  long sent = syscall(SYS_pidfd_send_signal, pidfd, SIGKILL, NULL, 0);
  if (sent != 0) {
    perror("pidfd_send_signal");
  }
  int status = 0;
  waitpid(pid, &status, 0);
  printf("%s: send %ld, killed by %d\n", mode, sent, WIFSIGNALED(status) ? WTERMSIG(status) : -1);
  return close(pidfd) == 0 ? 0 : 1;
}
