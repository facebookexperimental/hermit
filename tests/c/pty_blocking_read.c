/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A blocking read of a pseudoterminal slave with a complete line
 * already buffered must return it (dh-s0wj1y): one process opens a
 * pty pair, writes a line to the master, waits, then reads the slave.
 * With the argument "blocking" the slave is opened without
 * O_NONBLOCK; without it, with O_NONBLOCK. Both print
 * "slave read 2 bytes" natively. Under Hermit the blocking form
 * waited forever: the slave was classified as a regular file, so
 * its read took the deterministic fill-the-buffer loop, whose
 * second read blocked in the kernel holding the scheduler turn.
 *
 * The other forms pin the slave's noncanonical completion rules
 * (dh-s0wj1y D1), which a forced-O_NONBLOCK read must still obey:
 * "vtime" (VMIN=0, VTIME=5, no input) returns 0, "vmin" (VMIN=5)
 * returns nothing until a forked writer's fifth byte arrives and
 * prints 5, and "vmin-timeout" (VMIN=5, VTIME=5, two bytes) returns
 * the 2 when the inter-byte time passes. "preadv2-flags" keeps a
 * queued byte across an unknown-flags preadv2 (EOPNOTSUPP) and a
 * whole vector whose second iovec is above the user limit
 * (EFAULT), consuming nothing either time; "vmin-two-readers" has
 * two forked readers at VMIN=2 take whole pairs in turn, never a
 * byte apiece. Every form exits nonzero unless its read returns
 * the count it prints.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static void pause_50ms(void) {
  struct timespec pause = {0, 50 * 1000 * 1000};
  nanosleep(&pause, NULL);
}

static int set_noncanonical_extproc(int slave, int vmin, int vtime) {
  struct termios settings;
  if (tcgetattr(slave, &settings) != 0) return -1;
  settings.c_lflag &= ~(ICANON | ECHO);
  settings.c_lflag |= EXTPROC;
  settings.c_cc[VMIN] = vmin;
  settings.c_cc[VTIME] = vtime;
  return tcsetattr(slave, TCSANOW, &settings);
}

static int set_noncanonical(int slave, int vmin, int vtime) {
  struct termios settings;
  if (tcgetattr(slave, &settings) != 0) return -1;
  settings.c_lflag &= ~(ICANON | ECHO);
  settings.c_cc[VMIN] = vmin;
  settings.c_cc[VTIME] = vtime;
  return tcsetattr(slave, TCSANOW, &settings);
}

static volatile sig_atomic_t got_signal;
static void on_signal(int sig) { (void)sig; got_signal = 1; }

static int read_frame(int fd, unsigned char frame[4], int timeout_ms) {
  size_t done = 0;
  while (done < 4) {
    struct pollfd pfd = {fd, POLLIN, 0};
    if (poll(&pfd, 1, timeout_ms) <= 0) return -1;
    ssize_t got = read(fd, frame + done, 4 - done);
    if (got <= 0) return -1;
    done += (size_t)got;
  }
  return 0;
}

static int report(ssize_t got, ssize_t want) {
  if (got < 0) printf("slave read failed: %s\n", strerror(errno));
  else printf("slave read %zd bytes\n", got);
  return got == want ? 0 : 2;
}

int main(int argc, char **argv) {
  setvbuf(stdout, NULL, _IONBF, 0);
  const char *form = argc == 2 ? argv[1] : "";
  int blocking = strcmp(form, "") != 0;
  int master = posix_openpt(O_RDWR | O_NOCTTY);
  if (master < 0 || grantpt(master) != 0 || unlockpt(master) != 0) return 1;
  char slave_name[128];
  if (snprintf(slave_name, sizeof slave_name, "%s", ptsname(master)) >=
      (int)sizeof slave_name)
    return 1;
  int slave = open(slave_name, O_RDWR | O_NOCTTY | (blocking ? 0 : O_NONBLOCK));
  if (slave < 0) return 1;
  char line[16];
  if (strcmp(form, "vtime") == 0) {
    if (set_noncanonical(slave, 0, 5) != 0) return 1;
    return report(read(slave, line, sizeof line), 0);
  }
  if (strcmp(form, "vmin") == 0) {
    if (set_noncanonical(slave, 5, 0) != 0) return 1;
    pid_t writer = fork();
    if (writer < 0) return 1;
    if (writer == 0) {
      if (write(master, "ab", 2) != 2) _exit(1);
      pause_50ms();
      _exit(write(master, "cde", 3) == 3 ? 0 : 1);
    }
    ssize_t got = read(slave, line, sizeof line);
    int status = report(got, 5);
    if (got == 5 && memcmp(line, "abcde", 5) != 0) status = 2;
    int waited = 0;
    if (waitpid(writer, &waited, 0) < 0 || !WIFEXITED(waited) || WEXITSTATUS(waited) != 0)
      status = 2;
    return status;
  }
  if (strcmp(form, "vmin-timeout") == 0) {
    if (set_noncanonical(slave, 5, 5) != 0) return 1;
    if (write(master, "ab", 2) != 2) return 1;
    pause_50ms();
    ssize_t got = read(slave, line, sizeof line);
    int status = report(got, 2);
    if (got == 2 && memcmp(line, "ab", 2) != 0) status = 2;
    return status;
  }
  if (strcmp(form, "preadv2-flags") == 0) {
    if (set_noncanonical(slave, 1, 0) != 0) return 1;
    if (write(master, "q", 1) != 1) return 1;
    pause_50ms();
    struct iovec one = {line, 1};
    errno = 0;
    ssize_t flagged = preadv2(slave, &one, 1, -1, 0x80000000);
    int flag_errno = errno;
    ssize_t kept = flagged == -1 && flag_errno == EOPNOTSUPP ? read(slave, line, 1) : -1;
    if (flagged != -1 || flag_errno != EOPNOTSUPP || kept != 1 || line[0] != 'q') {
      printf("preadv2 flags got %zd errno %d then %zd\n", flagged, flag_errno, kept);
      return 2;
    }
    if (set_noncanonical(slave, 2, 0) != 0) return 1;
    if (write(master, "rs", 2) != 2) return 1;
    pause_50ms();
    char *above_limit = (char *)(uintptr_t)-4096;
    struct iovec whole[2] = {{line, 1}, {above_limit, 1}};
    errno = 0;
    ssize_t bad = preadv2(slave, whole, 2, -1, 0);
    int bad_errno = errno;
    ssize_t kept_pair = bad == -1 && bad_errno == EFAULT ? read(slave, line, 2) : -1;
    if (bad != -1 || bad_errno != EFAULT || kept_pair != 2 || memcmp(line, "rs", 2) != 0) {
      printf("preadv2 bad vector got %zd errno %d then %zd\n", bad, bad_errno, kept_pair);
      return 2;
    }
    printf("preadv2 rejected calls kept bytes\n");
    return 0;
  }
  if (strcmp(form, "extproc-noncanon") == 0) {
    if (set_noncanonical_extproc(slave, 5, 0) != 0) return 1;
    pid_t writer = fork();
    if (writer < 0) return 1;
    if (writer == 0) {
      if (write(master, "ab", 2) != 2) _exit(1);
      pause_50ms();
      _exit(write(master, "cde", 3) == 3 ? 0 : 1);
    }
    ssize_t got = read(slave, line, sizeof line);
    int waited = 0;
    if (waitpid(writer, &waited, 0) < 0 || !WIFEXITED(waited) || WEXITSTATUS(waited) != 0)
      return 2;
    if (got != 5 || memcmp(line, "abcde", 5) != 0) {
      printf("extproc minimum got %zd\n", got);
      return 2;
    }
    if (set_noncanonical_extproc(slave, 0, 5) != 0) return 1;
    got = read(slave, line, sizeof line);
    if (got != 0) {
      printf("extproc timed got %zd\n", got);
      return 2;
    }
    printf("extproc noncanon kept minimum and timed rules\n");
    return 0;
  }
  if (strcmp(form, "preadv2-hipri") == 0) {
    if (set_noncanonical(slave, 5, 0) != 0) return 1;
    pid_t writer = fork();
    if (writer < 0) return 1;
    if (writer == 0) {
      if (write(master, "ab", 2) != 2) _exit(1);
      pause_50ms();
      _exit(write(master, "cde", 3) == 3 ? 0 : 1);
    }
    struct iovec whole = {line, sizeof line};
    ssize_t got = preadv2(slave, &whole, 1, -1, RWF_HIPRI);
    int waited = 0;
    if (waitpid(writer, &waited, 0) < 0 || !WIFEXITED(waited) || WEXITSTATUS(waited) != 0)
      return 2;
    if (got != 5 || memcmp(line, "abcde", 5) != 0) {
      printf("hipri minimum got %zd\n", got);
      return 2;
    }
    if (set_noncanonical(slave, 0, 5) != 0) return 1;
    got = preadv2(slave, &whole, 1, -1, RWF_HIPRI);
    if (got != 0) {
      printf("hipri timed got %zd\n", got);
      return 2;
    }
    printf("hipri kept terminal completion\n");
    return 0;
  }
  if (strcmp(form, "validate-first") == 0) {
    if (set_noncanonical(slave, 2, 0) != 0) return 1;
    if (write(master, "a", 1) != 1) return 1;
    pause_50ms();
    char *above_limit = (char *)(uintptr_t)-4096;
    struct iovec whole[2] = {{line, 1}, {above_limit, 1}};
    errno = 0;
    ssize_t bad = readv(slave, whole, 2);
    int bad_errno = errno;
    errno = 0;
    ssize_t bad_scalar = read(slave, above_limit, 2);
    int scalar_errno = errno;
    if (bad != -1 || bad_errno != EFAULT || bad_scalar != -1 || scalar_errno != EFAULT) {
      printf("validate vector %zd/%d scalar %zd/%d\n", bad, bad_errno, bad_scalar,
             scalar_errno);
      return 2;
    }
    if (write(master, "b", 1) != 1) return 1;
    if (read(slave, line, 2) != 2 || memcmp(line, "ab", 2) != 0) return 2;
    int write_only = open(slave_name, O_WRONLY | O_NOCTTY);
    if (write_only < 0) return 1;
    if (write(master, "c", 1) != 1) return 1;
    pause_50ms();
    errno = 0;
    ssize_t denied = read(write_only, line, 2);
    int denied_errno = errno;
    close(write_only);
    if (denied != -1 || denied_errno != EBADF) {
      printf("validate write-only %zd/%d\n", denied, denied_errno);
      return 2;
    }
    if (write(master, "d", 1) != 1) return 1;
    if (read(slave, line, 2) != 2 || memcmp(line, "cd", 2) != 0) return 2;
    printf("validation refused before waiting\n");
    return 0;
  }
  if (strcmp(form, "vmin-signal") == 0) {
    if (set_noncanonical(slave, 5, 0) != 0) return 1;
    if (write(master, "ab", 2) != 2) return 1;
    pause_50ms();
    int ready[2];
    if (pipe(ready) != 0) return 1;
    pid_t reader = fork();
    if (reader < 0) return 1;
    if (reader == 0) {
      close(ready[0]);
      close(master);
      struct sigaction action = {0};
      action.sa_handler = on_signal;
      if (sigaction(SIGUSR1, &action, NULL) != 0) _exit(1);
      if (write(ready[1], "R", 1) != 1) _exit(1);
      ssize_t got = read(slave, line, sizeof line);
      if (got != 2 || memcmp(line, "ab", 2) != 0 || !got_signal) {
        printf("signal read got %zd errno %d signal %d\n", got, errno, (int)got_signal);
        _exit(2);
      }
      _exit(0);
    }
    close(ready[1]);
    char mark = 0;
    if (read(ready[0], &mark, 1) != 1) return 1;
    close(ready[0]);
    pause_50ms();
    pause_50ms();
    if (kill(reader, SIGUSR1) != 0) return 1;
    int waited = 0;
    if (waitpid(reader, &waited, 0) < 0 || !WIFEXITED(waited) || WEXITSTATUS(waited) != 0)
      return 2;
    printf("signal returned queued part\n");
    return 0;
  }
  if (strcmp(form, "vmin-two-readers") == 0 ||
      strcmp(form, "vmin-two-readers-open") == 0) {
    if (set_noncanonical(slave, 2, 0) != 0) return 1;
    int reports[2];
    if (pipe(reports) != 0) return 1;
    pid_t readers[2];
    for (int i = 0; i < 2; i++) {
      readers[i] = fork();
      if (readers[i] < 0) return 1;
      if (readers[i] == 0) {
        close(reports[0]);
        close(master);
        if (strcmp(form, "vmin-two-readers-open") == 0) {
          close(slave);
          slave = open(slave_name, O_RDWR | O_NOCTTY);
          if (slave < 0) _exit(1);
        }
        char pair[2] = {0, 0};
        ssize_t got = read(slave, pair, 2);
        unsigned char frame[4] = {(unsigned char)('A' + i),
                                  (unsigned char)(got > 0 ? got : 0),
                                  (unsigned char)pair[0],
                                  (unsigned char)pair[1]};
        if (write(reports[1], frame, 4) != 4) _exit(1);
        _exit(got == 2 ? 0 : 2);
      }
    }
    close(reports[1]);
    pause_50ms();
    pause_50ms();
    // Staggered one at a time: with one byte queued neither reader
    // may take it as half of its pair; the pair completes whole in
    // whichever reader the kernel serves when the second arrives.
    if (write(master, "a", 1) != 1) return 1;
    pause_50ms();
    pause_50ms();
    if (write(master, "b", 1) != 1) return 1;
    unsigned char first[4], second[4];
    int status = 0;
    if (read_frame(reports[0], first, 1500) != 0 || first[1] != 2 ||
        memcmp(first + 2, "ab", 2) != 0) {
      status = 2;
    }
    if (status == 0 && read_frame(reports[0], second, 200) == 0) status = 2;
    if (write(master, "c", 1) != 1) return 1;
    pause_50ms();
    if (write(master, "d", 1) != 1) return 1;
    if (status != 0) {
      (void)read_frame(reports[0], first, 1500);
      (void)read_frame(reports[0], second, 1500);
    } else if (read_frame(reports[0], second, 1500) != 0 || second[1] != 2 ||
               memcmp(second + 2, "cd", 2) != 0 || second[0] == first[0]) {
      status = 2;
    }
    for (int i = 0; i < 2; i++) {
      int waited = 0;
      if (waitpid(readers[i], &waited, 0) < 0 || !WIFEXITED(waited) ||
          WEXITSTATUS(waited) != 0)
        status = 2;
    }
    if (status == 0) printf("two readers took whole reads\n");
    else printf("two readers split or stalled\n");
    return status;
  }
  if (strcmp(form, "vmin1-two-writes") == 0 ||
      strcmp(form, "vmin1-two-writes-wide") == 0) {
    // Two writes before the read: every byte their writes delivered
    // is the read's, whatever the kernel's flip-buffer worker had
    // moved by then. "wide" asks for more than was written, which
    // VMIN=1 answers with the 5 that are there.
    if (set_noncanonical(slave, 1, 0) != 0) return 1;
    if (write(master, "ab", 2) != 2) return 1;
    if (write(master, "cde", 3) != 3) return 1;
    pause_50ms();
    size_t want = strcmp(form, "vmin1-two-writes") == 0 ? 5 : sizeof line;
    ssize_t got = read(slave, line, want);
    int status = report(got, 5);
    if (got == 5 && memcmp(line, "abcde", 5) != 0) status = 2;
    return status;
  }
  if (strcmp(form, "ptsname") == 0) {
    // The slave's name, which shows whether the host's pty number
    // reaches the guest (dh-bfvljp).
    printf("pts name %s\n", slave_name);
    return 0;
  }
  if (strcmp(form, "master-close") == 0) {
    // A canonical read already waiting when the last master closes:
    // Linux wakes it with EIO (n_tty_read's TTY_OTHER_CLOSED test).
    pid_t closer = fork();
    if (closer < 0) return 1;
    if (closer == 0) {
      close(slave);
      pause_50ms();
      pause_50ms();
      _exit(close(master) == 0 ? 0 : 1);
    }
    close(master);
    errno = 0;
    ssize_t got = read(slave, line, sizeof line);
    int saved = errno;
    int waited = 0;
    int status = 0;
    if (waitpid(closer, &waited, 0) < 0 || !WIFEXITED(waited) || WEXITSTATUS(waited) != 0)
      status = 2;
    if (got < 0) printf("slave read failed: %s\n", strerror(saved));
    else printf("slave read %zd bytes\n", got);
    if (got != -1 || saved != EIO) status = 2;
    return status;
  }
  if (strcmp(form, "master-read") == 0) {
    // A master drains like a raw VMIN=1 read: every byte the slave's two
    // writes delivered, then EIO once every slave is closed.
    struct termios raw;
    if (tcgetattr(slave, &raw) != 0) return 1;
    cfmakeraw(&raw);
    if (tcsetattr(slave, TCSANOW, &raw) != 0) return 1;
    if (write(slave, "ab", 2) != 2 || write(slave, "cde", 3) != 3) return 1;
    pause_50ms();
    ssize_t got = read(master, line, sizeof line);
    if (got != 5 || memcmp(line, "abcde", 5) != 0) {
      printf("master read got %zd\n", got);
      return 2;
    }
    close(slave);
    errno = 0;
    ssize_t after = read(master, line, sizeof line);
    if (after != -1 || errno != EIO) {
      printf("master read after slave close got %zd errno %d\n", after, errno);
      return 2;
    }
    printf("master read 5 bytes then EIO\n");
    return 0;
  }
  if (strcmp(form, "master-echo") == 0) {
    // NAMED GAP (bead dh-3j6qrz; pty seats A-F1, B-F1): a master read of what the
    // slave's line discipline produces (here ECHO) is host-timed, because
    // the slave port's worker makes the echo after the master write
    // returns. This pins only a Linux-valid result -- a nonempty prefix of
    // the echo -- never its length, so it has no --verify twin.
    if (write(master, "hi\n", 3) != 3) return 1;
    ssize_t got = read(master, line, sizeof line);
    if (got < 1 || got > 4 || memcmp(line, "hi\r\n", (size_t)got) != 0) {
      printf("master echo got %zd\n", got);
      return 2;
    }
    if (read(slave, line, sizeof line) != 3 || memcmp(line, "hi\n", 3) != 0) return 2;
    printf("master echo read a prefix of the echo\n");
    return 0;
  }
  if (strcmp(form, "nonblocking-noncanon") == 0) {
    // A guest-nonblocking VMIN=5 read drains every byte two writes
    // delivered, then answers EAGAIN; and while another reader holds the
    // terminal, it answers EAGAIN at once (n_tty_read's mutex_trylock).
    if (set_noncanonical(slave, 5, 0) != 0) return 1;
    int flags = fcntl(slave, F_GETFL);
    if (flags < 0 || fcntl(slave, F_SETFL, flags | O_NONBLOCK) != 0) return 1;
    if (write(master, "ab", 2) != 2 || write(master, "cde", 3) != 3) return 1;
    pause_50ms();
    ssize_t got = read(slave, line, sizeof line);
    errno = 0;
    ssize_t empty = read(slave, line + 8, sizeof line - 8);
    int empty_errno = errno;
    if (got != 5 || memcmp(line, "abcde", 5) != 0 || empty != -1 || empty_errno != EAGAIN) {
      printf("nonblocking drain got %zd then %zd/%d\n", got, empty, empty_errno);
      return 2;
    }
    if (set_noncanonical(slave, 2, 0) != 0) return 1;
    int ready[2];
    if (pipe(ready) != 0) return 1;
    pid_t holder = fork();
    if (holder < 0) return 1;
    if (holder == 0) {
      close(ready[0]);
      int blocking = open(slave_name, O_RDWR | O_NOCTTY);
      if (blocking < 0 || write(ready[1], "R", 1) != 1) _exit(1);
      char pair[2];
      _exit(read(blocking, pair, 2) == 2 && memcmp(pair, "xy", 2) == 0 ? 0 : 2);
    }
    close(ready[1]);
    char mark = 0;
    if (read(ready[0], &mark, 1) != 1) return 1;
    pause_50ms();
    pause_50ms();
    errno = 0;
    ssize_t locked = read(slave, line, sizeof line);
    int locked_errno = errno;
    if (write(master, "xy", 2) != 2) return 1;
    int waited = 0;
    if (waitpid(holder, &waited, 0) < 0 || !WIFEXITED(waited) || WEXITSTATUS(waited) != 0)
      return 2;
    if (locked != -1 || locked_errno != EAGAIN) {
      printf("nonblocking read beside a holder got %zd/%d\n", locked, locked_errno);
      return 2;
    }
    printf("nonblocking drained 5 then EAGAIN, and EAGAIN beside a reader\n");
    return 0;
  }
  if (strcmp(form, "polling") == 0) {
    // VMIN=0, VTIME=0: 0 with nothing queued, then every queued byte.
    if (set_noncanonical(slave, 0, 0) != 0) return 1;
    ssize_t none = read(slave, line, sizeof line);
    if (write(master, "ab", 2) != 2 || write(master, "c", 1) != 1) return 1;
    pause_50ms();
    ssize_t some = read(slave, line, sizeof line);
    if (none != 0 || some != 3 || memcmp(line, "abc", 3) != 0) {
      printf("polling got %zd then %zd\n", none, some);
      return 2;
    }
    printf("polling read 0 then 3\n");
    return 0;
  }
  if (strcmp(form, "signal-nothing") == 0) {
    // A signal ends a wait that took nothing: EINTR without SA_RESTART;
    // with it the read restarts and takes the byte written afterwards.
    if (set_noncanonical(slave, 1, 0) != 0) return 1;
    int status = 0;
    for (int restart = 0; restart < 2; restart++) {
      int ready[2];
      if (pipe(ready) != 0) return 1;
      pid_t reader = fork();
      if (reader < 0) return 1;
      if (reader == 0) {
        close(ready[0]);
        struct sigaction action = {0};
        action.sa_handler = on_signal;
        action.sa_flags = restart ? SA_RESTART : 0;
        if (sigaction(SIGUSR1, &action, NULL) != 0) _exit(1);
        if (write(ready[1], "R", 1) != 1) _exit(1);
        errno = 0;
        ssize_t got = read(slave, line, sizeof line);
        if (restart) _exit(got == 1 && line[0] == 'z' && got_signal ? 0 : 2);
        _exit(got == -1 && errno == EINTR && got_signal ? 0 : 2);
      }
      close(ready[1]);
      char mark = 0;
      if (read(ready[0], &mark, 1) != 1) return 1;
      close(ready[0]);
      pause_50ms();
      pause_50ms();
      if (kill(reader, SIGUSR1) != 0) return 1;
      if (restart) {
        pause_50ms();
        if (write(master, "z", 1) != 1) return 1;
      }
      int waited = 0;
      if (waitpid(reader, &waited, 0) < 0 || !WIFEXITED(waited) || WEXITSTATUS(waited) != 0)
        status = 2;
    }
    if (status == 0) printf("signal with nothing taken: EINTR, then restarted\n");
    return status;
  }
  if (strcmp(form, "extproc-canon") == 0) {
    // ICANON|EXTPROC copies whatever is queued: both writes' 4 bytes, not
    // one line; a lone VEOF is a zero-length read; VEOF behind bytes in one
    // write is a byte of the read.
    struct termios settings;
    if (tcgetattr(slave, &settings) != 0) return 1;
    settings.c_lflag |= ICANON | EXTPROC;
    settings.c_lflag &= ~ECHO;
    if (tcsetattr(slave, TCSANOW, &settings) != 0) return 1;
    char veof = (char)settings.c_cc[VEOF];
    if (write(master, "ab", 2) != 2 || write(master, "cd", 2) != 2) return 1;
    pause_50ms();
    ssize_t four = read(slave, line, sizeof line);
    if (write(master, &veof, 1) != 1) return 1;
    pause_50ms();
    ssize_t zero = read(slave, line + 8, sizeof line - 8);
    char tail[3] = {'e', 'f', veof};
    if (write(master, tail, 3) != 3) return 1;
    pause_50ms();
    ssize_t three = read(slave, line + 8, sizeof line - 8);
    if (four != 4 || memcmp(line, "abcd", 4) != 0 || zero != 0 || three != 3 ||
        memcmp(line + 8, tail, 3) != 0) {
      printf("extproc canonical got %zd, %zd, %zd\n", four, zero, three);
      return 2;
    }
    printf("extproc canonical read 4, 0, 3\n");
    return 0;
  }
  if (strcmp(form, "extproc-veof-split") == 0) {
    // ICANON|EXTPROC with VEOF and its neighbours in SEPARATE writes: once
    // every write has reached the line discipline, one read copies them all,
    // VEOF as a byte; only a VEOF alone is a zero-length read.
    struct termios settings;
    if (tcgetattr(slave, &settings) != 0) return 1;
    settings.c_lflag |= ICANON | EXTPROC;
    settings.c_lflag &= ~ECHO;
    if (tcsetattr(slave, TCSANOW, &settings) != 0) return 1;
    char veof = (char)settings.c_cc[VEOF];
    char want[3][8] = {{'a', 'b', veof, 'c', 'd'}, {veof, 'e', 'f'}, {veof, veof}};
    ssize_t sizes[3] = {5, 3, 2};
    if (write(master, "ab", 2) != 2 || write(master, &veof, 1) != 1 ||
        write(master, "cd", 2) != 2)
      return 1;
    pause_50ms();
    ssize_t got[4];
    char seen[3][16];
    got[0] = read(slave, seen[0], sizeof seen[0]);
    if (write(master, &veof, 1) != 1 || write(master, "ef", 2) != 2) return 1;
    pause_50ms();
    got[1] = read(slave, seen[1], sizeof seen[1]);
    if (write(master, &veof, 1) != 1 || write(master, &veof, 1) != 1) return 1;
    pause_50ms();
    got[2] = read(slave, seen[2], sizeof seen[2]);
    if (write(master, &veof, 1) != 1) return 1;
    pause_50ms();
    got[3] = read(slave, line, sizeof line);
    int status = got[3] == 0 ? 0 : 2;
    for (int i = 0; i < 3; i++)
      if (got[i] != sizes[i] || memcmp(seen[i], want[i], (size_t)sizes[i]) != 0) status = 2;
    if (status != 0) {
      printf("extproc split got %zd, %zd, %zd, %zd\n", got[0], got[1], got[2], got[3]);
      return 2;
    }
    printf("extproc split writes read 5, 3, 2, then 0\n");
    return 0;
  }
  if (strcmp(form, "lock-discriminating") == 0) {
    // While a blocked reader holds the terminal with data queued, a
    // guest-nonblocking read answers EAGAIN (mutex_trylock), never the data:
    // first a VMIN=2 holder that has taken one byte, then a canonical holder
    // waiting for a line. Natively EAGAIN either way (the holder may already
    // have taken everything); under Hermit it is deterministic.
    int flags = fcntl(slave, F_GETFL);
    if (flags < 0) return 1;
    int status = 0;
    for (int canonical = 0; canonical < 2; canonical++) {
      if (canonical) {
        struct termios settings;
        if (tcgetattr(slave, &settings) != 0) return 1;
        settings.c_lflag |= ICANON;
        settings.c_lflag &= ~ECHO;
        if (tcsetattr(slave, TCSANOW, &settings) != 0) return 1;
      } else if (set_noncanonical(slave, 2, 0) != 0) {
        return 1;
      }
      int ready[2];
      if (pipe(ready) != 0) return 1;
      pid_t holder = fork();
      if (holder < 0) return 1;
      if (holder == 0) {
        close(ready[0]);
        int blocking = open(slave_name, O_RDWR | O_NOCTTY);
        if (blocking < 0 || write(ready[1], "R", 1) != 1) _exit(1);
        char got_line[16];
        ssize_t got = read(blocking, got_line, sizeof got_line);
        if (canonical) _exit(got == 3 && memcmp(got_line, "ab\n", 3) == 0 ? 0 : 2);
        _exit(got == 2 && memcmp(got_line, "xy", 2) == 0 ? 0 : 2);
      }
      close(ready[1]);
      char mark = 0;
      if (read(ready[0], &mark, 1) != 1) return 1;
      close(ready[0]);
      pause_50ms();
      pause_50ms();
      if (!canonical) {
        if (write(master, "x", 1) != 1) return 1;
        pause_50ms();
      }
      if (fcntl(slave, F_SETFL, flags | O_NONBLOCK) != 0) return 1;
      ssize_t wrote = canonical ? write(master, "ab\n", 3) : write(master, "y", 1);
      errno = 0;
      ssize_t locked = read(slave, line, sizeof line);
      int locked_errno = errno;
      if (fcntl(slave, F_SETFL, flags) != 0) return 1;
      int waited = 0;
      if (wrote < 1 || waitpid(holder, &waited, 0) < 0 || !WIFEXITED(waited) ||
          WEXITSTATUS(waited) != 0 || locked != -1 || locked_errno != EAGAIN) {
        printf("lock form %d: nonblocking read got %zd/%d\n", canonical, locked, locked_errno);
        status = 2;
      }
    }
    if (status == 0) printf("nonblocking reads beside holders got EAGAIN, raw and canonical\n");
    return status;
  }
  if (strcmp(form, "packet") == 0) {
    // A packet-mode master returns one TIOCPKT_DATA header, then data: a
    // drain must never put a header byte inside the data.
    // Raw first: a termios change made in packet mode queues a status
    // byte (TIOCPKT_NOSTOP), which the next read returns alone.
    struct termios raw;
    if (tcgetattr(slave, &raw) != 0) return 1;
    cfmakeraw(&raw);
    if (tcsetattr(slave, TCSANOW, &raw) != 0) return 1;
    int on = 1;
    if (ioctl(master, TIOCPKT, &on) != 0) return 1;
    if (write(slave, "abcd", 4) != 4) return 1;
    pause_50ms();
    ssize_t got = read(master, line, sizeof line);
    if (got != 5 || line[0] != TIOCPKT_DATA || memcmp(line + 1, "abcd", 4) != 0) {
      printf("packet read got %zd first %d\n", got, got > 0 ? line[0] : -1);
      return 2;
    }
    printf("packet read a header then 4 bytes\n");
    return 0;
  }
  if (strcmp(form, "vmin-chunk") == 0) {
    // VMIN above n_tty_read's 64-byte chunk: Linux returns exactly 64.
    char many[200];
    memset(many, 'm', sizeof many);
    if (set_noncanonical(slave, 100, 0) != 0) return 1;
    if (write(master, many, 130) != 130) return 1;
    pause_50ms();
    char big[200];
    ssize_t got = read(slave, big, sizeof big);
    return report(got, 64);
  }
  if (write(master, "x\n", 2) != 2) return 1;
  pause_50ms();
  ssize_t got = read(slave, line, sizeof line);
  int status = report(got, 2);
  if (got == 2 && memcmp(line, "x\n", 2) != 0) status = 2;
  return status;
}
