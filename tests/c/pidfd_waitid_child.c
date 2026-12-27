/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef P_PIDFD
#define P_PIDFD ((idtype_t)3)
#endif

/*
 * Linux stores six zeroed words before it returns a waitid error, so a
 * faulting infop wins over the selector error and the stores before the
 * fault stay, with padding, the tail, and rusage untouched. Each word
 * lands whole or not at all, including one split across the page. The
 * pidfd selectors run at every byte count; the other errors Linux
 * answers at entry or for a missing child run around each boundary.
 */
static int check_error_copyout(
    unsigned char* page_end,
    const char* name,
    int which,
    long id,
    int options,
    int want,
    int bytes) {
  static const size_t offsets[] = {
      offsetof(siginfo_t, si_signo), offsetof(siginfo_t, si_errno),
      offsetof(siginfo_t, si_code),  offsetof(siginfo_t, si_pid),
      offsetof(siginfo_t, si_uid),   offsetof(siginfo_t, si_status)};
  unsigned char expected[128];
  unsigned char rusage[144];
  memset(page_end - 128, 0xa5, 128);
  memset(expected, 0xa5, sizeof(expected));
  memset(rusage, 0x5a, sizeof(rusage));
  int fault = 0;
  for (size_t i = 0; bytes >= 0 && i < 6; i++) {
    if (offsets[i] + 4 > (size_t)bytes) {
      fault = 1;
      break;
    }
    memset(expected + 128 - bytes + offsets[i], 0, 4);
  }
  errno = 0;
  long result = syscall(
      SYS_waitid, which, id, bytes < 0 ? NULL : (void*)(page_end - bytes),
      options, rusage);
  int rusage_untouched = 1;
  for (size_t i = 0; i < sizeof(rusage); i++) {
    rusage_untouched &= rusage[i] == 0x5a;
  }
  if (result != -1 || errno != (fault ? EFAULT : want) ||
      memcmp(expected, page_end - 128, 128) != 0 || !rusage_untouched) {
    fprintf(
        stderr, "%s bytes=%d result=%ld errno=%d, expected errno=%d\n", name,
        bytes, result, errno, fault ? EFAULT : want);
    return 1;
  }
  return 0;
}

static int error_copyouts(void) {
  long page = sysconf(_SC_PAGESIZE);
  if (page < 128) {
    return 1;
  }
  void* start = mmap(
      NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_PRIVATE, -1,
      0);
  if (start == MAP_FAILED) {
    perror("mmap");
    return 1;
  }
  unsigned char* page_end = (unsigned char*)start + page;
  int pair[2];
  if (mprotect(page_end, page, PROT_NONE) != 0 || pipe(pair) != 0) {
    perror("error copyout setup");
    return 1;
  }
  int self = (int)syscall(SYS_pidfd_open, getpid(), 0);
  int closed = dup(pair[0]);
  if (self < 0 || closed < 0 || close(closed) != 0) {
    perror("pidfd_open self");
    return 1;
  }
  int bad = 0;
  // -1 specifies a null pointer. The last case has the full buffer.
  for (int n = -1; n <= 29; n++) {
    int bytes = n == 29 ? 128 : n;
    bad += check_error_copyout(
        page_end, "negative", P_PIDFD, -1, WEXITED | WNOHANG, EINVAL, bytes);
    bad += check_error_copyout(
        page_end, "pipe", P_PIDFD, pair[0], WEXITED | WNOHANG, EBADF, bytes);
    bad += check_error_copyout(
        page_end, "no-child", P_PIDFD, self, WEXITED | WNOHANG, ECHILD, bytes);
  }
  // Bad options answer before the selector is even looked at, so the
  // nonexistent pid below still gets EINVAL rather than ECHILD.
  struct {
    const char* name;
    int which;
    long id;
    int options;
    int want;
  } cases[] = {
      {"bad-options", P_ALL, 0, 0, EINVAL},
      {"bad-option-bit", P_ALL, 0, WEXITED | 0x1000, EINVAL},
      {"invalid-which", 999, 123, WEXITED, EINVAL},
      {"pid-zero", P_PID, 0, WEXITED, EINVAL},
      {"pgid-negative", P_PGID, -5, WEXITED, EINVAL},
      {"all-nochild", P_ALL, 0, WEXITED | WNOHANG, ECHILD},
      {"pid-nonexist", P_PID, 999999, WEXITED | WNOHANG, ECHILD},
      {"closed-fd", P_PIDFD, closed, WEXITED | WNOHANG, EBADF},
      {"options-before-child", P_PID, 999999, 0, EINVAL},
  };
  static const int sizes[] = {-1, 0, 2, 4, 13, 27, 28, 128};
  for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
    for (size_t j = 0; j < sizeof(sizes) / sizeof(sizes[0]); j++) {
      bad += check_error_copyout(
          page_end, cases[i].name, cases[i].which, cases[i].id,
          cases[i].options, cases[i].want, sizes[j]);
    }
  }
  close(pair[0]);
  close(pair[1]);
  close(self);
  munmap(start, 2 * page);
  return bad;
}

/* A write-only split cannot be read back by a probe, and Linux stores it. */
static int write_only_copyout(void) {
  long page = sysconf(_SC_PAGESIZE);
  char* start = mmap(
      NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_PRIVATE, -1,
      0);
  if (start == MAP_FAILED) {
    return 1;
  }
  memset(start, 0xa5, 2 * page);
  if (mprotect(start, 2 * page, PROT_WRITE) != 0) {
    return 1;
  }
  errno = 0;
  long result =
      syscall(SYS_waitid, P_PIDFD, -1, start + page - 2, WEXITED | WNOHANG, NULL);
  int error = errno;
  if (mprotect(start, 2 * page, PROT_READ | PROT_WRITE) != 0) {
    return 1;
  }
  int bad = result != -1 || error != EINVAL || start[page - 2] != 0 ||
      start[page] != 0 || (unsigned char)start[page + 10] != 0xa5;
  if (bad) {
    fprintf(stderr, "write-only result=%ld errno=%d\n", result, error);
  }
  munmap(start, 2 * page);
  return bad;
}

static pid_t gated_child(int* release) {
  int gate[2];
  if (pipe(gate) != 0) {
    return -1;
  }
  pid_t child = fork();
  if (child == 0) {
    close(gate[1]);
    char byte;
    if (read(gate[0], &byte, 1) != 1) {
      _exit(1);
    }
    _exit(42);
  }
  close(gate[0]);
  *release = gate[1];
  return child;
}

/*
 * A ready child is consumed before either output can fault. A split
 * infop faults without changing the split word, and a faulting rusage
 * leaves the whole info alone, because Linux copies rusage first.
 */
static int consumed_child_faults(void) {
  long page = sysconf(_SC_PAGESIZE);
  for (int mode = 0; mode < 2; mode++) {
    int release;
    pid_t child = gated_child(&release);
    char byte = 1;
    if (child < 0 || write(release, &byte, 1) != 1) {
      return 1;
    }
    close(release);
    unsigned char info[128];
    int ready = 0;
    for (int i = 0; i < 10000 && !ready; i++) {
      memset(info, 0, sizeof(info));
      syscall(SYS_waitid, P_PID, child, info, WEXITED | WNOHANG | WNOWAIT, NULL);
      ready = *(int*)(info + offsetof(siginfo_t, si_pid)) == child;
      if (!ready) {
        usleep(1000);
      }
    }
    char* start = mmap(
        NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_PRIVATE,
        -1, 0);
    if (!ready || start == MAP_FAILED) {
      return 1;
    }
    memset(start, 0xa5, 2 * page);
    mprotect(start + page, page, PROT_NONE);
    memset(info, 0xa5, sizeof(info));
    errno = 0;
    long result = mode == 0
        ? syscall(SYS_waitid, P_PID, child, start + page - 2, WEXITED, NULL)
        : syscall(SYS_waitid, P_PID, child, info, WEXITED, start + page);
    int error = errno;
    int bad = result != -1 || error != EFAULT ||
        (mode == 0 && (unsigned char)start[page - 2] != 0xa5) ||
        (mode == 1 && info[0] != 0xa5);
    errno = 0;
    result = syscall(SYS_waitid, P_PID, child, info, WEXITED | WNOHANG, NULL);
    bad |= result != -1 || errno != ECHILD;
    munmap(start, 2 * page);
    if (bad) {
      fprintf(stderr, "consumed fault mode=%d errno=%d\n", mode, error);
      return 1;
    }
  }
  return 0;
}

/*
 * The pidfd keeps naming the process it was opened for after that
 * process is reaped, and its number names the pipe once the number is
 * reused, never the old child again.
 */
static int pidfd_close_and_reuse(void) {
  int release;
  pid_t child = gated_child(&release);
  int fd = (int)syscall(SYS_pidfd_open, child, 0);
  char byte = 1;
  if (child < 0 || fd < 0 || write(release, &byte, 1) != 1) {
    return 1;
  }
  close(release);
  int status;
  if (waitpid(child, &status, 0) != child) {
    return 1;
  }
  unsigned char info[128];
  memset(info, 0xa5, sizeof(info));
  errno = 0;
  if (syscall(SYS_waitid, P_PIDFD, fd, info, WEXITED | WNOHANG, NULL) != -1 ||
      errno != ECHILD || info[0] != 0 || info[12] != 0xa5) {
    fprintf(stderr, "reaped pidfd errno=%d\n", errno);
    return 1;
  }
  close(fd);
  int pair[2];
  if (pipe(pair) != 0 || dup2(pair[0], fd) != fd) {
    return 1;
  }
  memset(info, 0xa5, sizeof(info));
  errno = 0;
  int bad = syscall(SYS_waitid, P_PIDFD, fd, info, WEXITED | WNOHANG, NULL) !=
          -1 ||
      errno != EBADF || info[0] != 0 || info[12] != 0xa5;
  if (pair[0] != fd) {
    close(pair[0]);
  }
  if (pair[1] != fd) {
    close(pair[1]);
  }
  close(fd);
  return bad;
}

int main(void) {
  if (error_copyouts() != 0 || write_only_copyout() != 0) {
    return 1;
  }
  int gate[2];
  if (pipe(gate) != 0) {
    perror("pipe");
    return 1;
  }
  pid_t child = fork();
  if (child < 0) {
    perror("fork");
    return 1;
  }
  if (child == 0) {
    close(gate[1]);
    char byte;
    if (read(gate[0], &byte, 1) != 1) {
      _exit(1);
    }
    _exit(42);
  }
  close(gate[0]);

  int fd = (int)syscall(SYS_pidfd_open, child, O_NONBLOCK);
  if (fd < 0) {
    fprintf(stderr, "pidfd_open child failed: %s\n", strerror(errno));
    return 1;
  }

  // A sentinel, so the zeroed fields show the copyout actually ran.
  siginfo_t info;
  memset(&info, 0xa5, sizeof(info));
  errno = 0;
  if (waitid(P_PIDFD, (id_t)fd, &info, WEXITED) != -1 || errno != EAGAIN ||
      info.si_signo != 0 || info.si_pid != 0 ||
      ((unsigned char*)&info)[12] != 0xa5) {
    fprintf(
        stderr, "nonblocking waitid returned errno=%d, expected EAGAIN\n", errno);
    close(fd);
    return 1;
  }
  memset(&info, 0xa5, sizeof(info));
  if (syscall(SYS_waitid, P_PID, child, &info, WEXITED | WNOHANG, NULL) != 0 ||
      info.si_signo != 0 || info.si_pid != 0 ||
      ((unsigned char*)&info)[12] != 0xa5) {
    fprintf(stderr, "WNOHANG no-event waitid errno=%d\n", errno);
    return 1;
  }

  char byte = 1;
  if (write(gate[1], &byte, 1) != 1) {
    perror("write gate");
    close(fd);
    return 1;
  }
  close(gate[1]);
  int status;
  if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 42) {
    fprintf(
        stderr, "unexpected child wait status=%d errno=%d\n", status, errno);
    close(fd);
    return 1;
  }
  close(fd);
  if (consumed_child_faults() != 0 || pidfd_close_and_reuse() != 0) {
    return 1;
  }
  puts("pidfd-waitid-child-ok eagain=1 status=42");
  return 0;
}
