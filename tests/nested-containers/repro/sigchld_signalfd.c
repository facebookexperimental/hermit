// Repro guest: a parent that blocks SIGCHLD waits on a blocking SIGCHLD
// signalfd while its children exit, with an optional busy sibling that keeps
// the schedule turning. Each child records the virtual CLOCK_MONOTONIC time
// at which it exits; after each wake the parent prints the record's code and
// status, its own time, and for every child it reaped then, the child's exit
// code (the busy sibling exits with 100, child i with i+1) and how long after
// that child's recorded exit the parent woke.
// usage: sigchld_signalfd [children=8] [busy_iters=4000] [child_step_us=1000] [wait=read|poll|epoll]
//                         [reader=main|thread|thread-busy|thread-spin] [busy_delay_us=0]
//                         [main_busy_iters=40000]
//   read:  read(2) on the blocking signalfd;
//   poll:  poll(2) on it, then read(2);
//   epoll: epoll_wait(2) on an epoll set holding it, then read(2);
//   thread: a second thread waits and reads while the main thread, which
//   blocks SIGCHLD too, waits in pthread_join (Linux wakes every signalfd
//   reader of the process, whichever thread a process-directed signal picks);
//   thread-busy: as thread, but the main thread keeps making system calls
//   (getppid, up to main_busy_iters) until the reader is done, so it is
//   runnable, not parked, while the children exit;
//   thread-spin: as thread-busy, but the main thread spins without system
//   calls (only preemption takes it off the CPU).
// busy_delay_us: how long the busy sibling sleeps before its loop.
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/signalfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define MAXC 64

static long long now_ns(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

static int sfd = -1, epfd = -1, live = 0, failed = 0;
static volatile int reader_done = 0;
static long busy_delay_us = 0, main_busy_iters = 40000;
static long long t0, *exit_ns;
static const char *wait_mode = "read";

static void *wait_loop(void *arg) {
  (void)arg;
  for (int round = 0; live > 0; round++) {
    if (epfd >= 0) {
      struct epoll_event ev;
      int n = epoll_wait(epfd, &ev, 1, -1);
      if (n != 1) { printf("round %d: epoll_wait=%d errno=%s\n", round, n, strerror(errno)); { failed = 1; return NULL; } }
    } else if (!strcmp(wait_mode, "poll")) {
      struct pollfd p = {.fd = sfd, .events = POLLIN};
      int n = poll(&p, 1, -1);
      if (n != 1) { printf("round %d: poll=%d errno=%s\n", round, n, strerror(errno)); { failed = 1; return NULL; } }
    }
    struct signalfd_siginfo si;
    ssize_t n = read(sfd, &si, sizeof si);
    long long t = now_ns() - t0;
    if (n != (ssize_t)sizeof si) {
      printf("round %d: read=%zd errno=%s\n", round, n, strerror(errno));
      { failed = 1; return NULL; }
    }
    char reaped[1024];
    int len = 0;
    reaped[0] = 0;
    for (;;) {
      int st;
      pid_t w = waitpid(-1, &st, WNOHANG);
      if (w <= 0) break;
      live--;
      int code = WIFEXITED(st) ? WEXITSTATUS(st) : -WTERMSIG(st);
      long long e = code > 0 ? exit_ns[code % MAXC] : 0;
      len += snprintf(reaped + len, sizeof reaped - len, " %d(exit %lld.%06lld woke +%lld us)", code,
                      e / 1000000, e % 1000000, (t - e) / 1000);
    }
    printf("round %d: t=%lld.%06lld ms signo=%u code=%d status=%d reaped:%s\n", round, t / 1000000,
           t % 1000000, si.ssi_signo, si.ssi_code, si.ssi_status, reaped);
  }
  reader_done = 1;
  return NULL;
}

int main(int argc, char **argv) {
  int children = argc > 1 ? atoi(argv[1]) : 8;
  int busy_iters = argc > 2 ? atoi(argv[2]) : 4000;
  long step_us = argc > 3 ? atol(argv[3]) : 1000;
  wait_mode = argc > 4 ? argv[4] : "read";
  const char *reader_mode = argc > 5 ? argv[5] : "main";
  if (argc > 6) busy_delay_us = atol(argv[6]);
  if (argc > 7) main_busy_iters = atol(argv[7]);
  if (children < 1 || children > MAXC - 1) children = 8;
  sigset_t mask;
  sigemptyset(&mask);
  sigaddset(&mask, SIGCHLD);
  if (sigprocmask(SIG_BLOCK, &mask, NULL) != 0) { perror("sigprocmask"); return 1; }
  sfd = signalfd(-1, &mask, SFD_CLOEXEC); // blocking, as conmon's is
  if (sfd < 0) { perror("signalfd"); return 1; }
  if (!strcmp(wait_mode, "epoll")) {
    epfd = epoll_create1(EPOLL_CLOEXEC);
    struct epoll_event ev = {.events = EPOLLIN, .data.fd = sfd};
    if (epfd < 0 || epoll_ctl(epfd, EPOLL_CTL_ADD, sfd, &ev) != 0) { perror("epoll"); return 1; }
  }
  // exit_ns[code]: the virtual time at which the child with that exit code exited.
  exit_ns = mmap(NULL, MAXC * 2 * sizeof(long long), PROT_READ | PROT_WRITE,
                            MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  if (exit_ns == MAP_FAILED) { perror("mmap"); return 1; }
  printf("start children=%d busy_iters=%d child_step_us=%ld wait=%s reader=%s\n", children,
         busy_iters, step_us, wait_mode, reader_mode);
  fflush(stdout);
  t0 = now_ns();
  live = children;
  if (busy_iters > 0) {
    live++;
    if (fork() == 0) {
      if (busy_delay_us > 0) {
        struct timespec pause_ts = {busy_delay_us / 1000000, (busy_delay_us % 1000000) * 1000};
        nanosleep(&pause_ts, NULL);
      }
      for (int i = 0; i < busy_iters; i++) getppid();
      exit_ns[100 % MAXC] = now_ns() - t0;
      _exit(100);
    }
  }
  for (int i = 0; i < children; i++) {
    if (fork() == 0) {
      long long ns = (long long)(i + 1) * step_us * 1000;
      struct timespec ts = {ns / 1000000000LL, ns % 1000000000LL};
      nanosleep(&ts, NULL);
      exit_ns[i + 1] = now_ns() - t0;
      _exit(i + 1);
    }
  }
  if (!strncmp(reader_mode, "thread", 6)) {
    pthread_t th;
    if (pthread_create(&th, NULL, wait_loop, NULL) != 0) { perror("pthread_create"); return 1; }
    if (!strcmp(reader_mode, "thread-busy"))
      for (long i = 0; !reader_done && i < main_busy_iters; i++) getppid();
    else if (!strcmp(reader_mode, "thread-spin"))
      while (!reader_done) {
      }
    pthread_join(th, NULL);
  } else {
    wait_loop(NULL);
  }
  if (failed) return 1;
  printf("done\n");
  return 0;
}
