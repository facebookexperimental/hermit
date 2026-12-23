/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Timed waits that must last their duration on the guest's CLOCK_MONOTONIC,
 * which under `hermit record` is the host's. Most sections time one wait on
 * that clock and print whether it lasted at least what it asked, and how it
 * ended, but never the elapsed time itself, so native Linux, a recording and
 * its replay print the same lines. Three kinds of section print clock reads
 * instead, which differ from run to run and which a test judges against
 * Linux's rules: sigev_none_remaining, the busy_sender_ sections and
 * alarm_after_host_blocking_into_sleep (their lines are described below).
 *
 * Usage: record_timed_waits SECTION...
 *
 * - sleep: nanosleep of 300 ms.
 * - clock_nanosleep: clock_nanosleep(CLOCK_MONOTONIC, 0) of 300 ms.
 * - futex_relative: FUTEX_WAIT nobody wakes, 300 ms relative timeout.
 * - futex_absolute: FUTEX_WAIT_BITSET nobody wakes, absolute CLOCK_MONOTONIC
 *   deadline 300 ms ahead.
 * - futex_woken: a waiter with a 2 s timeout and a waker that sleeps 50 ms
 *   and then wakes it: the waiter returns 0 well before its timeout, and the
 *   waker reports one woken.
 * - cond_timedwait: a lone pthread_cond_timedwait, 200 ms ahead on
 *   CLOCK_MONOTONIC, that nothing signals: ETIMEDOUT, not a deadlock.
 * - virtual_clocks: times() and /proc/uptime across a 1200 ms sleep: times()
 *   advances by at least the sleep in clock ticks, and /proc/uptime, which
 *   Hermit renders to the whole second, by at least a second.
 * - sigkill_sleeper: a child sleeps 60 s and the parent, after 100 ms, kills
 *   it with SIGKILL and reaps it.
 * - child_exit: a parent pauses for its child's exit SIGCHLD, which the
 *   scheduler delivers on virtual time with no host-clock wait.
 * - timer_remaining: an ITIMER_REAL and a one-shot CLOCK_MONOTONIC POSIX
 *   timer, both of 10 s, then 1 s of busy work timed on CLOCK_MONOTONIC:
 *   getitimer, timer_gettime, timer_settime's old value and setitimer's old
 *   value each report more than 0 and at most 9 s left. Then alarm(10),
 *   another 1 s of busy work, and alarm(0) returns more than 0 and at most 9.
 * - sigev_none_remaining: two CLOCK_MONOTONIC POSIX timers that notify
 *   nobody (SIGEV_NONE), a one-shot and a periodic one of 10 s each, read
 *   after 1 s of busy work with timer_gettime and then with the
 *   timer_settime that disarms each. One line per reading, in this order:
 *     name=N arm_lo_ns=A0 arm_hi_ns=A1 read_lo_ns=R0 read_hi_ns=R1 left_ns=V
 *   with N one of one-shot-gettime, one-shot-disarm, periodic-gettime,
 *   periodic-disarm; V the time left the call read (for a disarm, its old
 *   value); A0 and A1 CLOCK_MONOTONIC reads just before and just after the
 *   timer's arming timer_settime, and R0 and R1 just before and just after
 *   the reading call; every read in nanoseconds after one base read.
 * - interrupted_sleep_remaining: a 10 s nanosleep that a sibling thread
 *   interrupts with a caught SIGUSR1 (no SA_RESTART) once CLOCK_MONOTONIC is
 *   2 s past a read taken just before the sleep: EINTR, the handler ran, and
 *   the time left in rem is more than 0 and at most 9 s.
 * - outside_usr1_sleep: a caught SIGUSR1, then `about to sleep`, then a 20 s
 *   nanosleep for a test to signal from outside the run; it prints how the
 *   sleep ended and whether the handler ran. nanosleep is never restarted,
 *   so SA_RESTART plays no part.
 * - outside_usr1_blocked_sleep: the same with SIGUSR1 blocked, then whether
 *   sigpending holds SIGUSR1.
 * - outside_rt_sleep: the same with a caught SIGRTMIN+2 and a 3 s sleep.
 * - guest_usr1_sleep: a caught SIGUSR1 and a 10 s nanosleep that a forked
 *   child interrupts with kill(getppid(), SIGUSR1) 100 ms after the fork:
 *   EINTR and the handler ran. Then the parent reaps the child.
 * - busy_sender_usr1_sleep: a 5 s nanosleep of the main thread, made as a
 *   raw system call, with SIGUSR1 caught, and a sibling thread that sends
 *   main SIGUSR1 with pthread_kill once it has computed: a fixed loop of
 *   pure arithmetic and conditional branches, with no system call. Then main
 *   joins the sibling. Prints one busy-sender line (below).
 * - busy_sender_pre_entry: the same line for a send before the sleep: the
 *   sibling sends at once, and main spins until the send is done and 10 ms
 *   more, then sleeps 1 s.
 * - busy_sender_post_return: the same line for a send after the sleep: main
 *   sleeps 100 ms and then says so, the sibling spins until it has, then
 *   sends, and main spins until the send is done.
 * - busy_sender_null_rem: busy_sender_usr1_sleep with a null rem, so the
 *   line's left_us is -1.
 * - busy_sender_absolute: busy_sender_usr1_sleep as a raw
 *   clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME) to N plus 5 s, with rem
 *   set to a sentinel Linux never touches for TIMER_ABSTIME.
 * - busy_sender_expiry_first: the expiry control: an absolute
 *   CLOCK_MONOTONIC sleep to N plus 500 ms, and a sibling that busy-works
 *   until CLOCK_MONOTONIC is 700 ms past N, past the known deadline, then
 *   sends. The sleep returns 0 with its sentinel rem untouched, whether the
 *   signal lands at its exit or elsewhere.
 * - blocked_sigpipe_then_sleep: with SIGPIPE blocked, a one-byte write to a
 *   pipe whose read end is closed fails with EPIPE and leaves SIGPIPE
 *   pending, which sigpending shows; then a 200 ms nanosleep with that copy
 *   still pending, which does not end it.
 * - own_timer_into_sleep: a caught SIGUSR2, a one-shot CLOCK_MONOTONIC POSIX
 *   timer of 100 ms that notifies with it (SIGEV_SIGNAL), and a 10 s
 *   nanosleep the timer interrupts: EINTR, the handler ran, and more than
 *   half the request left. Then the timer is deleted.
 * - outside_usr1_spin: a caught SIGUSR1 and a spin in user code, with no
 *   system call, until the handler ran or SPIN_CAP iterations; `about to
 *   spin` goes to stderr first. A test sends the signal from outside the run.
 * - guest_usr1_spin: its control: the same spin, which a forked child ends
 *   after 100 ms with a tgkill of SIGUSR1 to the spinning thread.
 * - alarm_after_host_blocking_into_sleep: a caught SIGALRM and alarm(2); then
 *   the process waits in waitpid for a child that busy-works 1.5 s of
 *   CLOCK_MONOTONIC from a read taken just after the arming and exits; then
 *   a raw 1.6 s nanosleep, which on an unloaded host the alarm interrupts
 *   about 0.5 s in; then, if the handler has not run yet, sigsuspend until it
 *   has (with no timeout: Linux delivers the alarm eventually). Prints one
 *   alarm-sleep line (below).
 * - fifo_open_beside_host_sleep DIR: makes the FIFO DIR/fifo; a forked child
 *   sleeps 1 s, opens it for writing and writes one byte, while the parent
 *   opens it for reading, which waits for the writer, and reads. Prints the
 *   byte count, the byte and the child's exit status. The one section that
 *   takes an argument: the next one, DIR.
 *
 * timer_remaining and interrupted_sleep_remaining print only whether each
 * remaining time is within its bound, an upper bound that a loaded host only
 * makes easier to meet. Their busy work retires one conditional branch per 64
 * integer divisions, so a clock that counts retired branches, as Hermit's
 * virtual clock does, moves far less across it than CLOCK_MONOTONIC: a
 * remaining time measured on such a clock would be above the bound.
 *
 * Where a signal landed. The busy_sender_ sections and
 * alarm_after_host_blocking_into_sleep make their nanosleep as a raw system
 * call, with the global label after_sleep_syscall on the instruction right
 * after it, and catch their signal with an SA_SIGINFO handler that saves,
 * the first time it runs, the interrupted context's instruction pointer and
 * system call result register and its own CLOCK_MONOTONIC read. The kernel
 * delivers a signal on a return to user mode, so:
 * - the instruction pointer at the label and the result -EINTR: the signal
 *   interrupted the sleep (interrupted-sleep);
 * - at the label with the sleep's own result: it was delivered at the
 *   sleep's exit, after the sleep completed (completed-sleep-exit);
 * - anywhere else: it was delivered outside the sleep, before its entry or
 *   after its return (elsewhere);
 * - the handler never ran: not-run.
 * Before printing, the busy_sender_ sections join the sender and make one
 * cheap system call (getppid), so that a signal already sent, and still
 * pending, is delivered first; the alarm section waits for its handler.
 *
 * Their lines, one per section, with every time in whole microseconds after
 * N, main's CLOCK_MONOTONIC read just before the sleep (rounded down), and
 * L, the time left in rem in whole microseconds (rounded up, so that any
 * time left shows; -1 for a null rem, and the sentinel's value for an
 * absolute sleep):
 *   busy-sender ret=R errno=E left_us=L where=W sleep_us=D sent_before_us=X0
 *     sent_after_us=X1 return_us=T handler_us=S
 *   alarm-sleep ret=R errno=E left_us=L where=W sleep_us=D alarm_armed_us=A0
 *     return_us=T handler_us=S
 * R and E are the sleep's result and errno as libc reports them (-1 and the
 * error, or 0 and 0); W as above; D the requested sleep; X0 and X1 the
 * sender's reads just before and just after its pthread_kill; A0 the read
 * just before alarm(); T the read just after the sleep returned; S the
 * handler's read, or -1 if it never ran.
 *
 * These sections read the x86_64 register context, so they run on x86_64
 * only; on any other architecture they print `unsupported architecture:
 * SECTION` to stderr and exit with status 2.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/times.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define WAIT_MS 300

static long long now_ns(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000000000LL + t.tv_nsec;
}

static const char* at_least(long long start, long long ms) {
  return now_ns() - start >= ms * 1000000LL ? "yes" : "NO";
}

static struct timespec duration(long ms) {
  struct timespec t = {ms / 1000, (ms % 1000) * 1000000L};
  return t;
}

static long futex(uint32_t* word, int op, uint32_t value, const struct timespec* timeout,
                  uint32_t bitset) {
  return syscall(SYS_futex, word, op, value, timeout, NULL, bitset);
}

static void sleep_section(void) {
  struct timespec request = duration(WAIT_MS);
  long long start = now_ns();
  int r = nanosleep(&request, NULL);
  printf("nanosleep: %d, lasted at least its duration: %s\n", r, at_least(start, WAIT_MS));
}

static void clock_nanosleep_section(void) {
  struct timespec request = duration(WAIT_MS);
  long long start = now_ns();
  int r = clock_nanosleep(CLOCK_MONOTONIC, 0, &request, NULL);
  printf("clock_nanosleep: %d, lasted at least its duration: %s\n", r,
         at_least(start, WAIT_MS));
}

static void futex_relative_section(void) {
  static uint32_t word = 0;
  struct timespec timeout = duration(WAIT_MS);
  long long start = now_ns();
  long r = futex(&word, FUTEX_WAIT_PRIVATE, 0, &timeout, 0);
  printf("futex relative: %ld %s, lasted at least its timeout: %s\n", r,
         r < 0 ? strerror(errno) : "", at_least(start, WAIT_MS));
}

static void futex_absolute_section(void) {
  static uint32_t word = 0;
  long long start = now_ns();
  long long deadline = start + WAIT_MS * 1000000LL;
  struct timespec absolute = {deadline / 1000000000LL, deadline % 1000000000LL};
  long r = futex(&word, FUTEX_WAIT_BITSET_PRIVATE, 0, &absolute, FUTEX_BITSET_MATCH_ANY);
  printf("futex absolute: %ld %s, lasted until its deadline: %s\n", r,
         r < 0 ? strerror(errno) : "", at_least(start, WAIT_MS));
}

static uint32_t woken_word = 0;

static void* waker(void* arg) {
  (void)arg;
  struct timespec pause_for = duration(50);
  nanosleep(&pause_for, NULL);
  __atomic_store_n(&woken_word, 1, __ATOMIC_SEQ_CST);
  long woken = futex(&woken_word, FUTEX_WAKE_PRIVATE, 1, NULL, 0);
  return (void*)woken;
}

static void futex_woken_section(void) {
  pthread_t thread;
  if (pthread_create(&thread, NULL, waker, NULL) != 0) {
    printf("pthread_create failed\n");
    exit(1);
  }
  struct timespec timeout = duration(2000);
  long long start = now_ns();
  long r;
  do {
    r = futex(&woken_word, FUTEX_WAIT_PRIVATE, 0, &timeout, 0);
  } while (r < 0 && errno == EAGAIN && __atomic_load_n(&woken_word, __ATOMIC_SEQ_CST) == 0);
  int early = now_ns() - start < 2000 * 1000000LL;
  void* woken;
  pthread_join(thread, &woken);
  printf("futex woken: %ld before its timeout: %s, waker woke %ld\n", r < 0 && errno == EAGAIN ? 0 : r,
         early ? "yes" : "NO", (long)woken);
}

static void cond_timedwait_section(void) {
  pthread_condattr_t attributes;
  pthread_condattr_init(&attributes);
  pthread_condattr_setclock(&attributes, CLOCK_MONOTONIC);
  pthread_cond_t cond;
  pthread_cond_init(&cond, &attributes);
  pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
  long long start = now_ns();
  long long deadline = start + 200 * 1000000LL;
  struct timespec absolute = {deadline / 1000000000LL, deadline % 1000000000LL};
  pthread_mutex_lock(&mutex);
  int r = pthread_cond_timedwait(&cond, &mutex, &absolute);
  pthread_mutex_unlock(&mutex);
  printf("cond_timedwait: %s, lasted until its deadline: %s\n",
         r == ETIMEDOUT ? "ETIMEDOUT" : strerror(r), at_least(start, 200));
}

static double uptime_seconds(void) {
  FILE* file = fopen("/proc/uptime", "r");
  double up = -1;
  if (file != NULL) {
    if (fscanf(file, "%lf", &up) != 1) {
      up = -1;
    }
    fclose(file);
  }
  return up;
}

/*
 * A sleep of 1200 ms: Hermit renders /proc/uptime to the whole second, so
 * the sleep is long enough for its value to move by at least one second
 * wherever it is rendered more finely, natively included.
 */
static void virtual_clocks_section(void) {
  const long sleep_ms = 1200;
  struct tms ignored;
  long ticks_per_second = sysconf(_SC_CLK_TCK);
  clock_t ticks_before = times(&ignored);
  double up_before = uptime_seconds();
  struct timespec request = duration(sleep_ms);
  nanosleep(&request, NULL);
  clock_t ticks_after = times(&ignored);
  double up_after = uptime_seconds();
  long tick_floor = sleep_ms * ticks_per_second / 1000;
  printf("times() advanced at least the sleep: %s\n",
         (long)(ticks_after - ticks_before) >= tick_floor ? "yes" : "NO");
  printf("/proc/uptime advanced at least a second: %s\n",
         up_after - up_before >= 1.0 - 0.005 ? "yes" : "NO");
}

static void sigkill_sleeper_section(void) {
  pid_t child = fork();
  if (child == 0) {
    struct timespec request = duration(60000);
    nanosleep(&request, NULL);
    _exit(0);
  }
  struct timespec pause_for = duration(100);
  nanosleep(&pause_for, NULL);
  kill(child, SIGKILL);
  int status = 0;
  waitpid(child, &status, 0);
  printf("sleeper killed by SIGKILL: %s\n",
         WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL ? "yes" : "NO");
}

static volatile sig_atomic_t got_sigchld = 0;

static void on_sigchld(int signal) {
  (void)signal;
  got_sigchld = 1;
}

static void child_exit_section(void) {
  struct sigaction action;
  memset(&action, 0, sizeof(action));
  action.sa_handler = on_sigchld;
  sigaction(SIGCHLD, &action, NULL);
  sigset_t block, previous;
  sigemptyset(&block);
  sigaddset(&block, SIGCHLD);
  sigprocmask(SIG_BLOCK, &block, &previous);
  pid_t child = fork();
  if (child == 0) {
    _exit(7);
  }
  while (!got_sigchld) {
    sigsuspend(&previous);
  }
  sigprocmask(SIG_SETMASK, &previous, NULL);
  int status = 0;
  waitpid(child, &status, 0);
  printf("child exit SIGCHLD: %s, status %d\n", got_sigchld ? "yes" : "NO",
         WIFEXITED(status) ? WEXITSTATUS(status) : -1);
}

/*
 * Busy work with one retired conditional branch (the loop's) per 64 dependent
 * 64-bit divisions. Hermit's virtual clock advances 10 ns per retired
 * conditional branch, plus a fixed charge per system call, so one call of
 * burn() moves it about 0.2 ms, while CLOCK_MONOTONIC moves at least 2 ms even
 * on the fastest current cores (a division takes about 2 ns there) and more
 * on a loaded host. The divisor is read from a volatile so that no compiler
 * turns the divisions into multiplications.
 */
static volatile uint64_t burn_divisor = 3;
static volatile uint64_t burn_sink = 1;

#define BURN_DIVIDE x = x / d + 0x9e3779b97f4a7c15ULL;
#define BURN_DIVIDE_4 BURN_DIVIDE BURN_DIVIDE BURN_DIVIDE BURN_DIVIDE
#define BURN_DIVIDE_16 BURN_DIVIDE_4 BURN_DIVIDE_4 BURN_DIVIDE_4 BURN_DIVIDE_4
#define BURN_DIVIDE_64 BURN_DIVIDE_16 BURN_DIVIDE_16 BURN_DIVIDE_16 BURN_DIVIDE_16

static void burn(void) {
  uint64_t x = burn_sink;
  uint64_t d = burn_divisor;
  for (int i = 0; i < 20000; i++) {
    BURN_DIVIDE_64
  }
  burn_sink = x;
}

/* Busy work until CLOCK_MONOTONIC is at least `ms` past `start`. */
static void busy_until(long long start, long ms) {
  while (now_ns() - start < ms * 1000000LL) {
    burn();
  }
}

static long long timeval_ns(struct timeval t) {
  return t.tv_sec * 1000000000LL + t.tv_usec * 1000LL;
}

static long long timespec_ns(struct timespec t) {
  return t.tv_sec * 1000000000LL + t.tv_nsec;
}

static void print_left(const char* what, long long left_ns, long long bound_ns) {
  printf("%s: left above 0: %s, at most %lld ms: %s\n", what, left_ns > 0 ? "yes" : "NO",
         bound_ns / 1000000LL, left_ns <= bound_ns ? "yes" : "NO");
}

#define TIMER_MS 10000
#define TIMER_BUSY_MS 1000

/*
 * Each timer is armed before the read busy_until() starts from, and each
 * remaining time is read after the read that ended the busy work, so at least
 * TIMER_BUSY_MS of CLOCK_MONOTONIC passed between the arming and the reading:
 * Linux reports at most TIMER_MS - TIMER_BUSY_MS left, whatever the load.
 * Both timers' signals stay blocked until every reading is printed, so a
 * timer that fired early on a pathologically slow host shows as a line with
 * nothing left before its signal is delivered.
 */
static void timer_remaining_section(void) {
  sigset_t timer_signals, previous;
  sigemptyset(&timer_signals);
  sigaddset(&timer_signals, SIGALRM);
  sigaddset(&timer_signals, SIGUSR2);
  sigprocmask(SIG_BLOCK, &timer_signals, &previous);
  struct sigevent event;
  memset(&event, 0, sizeof(event));
  event.sigev_notify = SIGEV_SIGNAL;
  event.sigev_signo = SIGUSR2;
  timer_t timer;
  if (timer_create(CLOCK_MONOTONIC, &event, &timer) != 0) {
    perror("timer_create");
    exit(1);
  }
  struct itimerval itimer;
  memset(&itimer, 0, sizeof(itimer));
  itimer.it_value.tv_sec = TIMER_MS / 1000;
  struct itimerspec posix;
  memset(&posix, 0, sizeof(posix));
  posix.it_value = duration(TIMER_MS);
  if (setitimer(ITIMER_REAL, &itimer, NULL) != 0 || timer_settime(timer, 0, &posix, NULL) != 0) {
    perror("arming the timers");
    exit(1);
  }
  busy_until(now_ns(), TIMER_BUSY_MS);
  const long long bound = (TIMER_MS - TIMER_BUSY_MS) * 1000000LL;

  struct itimerval current_itimer;
  memset(&current_itimer, 0, sizeof(current_itimer));
  getitimer(ITIMER_REAL, &current_itimer);
  print_left("getitimer", timeval_ns(current_itimer.it_value), bound);

  struct itimerspec current_posix;
  memset(&current_posix, 0, sizeof(current_posix));
  timer_gettime(timer, &current_posix);
  print_left("timer_gettime", timespec_ns(current_posix.it_value), bound);

  struct itimerspec disarm_posix, old_posix;
  memset(&disarm_posix, 0, sizeof(disarm_posix));
  memset(&old_posix, 0, sizeof(old_posix));
  timer_settime(timer, 0, &disarm_posix, &old_posix);
  print_left("timer_settime old value", timespec_ns(old_posix.it_value), bound);
  timer_delete(timer);

  struct itimerval disarm_itimer, old_itimer;
  memset(&disarm_itimer, 0, sizeof(disarm_itimer));
  memset(&old_itimer, 0, sizeof(old_itimer));
  setitimer(ITIMER_REAL, &disarm_itimer, &old_itimer);
  print_left("setitimer old value", timeval_ns(old_itimer.it_value), bound);

  alarm(TIMER_MS / 1000);
  busy_until(now_ns(), TIMER_BUSY_MS);
  unsigned left = alarm(0);
  print_left("alarm(0)", left * 1000000000LL, bound);
  sigprocmask(SIG_SETMASK, &previous, NULL);
}

/*
 * One SIGEV_NONE timer with the CLOCK_MONOTONIC reads just before and just
 * after its arming timer_settime, in nanoseconds after the section's base
 * read.
 */
struct sigev_none_timer {
  const char* name;
  timer_t timer;
  long long arm_lo;
  long long arm_hi;
};

static void arm_sigev_none_timer(struct sigev_none_timer* armed, const char* name,
                                 const struct itimerspec* setting, long long base) {
  struct sigevent event;
  memset(&event, 0, sizeof(event));
  event.sigev_notify = SIGEV_NONE;
  armed->name = name;
  if (timer_create(CLOCK_MONOTONIC, &event, &armed->timer) != 0) {
    perror("timer_create");
    exit(1);
  }
  armed->arm_lo = now_ns() - base;
  int r = timer_settime(armed->timer, 0, setting, NULL);
  armed->arm_hi = now_ns() - base;
  if (r != 0) {
    perror("arming a SIGEV_NONE timer");
    exit(1);
  }
}

static void print_sigev_none_reading(const struct sigev_none_timer* armed, const char* call,
                                     long long read_lo, long long read_hi, long long left_ns) {
  printf("name=%s-%s arm_lo_ns=%lld arm_hi_ns=%lld read_lo_ns=%lld read_hi_ns=%lld left_ns=%lld\n",
         armed->name, call, armed->arm_lo, armed->arm_hi, read_lo, read_hi, left_ns);
}

/*
 * One SIGEV_NONE timer's readings: timer_gettime, then the old value of the
 * timer_settime that disarms it, each with the CLOCK_MONOTONIC reads around
 * its call; then the timer is deleted.
 */
static void report_sigev_none_timer(const struct sigev_none_timer* armed, long long base) {
  struct itimerspec current;
  memset(&current, 0, sizeof(current));
  long long read_lo = now_ns() - base;
  int r = timer_gettime(armed->timer, &current);
  long long read_hi = now_ns() - base;
  if (r != 0) {
    perror("timer_gettime");
    exit(1);
  }
  print_sigev_none_reading(armed, "gettime", read_lo, read_hi, timespec_ns(current.it_value));

  struct itimerspec disarm, old;
  memset(&disarm, 0, sizeof(disarm));
  memset(&old, 0, sizeof(old));
  long long disarm_lo = now_ns() - base;
  r = timer_settime(armed->timer, 0, &disarm, &old);
  long long disarm_hi = now_ns() - base;
  if (r != 0) {
    perror("disarming a SIGEV_NONE timer");
    exit(1);
  }
  print_sigev_none_reading(armed, "disarm", disarm_lo, disarm_hi, timespec_ns(old.it_value));
  timer_delete(armed->timer);
}

/*
 * timer_remaining_section's POSIX timer readings for timers that notify
 * nobody (SIGEV_NONE). Linux reads such a timer's remaining time on the
 * timer's clock (`common_timer_get` in kernel/time/posix-timers.c): a
 * one-shot one reads its deadline (the clock at its arming plus TIMER_MS)
 * minus the clock at the reading, or 0 once that is past; a periodic one is
 * first forwarded by whole periods until its deadline is past the reading's
 * clock, so it reads a value in (0, TIMER_MS]. The guest prints the value
 * with the CLOCK_MONOTONIC reads around the arming and around the reading,
 * and the test decides from those brackets alone whether Linux could read
 * that value, whatever the load. The busy work between the arming and the
 * readings moves Hermit's virtual clock far less than CLOCK_MONOTONIC, so a
 * remaining time counted down on the virtual clock falls outside the
 * brackets. No signal is involved, so none is blocked.
 */
static void sigev_none_remaining_section(void) {
  struct itimerspec once, every;
  memset(&once, 0, sizeof(once));
  once.it_value = duration(TIMER_MS);
  memset(&every, 0, sizeof(every));
  every.it_value = duration(TIMER_MS);
  every.it_interval = duration(TIMER_MS);
  long long base = now_ns();
  struct sigev_none_timer one_shot, periodic;
  arm_sigev_none_timer(&one_shot, "one-shot", &once, base);
  arm_sigev_none_timer(&periodic, "periodic", &every, base);
  busy_until(now_ns(), TIMER_BUSY_MS);
  report_sigev_none_timer(&one_shot, base);
  report_sigev_none_timer(&periodic, base);
}

#define SLEEP_MS 10000
#define SLEEP_BUSY_MS 2000
/* Room for the time between the sleeper's read and its sleep's arming. */
#define SLEEP_SLACK_MS 1000
/*
 * The interrupter's own short sleep before its busy work: where threads take
 * turns, as under Hermit, it hands the sleeper the turn its nanosleep waits
 * for, so the busy work never runs ahead of the sleep it is to interrupt.
 */
#define INTERRUPTER_PAUSE_MS 100

static pthread_t sleeper_thread;
/* The sleeper's CLOCK_MONOTONIC read just before its sleep; 0 until then. */
static long long sleep_begun_ns = 0;
static volatile sig_atomic_t usr1_handled = 0;

static void on_usr1(int signal) {
  (void)signal;
  usr1_handled = 1;
}

static void* sleep_interrupter(void* arg) {
  (void)arg;
  long long begun;
  while ((begun = __atomic_load_n(&sleep_begun_ns, __ATOMIC_SEQ_CST)) == 0) {
    sched_yield();
  }
  struct timespec pause_for = duration(INTERRUPTER_PAUSE_MS);
  nanosleep(&pause_for, NULL);
  busy_until(begun, SLEEP_BUSY_MS);
  pthread_kill(sleeper_thread, SIGUSR1);
  return NULL;
}

/*
 * The sleep is armed after its sleeper's read and interrupted after the
 * interrupter's read SLEEP_BUSY_MS past it, so Linux leaves at most
 * SLEEP_MS - SLEEP_BUSY_MS in rem, plus however long the sleeper took from
 * its read to the arming, which SLEEP_SLACK_MS covers.
 */
static void interrupted_sleep_remaining_section(void) {
  struct sigaction action;
  memset(&action, 0, sizeof(action));
  action.sa_handler = on_usr1;
  sigaction(SIGUSR1, &action, NULL);
  sleeper_thread = pthread_self();
  pthread_t thread;
  if (pthread_create(&thread, NULL, sleep_interrupter, NULL) != 0) {
    printf("pthread_create failed\n");
    exit(1);
  }
  struct timespec request = duration(SLEEP_MS);
  struct timespec left = {0, 0};
  __atomic_store_n(&sleep_begun_ns, now_ns(), __ATOMIC_SEQ_CST);
  int r = nanosleep(&request, &left);
  int error = errno;
  pthread_join(thread, NULL);
  const long long bound = (SLEEP_MS - SLEEP_BUSY_MS + SLEEP_SLACK_MS) * 1000000LL;
  long long left_ns = timespec_ns(left);
  printf("interrupted nanosleep: %s, handler ran: %s, left above 0: %s, at most %lld ms: %s\n",
         r == 0 ? "0" : error == EINTR ? "EINTR" : strerror(error), usr1_handled ? "yes" : "NO",
         left_ns > 0 ? "yes" : "NO", bound / 1000000LL, left_ns <= bound ? "yes" : "NO");
}

/*
 * The signal sections. The outside_ ones wait for a signal that a test sends
 * from outside the run (`record_refuses_an_outside_signal_during_a_host_clock_wait`
 * in hermit-cli/tests/cli.rs); `about to sleep`, flushed, marks that the sleep
 * is next. guest_usr1_sleep is their control: a guest process sends the
 * signal, which a recording must deliver as Linux does.
 */
#define OUTSIDE_SLEEP_MS 20000
#define OUTSIDE_RT_SLEEP_MS 3000
#define GUEST_SLEEP_MS 10000
#define GUEST_SENDER_PAUSE_MS 100

static volatile sig_atomic_t wait_signal_handled = 0;

static void on_wait_signal(int signal) {
  (void)signal;
  wait_signal_handled = 1;
}

static void catch_wait_signal(int signal) {
  wait_signal_handled = 0;
  struct sigaction action;
  memset(&action, 0, sizeof(action));
  action.sa_handler = on_wait_signal;
  sigaction(signal, &action, NULL);
}

static void announce_sleep(void) {
  printf("about to sleep\n");
  fflush(stdout);
}

/* A nanosleep of `ms`, then how it ended and whether the handler ran. */
static void sleep_and_report(long ms) {
  struct timespec request = duration(ms);
  int r = nanosleep(&request, NULL);
  int error = errno;
  printf("sleep rc=%d errno=%s handler_ran=%d\n", r,
         r == 0 ? "none" : error == EINTR ? "EINTR" : strerror(error), (int)wait_signal_handled);
}

static void outside_usr1_sleep_section(void) {
  catch_wait_signal(SIGUSR1);
  announce_sleep();
  sleep_and_report(OUTSIDE_SLEEP_MS);
}

static void outside_usr1_blocked_sleep_section(void) {
  catch_wait_signal(SIGUSR1);
  sigset_t usr1;
  sigemptyset(&usr1);
  sigaddset(&usr1, SIGUSR1);
  sigprocmask(SIG_BLOCK, &usr1, NULL);
  announce_sleep();
  sleep_and_report(OUTSIDE_SLEEP_MS);
  sigset_t pending;
  sigemptyset(&pending);
  sigpending(&pending);
  printf("sigpending usr1=%d\n", sigismember(&pending, SIGUSR1) == 1);
}

static void outside_rt_sleep_section(void) {
  catch_wait_signal(SIGRTMIN + 2);
  announce_sleep();
  sleep_and_report(OUTSIDE_RT_SLEEP_MS);
}

static void guest_usr1_sleep_section(void) {
  catch_wait_signal(SIGUSR1);
  pid_t child = fork();
  if (child < 0) {
    printf("fork failed\n");
    exit(1);
  }
  if (child == 0) {
    struct timespec pause_for = duration(GUEST_SENDER_PAUSE_MS);
    nanosleep(&pause_for, NULL);
    _exit(kill(getppid(), SIGUSR1) == 0 ? 0 : 1);
  }
  struct timespec request = duration(GUEST_SLEEP_MS);
  struct timespec left = {0, 0};
  int r = nanosleep(&request, &left);
  int error = errno;
  printf("sleep rc=%d errno=%s handler_ran=%d\n", r,
         r == 0 ? "none" : error == EINTR ? "EINTR" : strerror(error), (int)wait_signal_handled);
  /*
   * More than half the request left: the signal ended the sleep near the
   * child's send, as on Linux, not at or near the deadline.
   */
  printf("left more than half: %s\n",
         timespec_ns(left) > (long long)GUEST_SLEEP_MS * 1000000LL / 2 ? "yes" : "NO");
  waitpid(child, NULL, 0);
}

#if defined(__x86_64__)
#include <ucontext.h>

/*
 * Whole microseconds from `origin_ns` to `t_ns`, rounded down, so that the
 * order of any two reads survives the rounding, negative values included.
 */
static long long micros_floor(long long origin_ns, long long t_ns) {
  long long d = t_ns - origin_ns;
  long long q = d / 1000;
  return d % 1000 < 0 ? q - 1 : q;
}

/* A nonnegative duration in whole microseconds, rounded up. */
static long long micros_ceil(long long ns) {
  return (ns + 999) / 1000;
}

/*
 * Where a caught signal landed (see the comment at the top): the first time
 * the SA_SIGINFO handler runs it saves the interrupted context's instruction
 * pointer and result register and its own CLOCK_MONOTONIC read. Lock-free
 * atomic stores are what a handler may make.
 */
static long long landing_handled = 0;
static long long landing_rip = 0;
static long long landing_rax = 0;
static long long landing_ns = 0;

static void on_landing_signal(int signal, siginfo_t* info, void* context) {
  (void)signal;
  (void)info;
  int saved_errno = errno;
  if (__atomic_load_n(&landing_handled, __ATOMIC_SEQ_CST) == 0) {
    ucontext_t* interrupted = context;
    __atomic_store_n(&landing_rip, (long long)interrupted->uc_mcontext.gregs[REG_RIP],
                     __ATOMIC_SEQ_CST);
    __atomic_store_n(&landing_rax, (long long)interrupted->uc_mcontext.gregs[REG_RAX],
                     __ATOMIC_SEQ_CST);
    __atomic_store_n(&landing_ns, now_ns(), __ATOMIC_SEQ_CST);
  }
  __atomic_fetch_add(&landing_handled, 1, __ATOMIC_SEQ_CST);
  errno = saved_errno;
}

static void catch_landing_signal(int signal) {
  __atomic_store_n(&landing_handled, 0, __ATOMIC_SEQ_CST);
  struct sigaction action;
  memset(&action, 0, sizeof(action));
  action.sa_sigaction = on_landing_signal;
  action.sa_flags = SA_SIGINFO;
  sigemptyset(&action.sa_mask);
  sigaction(signal, &action, NULL);
}

extern char after_sleep_syscall[];

/*
 * A sleep as a raw system call, with the global label after_sleep_syscall
 * on the instruction right after it. Returns the kernel's result: 0, or a
 * negated errno. Never inlined, so that the label is defined once, and one
 * function for both calls, so that nanosleep and clock_nanosleep share it.
 */
static __attribute__((noinline)) long raw_sleep(long sysno, long a1, long a2, long a3,
                                                long a4) {
  long ret;
  register long rdi __asm__("rdi") = a1;
  register long rsi __asm__("rsi") = a2;
  register long rdx __asm__("rdx") = a3;
  register long r10 __asm__("r10") = a4;
  __asm__ volatile("syscall\n\t.globl after_sleep_syscall\nafter_sleep_syscall:\n\t"
                   : "=a"(ret)
                   : "0"(sysno), "r"(rdi), "r"(rsi), "r"(rdx), "r"(r10)
                   : "rcx", "r11", "memory");
  return ret;
}

static long raw_nanosleep(const struct timespec* request, struct timespec* left) {
  return raw_sleep(SYS_nanosleep, (long)request, (long)left, 0, 0);
}

static long raw_clock_nanosleep_absolute(const struct timespec* request,
                                         struct timespec* left) {
  return raw_sleep(SYS_clock_nanosleep, CLOCK_MONOTONIC, TIMER_ABSTIME, (long)request,
                   (long)left);
}

/* Where the caught signal landed relative to the raw nanosleep that returned `raw`. */
static const char* sleep_landing(long raw) {
  if (__atomic_load_n(&landing_handled, __ATOMIC_SEQ_CST) == 0) {
    return "not-run";
  }
  if (__atomic_load_n(&landing_rip, __ATOMIC_SEQ_CST) != (long long)(uintptr_t)after_sleep_syscall) {
    return "elsewhere";
  }
  long long rax = __atomic_load_n(&landing_rax, __ATOMIC_SEQ_CST);
  if (rax == -EINTR) {
    return "interrupted-sleep";
  }
  return rax == (long long)raw ? "completed-sleep-exit" : "unexpected-result-register";
}

/* The handler's read in whole microseconds after `origin_ns`, or -1 if it never ran. */
static long long landing_micros(long long origin_ns) {
  if (__atomic_load_n(&landing_handled, __ATOMIC_SEQ_CST) == 0) {
    return -1;
  }
  return micros_floor(origin_ns, __atomic_load_n(&landing_ns, __ATOMIC_SEQ_CST));
}

/*
 * guest_usr1_sleep with a sender that computes instead of sleeping
 * (`record_ends_a_host_clock_sleep_at_a_computing_siblings_signal` in
 * hermit-cli/tests/cli.rs). The sibling thread runs BUSY_SENDER_ITERATIONS
 * iterations of pure arithmetic, each retiring one conditional branch (the
 * loop's own), with no system call, then sends the sleeping main thread
 * SIGUSR1 with pthread_kill. Main prints a busy-sender line (see the comment
 * at the top), and the test requires on every leg that the signal
 * interrupted the sleep; a line from which that case cannot be read is
 * reported as the scenario not reached, and only an outcome Linux cannot
 * give as a Linux violation.
 *
 * Why these sizes. Hermit's virtual clock advances 10 ns per retired
 * conditional branch, so the loop's 6e8 branches move it about 6 s: it
 * passes the sleep's 5 s virtual twin when the send comes, whatever the
 * host's speed, because the count of branches alone decides it. On the host
 * clock a recording runs the loop more slowly than Linux (a precise
 * preemption ends each timeslice while the sleeper waits): at about 4.9 ns
 * per iteration, the rate recordings of longer loops showed, about 2.9 s,
 * well inside the 5 s host-clock sleep. That keeps the margin, sleep over
 * host loop time, of about 1.7 that longer loops and sleeps had.
 *
 * Why they fit the per-test CPU base (22 CPU-s): the loop is the test's only
 * long computation, and the test runs it three times, natively, in the
 * recording and in its replay, each in time proportional to
 * BUSY_SENDER_ITERATIONS; the sleep itself computes nothing. The recording
 * and its replay may run again inside the same test when a timeslice
 * landing overshoots and the shared retry repeats them, so the count is
 * chosen to leave room for one such retry inside the base, while the
 * margins above stay as they were.
 *
 * The sibling starts computing only once main has stored busy_sender_ready
 * just after N, its read before the sleep.
 *
 * busy_sender_pre_entry and busy_sender_post_return print the same line for
 * a send before the sleep and after it. They check the classification: the
 * test requires each to read as delivered outside the sleep. The null-rem
 * and absolute variants ask the same computing sibling of a sleep whose
 * answer no remainder can rescue, and expiry_first sends only once the
 * known absolute deadline is past, so a fix that turned expiry into EINTR
 * would show there.
 */
#define BUSY_SENDER_ITERATIONS 600000000LL
#define BUSY_SENDER_SLEEP_MS 5000
#define BUSY_PRE_ENTRY_SLEEP_MS 1000
#define BUSY_PRE_ENTRY_SETTLE_MS 10
#define BUSY_POST_RETURN_SLEEP_MS 100
#define BUSY_EXPIRY_SLEEP_MS 500
#define BUSY_EXPIRY_SEND_MS 700
/* The absolute sections' rem sentinel; ABSOLUTE_REM_SENTINEL_US in cli.rs. */
#define BUSY_ABSOLUTE_REM_SEC 7
#define BUSY_ABSOLUTE_REM_NSEC 123456789

enum busy_sender_case {
  BUSY_SENDER_DURING,
  BUSY_SENDER_PRE_ENTRY,
  BUSY_SENDER_POST_RETURN,
  BUSY_SENDER_EXPIRY_FIRST,
};

enum busy_sleep_kind {
  BUSY_RELATIVE_REM,
  BUSY_NULL_REM,
  BUSY_ABSOLUTE,
};

static enum busy_sender_case busy_sender_case;
static pthread_t busy_sender_target;
static int busy_sender_ready = 0;
static int busy_sender_returned = 0;
static int busy_sender_sent = 0;
static long long busy_sender_sent_before_ns = 0;
static long long busy_sender_sent_after_ns = 0;
static volatile uint64_t busy_sender_sink = 1;
static long long busy_sender_origin_ns = 0;

static void* busy_sender(void* arg) {
  (void)arg;
  while (!__atomic_load_n(&busy_sender_ready, __ATOMIC_SEQ_CST)) {
    sched_yield();
  }
  if (busy_sender_case == BUSY_SENDER_DURING) {
    uint64_t x = busy_sender_sink;
    for (long long i = 0; i < BUSY_SENDER_ITERATIONS; i++) {
      x += (uint64_t)i * 2654435761ULL;
    }
    busy_sender_sink = x;
  } else if (busy_sender_case == BUSY_SENDER_POST_RETURN) {
    while (!__atomic_load_n(&busy_sender_returned, __ATOMIC_SEQ_CST)) {
    }
  } else if (busy_sender_case == BUSY_SENDER_EXPIRY_FIRST) {
    busy_until(busy_sender_origin_ns, BUSY_EXPIRY_SEND_MS);
  }
  long long before = now_ns();
  pthread_kill(busy_sender_target, SIGUSR1);
  long long after = now_ns();
  __atomic_store_n(&busy_sender_sent_before_ns, before, __ATOMIC_SEQ_CST);
  __atomic_store_n(&busy_sender_sent_after_ns, after, __ATOMIC_SEQ_CST);
  __atomic_store_n(&busy_sender_sent, 1, __ATOMIC_SEQ_CST);
  return NULL;
}

static void wait_for_busy_send(void) {
  while (!__atomic_load_n(&busy_sender_sent, __ATOMIC_SEQ_CST)) {
  }
}

static void run_busy_sender_case(enum busy_sender_case which, long sleep_ms,
                                 enum busy_sleep_kind kind) {
  catch_landing_signal(SIGUSR1);
  busy_sender_case = which;
  busy_sender_target = pthread_self();
  __atomic_store_n(&busy_sender_ready, 0, __ATOMIC_SEQ_CST);
  __atomic_store_n(&busy_sender_returned, 0, __ATOMIC_SEQ_CST);
  __atomic_store_n(&busy_sender_sent, 0, __ATOMIC_SEQ_CST);
  pthread_t sender;
  if (pthread_create(&sender, NULL, busy_sender, NULL) != 0) {
    printf("pthread_create failed\n");
    exit(1);
  }
  struct timespec request = duration(sleep_ms);
  struct timespec left = kind == BUSY_ABSOLUTE
      ? (struct timespec){BUSY_ABSOLUTE_REM_SEC, BUSY_ABSOLUTE_REM_NSEC}
      : (struct timespec){0, 0};
  long long n = now_ns();
  busy_sender_origin_ns = n;
  if (kind == BUSY_ABSOLUTE) {
    long long deadline = n + sleep_ms * 1000000LL;
    request.tv_sec = deadline / 1000000000LL;
    request.tv_nsec = deadline % 1000000000LL;
  }
  __atomic_store_n(&busy_sender_ready, 1, __ATOMIC_SEQ_CST);
  if (which == BUSY_SENDER_PRE_ENTRY) {
    wait_for_busy_send();
    long long seen = now_ns();
    while (now_ns() - seen < BUSY_PRE_ENTRY_SETTLE_MS * 1000000LL) {
    }
  }
  long raw = kind == BUSY_ABSOLUTE ? raw_clock_nanosleep_absolute(&request, &left)
             : kind == BUSY_NULL_REM ? raw_nanosleep(&request, NULL)
                                     : raw_nanosleep(&request, &left);
  long long t = now_ns();
  if (which == BUSY_SENDER_POST_RETURN) {
    __atomic_store_n(&busy_sender_returned, 1, __ATOMIC_SEQ_CST);
    wait_for_busy_send();
  }
  pthread_join(sender, NULL);
  /* Deliver a signal already sent and still pending before reading where it landed. */
  getppid();
  printf("busy-sender ret=%d errno=%ld left_us=%lld where=%s sleep_us=%lld sent_before_us=%lld "
         "sent_after_us=%lld return_us=%lld handler_us=%lld\n",
         raw < 0 ? -1 : (int)raw, raw < 0 ? -raw : 0L,
         kind == BUSY_NULL_REM ? -1 : micros_ceil(timespec_ns(left)),
         sleep_landing(raw), sleep_ms * 1000LL,
         micros_floor(n, __atomic_load_n(&busy_sender_sent_before_ns, __ATOMIC_SEQ_CST)),
         micros_floor(n, __atomic_load_n(&busy_sender_sent_after_ns, __ATOMIC_SEQ_CST)),
         micros_floor(n, t), landing_micros(n));
}

static void busy_sender_usr1_sleep_section(void) {
  run_busy_sender_case(BUSY_SENDER_DURING, BUSY_SENDER_SLEEP_MS, BUSY_RELATIVE_REM);
}

static void busy_sender_null_rem_section(void) {
  run_busy_sender_case(BUSY_SENDER_DURING, BUSY_SENDER_SLEEP_MS, BUSY_NULL_REM);
}

static void busy_sender_absolute_section(void) {
  run_busy_sender_case(BUSY_SENDER_DURING, BUSY_SENDER_SLEEP_MS, BUSY_ABSOLUTE);
}

static void busy_sender_expiry_first_section(void) {
  run_busy_sender_case(BUSY_SENDER_EXPIRY_FIRST, BUSY_EXPIRY_SLEEP_MS, BUSY_ABSOLUTE);
}

static void busy_sender_pre_entry_section(void) {
  run_busy_sender_case(BUSY_SENDER_PRE_ENTRY, BUSY_PRE_ENTRY_SLEEP_MS, BUSY_RELATIVE_REM);
}

static void busy_sender_post_return_section(void) {
  run_busy_sender_case(BUSY_SENDER_POST_RETURN, BUSY_POST_RETURN_SLEEP_MS, BUSY_RELATIVE_REM);
}
#else
/* The sections that read the x86_64 register context refuse by name elsewhere. */
static void unsupported_architecture(const char* section) {
  fprintf(stderr, "unsupported architecture: %s\n", section);
  exit(2);
}

static void busy_sender_usr1_sleep_section(void) {
  unsupported_architecture("busy_sender_usr1_sleep");
}

static void busy_sender_pre_entry_section(void) {
  unsupported_architecture("busy_sender_pre_entry");
}

static void busy_sender_post_return_section(void) {
  unsupported_architecture("busy_sender_post_return");
}

static void busy_sender_null_rem_section(void) {
  unsupported_architecture("busy_sender_null_rem");
}

static void busy_sender_absolute_section(void) {
  unsupported_architecture("busy_sender_absolute");
}

static void busy_sender_expiry_first_section(void) {
  unsupported_architecture("busy_sender_expiry_first");
}
#endif

/*
 * A signal the thread raised itself before a timed wait, and still blocks: a
 * recording must not take it for one that arrived from outside the run during
 * the wait (`record_completes_a_host_clock_sleep_with_its_own_sigpipe_pending`
 * in hermit-cli/tests/cli.rs).
 */
#define SIGPIPE_SLEEP_MS 200

static void blocked_sigpipe_then_sleep_section(void) {
  sigset_t pipe_signal;
  sigemptyset(&pipe_signal);
  sigaddset(&pipe_signal, SIGPIPE);
  sigprocmask(SIG_BLOCK, &pipe_signal, NULL);
  int ends[2];
  if (pipe(ends) != 0) {
    perror("pipe");
    exit(1);
  }
  close(ends[0]);
  char byte = 'x';
  ssize_t written = write(ends[1], &byte, 1);
  int error = errno;
  sigset_t pending;
  sigemptyset(&pending);
  sigpending(&pending);
  close(ends[1]);
  struct timespec request = duration(SIGPIPE_SLEEP_MS);
  int r = nanosleep(&request, NULL);
  printf("write=%s sigpipe_pending=%d sleep rc=%d\n",
         written >= 0 ? "ok" : error == EPIPE ? "EPIPE" : strerror(error),
         sigismember(&pending, SIGPIPE) == 1, r);
}

/*
 * A signal of the guest's own POSIX timer: a send the run makes, which a
 * recording must deliver into a timed wait as Linux does
 * (`record_delivers_the_guests_own_posix_timer_into_a_host_clock_sleep` in
 * hermit-cli/tests/cli.rs).
 */
#define OWN_TIMER_MS 100

static void own_timer_into_sleep_section(void) {
  catch_wait_signal(SIGUSR2);
  struct sigevent event;
  memset(&event, 0, sizeof(event));
  event.sigev_notify = SIGEV_SIGNAL;
  event.sigev_signo = SIGUSR2;
  timer_t timer;
  if (timer_create(CLOCK_MONOTONIC, &event, &timer) != 0) {
    perror("timer_create");
    exit(1);
  }
  struct itimerspec once;
  memset(&once, 0, sizeof(once));
  once.it_value = duration(OWN_TIMER_MS);
  if (timer_settime(timer, 0, &once, NULL) != 0) {
    perror("timer_settime");
    exit(1);
  }
  struct timespec request = duration(GUEST_SLEEP_MS);
  struct timespec left = {0, 0};
  int r = nanosleep(&request, &left);
  int error = errno;
  printf("sleep rc=%d errno=%s handler_ran=%d\n", r,
         r == 0 ? "none" : error == EINTR ? "EINTR" : strerror(error), (int)wait_signal_handled);
  printf("left more than half: %s\n",
         timespec_ns(left) > (long long)GUEST_SLEEP_MS * 1000000LL / 2 ? "yes" : "NO");
  timer_delete(timer);
}

/* About 20 s of spinning on an unloaded host: far longer than a signal takes. */
#define SPIN_CAP 30000000000LL

/* Spins in user code until a handler ran or SPIN_CAP, then reports. */
static void spin_and_report(void) {
  volatile long long spun = 0;
  while (!wait_signal_handled && spun < SPIN_CAP) {
    spun++;
  }
  printf("spin done handler_ran=%d\n", (int)wait_signal_handled);
}

static void outside_usr1_spin_section(void) {
  catch_wait_signal(SIGUSR1);
  fprintf(stderr, "about to spin\n");
  spin_and_report();
}

static void guest_usr1_spin_section(void) {
  catch_wait_signal(SIGUSR1);
  pid_t parent = getpid();
  pid_t child = fork();
  if (child < 0) {
    printf("fork failed\n");
    exit(1);
  }
  if (child == 0) {
    struct timespec pause_for = duration(GUEST_SENDER_PAUSE_MS);
    nanosleep(&pause_for, NULL);
    _exit(syscall(SYS_tgkill, parent, parent, SIGUSR1) == 0 ? 0 : 1);
  }
  spin_and_report();
  waitpid(child, NULL, 0);
}

/*
 * An alarm into a short sleep after the process blocked while host time
 * passed (`record_ends_a_host_clock_sleep_at_its_alarm_after_host_blocking_work`
 * in hermit-cli/tests/cli.rs). A0 is read just before alarm(ALARM_AFTER_BLOCKING_S)
 * arms ITIMER_REAL; the process then blocks in waitpid while a child runs
 * busy_until for HOST_BLOCKING_MS of CLOCK_MONOTONIC from a read taken just
 * after the arming, and exits; then it reads N and makes a raw nanosleep of
 * SHORT_SLEEP_MS, and reads T when it returns. If the handler has not run
 * by then, the section waits for it with sigsuspend, with no timeout: Linux
 * delivers the alarm eventually, so a lost one hangs the guest and the
 * test's own timeout ends it. Then it prints an alarm-sleep line (see the
 * comment at the top). On an unloaded host the alarm fires about 500 ms into
 * the sleep and interrupts it, which the test requires on every leg; but
 * Linux sends an alarm late without bound, and a late alarm lands outside
 * the sleep or at its completed exit, so the test reports such a line as
 * the scenario not reached, never as a Linux violation. Only an alarm
 * before its deadline is one.
 *
 * Across the wait the host clock moves HOST_BLOCKING_MS, while Hermit's
 * virtual clock moves only by the child's retired branches, about a tenth of
 * that (burn: one branch per 64 divisions), so virtual time lags the host's.
 * Under `hermit record` the alarm's virtual deadline is 2 s past its arming's
 * virtual time, and the sleep's is 1.6 s past the sleep's own, which is only
 * the lag, about 0.15 s, past the arming's: on the virtual clock the sleep is
 * due first, for any lag under 0.4 s, while on the host clock the alarm comes
 * 1.1 s before the sleep's end. Only the host clock orders the two, as it
 * does for Linux.
 */
#if defined(__x86_64__)
#define ALARM_AFTER_BLOCKING_S 2
#define HOST_BLOCKING_MS 1500
#define SHORT_SLEEP_MS 1600

static void alarm_after_host_blocking_into_sleep_section(void) {
  catch_landing_signal(SIGALRM);
  long long alarm_armed = now_ns();
  alarm(ALARM_AFTER_BLOCKING_S);
  long long armed = now_ns();
  pid_t child = fork();
  if (child < 0) {
    printf("fork failed\n");
    exit(1);
  }
  if (child == 0) {
    busy_until(armed, HOST_BLOCKING_MS);
    _exit(0);
  }
  while (waitpid(child, NULL, 0) < 0 && errno == EINTR) {
  }
  struct timespec request = duration(SHORT_SLEEP_MS);
  struct timespec left = {0, 0};
  long long n = now_ns();
  long raw = raw_nanosleep(&request, &left);
  long long t = now_ns();
  /* Wait for the alarm with SIGALRM blocked between the check and the wait. */
  sigset_t alarm_signal, previous;
  sigemptyset(&alarm_signal);
  sigaddset(&alarm_signal, SIGALRM);
  sigprocmask(SIG_BLOCK, &alarm_signal, &previous);
  sigset_t waiting = previous;
  sigdelset(&waiting, SIGALRM);
  while (__atomic_load_n(&landing_handled, __ATOMIC_SEQ_CST) == 0) {
    sigsuspend(&waiting);
  }
  sigprocmask(SIG_SETMASK, &previous, NULL);
  printf("alarm-sleep ret=%d errno=%ld left_us=%lld where=%s sleep_us=%lld alarm_armed_us=%lld "
         "return_us=%lld handler_us=%lld\n",
         raw < 0 ? -1 : (int)raw, raw < 0 ? -raw : 0L, micros_ceil(timespec_ns(left)),
         sleep_landing(raw), SHORT_SLEEP_MS * 1000LL, micros_floor(n, alarm_armed),
         micros_floor(n, t), landing_micros(n));
}
#else
static void alarm_after_host_blocking_into_sleep_section(void) {
  unsupported_architecture("alarm_after_host_blocking_into_sleep");
}
#endif

/*
 * A FIFO's blocking open beside another process's sleep
 * (`record_completes_a_fifo_open_beside_a_host_clock_sleep` in
 * hermit-cli/tests/cli.rs): the parent's O_RDONLY open waits until the child,
 * after its FIFO_WRITER_SLEEP_MS nanosleep, opens the other end. Only the
 * sleeper can complete the open, so a scheduler that let the open wait while
 * it held the turn would never end the sleep. The FIFO lives in the directory
 * the test passes, and is removed before it is made and after it is used.
 */
#define FIFO_WRITER_SLEEP_MS 1000

static void fifo_open_beside_host_sleep_section(const char* dir) {
  char path[4096];
  if (snprintf(path, sizeof(path), "%s/fifo", dir) >= (int)sizeof(path)) {
    fprintf(stderr, "FIFO directory too long: %s\n", dir);
    exit(1);
  }
  unlink(path);
  if (mkfifo(path, 0600) != 0) {
    perror("mkfifo");
    exit(1);
  }
  pid_t child = fork();
  if (child < 0) {
    printf("fork failed\n");
    exit(1);
  }
  if (child == 0) {
    struct timespec pause_for = duration(FIFO_WRITER_SLEEP_MS);
    nanosleep(&pause_for, NULL);
    int writer = open(path, O_WRONLY);
    if (writer < 0) {
      _exit(3);
    }
    _exit(write(writer, "x", 1) == 1 ? 0 : 4);
  }
  int reader = open(path, O_RDONLY);
  if (reader < 0) {
    perror("open");
    exit(1);
  }
  char byte = '?';
  ssize_t n = read(reader, &byte, 1);
  int status = 0;
  waitpid(child, &status, 0);
  close(reader);
  unlink(path);
  printf("fifo read=%zd byte=%c child_status=%d\n", n, byte,
         WIFEXITED(status) ? WEXITSTATUS(status) : -1);
}

int main(int argc, char** argv) {
  setvbuf(stdout, NULL, _IONBF, 0);
  for (int i = 1; i < argc; i++) {
    const char* section = argv[i];
    if (strcmp(section, "sleep") == 0) {
      sleep_section();
    } else if (strcmp(section, "clock_nanosleep") == 0) {
      clock_nanosleep_section();
    } else if (strcmp(section, "futex_relative") == 0) {
      futex_relative_section();
    } else if (strcmp(section, "futex_absolute") == 0) {
      futex_absolute_section();
    } else if (strcmp(section, "futex_woken") == 0) {
      futex_woken_section();
    } else if (strcmp(section, "cond_timedwait") == 0) {
      cond_timedwait_section();
    } else if (strcmp(section, "virtual_clocks") == 0) {
      virtual_clocks_section();
    } else if (strcmp(section, "sigkill_sleeper") == 0) {
      sigkill_sleeper_section();
    } else if (strcmp(section, "child_exit") == 0) {
      child_exit_section();
    } else if (strcmp(section, "timer_remaining") == 0) {
      timer_remaining_section();
    } else if (strcmp(section, "sigev_none_remaining") == 0) {
      sigev_none_remaining_section();
    } else if (strcmp(section, "interrupted_sleep_remaining") == 0) {
      interrupted_sleep_remaining_section();
    } else if (strcmp(section, "outside_usr1_sleep") == 0) {
      outside_usr1_sleep_section();
    } else if (strcmp(section, "outside_usr1_blocked_sleep") == 0) {
      outside_usr1_blocked_sleep_section();
    } else if (strcmp(section, "outside_rt_sleep") == 0) {
      outside_rt_sleep_section();
    } else if (strcmp(section, "guest_usr1_sleep") == 0) {
      guest_usr1_sleep_section();
    } else if (strcmp(section, "busy_sender_usr1_sleep") == 0) {
      busy_sender_usr1_sleep_section();
    } else if (strcmp(section, "busy_sender_pre_entry") == 0) {
      busy_sender_pre_entry_section();
    } else if (strcmp(section, "busy_sender_post_return") == 0) {
      busy_sender_post_return_section();
    } else if (strcmp(section, "busy_sender_null_rem") == 0) {
      busy_sender_null_rem_section();
    } else if (strcmp(section, "busy_sender_absolute") == 0) {
      busy_sender_absolute_section();
    } else if (strcmp(section, "busy_sender_expiry_first") == 0) {
      busy_sender_expiry_first_section();
    } else if (strcmp(section, "blocked_sigpipe_then_sleep") == 0) {
      blocked_sigpipe_then_sleep_section();
    } else if (strcmp(section, "own_timer_into_sleep") == 0) {
      own_timer_into_sleep_section();
    } else if (strcmp(section, "outside_usr1_spin") == 0) {
      outside_usr1_spin_section();
    } else if (strcmp(section, "guest_usr1_spin") == 0) {
      guest_usr1_spin_section();
    } else if (strcmp(section, "alarm_after_host_blocking_into_sleep") == 0) {
      alarm_after_host_blocking_into_sleep_section();
    } else if (strcmp(section, "fifo_open_beside_host_sleep") == 0) {
      if (i + 1 >= argc) {
        fprintf(stderr, "section %s needs a directory\n", section);
        return 2;
      }
      fifo_open_beside_host_sleep_section(argv[++i]);
    } else {
      fprintf(stderr, "unknown section %s\n", section);
      return 2;
    }
  }
  return 0;
}
