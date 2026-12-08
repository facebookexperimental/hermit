/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * clone(CLONE_PIDFD) with the shapes Go's os/exec uses, and Linux's checks.
 *
 * CLONE_PIDFD stores a pidfd for the new process at clone's parent_tid
 * argument (kernel/fork.c: copy_process). The descriptor is close-on-exec,
 * in the caller's table only: copy_process installs it after copying the
 * table for the child.
 *
 *   probe   clone(CLONE_VFORK|CLONE_VM|CLONE_PIDFD), exit signal 0, the
 *           child exit_group(0)s at once: Go's checkClonePidfd;
 *   spawn   clone(CLONE_VM|CLONE_VFORK|CLONE_PIDFD|SIGCHLD), the child
 *           execs /bin/true: Go's forkExec; the parent then reaps it;
 *   fork    clone(CLONE_PIDFD|SIGCHLD): the child does not have the pidfd,
 *           and the parent's pidfd names it (pidfd_send_signal of 0);
 *   einval  CLONE_PIDFD beside CLONE_PARENT_SETTID, or CLONE_DETACHED;
 *   efault  a pidfd address that takes no store: no child is created.
 *
 * The vfork children run nothing but system calls, from assembly, so they
 * use no stack while they share the parent's, as Go's rawVforkSyscall.
 * Linux prints, for example:
 *   probe: pid=1 pidfd=1 cloexec=1
 *   spawn: pid=1 pidfd=1 cloexec=1 exited=1 status=0
 */

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef CLONE_PIDFD
#define CLONE_PIDFD 0x00001000
#endif

/*
 * clone(flags, 0, pidfd, 0, 0); in the child, execve(path, argv, envp) if
 * path is set, then exit_group(127), or exit_group(0) at once without path.
 * Returns clone's raw result in the parent.
 */
static long vfork_clone(
    unsigned long flags,
    int* pidfd,
    const char* path,
    char* const* argv,
    char* const* envp) {
  long result;
  register long child_tid __asm__("r10") = 0;
  register long tls __asm__("r8") = 0;
  register const char* exec_path __asm__("r12") = path;
  register char* const* exec_argv __asm__("r13") = argv;
  register char* const* exec_envp __asm__("r14") = envp;
  __asm__ volatile(
      "syscall\n\t"
      "test %%rax, %%rax\n\t"
      "jnz 2f\n\t"
      "test %%r12, %%r12\n\t"
      "jz 1f\n\t"
      "mov %%r12, %%rdi\n\t"
      "mov %%r13, %%rsi\n\t"
      "mov %%r14, %%rdx\n\t"
      "mov $59, %%eax\n\t"
      "syscall\n\t"
      "mov $127, %%edi\n\t"
      "mov $231, %%eax\n\t"
      "syscall\n\t"
      "1:\n\t"
      "xor %%edi, %%edi\n\t"
      "mov $231, %%eax\n\t"
      "syscall\n\t"
      "2:\n\t"
      : "=a"(result)
      : "0"((long)SYS_clone),
        "D"(flags),
        "S"(0L),
        "d"(pidfd),
        "r"(child_tid),
        "r"(tls),
        "r"(exec_path),
        "r"(exec_argv),
        "r"(exec_envp)
      : "rcx", "r11", "memory");
  return result;
}

static int cloexec(int fd) {
  int flags = fcntl(fd, F_GETFD);
  return flags >= 0 && (flags & FD_CLOEXEC) != 0;
}

/* Reaps the SIGCHLD child `pid`: whether it exited, and its status. */
static void reap(long pid, int* exited, int* status) {
  int raw = 0;
  *exited = waitpid((pid_t)pid, &raw, 0) == pid && WIFEXITED(raw);
  *status = *exited ? WEXITSTATUS(raw) : -1;
}

static int probe(void) {
  int pidfd = -1;
  long pid = vfork_clone(CLONE_VFORK | CLONE_VM | CLONE_PIDFD, &pidfd, NULL, NULL, NULL);
  if (pid < 0) {
    printf("probe: clone errno=%s\n", strerrorname_np((int)-pid));
    return 1;
  }
  printf("probe: pid=%d pidfd=%d cloexec=%d\n", pid > 0, pidfd >= 0, cloexec(pidfd));
  return 0;
}

static int spawn(char** envp) {
  int pidfd = -1;
  char* const argv[] = {"/bin/true", NULL};
  long pid = vfork_clone(
      CLONE_VM | CLONE_VFORK | CLONE_PIDFD | SIGCHLD, &pidfd, "/bin/true", argv, envp);
  if (pid < 0) {
    printf("spawn: clone errno=%s\n", strerrorname_np((int)-pid));
    return 1;
  }
  int exited, status;
  int closed = cloexec(pidfd);
  reap(pid, &exited, &status);
  printf(
      "spawn: pid=%d pidfd=%d cloexec=%d exited=%d status=%d\n",
      pid > 0,
      pidfd >= 0,
      closed,
      exited,
      status);
  return 0;
}

static int fork_pidfd(void) {
  int pidfd = -1;
  long pid = syscall(SYS_clone, CLONE_PIDFD | SIGCHLD, 0, &pidfd, 0, 0);
  if (pid < 0) {
    printf("fork: clone errno=%s\n", strerrorname_np(errno));
    return 1;
  }
  if (pid == 0) {
    /* The child's table was copied before the pidfd was installed. */
    _exit(fcntl(pidfd, F_GETFD) < 0 && errno == EBADF ? 7 : 8);
  }
  long signalled = syscall(SYS_pidfd_send_signal, pidfd, 0, NULL, 0);
  int exited, status;
  int closed = cloexec(pidfd);
  reap(pid, &exited, &status);
  printf(
      "fork: pid=%d pidfd=%d cloexec=%d signal0=%ld exited=%d status=%d\n",
      pid > 0,
      pidfd >= 0,
      closed,
      signalled,
      exited,
      status);
  return 0;
}

static int einval(void) {
  int word = -1;
  long settid = syscall(SYS_clone, CLONE_PIDFD | CLONE_PARENT_SETTID | SIGCHLD, 0, &word, 0, 0);
  int settid_errno = errno;
  long detached = syscall(SYS_clone, CLONE_PIDFD | CLONE_DETACHED | SIGCHLD, 0, &word, 0, 0);
  int detached_errno = errno;
  printf(
      "einval: settid=%ld %s detached=%ld %s word=%d\n",
      settid,
      strerrorname_np(settid_errno),
      detached,
      strerrorname_np(detached_errno),
      word);
  return settid == -1 && detached == -1 ? 0 : 1;
}

static int efault(void) {
  long pid = syscall(SYS_clone, CLONE_PIDFD | SIGCHLD, 0, (int*)8, 0, 0);
  int clone_errno = errno;
  /* No child was created, so there is none to wait for. */
  long waited = waitpid(-1, NULL, WNOHANG);
  printf(
      "efault: clone=%ld %s wait=%ld %s\n",
      pid,
      strerrorname_np(clone_errno),
      waited,
      strerrorname_np(errno));
  return pid == -1 ? 0 : 1;
}

int main(int argc, char** argv, char** envp) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s probe|spawn|fork|einval|efault\n", argv[0]);
    return 2;
  }
  setvbuf(stdout, NULL, _IONBF, 0);
  if (strcmp(argv[1], "probe") == 0) {
    return probe();
  }
  if (strcmp(argv[1], "spawn") == 0) {
    return spawn(envp);
  }
  if (strcmp(argv[1], "fork") == 0) {
    return fork_pidfd();
  }
  if (strcmp(argv[1], "einval") == 0) {
    return einval();
  }
  if (strcmp(argv[1], "efault") == 0) {
    return efault();
  }
  fprintf(stderr, "unknown mode %s\n", argv[1]);
  return 2;
}
