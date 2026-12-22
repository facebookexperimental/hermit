/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/* Coherence pins for record's host-clock timed waits
 * (hermit-cli/tests/cli.rs): timer and wait compositions an earlier version
 * refused by name, which record now serves as Linux does. Never refused.
 *
 * The two timer modes race a timer against a wait that start at different
 * times: the process can be preempted between arming the timer and entering
 * the wait, so Linux has more than one legal outcome. Each timer mode
 * therefore prints its own CLOCK_MONOTONIC reads, in whole microseconds
 * after a read taken just before the timer is armed, and the test's oracle
 * decides from them whether the outcome is one Linux gives. The guest never
 * assumes which side wins.
 *
 * usage: record_timer_coherence <mode>
 *   timer-vs-wait-200v100  SIGALRM blocked, a 200 ms ITIMER_REAL, then a
 *                          100 ms sigtimedwait on SIGALRM. Prints
 *                          winner=alarm|timeout|other errno=E waited_ms=W
 *                          armed_us=A enter_us=N return_us=T
 *                          pending_before=P later_taken=L
 *                          (A: just after setitimer returns; N: just
 *                          before the sigpending read and the wait that
 *                          follows it; T: just after the wait returns;
 *                          P: 1 if sigpending held SIGALRM right before
 *                          sigtimedwait, else 0; L: 1 if, after a timeout,
 *                          a sigwaitinfo with no timeout then took
 *                          SIGALRM, 0 after SIGALRM won).
 *   timer-vs-wait-300v200  the same with a 300 ms timer and a 200 ms wait.
 *   poll-alarm             a caught SIGALRM (SA_SIGINFO, no SA_RESTART), a
 *                          100 ms ITIMER_REAL, then a 200 ms poll on an
 *                          empty pipe, made as a raw system call; if the
 *                          handler has not run when the poll returns,
 *                          sigsuspend until it has. Prints
 *                          ret=R errno=E waited_ms=W handled=H
 *                          handler_us=S enter_us=N return_us=T where=X
 *                          (H: how many times the handler ran; S: when it
 *                          first ran, read inside the handler, or -1 if it
 *                          never ran; N and T around the poll; X where the
 *                          signal landed, below). x86_64 only.
 *   accept-timeout         accept on a quiet AF_UNIX listener with
 *                          SO_RCVTIMEO 100 ms: EAGAIN, >= 100 ms. Prints
 *                          ret=R errno=E waited_ms=W.
 *
 * waited_ms is the wait's own duration in whole milliseconds (return minus
 * enter), printed for reading; the timer modes' oracle uses the
 * microsecond reads.
 *
 * Where the poll-alarm signal landed: the raw poll has the global label
 * after_poll_syscall on the instruction right after its syscall, and the
 * handler saves, the first time it runs, the interrupted context's
 * instruction pointer and result register. The kernel delivers a signal on
 * a return to user mode, so the instruction pointer at the label with the
 * result -EINTR means the alarm interrupted the poll (interrupted-poll); at
 * the label with the poll's own result, it was delivered at the poll's exit
 * after the poll completed (completed-poll-exit); anywhere else, outside the
 * poll (elsewhere). This reads the x86_64 register context, so on any other
 * architecture poll-alarm prints `unsupported architecture: poll-alarm` to
 * stderr and exits with status 2.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

static long now_ms(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

/* CLOCK_MONOTONIC in nanoseconds. clock_gettime is async-signal-safe, so
 * the SIGALRM handler uses this too. */
static long long monotonic_ns(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (long long)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

/* Whole microseconds from `origin_ns` to `t_ns` (both monotonic_ns reads,
 * `t_ns` the later one, so the division truncates toward the earlier
 * value). */
static long long micros_after(long long origin_ns, long long t_ns) {
  return (t_ns - origin_ns) / 1000LL;
}

/* `timer_ms` ITIMER_REAL against a `wait_ms` sigtimedwait on SIGALRM, with
 * SIGALRM blocked. Linux returns SIGALRM if it is pending when the wait
 * starts or becomes pending before the wait's final check, and otherwise
 * times out with EAGAIN; the oracle decides from the printed reads, and
 * from whether SIGALRM was pending right before the wait. After a timeout
 * the guest waits for SIGALRM with no timeout: Linux sends it eventually, so
 * a lost timer hangs the guest and the test's own timeout ends it. */
static int run_timer_vs_wait(long timer_ms, long wait_ms) {
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGALRM);
  sigprocmask(SIG_BLOCK, &set, NULL);
  struct itimerval timer = {0};
  timer.it_value.tv_sec = timer_ms / 1000;
  timer.it_value.tv_usec = (timer_ms % 1000) * 1000;
  struct timespec timeout = {
      .tv_sec = wait_ms / 1000, .tv_nsec = (wait_ms % 1000) * 1000 * 1000L};
  long long t_arm = monotonic_ns();
  if (setitimer(ITIMER_REAL, &timer, NULL) != 0) {
    perror("setitimer");
    return 1;
  }
  long long t_armed = monotonic_ns();
  long long t_enter = monotonic_ns();
  sigset_t pending;
  sigemptyset(&pending);
  sigpending(&pending);
  int pending_before = sigismember(&pending, SIGALRM) == 1;
  errno = 0;
  int r = sigtimedwait(&set, NULL, &timeout);
  int e = errno;
  long long t_ret = monotonic_ns();
  int later_taken = 0;
  if (r == -1 && e == EAGAIN) {
    int later;
    do {
      later = sigwaitinfo(&set, NULL);
    } while (later == -1 && errno == EINTR);
    later_taken = later == SIGALRM;
  }
  const char* winner =
      r == SIGALRM ? "alarm" : (r == -1 && e == EAGAIN ? "timeout" : "other");
  printf(
      "winner=%s errno=%d waited_ms=%lld armed_us=%lld enter_us=%lld "
      "return_us=%lld pending_before=%d later_taken=%d\n",
      winner, e, (t_ret - t_enter) / 1000000LL, micros_after(t_arm, t_armed),
      micros_after(t_arm, t_enter), micros_after(t_arm, t_ret), pending_before,
      later_taken);
  return 0;
}

#if defined(__x86_64__)
#include <sys/syscall.h>
#include <ucontext.h>

/* The poll mode's handler records how many times it ran and, the first time,
 * when it ran and the interrupted context's instruction pointer and result
 * register. Lock-free atomics are what a handler may write. */
static atomic_int alarm_handled;
static atomic_llong alarm_ns;
static atomic_llong alarm_rip;
static atomic_llong alarm_rax;

static void on_alrm(int sig, siginfo_t* info, void* context) {
  (void)sig;
  (void)info;
  int saved_errno = errno;
  if (atomic_load(&alarm_handled) == 0) {
    ucontext_t* interrupted = context;
    atomic_store(&alarm_rip, (long long)interrupted->uc_mcontext.gregs[REG_RIP]);
    atomic_store(&alarm_rax, (long long)interrupted->uc_mcontext.gregs[REG_RAX]);
    atomic_store(&alarm_ns, monotonic_ns());
  }
  atomic_fetch_add(&alarm_handled, 1);
  errno = saved_errno;
}

extern char after_poll_syscall[];

/* poll as a raw system call, with the global label after_poll_syscall on the
 * instruction right after it. Returns the kernel's result: the number of
 * ready descriptors, or a negated errno. Never inlined, so that the label is
 * defined once. */
static __attribute__((noinline)) long raw_poll(struct pollfd* fds, unsigned long nfds,
                                               long timeout_ms) {
  long ret;
  register long rdi __asm__("rdi") = (long)fds;
  register long rsi __asm__("rsi") = (long)nfds;
  register long rdx __asm__("rdx") = timeout_ms;
  __asm__ volatile("syscall\n\t.globl after_poll_syscall\nafter_poll_syscall:\n\t"
                   : "=a"(ret)
                   : "0"((long)SYS_poll), "r"(rdi), "r"(rsi), "r"(rdx)
                   : "rcx", "r11", "memory");
  return ret;
}

/* Where the alarm landed relative to the raw poll that returned `raw`. */
static const char* poll_landing(long raw) {
  if (atomic_load(&alarm_handled) == 0) {
    return "not-run";
  }
  if (atomic_load(&alarm_rip) != (long long)(uintptr_t)after_poll_syscall) {
    return "elsewhere";
  }
  long long rax = atomic_load(&alarm_rax);
  if (rax == -EINTR) {
    return "interrupted-poll";
  }
  return rax == (long long)raw ? "completed-poll-exit" : "unexpected-result-register";
}

/* 200 ms poll on an empty pipe against a 100 ms ITIMER_REAL with a caught
 * SIGALRM. Linux interrupts the poll (EINTR) if the alarm is sent while it
 * waits; otherwise the poll times out (0), and the handler runs before the
 * poll began, at its exit, or after it returned. If it has not run when the
 * poll returns, the guest waits for it with sigsuspend, with no timeout:
 * Linux sends the alarm eventually, so a lost one hangs the guest and the
 * test's own timeout ends it. The oracle decides from the printed reads and
 * from where the alarm landed. */
static int run_poll_alarm(void) {
  int pipefd[2];
  if (pipe(pipefd) != 0) {
    perror("pipe");
    return 1;
  }
  struct sigaction sa = {0};
  sa.sa_sigaction = on_alrm;
  sa.sa_flags = SA_SIGINFO;
  sigemptyset(&sa.sa_mask);
  if (sigaction(SIGALRM, &sa, NULL) != 0) {
    perror("sigaction");
    return 1;
  }
  struct itimerval timer = {0};
  timer.it_value.tv_sec = 0;
  timer.it_value.tv_usec = 100 * 1000;
  struct pollfd pfd = {.fd = pipefd[0], .events = POLLIN};
  long long t_arm = monotonic_ns();
  if (setitimer(ITIMER_REAL, &timer, NULL) != 0) {
    perror("setitimer");
    return 1;
  }
  long long t_enter = monotonic_ns();
  long raw = raw_poll(&pfd, 1, 200);
  long long t_ret = monotonic_ns();
  /* Wait for the alarm with SIGALRM blocked between the check and the wait. */
  sigset_t alarm_signal, previous;
  sigemptyset(&alarm_signal);
  sigaddset(&alarm_signal, SIGALRM);
  sigprocmask(SIG_BLOCK, &alarm_signal, &previous);
  sigset_t waiting = previous;
  sigdelset(&waiting, SIGALRM);
  while (atomic_load(&alarm_handled) == 0) {
    sigsuspend(&waiting);
  }
  sigprocmask(SIG_SETMASK, &previous, NULL);
  int handled = atomic_load(&alarm_handled);
  long long handler_us =
      handled > 0 ? micros_after(t_arm, atomic_load(&alarm_ns)) : -1;
  printf(
      "ret=%d errno=%ld waited_ms=%lld handled=%d handler_us=%lld "
      "enter_us=%lld return_us=%lld where=%s\n",
      raw < 0 ? -1 : (int)raw, raw < 0 ? -raw : 0L,
      (t_ret - t_enter) / 1000000LL, handled, handler_us,
      micros_after(t_arm, t_enter), micros_after(t_arm, t_ret),
      poll_landing(raw));
  return 0;
}
#else
static int run_poll_alarm(void) {
  fprintf(stderr, "unsupported architecture: poll-alarm\n");
  exit(2);
}
#endif

/* accept on a quiet AF_UNIX listener (abstract namespace: no filesystem,
 * no network) with SO_RCVTIMEO 100 ms. Native: EAGAIN at about 100 ms. */
static int run_accept_timeout(void) {
  int listener = socket(AF_UNIX, SOCK_STREAM, 0);
  if (listener < 0) {
    perror("socket");
    return 1;
  }
  struct sockaddr_un addr = {0};
  addr.sun_family = AF_UNIX;
  const char* name = "hermit-accept-timeout-pin";
  addr.sun_path[0] = '\0';
  memcpy(addr.sun_path + 1, name, strlen(name));
  socklen_t addrlen =
      (socklen_t)(sizeof(addr.sun_family) + 1 + strlen(name));
  if (bind(listener, (struct sockaddr*)&addr, addrlen) != 0) {
    perror("bind");
    return 1;
  }
  if (listen(listener, 1) != 0) {
    perror("listen");
    return 1;
  }
  struct timeval timeout = {.tv_sec = 0, .tv_usec = 100 * 1000};
  if (
      setsockopt(listener, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) !=
      0) {
    perror("setsockopt");
    return 1;
  }
  long t0 = now_ms();
  errno = 0;
  int accepted = accept(listener, NULL, NULL);
  int e = errno;
  long waited_ms = now_ms() - t0;
  if (accepted >= 0) {
    close(accepted);
  }
  printf("ret=%d errno=%d waited_ms=%ld\n", accepted, e, waited_ms);
  return 0;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s <mode>\n", argv[0]);
    return 2;
  }
  const char* mode = argv[1];
  if (strcmp(mode, "timer-vs-wait-200v100") == 0) {
    return run_timer_vs_wait(200, 100);
  }
  if (strcmp(mode, "timer-vs-wait-300v200") == 0) {
    return run_timer_vs_wait(300, 200);
  }
  if (strcmp(mode, "poll-alarm") == 0) {
    return run_poll_alarm();
  }
  if (strcmp(mode, "accept-timeout") == 0) {
    return run_accept_timeout();
  }
  fprintf(stderr, "unknown mode %s\n", mode);
  return 2;
}
