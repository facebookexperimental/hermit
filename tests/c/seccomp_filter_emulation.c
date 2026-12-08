/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <pthread.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/*
 * Seccomp filters a guest installs, as Linux applies them (kernel/seccomp.c).
 *
 * Every line this program prints is the same natively and under Hermit, where
 * Detcore keeps the filters itself and runs them at each syscall's entry: the
 * probes libseccomp makes, a filter returning ERRNO(EPERM) for getppid while
 * other calls work, a 64-bit argument match, the instruction pointer a filter
 * sees (just past the syscall instruction), ERRNO(0), TRACE and USER_NOTIF
 * without a tracer or listener (ENOSYS), LOG, the newest filter winning a
 * tie, PR_GET_SECCOMP and the status lines, SECCOMP_FILTER_FLAG_TSYNC (a
 * thread made before the filter gets it; a thread with a filter of its own
 * makes a later TSYNC fail with its thread ID, or ESRCH), and inheritance
 * across fork and execve. No process or thread ID, time or address is
 * printed. It sets no_new_privs first, so it needs no capability.
 */

#ifndef SECCOMP_FILTER_FLAG_TSYNC_ESRCH
#define SECCOMP_FILTER_FLAG_TSYNC_ESRCH (1UL << 4)
#endif
#ifndef SECCOMP_RET_USER_NOTIF
#define SECCOMP_RET_USER_NOTIF 0x7fc00000U
#endif

#if defined(__x86_64__)
#define ARCH_NR AUDIT_ARCH_X86_64
#elif defined(__aarch64__)
#define ARCH_NR AUDIT_ARCH_AARCH64
#else
#error "unsupported architecture"
#endif

#define MAGIC_ENOEXEC 0x0000000100007777ULL
#define MAGIC_TSYNC 0x5555

static int failures = 0;

static void check(int ok, const char* what) {
  printf("%s: %s\n", what, ok ? "ok" : "FAILED");
  if (!ok) {
    failures++;
  }
}

static long sc_seccomp(unsigned op, unsigned flags, void* args) {
  return syscall(SYS_seccomp, op, flags, args);
}

/* Returns `action` for syscall `nr`, allows the rest. */
static int install_one(long nr, unsigned action, unsigned flags, long* ret) {
  struct sock_filter insns[] = {
      BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, arch)),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, ARCH_NR, 1, 0),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
      BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, (unsigned)nr, 0, 1),
      BPF_STMT(BPF_RET | BPF_K, action),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
  };
  struct sock_fprog prog = {sizeof(insns) / sizeof(insns[0]), insns};
  *ret = sc_seccomp(SECCOMP_SET_MODE_FILTER, flags, &prog);
  return *ret == 0;
}

static int errno_of(long ret, int expected) {
  return ret == -1 && errno == expected;
}

static int status_line_is(const char* name, const char* value) {
  FILE* f = fopen("/proc/self/status", "r");
  if (!f) {
    return 0;
  }
  char line[256];
  size_t len = strlen(name);
  int found = 0;
  while (fgets(line, sizeof line, f)) {
    if (strncmp(line, name, len) == 0 && line[len] == ':') {
      char* v = line + len + 1;
      while (*v == '\t' || *v == ' ') {
        v++;
      }
      v[strcspn(v, "\n")] = 0;
      found = strcmp(v, value) == 0;
      if (!found) {
        printf("  %s is %s\n", name, v);
      }
    }
  }
  fclose(f);
  return found;
}

/* The checks an exec'd image makes: the filters survived execve. */
static int exec_child(void) {
  errno = 0;
  check(errno_of(syscall(SYS_getppid), EPERM), "exec child: getppid still EPERM");
  check(prctl(PR_GET_SECCOMP, 0, 0, 0, 0) == 2, "exec child: PR_GET_SECCOMP is 2");
  check(prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 1, "exec child: no_new_privs kept");
  return failures == 0 ? 0 : 1;
}

static int to_thread[2], to_main[2];

static void* tsync_thread(void* unused) {
  (void)unused;
  char c;
  long ret;
  if (read(to_thread[0], &c, 1) != 1) {
    return NULL;
  }
  /* The main thread's TSYNC filter reached this thread. */
  errno = 0;
  check(
      errno_of(syscall(SYS_getpgid, MAGIC_TSYNC), EACCES),
      "tsync: the other thread has the filter");
  /* A filter of this thread's own makes the next TSYNC fail. */
  check(
      install_one(SYS_getpriority, SECCOMP_RET_ERRNO | E2BIG, 0, &ret),
      "tsync: the other thread installs its own filter");
  pid_t tid = (pid_t)syscall(SYS_gettid);
  if (write(to_main[1], &tid, sizeof tid) != sizeof tid) {
    return NULL;
  }
  if (read(to_thread[0], &c, 1) != 1) {
    return NULL;
  }
  return NULL;
}

int main(int argc, char** argv) {
  setvbuf(stdout, NULL, _IONBF, 0);
  if (argc > 1 && strcmp(argv[1], "exec-child") == 0) {
    return exec_child();
  }
  long ret;

  check(prctl(PR_GET_SECCOMP, 0, 0, 0, 0) == 0, "PR_GET_SECCOMP is 0 before any filter");
  check(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0, "PR_SET_NO_NEW_PRIVS");
  check(prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 1, "PR_GET_NO_NEW_PRIVS is 1");
  errno = 0;
  check(
      errno_of(prctl(PR_SET_NO_NEW_PRIVS, 2, 0, 0, 0), EINVAL),
      "PR_SET_NO_NEW_PRIVS 2 is EINVAL");

  /* libseccomp's probes: a known flag with no program faults, an unknown one
   * is EINVAL; strict mode with flags is EINVAL. */
  errno = 0;
  check(
      errno_of(sc_seccomp(SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC, NULL), EFAULT),
      "TSYNC probe is EFAULT");
  errno = 0;
  check(
      errno_of(sc_seccomp(SECCOMP_SET_MODE_FILTER, 1U << 6, NULL), EINVAL),
      "unknown flag is EINVAL");
  errno = 0;
  check(errno_of(sc_seccomp(SECCOMP_SET_MODE_STRICT, 1, NULL), EINVAL), "strict with flags is EINVAL");
  unsigned action = SECCOMP_RET_ERRNO;
  check(sc_seccomp(SECCOMP_GET_ACTION_AVAIL, 0, &action) == 0, "ERRNO is available");
  action = SECCOMP_RET_ALLOW;
  check(sc_seccomp(SECCOMP_GET_ACTION_AVAIL, 0, &action) == 0, "ALLOW is available");

  /* Programs Linux refuses. */
  struct sock_filter bad_opcode[] = {
      BPF_STMT(BPF_LD | BPF_H | BPF_ABS, 0),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
  };
  struct sock_fprog bad = {2, bad_opcode};
  errno = 0;
  check(errno_of(sc_seccomp(SECCOMP_SET_MODE_FILTER, 0, &bad), EINVAL), "a half-word load is EINVAL");
  struct sock_fprog empty = {0, bad_opcode};
  errno = 0;
  check(errno_of(sc_seccomp(SECCOMP_SET_MODE_FILTER, 0, &empty), EINVAL), "an empty program is EINVAL");
  struct sock_fprog unmapped = {2, (struct sock_filter*)8};
  errno = 0;
  check(
      errno_of(sc_seccomp(SECCOMP_SET_MODE_FILTER, 0, &unmapped), EFAULT),
      "an unreadable program is EFAULT");
  check(prctl(PR_GET_SECCOMP, 0, 0, 0, 0) == 0, "no filter installed by the refused ones");

  /* ERRNO(EPERM) for getppid, through seccomp(2); other calls work. */
  check(install_one(SYS_getppid, SECCOMP_RET_ERRNO | EPERM, 0, &ret), "install ERRNO(EPERM) for getppid");
  errno = 0;
  check(errno_of(syscall(SYS_getppid), EPERM), "getppid is EPERM");
  check(syscall(SYS_getpid) > 0, "getpid works");
  check(prctl(PR_GET_SECCOMP, 0, 0, 0, 0) == 2, "PR_GET_SECCOMP is 2");
  check(status_line_is("Seccomp", "2"), "status Seccomp is 2");
  check(status_line_is("Seccomp_filters", "1"), "status Seccomp_filters is 1");
  check(status_line_is("NoNewPrivs", "1"), "status NoNewPrivs is 1");
  errno = 0;
  check(errno_of(sc_seccomp(SECCOMP_SET_MODE_STRICT, 0, NULL), EINVAL), "strict in filter mode is EINVAL");

  /* A 64-bit argument, through prctl(PR_SET_SECCOMP). */
  struct sock_filter arg_insns[] = {
      BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpgid, 0, 5),
      BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, args[0])),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, (unsigned)MAGIC_ENOEXEC, 0, 3),
      BPF_STMT(
          BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, args[0]) + 4),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, (unsigned)(MAGIC_ENOEXEC >> 32), 0, 1),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | ENOEXEC),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
  };
  struct sock_fprog arg_prog = {sizeof(arg_insns) / sizeof(arg_insns[0]), arg_insns};
  check(prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &arg_prog, 0, 0) == 0, "prctl installs an argument filter");
  errno = 0;
  check(errno_of(syscall(SYS_getpgid, MAGIC_ENOEXEC), ENOEXEC), "getpgid of the magic is ENOEXEC");
  errno = 0;
  check(errno_of(syscall(SYS_getpgid, (uint32_t)MAGIC_ENOEXEC), ESRCH), "the low half alone is not matched");
  /* 0 where the group leader is outside the caller's PID namespace. */
  check(syscall(SYS_getpgid, 0) >= 0, "getpgid(0) works");

#if defined(__x86_64__)
  /* The instruction pointer a filter sees: just past the syscall. */
  struct sock_filter ip_insns[] = {
      BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getsid, 0, 5),
      BPF_STMT(
          BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, instruction_pointer)),
      BPF_STMT(BPF_ALU | BPF_AND | BPF_K, 0x7ff),
      BPF_STMT(BPF_ALU | BPF_ADD | BPF_K, 1),
      BPF_STMT(BPF_ALU | BPF_OR | BPF_K, SECCOMP_RET_ERRNO),
      BPF_STMT(BPF_RET | BPF_A, 0),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
  };
  struct sock_fprog ip_prog = {sizeof(ip_insns) / sizeof(ip_insns[0]), ip_insns};
  check(sc_seccomp(SECCOMP_SET_MODE_FILTER, 0, &ip_prog) == 0, "install an instruction-pointer filter");
  long ip_ret;
  uintptr_t after;
  __asm__ volatile("lea 1f(%%rip), %1\n\tsyscall\n1:"
                   : "=a"(ip_ret), "=&r"(after)
                   : "a"((long)SYS_getsid), "D"(0L)
                   : "rcx", "r11", "memory");
  check(ip_ret == -(long)((after & 0x7ff) + 1), "the filter sees the address past the syscall");
#endif

  /* ERRNO(0): skipped, returns 0. TRACE and USER_NOTIF with no tracer or
   * listener: ENOSYS. LOG: runs. */
  check(install_one(SYS_getpgrp, SECCOMP_RET_ERRNO | 0, 0, &ret), "install ERRNO(0) for getpgrp");
  check(syscall(SYS_getpgrp) == 0, "getpgrp returns 0 without running");
  check(install_one(SYS_getitimer, SECCOMP_RET_TRACE | 3, 0, &ret), "install TRACE for getitimer");
  errno = 0;
  check(errno_of(syscall(SYS_getitimer, 0, NULL), ENOSYS), "TRACE with no tracer is ENOSYS");
  check(install_one(SYS_sysinfo, SECCOMP_RET_USER_NOTIF, 0, &ret), "install USER_NOTIF for sysinfo");
  errno = 0;
  check(errno_of(syscall(SYS_sysinfo, NULL), ENOSYS), "USER_NOTIF with no listener is ENOSYS");
  check(
      install_one(SYS_umask, SECCOMP_RET_LOG, SECCOMP_FILTER_FLAG_LOG | SECCOMP_FILTER_FLAG_SPEC_ALLOW, &ret),
      "install LOG for umask, with LOG and SPEC_ALLOW");
  check(syscall(SYS_umask, 022) >= 0, "LOG runs umask");

  /* Two filters return ERRNO for times: the newest one's datum wins. */
  check(install_one(SYS_times, SECCOMP_RET_ERRNO | 5, 0, &ret), "install ERRNO(5) for times");
  check(install_one(SYS_times, SECCOMP_RET_ERRNO | 7, 0, &ret), "install ERRNO(7) for times");
  errno = 0;
  check(errno_of(syscall(SYS_times, NULL), 7), "the newest filter wins the tie");

  /* TSYNC: a thread made before the filter gets it. */
  pthread_t thread;
  if (pipe(to_thread) || pipe(to_main) || pthread_create(&thread, NULL, tsync_thread, NULL)) {
    printf("thread setup failed\n");
    return 2;
  }
  pid_t other;
  {
    struct sock_filter t_insns[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpgid, 0, 3),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, args[0])),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, MAGIC_TSYNC, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EACCES),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog t_prog = {sizeof(t_insns) / sizeof(t_insns[0]), t_insns};
    check(sc_seccomp(SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC, &t_prog) == 0, "TSYNC install");
  }
  if (write(to_thread[1], "g", 1) != 1 || read(to_main[0], &other, sizeof other) != sizeof other) {
    printf("thread handshake failed\n");
    return 2;
  }
  long tsync_ret = 0;
  install_one(SYS_getpriority, SECCOMP_RET_ERRNO | ENOMSG, SECCOMP_FILTER_FLAG_TSYNC, &tsync_ret);
  check(tsync_ret == other, "TSYNC fails with the diverged thread's ID");
  errno = 0;
  install_one(
      SYS_getpriority, SECCOMP_RET_ERRNO | ENOMSG,
      SECCOMP_FILTER_FLAG_TSYNC | SECCOMP_FILTER_FLAG_TSYNC_ESRCH, &tsync_ret);
  check(tsync_ret == -1 && errno == ESRCH, "with TSYNC_ESRCH it is ESRCH");
  if (write(to_thread[1], "g", 1) != 1) {
    return 2;
  }
  pthread_join(thread, NULL);

  /* Inheritance across fork, then execve. */
  pid_t child = fork();
  if (child == 0) {
    errno = 0;
    int ok = errno_of(syscall(SYS_getppid), EPERM);
    printf("fork child: getppid is EPERM: %s\n", ok ? "ok" : "FAILED");
    char* args[] = {argv[0], "exec-child", NULL};
    execv("/proc/self/exe", args);
    printf("execv failed: %d\n", errno);
    _exit(3);
  }
  int status = 0;
  waitpid(child, &status, 0);
  check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "fork and exec children kept the filters");

  printf("seccomp filter emulation: %s\n", failures == 0 ? "all ok" : "FAILURES");
  return failures == 0 ? EXIT_SUCCESS : EXIT_FAILURE;
}
