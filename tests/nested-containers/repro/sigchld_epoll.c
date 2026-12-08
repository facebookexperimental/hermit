// Repro guest: a parent blocked in epoll_pwait on pipe read ends is
// interrupted by SIGCHLD from a child that exits holding the write ends.
// Every outcome is printed, one line per iteration.
// usage: sigchld_epoll [iters=50] [npipes=2] [threaded=0] [child_delay_us=1000] [write_bytes=0]
//                      [child_mb=0] [child_threads=0] [exit_from_thread=0]
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define MAXP 4
static volatile sig_atomic_t got_chld = 0;
static void on_chld(int sig) { (void)sig; got_chld++; }

static int iters = 50, npipes = 2, threaded = 0, delay_us = 1000, wbytes = 0, child_mb = 0,
           child_threads = 0, exit_from_thread = 0;
static int pipes_[MAXP][2];
static int epfd;
static pid_t child;
static char line[512];

static void *child_idle(void *arg) {
  (void)arg;
  for (;;) pause(); // killed by the child's exit_group
  return NULL;
}

static void *child_exiter(void *arg) {
  (void)arg;
  if (delay_us > 0) {
    struct timespec ts = {delay_us / 1000000, (delay_us % 1000000) * 1000L};
    nanosleep(&ts, NULL);
  }
  for (int k = 0; k < npipes && wbytes > 0; k++) {
    ssize_t r = write(pipes_[k][1], "abcdefgh", wbytes > 8 ? 8 : wbytes);
    (void)r;
  }
  _exit(0); // exit_group, still holding the write ends
  return NULL;
}

static void child_body(void) {
  for (int k = 0; k < npipes; k++) close(pipes_[k][0]);
  if (child_mb > 0) { // a larger address space makes the physical exit slower
    size_t len = (size_t)child_mb << 20;
    char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m != MAP_FAILED) memset(m, 1, len);
  }
  for (int t = 0; t < child_threads; t++) {
    pthread_t th;
    pthread_create(&th, NULL, child_idle, NULL);
  }
  if (exit_from_thread) {
    // Go-like: a non-leader thread calls exit_group while the leader waits.
    pthread_t th;
    pthread_create(&th, NULL, child_exiter, NULL);
    for (;;) pause();
  }
  child_exiter(NULL);
}

static void wait_and_report(int i) {
  struct epoll_event out[MAXP];
  int n = epoll_pwait(epfd, out, MAXP, 2000, NULL);
  int e = errno;
  int len;
  if (n < 0) {
    len = snprintf(line, sizeof line, "%d: epoll=-1 %s chld=%d", i,
                   e == EINTR ? "EINTR" : strerror(e), (int)got_chld);
  } else {
    len = snprintf(line, sizeof line, "%d: epoll=%d", i, n);
    for (int k = 0; k < n; k++)
      len += snprintf(line + len, sizeof line - len, " [fd#%u ev=0x%x]", out[k].data.u32,
                      out[k].events);
    len += snprintf(line + len, sizeof line - len, " chld=%d", (int)got_chld);
  }
  // a second, zero-timeout poll shows the settled state
  int n2 = epoll_wait(epfd, out, MAXP, 0);
  len += snprintf(line + len, sizeof line - len, " | repoll=%d", n2);
  for (int k = 0; k < n2 && k < MAXP; k++)
    len += snprintf(line + len, sizeof line - len, " [fd#%u ev=0x%x]", out[k].data.u32,
                    out[k].events);
  for (int k = 0; k < npipes; k++) {
    char buf[16];
    ssize_t r = read(pipes_[k][0], buf, sizeof buf);
    len += snprintf(line + len, sizeof line - len, " read%d=%zd", k, r);
  }
  puts(line);
}

static void *waiter(void *arg) {
  // only this thread accepts SIGCHLD (Go-netpoller-like: a non-main thread in epoll_pwait)
  sigset_t s; sigemptyset(&s); sigaddset(&s, SIGCHLD);
  pthread_sigmask(SIG_UNBLOCK, &s, NULL);
  wait_and_report((int)(long)arg);
  return NULL;
}

int main(int argc, char **argv) {
  if (argc > 1) iters = atoi(argv[1]);
  if (argc > 2) npipes = atoi(argv[2]);
  if (argc > 3) threaded = atoi(argv[3]);
  if (argc > 4) delay_us = atoi(argv[4]);
  if (argc > 5) wbytes = atoi(argv[5]);
  if (argc > 6) child_mb = atoi(argv[6]);
  if (argc > 7) child_threads = atoi(argv[7]);
  if (argc > 8) exit_from_thread = atoi(argv[8]);
  if (npipes < 1) npipes = 1;
  if (npipes > MAXP) npipes = MAXP;
  setvbuf(stdout, NULL, _IOLBF, 0);
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_chld;
  sigemptyset(&sa.sa_mask);
  sa.sa_flags = 0; // no SA_RESTART
  sigaction(SIGCHLD, &sa, NULL);
  if (threaded) {
    sigset_t s; sigemptyset(&s); sigaddset(&s, SIGCHLD);
    pthread_sigmask(SIG_BLOCK, &s, NULL); // main thread blocks SIGCHLD
  }
  printf("start iters=%d npipes=%d threaded=%d delay_us=%d wbytes=%d child_mb=%d child_threads=%d "
         "exit_from_thread=%d\n",
         iters, npipes, threaded, delay_us, wbytes, child_mb, child_threads, exit_from_thread);
  for (int i = 0; i < iters; i++) {
    epfd = epoll_create1(EPOLL_CLOEXEC);
    for (int k = 0; k < npipes; k++) {
      if (pipe2(pipes_[k], O_CLOEXEC) != 0) { perror("pipe2"); return 1; }
      struct epoll_event ev = {.events = EPOLLIN | EPOLLHUP, .data.u32 = (unsigned)k};
      epoll_ctl(epfd, EPOLL_CTL_ADD, pipes_[k][0], &ev);
    }
    got_chld = 0;
    child = fork();
    if (child < 0) { perror("fork"); return 1; }
    if (child == 0) child_body();
    for (int k = 0; k < npipes; k++) close(pipes_[k][1]);
    if (threaded) {
      pthread_t t;
      pthread_create(&t, NULL, waiter, (void *)(long)i);
      pthread_join(t, NULL);
    } else {
      wait_and_report(i);
    }
    int st = 0;
    pid_t w = waitpid(child, &st, 0);
    printf("%d: waitpid=%s status=0x%x chld=%d\n", i, w == child ? "child" : "other", st,
           (int)got_chld);
    for (int k = 0; k < npipes; k++) close(pipes_[k][0]);
    close(epfd);
  }
  printf("done\n");
  return 0;
}
