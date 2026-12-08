// Repro guest: a parent blocked in read(2) on a blocking SIGCHLD signalfd
// while its children exit, with a busy sibling keeping the schedule turning.
// Each read prints the record's code and status, the virtual CLOCK_MONOTONIC
// time since the start, and the exit codes of the children reaped after it
// (the busy sibling exits with 100, child i with i+1).
// usage: sigchld_signalfd [children=8] [busy_iters=4000]
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/signalfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static long long now_ns(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

int main(int argc, char **argv) {
  int children = argc > 1 ? atoi(argv[1]) : 8;
  int busy_iters = argc > 2 ? atoi(argv[2]) : 4000;
  if (children < 1 || children > 64) children = 8;
  sigset_t mask;
  sigemptyset(&mask);
  sigaddset(&mask, SIGCHLD);
  if (sigprocmask(SIG_BLOCK, &mask, NULL) != 0) { perror("sigprocmask"); return 1; }
  int sfd = signalfd(-1, &mask, SFD_CLOEXEC); // blocking, as conmon's is
  if (sfd < 0) { perror("signalfd"); return 1; }
  printf("start children=%d busy_iters=%d\n", children, busy_iters);
  fflush(stdout);
  long long t0 = now_ns();
  pid_t busy = fork();
  if (busy == 0) {
    for (int i = 0; i < busy_iters; i++) getppid();
    _exit(100);
  }
  for (int i = 0; i < children; i++) {
    pid_t p = fork();
    if (p == 0) {
      struct timespec ts = {0, (i + 1) * 1000000L};
      nanosleep(&ts, NULL);
      _exit(i + 1);
    }
  }
  int live = children + 1, round = 0;
  while (live > 0) {
    struct signalfd_siginfo si;
    ssize_t n = read(sfd, &si, sizeof si);
    long long t = now_ns() - t0;
    if (n != (ssize_t)sizeof si) {
      printf("round %d: read=%zd errno=%s\n", round, n, strerror(errno));
      return 1;
    }
    char reaped[512];
    int len = 0;
    reaped[0] = 0;
    for (;;) {
      int st;
      pid_t w = waitpid(-1, &st, WNOHANG);
      if (w <= 0) break;
      live--;
      len += snprintf(reaped + len, sizeof reaped - len, " %d",
                      WIFEXITED(st) ? WEXITSTATUS(st) : -WTERMSIG(st));
    }
    printf("round %d: t=%lld.%06lld ms signo=%u code=%d status=%d reaped:%s\n", round++,
           t / 1000000, t % 1000000, si.ssi_signo, si.ssi_code, si.ssi_status, reaped);
  }
  printf("done\n");
  return 0;
}
