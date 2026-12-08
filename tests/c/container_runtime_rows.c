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
 *            fields after the child has burned CPU time, which Linux fills
 *            from the child's times (do_notify_parent) and which agree, to
 *            within Linux's sampling, with what times() and
 *            getrusage(RUSAGE_CHILDREN) add once it is reaped; the same for
 *            the siginfo sigtimedwait returns and an SA_SIGINFO handler gets.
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
#include <sys/times.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static const char* err(int value) {
  return value == 0 ? "0" : strerrorname_np(value);
}

static long long cpu_ms(void) {
  struct timespec ts;
  clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
  return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

/* Burn `ms` of this thread's CPU time, so that a child's records carry
 * several clock ticks of it. */
static void burn(long long ms) {
  long long until = cpu_ms() + ms;
  volatile unsigned long sum = 0;
  while (cpu_ms() < until) {
    for (unsigned long i = 0; i < 1000000UL; i++) {
      sum += i;
    }
  }
}

static const char* code_name(int code) {
  switch (code) {
    case CLD_EXITED:
      return "CLD_EXITED";
    default:
      return "other";
  }
}

/* What times() and getrusage(RUSAGE_CHILDREN) report of reaped children, in
 * clock ticks. */
struct reaped {
  long long times_user, times_system, rusage_user, rusage_system;
};

static long long timeval_ticks(struct timeval tv) {
  return (long long)tv.tv_sec * 100 + tv.tv_usec / 10000;
}

static struct reaped reaped_times(void) {
  struct tms t;
  struct rusage r;
  times(&t);
  getrusage(RUSAGE_CHILDREN, &r);
  struct reaped out = {
      t.tms_cutime,
      t.tms_cstime,
      timeval_ticks(r.ru_utime),
      timeval_ticks(r.ru_stime)};
  return out;
}

/* Linux fills a SIGCHLD's times from the child's sampled task_cputime
 * (do_notify_parent), and times() and getrusage from the times scaled to its
 * runtime (thread_group_cputime_adjusted, in wait_task_zombie), so the two
 * agree to within the sampling: two ticks and a tenth. */
static int within_sampling(long long a, long long b) {
  long long larger = a > b ? a : b;
  long long slack = 2 + larger / 10;
  return a - b <= slack && b - a <= slack;
}

/* Whether the CPU times a child's exit SIGCHLD carried agree with what
 * times() and getrusage(RUSAGE_CHILDREN) added when it was reaped. */
static const char* agreement(struct reaped before, long long utime, long long stime) {
  struct reaped after = reaped_times();
  int times_agree = within_sampling(utime, after.times_user - before.times_user) &&
      within_sampling(stime, after.times_system - before.times_system);
  int rusage_agree = within_sampling(utime, after.rusage_user - before.rusage_user) &&
      within_sampling(stime, after.rusage_system - before.rusage_system);
  if (times_agree && rusage_agree) {
    return "times=agree rusage=agree";
  }
  if (times_agree) {
    return "times=agree rusage=differ";
  }
  return rusage_agree ? "times=differ rusage=agree" : "times=differ rusage=differ";
}

static volatile sig_atomic_t handled;
static siginfo_t handled_info;

static void on_sigchld(int sig, siginfo_t* info, void* context) {
  (void)sig;
  (void)context;
  handled_info = *info;
  handled = 1;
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

  struct reaped before = reaped_times();
  pid_t child = fork();
  if (child == 0) {
    burn(60);
    _exit(7);
  }
  struct signalfd_siginfo info;
  memset(&info, 0xa5, sizeof(info));
  ssize_t n = read(sfd, &info, sizeof(info));
  printf(
      "sigchld: read=%zd signo=%u code=%s status=%d pid=%s errno=%d utime=%s\n",
      n,
      info.ssi_signo,
      code_name(info.ssi_code),
      info.ssi_status,
      info.ssi_pid == (unsigned)child ? "child" : "other",
      info.ssi_errno,
      info.ssi_utime > 0 ? "nonzero" : "0");
  int status = 0;
  waitpid(child, &status, 0);
  printf(
      "sigchld: waitpid status=0x%x %s\n",
      status,
      agreement(before, info.ssi_utime, info.ssi_stime));

  before = reaped_times();
  child = fork();
  if (child == 0) {
    burn(60);
    _exit(8);
  }
  siginfo_t si;
  memset(&si, 0xa5, sizeof(si));
  int signal = sigtimedwait(&chld, &si, NULL);
  waitpid(child, &status, 0);
  printf(
      "sigtimedwait: signal=%d code=%s status=%d utime=%s %s\n",
      signal,
      code_name(si.si_code),
      si.si_status,
      si.si_utime > 0 ? "nonzero" : "0",
      agreement(before, si.si_utime, si.si_stime));

  struct sigaction sa;
  memset(&sa, 0, sizeof(sa));
  sa.sa_sigaction = on_sigchld;
  sa.sa_flags = SA_SIGINFO;
  sigemptyset(&sa.sa_mask);
  sigaction(SIGCHLD, &sa, NULL);
  before = reaped_times();
  child = fork();
  if (child == 0) {
    burn(60);
    _exit(9);
  }
  sigset_t none;
  sigemptyset(&none);
  while (!handled) {
    sigsuspend(&none);
  }
  waitpid(child, &status, 0);
  printf(
      "handler: code=%s status=%d utime=%s %s\n",
      code_name(handled_info.si_code),
      handled_info.si_status,
      handled_info.si_utime > 0 ? "nonzero" : "0",
      agreement(before, handled_info.si_utime, handled_info.si_stime));
  sa.sa_handler = SIG_DFL;
  sa.sa_flags = 0;
  sigaction(SIGCHLD, &sa, NULL);

  return 0;
}
