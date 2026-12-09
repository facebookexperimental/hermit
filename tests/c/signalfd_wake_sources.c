/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Signals that wake a blocking signalfd read other than a kill from another
 * guest thread or a child's exit, the wake sources a read that waits in
 * Detcore's turns must handle (milestone seat A, item D1, on d59c9ef0).
 *
 * Usage: signalfd_wake_sources MODE. Each mode prints one line.
 *
 *   cldstop     SIGCHLD is blocked and read from a blocking signalfd. A child
 *               leads its own process group, stops itself with SIGTSTP, is
 *               continued with SIGCONT, and exits 7 after main tells it to;
 *               main prints each read's ssi_code/ssi_status: CLD_STOPPED by
 *               SIGTSTP, CLD_CONTINUED by SIGCONT, CLD_EXITED with 7. (Not
 *               SIGSTOP: Reverie's ptrace backend takes a SIGSTOP for its own
 *               suspension and never delivers it to a guest.)
 *   sigio-int   SIGIO is blocked and read from a blocking signalfd; the read
 *               end of a pipe has O_ASYNC and main as its owner, and a thread
 *               writes one byte 100 ms later: the read returns SIGIO.
 *   sigio-ext   Main sets itself as fd 0's owner, then O_ASYNC on it, and
 *               prints both results without waiting. Run with fd 0 a pipe
 *               whose writer is outside the guest, Linux arms SIGIO for data
 *               that arrives when the outside decides.
 *   sigio-ext-wait  The same arming, with a SIGIO handler that prints
 *               "sigio-ext-wait: SIGIO" and exits 0; main prints
 *               "sigio-ext-wait: armed" and makes up to two million getppid
 *               calls, so a pending signal is taken at the next one. Whoever
 *               runs it writes to fd 0 after the "armed" line. With no SIGIO,
 *               main prints "sigio-ext-wait: no SIGIO" and exits 1.
 *   tty-async   O_ASYNC alone on fd 0, with the same handler printing
 *               "tty-async: SIGIO". Run with fd 0 a terminal: Linux's
 *               terminal makes the owner itself (its foreground process group,
 *               or the caller), so its input sends SIGIO with no F_SETOWN.
 *               Main prints "tty-async: armed" and waits as sigio-ext-wait
 *               does; a failed F_SETFL prints "tty-async: setfl failed: E".
 *   sigio-rt-fallback  As sigio-ext-wait, with F_SETSIG choosing realtime
 *               signal 40. Run under a soft RLIMIT_SIGPENDING of 0
 *               (ulimit -S -i 0), the kernel cannot queue it and sends a
 *               plain SIGIO instead (send_sigio_to_task's fallback). The
 *               guest cannot lower the limit itself under Hermit, which
 *               keeps resource limits virtual. Handlers print
 *               "sigio-rt-fallback: SIGIO" or "sigio-rt-fallback: signal 40"
 *               and exit 0; whoever runs it writes to fd 0 after the "armed"
 *               line. With neither, main prints "sigio-rt-fallback: no
 *               signal" and exits 1.
 *   sigio-int-beside  As sigio-int, after a child has set itself as fd 0's
 *               owner and turned O_ASYNC on; the child then waits for main to
 *               finish. Run with fd 0 a pipe whose writer is outside the guest
 *               and stays open, never writing: armed, it can send SIGIO to the
 *               child alone. Main prints its read and the child's exit:
 *               "sigio-int-beside: signal 29 code 128, child exit 0".
 *   ip-setown   Main sets itself as the owner of a new TCP socket, then
 *               O_ASYNC on it, and prints both results: no data ever arrives,
 *               so no signal does.
 *   xcpu        SIGXCPU is blocked and taken from a blocking signalfd read.
 *               Run under a soft RLIMIT_CPU (ulimit -S -t N), main spins
 *               until the kernel has queued the SIGXCPU it sends when the
 *               process's CPU time reaches the limit, then reads it:
 *               "xcpu: signal 24 code 128" (SI_KERNEL). A spin that runs out
 *               (a minute or two of CPU) queues SIGXCPU itself, which reads
 *               with code 0 (SI_USER).
 *   xcpu-deliver  The same spin with SIGXCPU's default action: the kernel's
 *               SIGXCPU kills the process at a soft limit, and its SIGKILL
 *               at a hard one (ulimit -t N sets both, and the hard one
 *               wins). A spin that runs out prints "xcpu-deliver: no
 *               SIGXCPU" and exits 1.
 *   syscalls    Two million getppid calls, then "syscalls: done": under a
 *               tracer, the calls cost the tracer far more CPU than this
 *               process.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int signalfd_for(int signal) {
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, signal);
  sigprocmask(SIG_BLOCK, &set, NULL);
  return signalfd(-1, &set, 0);
}

static struct signalfd_siginfo take(int fd) {
  struct signalfd_siginfo info;
  memset(&info, 0, sizeof(info));
  if (read(fd, &info, sizeof(info)) != sizeof(info)) {
    info.ssi_signo = 0;
  }
  return info;
}

static int pipe_ends[2];

static void *late_writer(void *unused) {
  (void)unused;
  struct timespec wait = {0, 100000000};
  nanosleep(&wait, NULL);
  if (write(pipe_ends[1], "x", 1) != 1) {
    perror("write");
  }
  return NULL;
}

/* Spins without system calls, but for a look at the pending set every
 * 2^27 iterations, until SIGXCPU is pending or about 2^36 iterations have
 * gone by. Returns whether it was pending. */
static int spin_until_sigxcpu_pending(void) {
  for (unsigned long round = 0; round < 512; round++) {
    for (volatile unsigned long i = 0; i < (1UL << 27); i++) {
    }
    sigset_t pending;
    if (sigpending(&pending) == 0 && sigismember(&pending, SIGXCPU)) {
      return 1;
    }
  }
  return 0;
}

static void on_sigio(int signal) {
  (void)signal;
  static const char line[] = "sigio-ext-wait: SIGIO\n";
  if (write(1, line, sizeof(line) - 1) < 0) {
    _exit(2);
  }
  _exit(0);
}

static void on_fallback_signal(int signal) {
  static const char sigio[] = "sigio-rt-fallback: SIGIO\n";
  static const char rt[] = "sigio-rt-fallback: signal 40\n";
  int failed = signal == SIGIO ? write(1, sigio, sizeof(sigio) - 1) < 0
                               : write(1, rt, sizeof(rt) - 1) < 0;
  _exit(failed ? 2 : 0);
}

static void on_tty_sigio(int signal) {
  (void)signal;
  static const char line[] = "tty-async: SIGIO\n";
  if (write(1, line, sizeof(line) - 1) < 0) {
    _exit(2);
  }
  _exit(0);
}

static const char *result(int rc, int error) {
  static char text[64];
  if (rc == -1) {
    snprintf(text, sizeof(text), "-1 %s", strerrorname_np(error));
  } else {
    snprintf(text, sizeof(text), "%d", rc);
  }
  return text;
}

int main(int argc, char **argv) {
  const char *mode = argc > 1 ? argv[1] : "";
  if (!strcmp(mode, "cldstop")) {
    int fd = signalfd_for(SIGCHLD);
    int go[2];
    if (pipe(go) != 0) {
      return 2;
    }
    pid_t child = fork();
    if (child == 0) {
      char byte;
      setpgid(0, 0);
      raise(SIGTSTP);
      if (read(go[0], &byte, 1) != 1) {
        _exit(3);
      }
      _exit(7);
    }
    struct signalfd_siginfo stopped = take(fd);
    kill(child, SIGCONT);
    struct signalfd_siginfo continued = take(fd);
    if (write(go[1], "g", 1) != 1) {
      return 4;
    }
    struct signalfd_siginfo exited = take(fd);
    waitpid(child, NULL, 0);
    printf("cldstop: %d/%d %d/%d %d/%d\n", stopped.ssi_code, stopped.ssi_status,
           continued.ssi_code, continued.ssi_status, exited.ssi_code, exited.ssi_status);
  } else if (!strcmp(mode, "sigio-int")) {
    int fd = signalfd_for(SIGIO);
    if (pipe(pipe_ends) != 0) {
      return 2;
    }
    fcntl(pipe_ends[0], F_SETOWN, getpid());
    fcntl(pipe_ends[0], F_SETFL, fcntl(pipe_ends[0], F_GETFL) | O_ASYNC);
    pthread_t thread;
    pthread_create(&thread, NULL, late_writer, NULL);
    struct signalfd_siginfo info = take(fd);
    pthread_join(thread, NULL);
    printf("sigio-int: signal %u code %d\n", info.ssi_signo, info.ssi_code);
  } else if (!strcmp(mode, "sigio-ext")) {
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGIO);
    sigprocmask(SIG_BLOCK, &set, NULL);
    int owner = fcntl(0, F_SETOWN, getpid());
    int owner_error = errno;
    int flags = fcntl(0, F_GETFL);
    int async = fcntl(0, F_SETFL, flags | O_ASYNC);
    int async_error = errno;
    printf("sigio-ext: setown %s,", result(owner, owner_error));
    printf(" setfl %s\n", result(async, async_error));
  } else if (!strcmp(mode, "sigio-ext-wait")) {
    signal(SIGIO, on_sigio);
    if (fcntl(0, F_SETOWN, getpid()) != 0 ||
        fcntl(0, F_SETFL, fcntl(0, F_GETFL) | O_ASYNC) != 0) {
      printf("sigio-ext-wait: arming failed: %s\n", strerrorname_np(errno));
      return 1;
    }
    printf("sigio-ext-wait: armed\n");
    fflush(stdout);
    for (int i = 0; i < 2000000; i++) {
      getppid();
    }
    printf("sigio-ext-wait: no SIGIO\n");
    return 1;
  } else if (!strcmp(mode, "tty-async")) {
    signal(SIGIO, on_tty_sigio);
    if (fcntl(0, F_SETFL, fcntl(0, F_GETFL) | O_ASYNC) != 0) {
      printf("tty-async: setfl failed: %s\n", strerrorname_np(errno));
      return 1;
    }
    printf("tty-async: armed\n");
    fflush(stdout);
    for (int i = 0; i < 2000000; i++) {
      getppid();
    }
    printf("tty-async: no SIGIO\n");
    return 1;
  } else if (!strcmp(mode, "sigio-rt-fallback")) {
    signal(SIGIO, on_fallback_signal);
    signal(40, on_fallback_signal);
    if (fcntl(0, F_SETOWN, getpid()) != 0 || fcntl(0, F_SETSIG, 40) != 0 ||
        fcntl(0, F_SETFL, fcntl(0, F_GETFL) | O_ASYNC) != 0) {
      printf("sigio-rt-fallback: arming failed: %s\n", strerrorname_np(errno));
      return 1;
    }
    printf("sigio-rt-fallback: armed\n");
    fflush(stdout);
    for (int i = 0; i < 2000000; i++) {
      getppid();
    }
    printf("sigio-rt-fallback: no signal\n");
    return 1;
  } else if (!strcmp(mode, "sigio-int-beside")) {
    int ready[2];
    int done[2];
    if (pipe(ready) != 0 || pipe(done) != 0) {
      return 2;
    }
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
      char byte;
      if (fcntl(0, F_SETOWN, getpid()) != 0 ||
          fcntl(0, F_SETFL, fcntl(0, F_GETFL) | O_ASYNC) != 0 ||
          write(ready[1], "r", 1) != 1) {
        _exit(3);
      }
      _exit(read(done[0], &byte, 1) == 1 ? 0 : 4);
    }
    char byte;
    if (read(ready[0], &byte, 1) != 1) {
      return 4;
    }
    int fd = signalfd_for(SIGIO);
    if (pipe(pipe_ends) != 0) {
      return 2;
    }
    fcntl(pipe_ends[0], F_SETOWN, getpid());
    fcntl(pipe_ends[0], F_SETFL, fcntl(pipe_ends[0], F_GETFL) | O_ASYNC);
    pthread_t thread;
    pthread_create(&thread, NULL, late_writer, NULL);
    struct signalfd_siginfo info = take(fd);
    pthread_join(thread, NULL);
    int status = 0;
    if (write(done[1], "d", 1) != 1 || waitpid(child, &status, 0) != child) {
      return 5;
    }
    printf("sigio-int-beside: signal %u code %d, child exit %d\n", info.ssi_signo,
           info.ssi_code, WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  } else if (!strcmp(mode, "ip-setown")) {
    int socket_fd = socket(AF_INET, SOCK_STREAM, 0);
    if (socket_fd < 0) {
      return 2;
    }
    int owner = fcntl(socket_fd, F_SETOWN, getpid());
    int owner_error = errno;
    int async = fcntl(socket_fd, F_SETFL, fcntl(socket_fd, F_GETFL) | O_ASYNC);
    int async_error = errno;
    printf("ip-setown: setown %s,", result(owner, owner_error));
    printf(" setfl %s\n", result(async, async_error));
  } else if (!strcmp(mode, "xcpu")) {
    int fd = signalfd_for(SIGXCPU);
    if (!spin_until_sigxcpu_pending()) {
      kill(getpid(), SIGXCPU);
    }
    struct signalfd_siginfo info = take(fd);
    printf("xcpu: signal %u code %d\n", info.ssi_signo, info.ssi_code);
  } else if (!strcmp(mode, "xcpu-deliver")) {
    spin_until_sigxcpu_pending();
    printf("xcpu-deliver: no SIGXCPU\n");
    return 1;
  } else if (!strcmp(mode, "syscalls")) {
    for (int i = 0; i < 2000000; i++) {
      getppid();
    }
    printf("syscalls: done\n");
  } else {
    fprintf(stderr, "unknown mode %s\n", mode);
    return 2;
  }
  return 0;
}
