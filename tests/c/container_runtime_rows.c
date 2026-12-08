/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Three calls container runtimes make, each with its Linux-visible result:
 *
 *   nproc    setrlimit(RLIMIT_NPROC) to 1048576, as crun applies podman's
 *            rootful default, read back by getrlimit and prlimit;
 *   cloexec  close_range(first, last, CLOSE_RANGE_CLOEXEC), which crun uses
 *            before exec: the range is marked close-on-exec, stays open, and
 *            a descriptor below it is untouched;
 *   sigchld  a child's exit read as SIGCHLD from a signalfd, as conmon reads
 *            it: the record's signal, code, status and pid, and its CPU-time
 *            fields after the child has burned host CPU time.
 *
 * Linux prints, for example:
 *   nproc: setrlimit=0 getrlimit=1048576/1048576 prlimit=1048576/1048576
 */

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <linux/close_range.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static const char* err(int value) {
  return value == 0 ? "0" : strerrorname_np(value);
}

static int cloexec(int fd) {
  int flags = fcntl(fd, F_GETFD);
  return flags < 0 ? -1 : (flags & FD_CLOEXEC) != 0;
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);

  struct rlimit limit = {1048576, 1048576};
  int rc = setrlimit(RLIMIT_NPROC, &limit);
  int set_errno = rc == 0 ? 0 : errno;
  struct rlimit got = {0, 0};
  struct rlimit old = {0, 0};
  getrlimit(RLIMIT_NPROC, &got);
  prlimit(0, RLIMIT_NPROC, NULL, &old);
  printf(
      "nproc: setrlimit=%s getrlimit=%llu/%llu prlimit=%llu/%llu\n",
      err(set_errno),
      (unsigned long long)got.rlim_cur,
      (unsigned long long)got.rlim_max,
      (unsigned long long)old.rlim_cur,
      (unsigned long long)old.rlim_max);

  int below = open("/dev/null", O_RDONLY);
  int first = open("/dev/null", O_RDONLY);
  int last = open("/dev/null", O_RDONLY);
  rc = (int)syscall(SYS_close_range, first, last, CLOSE_RANGE_CLOEXEC);
  int range_errno = rc == 0 ? 0 : errno;
  printf(
      "cloexec: close_range=%s below=%d first=%d last=%d\n",
      err(range_errno),
      cloexec(below),
      cloexec(first),
      cloexec(last));

  sigset_t chld;
  sigemptyset(&chld);
  sigaddset(&chld, SIGCHLD);
  sigprocmask(SIG_BLOCK, &chld, NULL);
  int sfd = signalfd(-1, &chld, SFD_CLOEXEC);
  pid_t child = fork();
  if (child == 0) {
    /* Burn host CPU time, so that the kernel's record carries some. */
    volatile unsigned long sum = 0;
    for (unsigned long i = 0; i < 200000000UL; i++) {
      sum += i;
    }
    _exit(7);
  }
  struct signalfd_siginfo info;
  memset(&info, 0xa5, sizeof(info));
  ssize_t n = read(sfd, &info, sizeof(info));
  printf(
      "sigchld: read=%zd signo=%u code=%s status=%d pid=%s errno=%d utime=%llu stime=%llu\n",
      n,
      info.ssi_signo,
      info.ssi_code == CLD_EXITED ? "CLD_EXITED" : "other",
      info.ssi_status,
      info.ssi_pid == (unsigned)child ? "child" : "other",
      info.ssi_errno,
      (unsigned long long)info.ssi_utime,
      (unsigned long long)info.ssi_stime);
  int status = 0;
  waitpid(child, &status, 0);
  printf("sigchld: waitpid status=0x%x\n", status);
  return 0;
}
