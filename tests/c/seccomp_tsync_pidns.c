/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <pthread.h>
#include <sched.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/*
 * Two seccomp answers Linux gives that depend on more than the filter:
 *
 * - SECCOMP_GET_NOTIF_SIZES copies out the sizes of struct seccomp_notif,
 *   seccomp_notif_resp and seccomp_data (kernel/seccomp.c
 *   seccomp_get_notif_sizes), whether or not a listener could exist.
 * - A SECCOMP_FILTER_FLAG_TSYNC that cannot synchronize a thread returns that
 *   thread's ID as the caller's PID namespace sees it (task_pid_vnr in
 *   seccomp_can_sync_threads): in a new PID namespace, the ID the thread's own
 *   gettid() returns there.
 *
 * It needs CLONE_NEWPID, so natively run it as root in a user namespace
 * (`unshare -Ur`). In the fresh namespace the child is PID 1 and its thread 2,
 * so every line is the same natively and under Hermit.
 */

#ifndef SECCOMP_GET_NOTIF_SIZES
#define SECCOMP_GET_NOTIF_SIZES 3
#endif

static int to_thread[2], to_main[2];

static long install(long nr, unsigned flags) {
  struct sock_filter insns[] = {
      BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, (unsigned)nr, 0, 1),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
  };
  struct sock_fprog prog = {sizeof(insns) / sizeof(insns[0]), insns};
  return syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, flags, &prog);
}

static void* diverging_thread(void* unused) {
  (void)unused;
  pid_t tid = (pid_t)syscall(SYS_gettid);
  char c;
  if (install(SYS_getpriority, 0) != 0 ||
      write(to_main[1], &tid, sizeof tid) != sizeof tid ||
      read(to_thread[0], &c, 1) != 1) {
    return NULL;
  }
  return NULL;
}

static int in_new_namespace(void) {
  printf("child pid in its namespace: %d\n", getpid());
  if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 || pipe(to_thread) ||
      pipe(to_main)) {
    printf("setup failed: %s\n", strerror(errno));
    return 1;
  }
  pthread_t thread;
  pid_t tid = 0;
  if (pthread_create(&thread, NULL, diverging_thread, NULL) ||
      read(to_main[0], &tid, sizeof tid) != sizeof tid) {
    printf("thread setup failed\n");
    return 1;
  }
  long ret = install(SYS_getppid, SECCOMP_FILTER_FLAG_TSYNC);
  printf("thread's own gettid: %d\n", tid);
  printf("failed TSYNC returns: %ld\n", ret);
  printf("TSYNC names the thread as its namespace sees it: %s\n",
         ret == tid ? "ok" : "FAILED");
  if (write(to_thread[1], "g", 1) != 1) {
    return 1;
  }
  pthread_join(thread, NULL);
  return ret == tid ? 0 : 1;
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  struct seccomp_notif_sizes sizes;
  memset(&sizes, 0xff, sizeof sizes);
  long ret = syscall(SYS_seccomp, SECCOMP_GET_NOTIF_SIZES, 0, &sizes);
  printf(
      "notif sizes: ret=%ld notif=%u resp=%u data=%u\n",
      ret,
      sizes.seccomp_notif,
      sizes.seccomp_notif_resp,
      sizes.seccomp_data);
  errno = 0;
  ret = syscall(SYS_seccomp, SECCOMP_GET_NOTIF_SIZES, 1, &sizes);
  printf("notif sizes with a flag: %s\n", ret == -1 && errno == EINVAL ? "EINVAL" : "other");
  errno = 0;
  ret = syscall(SYS_seccomp, SECCOMP_GET_NOTIF_SIZES, 0, (void*)8);
  printf("notif sizes to an unmapped address: %s\n", ret == -1 && errno == EFAULT ? "EFAULT" : "other");

  if (unshare(CLONE_NEWPID) != 0) {
    printf("unshare(CLONE_NEWPID) failed: %s\n", strerror(errno));
    return 2;
  }
  pid_t child = fork();
  if (child == 0) {
    _exit(in_new_namespace());
  }
  int status = 0;
  waitpid(child, &status, 0);
  printf("child exited %d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  return WIFEXITED(status) && WEXITSTATUS(status) == 0 ? EXIT_SUCCESS : EXIT_FAILURE;
}
