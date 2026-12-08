/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// unshare_task_rows.c: unshare(2) of the flags that unshare no namespace,
// row by row: CLONE_FILES and CLONE_FS from a thread (its copy is its own),
// CLONE_SYSVSEM, and CLONE_THREAD, CLONE_SIGHAND and CLONE_VM beside a live
// thread, right after a thread was joined, and alone; and Linux's EINVAL
// before EPERM for a caller without CAP_SYS_ADMIN beside a thread. Each row
// prints Linux's answer; only the last row needs a capability, and it drops
// it itself.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/capability.h>
#include <pthread.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static const char* answer(int r) {
  static __thread char buf[64];
  if (r >= 0) {
    snprintf(buf, sizeof buf, "%d", r);
  } else {
    snprintf(buf, sizeof buf, "-1 %s", strerror(errno));
  }
  return buf;
}

static void must(int ok, const char* what) {
  if (!ok) {
    perror(what);
    exit(1);
  }
}

static int shared_fd;
static int thread_opened = -1;

static void* files_thread(void* arg) {
  (void)arg;
  printf("thread unshare(CLONE_FILES): %s\n", answer(unshare(CLONE_FILES)));
  printf("thread close(shared): %s\n", answer(close(shared_fd)));
  printf("thread fcntl(shared, F_GETFD): %s\n", answer(fcntl(shared_fd, F_GETFD)));
  thread_opened = open("/dev/null", O_RDONLY);
  printf("thread open: %s\n", thread_opened >= 0 ? "ok" : "failed");
  return NULL;
}

static char thread_cwd[4096];

static void* fs_thread(void* arg) {
  (void)arg;
  printf("thread unshare(CLONE_FS): %s\n", answer(unshare(CLONE_FS)));
  printf("thread chdir(/): %s\n", answer(chdir("/")));
  must(getcwd(thread_cwd, sizeof thread_cwd) != NULL, "getcwd");
  return NULL;
}

static void* idle_thread(void* arg) {
  // Keeps a second thread alive until the main thread is done asking.
  int* go = arg;
  while (!__atomic_load_n(go, __ATOMIC_ACQUIRE)) {
    sched_yield();
  }
  return NULL;
}

static void* empty_thread(void* arg) {
  (void)arg;
  return NULL;
}

int main(void) {
  setvbuf(stdout, NULL, _IOLBF, 0);
  pthread_t thread;

  // CLONE_FILES from a thread: its close and open stay in its copy.
  shared_fd = open("/dev/null", O_RDONLY);
  must(shared_fd >= 0, "open");
  must(pthread_create(&thread, NULL, files_thread, NULL) == 0, "pthread_create");
  must(pthread_join(thread, NULL) == 0, "pthread_join");
  printf("main fcntl(shared, F_GETFD): %s\n", answer(fcntl(shared_fd, F_GETFD)));
  printf(
      "main fcntl(thread's descriptor, F_GETFD): %s\n",
      answer(fcntl(thread_opened, F_GETFD)));

  // CLONE_FS from a thread: its working directory stays its own.
  char main_cwd[4096];
  must(chdir("/tmp") == 0, "chdir");
  must(pthread_create(&thread, NULL, fs_thread, NULL) == 0, "pthread_create");
  must(pthread_join(thread, NULL) == 0, "pthread_join");
  must(getcwd(main_cwd, sizeof main_cwd) != NULL, "getcwd");
  printf("thread cwd: %s, main cwd: %s\n", thread_cwd, main_cwd);

  // With another thread alive.
  int go = 0;
  must(pthread_create(&thread, NULL, idle_thread, &go) == 0, "pthread_create");
  printf("unshare(CLONE_THREAD) beside a thread: %s\n", answer(unshare(CLONE_THREAD)));
  printf("unshare(CLONE_SIGHAND) beside a thread: %s\n", answer(unshare(CLONE_SIGHAND)));
  printf("unshare(CLONE_VM) beside a thread: %s\n", answer(unshare(CLONE_VM)));
  printf("unshare(CLONE_SYSVSEM) beside a thread: %s\n", answer(unshare(CLONE_SYSVSEM)));
  __atomic_store_n(&go, 1, __ATOMIC_RELEASE);
  must(pthread_join(thread, NULL) == 0, "pthread_join");

  // Right after a thread was joined: the group holds the caller alone.
  must(pthread_create(&thread, NULL, empty_thread, NULL) == 0, "pthread_create");
  must(pthread_join(thread, NULL) == 0, "pthread_join");
  printf("unshare(CLONE_VM) right after a join: %s\n", answer(unshare(CLONE_VM)));

  // Alone, in a child.
  pid_t child = fork();
  must(child >= 0, "fork");
  if (child == 0) {
    printf("alone unshare(CLONE_THREAD): %s\n", answer(unshare(CLONE_THREAD)));
    printf("alone unshare(CLONE_SIGHAND): %s\n", answer(unshare(CLONE_SIGHAND)));
    printf("alone unshare(CLONE_VM): %s\n", answer(unshare(CLONE_VM)));
    printf("alone unshare(CLONE_FILES): %s\n", answer(unshare(CLONE_FILES)));
    printf("alone unshare(CLONE_FS): %s\n", answer(unshare(CLONE_FS)));
    printf("alone fcntl(shared, F_GETFD): %s\n", answer(fcntl(shared_fd, F_GETFD)));
    exit(0);
  }
  int status = 0;
  must(waitpid(child, &status, 0) == child, "waitpid");
  printf("child status: %d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);

  // Without CAP_SYS_ADMIN, beside a live thread: Linux's flag checks come
  // first, so a UTS namespace with CLONE_THREAD is EINVAL, not EPERM.
  child = fork();
  must(child >= 0, "fork");
  if (child == 0) {
    struct __user_cap_header_struct hdr = {_LINUX_CAPABILITY_VERSION_3, 0};
    struct __user_cap_data_struct data[2];
    memset(data, 0, sizeof data);
    must(syscall(SYS_capget, &hdr, data) == 0, "capget");
    data[0].effective &= ~(1u << CAP_SYS_ADMIN);
    must(syscall(SYS_capset, &hdr, data) == 0, "capset");
    int go2 = 0;
    must(pthread_create(&thread, NULL, idle_thread, &go2) == 0, "pthread_create");
    printf(
        "without CAP_SYS_ADMIN, unshare(CLONE_NEWUTS|CLONE_THREAD) beside a thread: %s\n",
        answer(unshare(CLONE_NEWUTS | CLONE_THREAD)));
    printf(
        "without CAP_SYS_ADMIN, unshare(CLONE_NEWUTS): %s\n",
        answer(unshare(CLONE_NEWUTS)));
    __atomic_store_n(&go2, 1, __ATOMIC_RELEASE);
    must(pthread_join(thread, NULL) == 0, "pthread_join");
    exit(0);
  }
  must(waitpid(child, &status, 0) == child, "waitpid");
  printf("done\n");
  return 0;
}
