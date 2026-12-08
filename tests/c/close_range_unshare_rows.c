/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// close_range_unshare_rows.c: close_range(2) with CLOSE_RANGE_UNSHARE,
// alone and with CLOSE_RANGE_CLOEXEC, each from its own thread whose table
// the main thread genuinely shares when it calls (the close or the marking
// acts on the thread's copy alone; rows that differ between a shared and a
// private table, and listings of /proc/thread-self/fd and /proc/self/fd,
// which Detcore renders from its record), the size of a copy whose range
// covers the highest descriptor (the end offset of its /proc/thread-self/fd
// listing), an exec of a copy of the main thread's table after another
// thread marked a descriptor in its own copy, a single-threaded child
// (nothing to copy), and Linux's EINVAL rows. Each row prints Linux's
// answer; no privilege is needed.
//
// The "after-join" mode: a process whose only other thread has exited no
// longer shares its table, so close_range(3, ~0U, UNSHARE) closes in the
// process's own table, which keeps the capacity descriptor 200 gave it (the
// end offset of /proc/self/fd's listing: 258, where a copy would show 66).
// Linux drops the exited thread's reference in its exit (exit_files), just
// after the wake that ends pthread_join (exit_mm), so a join that wins that
// race would see a copy; 400 of 400 native runs printed 258.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef CLOSE_RANGE_UNSHARE
#define CLOSE_RANGE_UNSHARE (1U << 1)
#endif
#ifndef CLOSE_RANGE_CLOEXEC
#define CLOSE_RANGE_CLOEXEC (1U << 2)
#endif

static const char* answer(long r) {
  static __thread char buf[64];
  if (r >= 0) {
    snprintf(buf, sizeof buf, "%ld", r);
  } else {
    snprintf(buf, sizeof buf, "-1 %s", strerror(errno));
  }
  return buf;
}

static long close_range_(unsigned first, unsigned last, unsigned flags) {
  return syscall(SYS_close_range, first, last, flags);
}

static void must(int ok, const char* what) {
  if (!ok) {
    perror(what);
    exit(1);
  }
}

// The descriptors a listing of `dir` shows, ascending, without the one the
// listing itself holds; with `end`, also the directory's offset once read
// to its end.
static void print_listing(const char* who, const char* dir, int end) {
  int fds[512];
  int n = 0;
  DIR* d = opendir(dir);
  must(d != NULL, dir);
  int own = dirfd(d);
  struct dirent* e;
  while ((e = readdir(d)) != NULL && n < 512) {
    if (e->d_name[0] == '.') {
      continue;
    }
    int fd = atoi(e->d_name);
    if (fd != own) {
      fds[n++] = fd;
    }
  }
  long offset = telldir(d);
  closedir(d);
  for (int i = 0; i < n; i++) {
    for (int j = i + 1; j < n; j++) {
      if (fds[j] < fds[i]) {
        int t = fds[i];
        fds[i] = fds[j];
        fds[j] = t;
      }
    }
  }
  printf("%s %s:", who, dir);
  for (int i = 0; i < n; i++) {
    printf(" %d", fds[i]);
  }
  if (end) {
    printf(" (end offset %ld)", offset);
  }
  printf("\n");
}

static int closed_fd, marked_fd, high_fd;

static void* cloexec_thread(void* arg) {
  (void)arg;
  printf(
      "thread close_range(marked, marked, UNSHARE|CLOEXEC): %s\n",
      answer(close_range_(marked_fd, marked_fd, CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC)));
  printf("thread fcntl(marked, F_GETFD): %s\n", answer(fcntl(marked_fd, F_GETFD)));
  return NULL;
}

static void* close_thread(void* arg) {
  (void)arg;
  printf(
      "thread close_range(closed, closed, UNSHARE): %s\n",
      answer(close_range_(closed_fd, closed_fd, CLOSE_RANGE_UNSHARE)));
  printf("thread fcntl(closed, F_GETFD): %s\n", answer(fcntl(closed_fd, F_GETFD)));
  print_listing("thread", "/proc/thread-self/fd", 0);
  return NULL;
}

static void* exiting_thread(void* arg) {
  return arg;
}

static void* size_thread(void* arg) {
  (void)arg;
  printf(
      "thread close_range(3, ~0U, UNSHARE): %s\n",
      answer(close_range_(3, ~0U, CLOSE_RANGE_UNSHARE)));
  print_listing("thread", "/proc/thread-self/fd", 1);
  return NULL;
}

int main(int argc, char** argv) {
  setvbuf(stdout, NULL, _IOLBF, 0);
  if (argc == 2 && strcmp(argv[1], "after-exec") == 0) {
    // A descriptor marked close-on-exec in another thread's copy only is
    // still open in this image (Detcore renders the listing from its record).
    print_listing("after exec", "/proc/self/fd", 0);
    return 0;
  }
  if (argc == 2 && strcmp(argv[1], "after-join") == 0) {
    must(dup2(1, 200) == 200 && close(200) == 0, "dup2");
    pthread_t joined;
    must(pthread_create(&joined, NULL, exiting_thread, NULL) == 0, "pthread_create");
    must(pthread_join(joined, NULL) == 0, "pthread_join");
    printf(
        "after join close_range(3, ~0U, UNSHARE): %s\n",
        answer(close_range_(3, ~0U, CLOSE_RANGE_UNSHARE)));
    print_listing("after join", "/proc/self/fd", 1);
    return 0;
  }
  closed_fd = open("/dev/null", O_RDONLY);
  marked_fd = open("/dev/null", O_RDONLY);
  high_fd = dup2(closed_fd, 200);
  must(closed_fd >= 0 && marked_fd >= 0 && high_fd == 200, "open");

  pthread_t thread;
  // UNSHARE|CLOEXEC first, on the table main shares.
  must(pthread_create(&thread, NULL, cloexec_thread, NULL) == 0, "pthread_create");
  must(pthread_join(thread, NULL) == 0, "pthread_join");
  printf("main fcntl(marked, F_GETFD): %s\n", answer(fcntl(marked_fd, F_GETFD)));
  // An exec of a copy of main's table: the marking was the thread's alone.
  pid_t execed = fork();
  must(execed >= 0, "fork");
  if (execed == 0) {
    execl("/proc/self/exe", "close_range_unshare_rows", "after-exec", (char*)NULL);
    perror("execl");
    _exit(127);
  }
  int exec_status = 0;
  must(waitpid(execed, &exec_status, 0) == execed, "waitpid");
  // UNSHARE alone, from a second thread, on the table main shares.
  must(pthread_create(&thread, NULL, close_thread, NULL) == 0, "pthread_create");
  must(pthread_join(thread, NULL) == 0, "pthread_join");
  printf("main fcntl(closed, F_GETFD): %s\n", answer(fcntl(closed_fd, F_GETFD)));
  print_listing("main", "/proc/self/fd", 0);
  // A copy whose range covers the highest descriptor is sized from below it.
  must(pthread_create(&thread, NULL, size_thread, NULL) == 0, "pthread_create");
  must(pthread_join(thread, NULL) == 0, "pthread_join");
  print_listing("main", "/proc/self/fd", 1);

  pid_t child = fork();
  must(child >= 0, "fork");
  if (child == 0) {
    printf(
        "alone close_range(marked, marked, UNSHARE|CLOEXEC): %s\n",
        answer(close_range_(marked_fd, marked_fd, CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC)));
    printf("alone fcntl(marked, F_GETFD): %s\n", answer(fcntl(marked_fd, F_GETFD)));
    printf(
        "alone close_range(closed, closed, UNSHARE): %s\n",
        answer(close_range_(closed_fd, closed_fd, CLOSE_RANGE_UNSHARE)));
    printf("alone fcntl(closed, F_GETFD): %s\n", answer(fcntl(closed_fd, F_GETFD)));
    exit(0);
  }
  int status = 0;
  must(waitpid(child, &status, 0) == child, "waitpid");
  printf("child status: %d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);

  printf(
      "close_range(3, 3, unknown flag): %s\n",
      answer(close_range_(3, 3, 1U << 8)));
  printf(
      "close_range(9, 3, UNSHARE): %s\n",
      answer(close_range_(9, 3, CLOSE_RANGE_UNSHARE)));
  printf("done\n");
  return 0;
}
