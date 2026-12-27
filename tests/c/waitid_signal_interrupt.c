/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Blocking `waitid` and `wait4` have signal-sensitive contracts covered here:
 * an interrupt must make progress and run its handler, SA_RESTART must run the
 * handler before resuming the wait, non-interrupting default dispositions must
 * not interrupt,
 * blocked signals must remain pending, and an already-ready child status must
 * win when SIGCHLD is pending at the same scheduling boundary.
 */

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <ucontext.h>
#include <unistd.h>

static volatile sig_atomic_t handler_ran;
static volatile sig_atomic_t handler_target;
static volatile sig_atomic_t handler_expected_wait_target;
static volatile sig_atomic_t handler_replacement_wait_target;
static volatile sig_atomic_t handler_wait_uses_wait4;
static volatile sig_atomic_t handler_saw_expected_wait_target;
static volatile sig_atomic_t restart_handler_ran;
static volatile sig_atomic_t interrupt_handler_ran;

static void on_signal(int signum) {
  (void)signum;
  handler_ran = 1;
}

static void on_signal_kill_target(int signum) {
  (void)signum;
  handler_ran = 1;
  if (handler_target > 0) {
    kill((pid_t)handler_target, SIGKILL);
  }
}

static void on_restart_signal(int signum) {
  (void)signum;
  restart_handler_ran = 1;
}

static void on_interrupt_signal(int signum) {
  (void)signum;
  interrupt_handler_ran = 1;
}

static void note_signal_wait_target(ucontext_t* signal_context) {
  greg_t target = signal_context->uc_mcontext
                      .gregs[handler_wait_uses_wait4 ? REG_RDI : REG_RSI];
  handler_saw_expected_wait_target =
      target == (greg_t)handler_expected_wait_target;
}

static void
on_signal_observe_wait_target(int signum, siginfo_t* info, void* context) {
  (void)signum;
  (void)info;
  handler_ran = 1;
  note_signal_wait_target((ucontext_t*)context);
}

static void
on_signal_change_wait_context(int signum, siginfo_t* info, void* context) {
  (void)signum;
  (void)info;
  handler_ran = 1;
  ucontext_t* signal_context = (ucontext_t*)context;
  note_signal_wait_target(signal_context);
  signal_context->uc_mcontext.gregs[REG_RAX] = -EINTR;
  signal_context->uc_mcontext.gregs[REG_RIP] += 2;
}

static void
on_signal_change_wait_target(int signum, siginfo_t* info, void* context) {
  (void)signum;
  (void)info;
  handler_ran = 1;
  ucontext_t* signal_context = (ucontext_t*)context;
  note_signal_wait_target(signal_context);
  signal_context->uc_mcontext
      .gregs[handler_wait_uses_wait4 ? REG_RDI : REG_RSI] =
      (greg_t)handler_replacement_wait_target;
  if (handler_replacement_wait_target > 0) {
    kill((pid_t)handler_replacement_wait_target, SIGKILL);
  }
}

static int signal_interrupt(int use_wait4) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_sigaction = on_signal_observe_wait_target;
  sigemptyset(&action.sa_mask);
  action.sa_flags = SA_SIGINFO; /* deliberately NOT SA_RESTART */
  if (sigaction(SIGALRM, &action, NULL) != 0) {
    printf("waitid-signal-interrupt-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  pid_t child = fork();
  if (child < 0) {
    printf("waitid-signal-interrupt-setup-failed fork errno=%d\n", errno);
    return 1;
  }
  if (child == 0) {
    /* Never exits on its own, so the parent's wait condition stays unsatisfied
     * and only the signal can end the wait. */
    for (;;) {
      pause();
    }
  }

  handler_expected_wait_target = (sig_atomic_t)child;
  handler_wait_uses_wait4 = use_wait4;
  siginfo_t info;
  memset(&info, 0, sizeof info);
  int status = 0;
  alarm(1);
  int rc = use_wait4 ? waitpid(child, &status, 0)
                     : waitid(P_PID, child, &info, WEXITED);
  int saved_errno = errno;
  alarm(0);

  printf(
      use_wait4
          ? "wait4-signal-interrupt rc=%d errno=%d handler=%d target-match=%d\n"
          : "waitid-signal-interrupt rc=%d errno=%d handler=%d target-match=%d\n",
      rc,
      rc < 0 ? saved_errno : 0,
      (int)handler_ran,
      (int)handler_saw_expected_wait_target);

  kill(child, SIGKILL);
  waitpid(child, &status, 0);
  printf(
      use_wait4 ? "wait4-signal-interrupt-done\n"
                : "waitid-signal-interrupt-done\n");
  return rc == -1 && saved_errno == EINTR && handler_ran &&
          handler_saw_expected_wait_target
      ? 0
      : 2;
}

static int child_ready_wins(int use_wait4) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_handler = on_signal;
  sigemptyset(&action.sa_mask);
  action.sa_flags = 0; /* deliberately NOT SA_RESTART */
  if (sigaction(SIGCHLD, &action, NULL) != 0) {
    printf("waitid-ready-wins-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  pid_t child = fork();
  if (child < 0) {
    printf("waitid-ready-wins-setup-failed fork errno=%d\n", errno);
    return 1;
  }
  if (child == 0) {
    // Give the parent time to enter waitid. The resulting child exit makes
    // SIGCHLD pending at the same scheduler boundary at which the child's
    // wait status becomes observable.
    const struct timespec delay = {.tv_sec = 0, .tv_nsec = 20 * 1000 * 1000};
    struct timespec remaining = delay;
    while (nanosleep(&remaining, &remaining) != 0 && errno == EINTR) {
    }
    _exit(23);
  }

  siginfo_t info;
  memset(&info, 0, sizeof info);
  int status = 0;
  errno = 0;
  int rc = use_wait4 ? waitpid(child, &status, 0)
                     : waitid(P_PID, child, &info, WEXITED);
  int saved_errno = errno;

  if (use_wait4) {
    printf(
        "wait4-ready-wins rc-ok=%d errno=%d handler=%d pid-match=%d exited=%d status=%d\n",
        rc >= 0,
        rc < 0 ? saved_errno : 0,
        (int)handler_ran,
        rc == child,
        WIFEXITED(status),
        WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  } else {
    printf(
        "waitid-ready-wins rc=%d errno=%d handler=%d pid-match=%d code=%d status=%d\n",
        rc,
        rc < 0 ? saved_errno : 0,
        (int)handler_ran,
        info.si_pid == child,
        info.si_code,
        info.si_status);
  }

  int correct = use_wait4
      ? rc == child && WIFEXITED(status) && WEXITSTATUS(status) == 23
      : rc == 0 && info.si_pid == child && info.si_code == CLD_EXITED &&
          info.si_status == 23;
  if (!correct) {
    // The rejected implementation reaches this path: it observes SIGCHLD and
    // returns EINTR without first polling the now-ready child status.
    waitpid(child, NULL, 0);
    return 2;
  }
  return 0;
}

static int signal_restart(int use_wait4) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_handler = on_signal;
  sigemptyset(&action.sa_mask);
  action.sa_flags = SA_RESTART;
  if (sigaction(SIGALRM, &action, NULL) != 0) {
    printf("waitid-signal-restart-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  pid_t child = fork();
  if (child < 0) {
    printf("waitid-signal-restart-setup-failed fork errno=%d\n", errno);
    return 1;
  }
  if (child == 0) {
    sleep(2);
    _exit(17);
  }

  siginfo_t info;
  memset(&info, 0, sizeof info);
  int status = 0;
  alarm(1);
  int rc = use_wait4 ? waitpid(child, &status, 0)
                     : waitid(P_PID, child, &info, WEXITED);
  int saved_errno = errno;
  alarm(0);
  if (use_wait4) {
    printf(
        "wait4-signal-restart rc-ok=%d errno=%d handler=%d pid-match=%d exited=%d status=%d\n",
        rc >= 0,
        rc < 0 ? saved_errno : 0,
        (int)handler_ran,
        rc == child,
        WIFEXITED(status),
        WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  } else {
    printf(
        "waitid-signal-restart rc=%d errno=%d handler=%d pid-match=%d code=%d status=%d\n",
        rc,
        rc < 0 ? saved_errno : 0,
        (int)handler_ran,
        info.si_pid == child,
        info.si_code,
        info.si_status);
  }

  int correct = use_wait4
      ? rc == child && WIFEXITED(status) && WEXITSTATUS(status) == 17
      : rc == 0 && info.si_pid == child && info.si_code == CLD_EXITED &&
          info.si_status == 17;
  if (!correct) {
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
    return 2;
  }
  if (!handler_ran) {
    return 3;
  }
  return 0;
}

static int signal_restart_handler_makes_child_waitable(int use_wait4) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_handler = on_signal_kill_target;
  sigemptyset(&action.sa_mask);
  action.sa_flags = SA_RESTART;
  if (sigaction(SIGALRM, &action, NULL) != 0) {
    printf("wait-restart-handler-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  pid_t child = fork();
  if (child < 0) {
    printf("wait-restart-handler-setup-failed fork errno=%d\n", errno);
    return 1;
  }
  if (child == 0) {
    for (;;) {
      pause();
    }
  }

  handler_target = (sig_atomic_t)child;
  siginfo_t info;
  memset(&info, 0, sizeof info);
  int status = 0;
  alarm(1);
  int rc = use_wait4 ? waitpid(child, &status, 0)
                     : waitid(P_PID, child, &info, WEXITED);
  int saved_errno = errno;
  alarm(0);
  handler_target = 0;

  if (use_wait4) {
    printf(
        "wait4-restart-handler rc-ok=%d errno=%d handler=%d pid-match=%d signaled=%d signal=%d\n",
        rc >= 0,
        rc < 0 ? saved_errno : 0,
        (int)handler_ran,
        rc == child,
        WIFSIGNALED(status),
        WIFSIGNALED(status) ? WTERMSIG(status) : 0);
  } else {
    printf(
        "waitid-restart-handler rc=%d errno=%d handler=%d pid-match=%d code=%d status=%d\n",
        rc,
        rc < 0 ? saved_errno : 0,
        (int)handler_ran,
        info.si_pid == child,
        info.si_code,
        info.si_status);
  }

  int correct = use_wait4
      ? rc == child && WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL
      : rc == 0 && info.si_pid == child && info.si_code == CLD_KILLED &&
          info.si_status == SIGKILL;
  if (!correct) {
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
    return 2;
  }
  return handler_ran ? 0 : 3;
}

static int signal_restart_then_interrupt(int use_wait4) {
  struct sigaction restart_action;
  memset(&restart_action, 0, sizeof restart_action);
  restart_action.sa_handler = on_restart_signal;
  sigemptyset(&restart_action.sa_mask);
  restart_action.sa_flags = SA_RESTART;
  struct sigaction interrupt_action;
  memset(&interrupt_action, 0, sizeof interrupt_action);
  interrupt_action.sa_handler = on_interrupt_signal;
  sigemptyset(&interrupt_action.sa_mask);
  if (sigaction(SIGUSR1, &restart_action, NULL) != 0 ||
      sigaction(SIGUSR2, &interrupt_action, NULL) != 0) {
    printf(
        "wait-restart-then-interrupt-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  pid_t target = fork();
  if (target < 0) {
    printf(
        "wait-restart-then-interrupt-setup-failed target-fork errno=%d\n",
        errno);
    return 1;
  }
  if (target == 0) {
    for (;;) {
      pause();
    }
  }

  pid_t parent = getpid();
  pid_t signaler = fork();
  if (signaler < 0) {
    printf(
        "wait-restart-then-interrupt-setup-failed signaler-fork errno=%d\n",
        errno);
    kill(target, SIGKILL);
    waitpid(target, NULL, 0);
    return 1;
  }
  if (signaler == 0) {
    const struct timespec first_delay = {
        .tv_sec = 0, .tv_nsec = 20 * 1000 * 1000};
    nanosleep(&first_delay, NULL);
    if (kill(parent, SIGUSR1) != 0) {
      _exit(1);
    }
    const struct timespec second_delay = {
        .tv_sec = 0, .tv_nsec = 100 * 1000 * 1000};
    nanosleep(&second_delay, NULL);
    if (kill(parent, SIGUSR2) != 0) {
      _exit(2);
    }
    for (;;) {
      pause();
    }
  }

  siginfo_t info;
  memset(&info, 0, sizeof info);
  int status = 0;
  errno = 0;
  int rc = use_wait4 ? waitpid(target, &status, 0)
                     : waitid(P_PID, target, &info, WEXITED);
  int saved_errno = errno;
  int target_live = kill(target, 0) == 0;
  int sender_live = kill(signaler, 0) == 0;
  printf(
      use_wait4
          ? "wait4-restart-then-interrupt rc=%d errno=%d restart-handler=%d interrupt-handler=%d target-live=%d sender-live=%d\n"
          : "waitid-restart-then-interrupt rc=%d errno=%d restart-handler=%d interrupt-handler=%d target-live=%d sender-live=%d\n",
      rc,
      rc < 0 ? saved_errno : 0,
      (int)restart_handler_ran,
      (int)interrupt_handler_ran,
      target_live,
      sender_live);

  kill(signaler, SIGKILL);
  kill(target, SIGKILL);
  waitpid(signaler, NULL, 0);
  waitpid(target, NULL, 0);
  return rc == -1 && saved_errno == EINTR && restart_handler_ran &&
          interrupt_handler_ran && target_live && sender_live
      ? 0
      : 2;
}

static int signal_restart_handler_changes_context(int use_wait4) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_sigaction = on_signal_change_wait_context;
  sigemptyset(&action.sa_mask);
  action.sa_flags = SA_RESTART | SA_SIGINFO;
  if (sigaction(SIGALRM, &action, NULL) != 0) {
    printf("wait-restart-context-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  pid_t child = fork();
  if (child < 0) {
    printf("wait-restart-context-setup-failed fork errno=%d\n", errno);
    return 1;
  }
  if (child == 0) {
    for (;;) {
      pause();
    }
  }

  handler_expected_wait_target = (sig_atomic_t)child;
  handler_wait_uses_wait4 = use_wait4;
  siginfo_t info;
  memset(&info, 0, sizeof info);
  int status = 0;
  alarm(1);
  errno = 0;
  int rc = use_wait4 ? waitpid(child, &status, 0)
                     : waitid(P_PID, child, &info, WEXITED);
  int saved_errno = errno;
  alarm(0);
  printf(
      use_wait4
          ? "wait4-restart-context rc=%d errno=%d handler=%d target-match=%d\n"
          : "waitid-restart-context rc=%d errno=%d handler=%d target-match=%d\n",
      rc,
      rc < 0 ? saved_errno : 0,
      (int)handler_ran,
      (int)handler_saw_expected_wait_target);

  kill(child, SIGKILL);
  waitpid(child, NULL, 0);
  return rc == -1 && saved_errno == EINTR && handler_ran &&
          handler_saw_expected_wait_target
      ? 0
      : 2;
}

static int signal_restart_handler_changes_wait_target(int use_wait4) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_sigaction = on_signal_change_wait_target;
  sigemptyset(&action.sa_mask);
  action.sa_flags = SA_RESTART | SA_SIGINFO;
  if (sigaction(SIGALRM, &action, NULL) != 0) {
    printf("wait-restart-target-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  pid_t original = fork();
  if (original < 0) {
    printf("wait-restart-target-setup-failed original-fork errno=%d\n", errno);
    return 1;
  }
  if (original == 0) {
    for (;;) {
      pause();
    }
  }

  pid_t replacement = fork();
  if (replacement < 0) {
    printf(
        "wait-restart-target-setup-failed replacement-fork errno=%d\n", errno);
    kill(original, SIGKILL);
    waitpid(original, NULL, 0);
    return 1;
  }
  if (replacement == 0) {
    for (;;) {
      pause();
    }
  }

  handler_expected_wait_target = (sig_atomic_t)original;
  handler_replacement_wait_target = (sig_atomic_t)replacement;
  handler_wait_uses_wait4 = use_wait4;
  siginfo_t info;
  memset(&info, 0, sizeof info);
  int status = 0;
  alarm(1);
  errno = 0;
  int rc = use_wait4 ? waitpid(original, &status, 0)
                     : waitid(P_PID, original, &info, WEXITED);
  int saved_errno = errno;
  alarm(0);
  int original_live = kill(original, 0) == 0;

  if (use_wait4) {
    printf(
        "wait4-restart-target rc-ok=%d errno=%d handler=%d target-match=%d replacement-match=%d signaled=%d signal=%d original-live=%d\n",
        rc >= 0,
        rc < 0 ? saved_errno : 0,
        (int)handler_ran,
        (int)handler_saw_expected_wait_target,
        rc == replacement,
        WIFSIGNALED(status),
        WIFSIGNALED(status) ? WTERMSIG(status) : 0,
        original_live);
  } else {
    printf(
        "waitid-restart-target rc=%d errno=%d handler=%d target-match=%d replacement-match=%d code=%d status=%d original-live=%d\n",
        rc,
        rc < 0 ? saved_errno : 0,
        (int)handler_ran,
        (int)handler_saw_expected_wait_target,
        info.si_pid == replacement,
        info.si_code,
        info.si_status,
        original_live);
  }

  kill(original, SIGKILL);
  waitpid(original, NULL, 0);
  int correct = use_wait4
      ? rc == replacement && WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL
      : rc == 0 && info.si_pid == replacement && info.si_code == CLD_KILLED &&
          info.si_status == SIGKILL;
  return correct && handler_ran && handler_saw_expected_wait_target &&
          original_live
      ? 0
      : 2;
}

static int default_disposition_does_not_interrupt(int use_wait4, int signum) {
  pid_t target = fork();
  if (target < 0) {
    printf(
        "wait-default-disposition-setup-failed target-fork errno=%d\n", errno);
    return 1;
  }
  if (target == 0) {
    for (;;) {
      pause();
    }
  }

  pid_t parent = getpid();
  pid_t signaler = fork();
  if (signaler < 0) {
    printf(
        "wait-default-disposition-setup-failed signaler-fork errno=%d\n",
        errno);
    kill(target, SIGKILL);
    waitpid(target, NULL, 0);
    return 1;
  }
  if (signaler == 0) {
    const struct timespec delay = {.tv_sec = 0, .tv_nsec = 20 * 1000 * 1000};
    nanosleep(&delay, NULL);
    if (kill(parent, signum) != 0) {
      _exit(1);
    }
    const struct timespec target_delay = {
        .tv_sec = 0, .tv_nsec = 100 * 1000 * 1000};
    nanosleep(&target_delay, NULL);
    if (kill(target, SIGKILL) != 0) {
      _exit(2);
    }
    for (;;) {
      pause();
    }
  }

  siginfo_t info;
  memset(&info, 0, sizeof info);
  int status = 0;
  errno = 0;
  int rc = use_wait4 ? waitpid(target, &status, 0)
                     : waitid(P_PID, target, &info, WEXITED);
  int saved_errno = errno;
  int sender_live = kill(signaler, 0) == 0;

  if (use_wait4) {
    printf(
        "wait4-default-disposition signal=%d rc-ok=%d errno=%d pid-match=%d signaled=%d signal-status=%d sender-live=%d\n",
        signum,
        rc >= 0,
        rc < 0 ? saved_errno : 0,
        rc == target,
        WIFSIGNALED(status),
        WIFSIGNALED(status) ? WTERMSIG(status) : 0,
        sender_live);
  } else {
    printf(
        "waitid-default-disposition signal=%d rc=%d errno=%d pid-match=%d code=%d signal-status=%d sender-live=%d\n",
        signum,
        rc,
        rc < 0 ? saved_errno : 0,
        info.si_pid == target,
        info.si_code,
        info.si_status,
        sender_live);
  }

  kill(signaler, SIGKILL);
  waitpid(signaler, NULL, 0);
  int correct = use_wait4
      ? rc == target && WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL
      : rc == 0 && info.si_pid == target && info.si_code == CLD_KILLED &&
          info.si_status == SIGKILL;
  return correct && sender_live ? 0 : 2;
}

static int legacy_waitid_signal(int options) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_handler = on_signal;
  sigemptyset(&action.sa_mask);
  action.sa_flags = 0; /* deliberately NOT SA_RESTART */
  if (sigaction(SIGALRM, &action, NULL) != 0) {
    printf("waitid-legacy-signal-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  pid_t child = fork();
  if (child < 0) {
    printf("waitid-legacy-signal-setup-failed fork errno=%d\n", errno);
    return 1;
  }
  if (child == 0) {
    for (;;) {
      pause();
    }
  }

  siginfo_t info;
  memset(&info, 0, sizeof info);
  errno = 0;
  alarm(1);
  int rc = waitid(P_PID, child, &info, options);
  int saved_errno = errno;
  alarm(0);

  if (options == WSTOPPED) {
    printf(
        "waitid-wstopped-signal-interrupt rc=%d errno=%d handler=%d\n",
        rc,
        rc < 0 ? saved_errno : 0,
        (int)handler_ran);
  } else {
    printf(
        "waitid-wcontinued-signal-interrupt rc=%d errno=%d handler=%d\n",
        rc,
        rc < 0 ? saved_errno : 0,
        (int)handler_ran);
  }

  kill(child, SIGKILL);
  waitpid(child, NULL, 0);
  return rc == -1 && saved_errno == EINTR && handler_ran ? 0 : 2;
}

static int legacy_waitid_signal_context(int options) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_sigaction = on_signal_change_wait_context;
  sigemptyset(&action.sa_mask);
  action.sa_flags = SA_RESTART | SA_SIGINFO;
  if (sigaction(SIGALRM, &action, NULL) != 0) {
    printf("waitid-legacy-context-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  pid_t child = fork();
  if (child < 0) {
    printf("waitid-legacy-context-setup-failed fork errno=%d\n", errno);
    return 1;
  }
  if (child == 0) {
    for (;;) {
      pause();
    }
  }

  handler_expected_wait_target = (sig_atomic_t)child;
  handler_wait_uses_wait4 = 0;
  siginfo_t info;
  memset(&info, 0, sizeof info);
  errno = 0;
  alarm(1);
  int rc = waitid(P_PID, child, &info, options);
  int saved_errno = errno;
  alarm(0);

  printf(
      options == WSTOPPED
          ? "waitid-wstopped-signal-context rc=%d errno=%d handler=%d target-match=%d\n"
          : "waitid-wcontinued-signal-context rc=%d errno=%d handler=%d target-match=%d\n",
      rc,
      rc < 0 ? saved_errno : 0,
      (int)handler_ran,
      (int)handler_saw_expected_wait_target);

  kill(child, SIGKILL);
  waitpid(child, NULL, 0);
  return rc == -1 && saved_errno == EINTR && handler_ran &&
          handler_saw_expected_wait_target
      ? 0
      : 2;
}

static int live_sibling_signal(int mode) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_handler = on_signal;
  sigemptyset(&action.sa_mask);
  action.sa_flags = mode == 1 ? SA_RESTART : 0;
  if (sigaction(SIGUSR1, &action, NULL) != 0 ||
      sigaction(SIGUSR2, &action, NULL) != 0) {
    printf("waitid-live-sibling-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  sigset_t preserve_blocked;
  sigset_t original_mask;
  sigemptyset(&preserve_blocked);
  sigaddset(&preserve_blocked, SIGUSR2);
  if (mode == 2 || mode == 3) {
    sigaddset(&preserve_blocked, SIGUSR1);
  }
  if (sigprocmask(SIG_BLOCK, &preserve_blocked, &original_mask) != 0) {
    printf("waitid-live-sibling-setup-failed sigprocmask errno=%d\n", errno);
    return 1;
  }

  pid_t target = fork();
  if (target < 0) {
    printf("waitid-live-sibling-setup-failed target-fork errno=%d\n", errno);
    sigprocmask(SIG_SETMASK, &original_mask, NULL);
    return 1;
  }
  if (target == 0) {
    if (mode != 0) {
      const struct timespec delay = {.tv_sec = 0, .tv_nsec = 100 * 1000 * 1000};
      nanosleep(&delay, NULL);
      _exit(29);
    }
    for (;;) {
      pause();
    }
  }

  pid_t parent = getpid();
  pid_t signaler = fork();
  if (signaler < 0) {
    printf("waitid-live-sibling-setup-failed signaler-fork errno=%d\n", errno);
    kill(target, SIGKILL);
    waitpid(target, NULL, 0);
    sigprocmask(SIG_SETMASK, &original_mask, NULL);
    return 1;
  }
  if (signaler == 0) {
    const struct timespec delay = {.tv_sec = 0, .tv_nsec = 20 * 1000 * 1000};
    nanosleep(&delay, NULL);
    if (kill(parent, SIGUSR2) != 0 || kill(parent, SIGUSR1) != 0) {
      _exit(0);
    }
    /* Stay live after the independently generated signals. The wait must
     * not rely on sender exit or SIGCHLD to make progress. */
    for (;;) {
      pause();
    }
  }

  siginfo_t info;
  memset(&info, 0, sizeof info);
  int wait_status = 0;
  errno = 0;
  int rc = mode == 3 ? waitpid(target, &wait_status, 0)
                     : waitid(P_PID, target, &info, WEXITED);
  int saved_errno = errno;
  sigset_t current_mask;
  sigprocmask(SIG_BLOCK, NULL, &current_mask);
  sigset_t expected_mask = original_mask;
  sigaddset(&expected_mask, SIGUSR2);
  if (mode == 2 || mode == 3) {
    sigaddset(&expected_mask, SIGUSR1);
  }
  int mask_preserved = 1;
  for (int signum = 1; signum < NSIG; ++signum) {
    if (sigismember(&current_mask, signum) !=
        sigismember(&expected_mask, signum)) {
      mask_preserved = 0;
      break;
    }
  }
  sigset_t pending_signals;
  int signals_pending = sigpending(&pending_signals) == 0 &&
      sigismember(&pending_signals, SIGUSR1) == 1 &&
      sigismember(&pending_signals, SIGUSR2) == 1;
  int sender_live = kill(signaler, 0) == 0;

  int handler_before_restore = handler_ran;
  if (mode == 1) {
    printf(
        "waitid-live-sibling-restart rc=%d errno=%d handler=%d pid-match=%d code=%d status=%d mask-preserved=%d sender-live=%d\n",
        rc,
        rc < 0 ? saved_errno : 0,
        handler_before_restore,
        info.si_pid == target,
        info.si_code,
        info.si_status,
        mask_preserved,
        sender_live);
  } else if (mode == 2) {
    printf(
        "waitid-live-sibling-blocked rc=%d errno=%d handler=%d pid-match=%d code=%d status=%d mask-preserved=%d sender-live=%d\n",
        rc,
        rc < 0 ? saved_errno : 0,
        handler_before_restore,
        info.si_pid == target,
        info.si_code,
        info.si_status,
        mask_preserved,
        sender_live);
  } else if (mode == 3) {
    printf(
        "wait4-live-sibling-blocked rc-ok=%d errno=%d handler=%d pid-match=%d exited=%d status=%d mask-preserved=%d signals-pending=%d sender-live=%d\n",
        rc >= 0,
        rc < 0 ? saved_errno : 0,
        handler_before_restore,
        rc == target,
        WIFEXITED(wait_status),
        WIFEXITED(wait_status) ? WEXITSTATUS(wait_status) : -1,
        mask_preserved,
        signals_pending,
        sender_live);
  } else {
    printf(
        "waitid-live-sibling rc=%d errno=%d handler=%d mask-preserved=%d sender-live=%d\n",
        rc,
        rc < 0 ? saved_errno : 0,
        handler_before_restore,
        mask_preserved,
        sender_live);
  }

  kill(signaler, SIGKILL);
  kill(target, SIGKILL);
  waitpid(signaler, NULL, 0);
  waitpid(target, NULL, 0);
  sigprocmask(SIG_SETMASK, &original_mask, NULL);
  printf(
      mode == 3 ? "wait4-live-sibling-done\n" : "waitid-live-sibling-done\n");

  if (!mask_preserved || !sender_live ||
      ((mode == 2 || mode == 3) ? handler_before_restore
                                : !handler_before_restore)) {
    return 2;
  }
  if (mode == 3) {
    return signals_pending && rc == target && WIFEXITED(wait_status) &&
            WEXITSTATUS(wait_status) == 29
        ? 0
        : 3;
  }
  if (mode != 0) {
    return rc == 0 && info.si_pid == target && info.si_code == CLD_EXITED &&
            info.si_status == 29
        ? 0
        : 3;
  }
  return rc == -1 && saved_errno == EINTR ? 0 : 4;
}

/*
 * A sibling THREAD, not a sibling process. `pthread_kill` lowers to `tgkill`,
 * which is a different Detcore handler from `kill`: an earlier revision of the
 * waitid wakeup notified the scheduler only from `handle_kill`, so a
 * thread-directed signal to a waiter parked on a child that never exits was
 * recorded nowhere and the wait hung forever. Every fixture above sends from a
 * forked PROCESS, which is why none of them could see it.
 */
static pthread_t waitid_waiter_thread;

static void* thread_signaler(void* unused) {
  (void)unused;
  const struct timespec delay = {.tv_sec = 0, .tv_nsec = 150 * 1000 * 1000};
  nanosleep(&delay, NULL);
  pthread_kill(waitid_waiter_thread, SIGUSR1);
  return NULL;
}

static int live_sibling_thread_signal(void) {
  struct sigaction action;
  memset(&action, 0, sizeof action);
  action.sa_handler = on_signal;
  sigemptyset(&action.sa_mask);
  action.sa_flags = 0; /* deliberately NOT SA_RESTART */
  if (sigaction(SIGUSR1, &action, NULL) != 0) {
    printf("waitid-thread-sibling-setup-failed sigaction errno=%d\n", errno);
    return 1;
  }

  pid_t target = fork();
  if (target < 0) {
    printf("waitid-thread-sibling-setup-failed fork errno=%d\n", errno);
    return 1;
  }
  if (target == 0) {
    for (;;) {
      pause();
    }
  }

  waitid_waiter_thread = pthread_self();
  pthread_t signaler;
  if (pthread_create(&signaler, NULL, thread_signaler, NULL) != 0) {
    printf(
        "waitid-thread-sibling-setup-failed pthread_create errno=%d\n", errno);
    kill(target, SIGKILL);
    return 1;
  }

  siginfo_t info;
  memset(&info, 0, sizeof info);
  errno = 0;
  int rc = waitid(P_PID, target, &info, WEXITED);
  int captured = errno;

  printf(
      "waitid-thread-sibling rc=%d errno=%d handler=%d\n",
      rc,
      rc < 0 ? captured : 0,
      handler_ran);

  pthread_join(signaler, NULL);
  kill(target, SIGKILL);
  int status = 0;
  waitpid(target, &status, 0);
  printf("waitid-thread-sibling-done\n");
  return 0;
}

/*
 * Linux's waitid wrapper attempts six zero stores before it returns an
 * error or decides what a signal does to the call. A handler therefore
 * reads zeros rather than the caller's stale bytes, a restarting handler
 * reads them before the re-entry, and a faulting output answers EFAULT
 * instead of restarting. The output may also sit on memory the
 * instrumentation itself uses, which must not cost the guest its signal
 * mask, and a writable mapping past the end of its file must fault
 * without clearing the last accessible byte.
 */
static unsigned char copyout_buffer[128];
static volatile sig_atomic_t copyout_saw[8];
static volatile sig_atomic_t copyout_calls;
static volatile sig_atomic_t copyout_release = -1;

static void on_copyout_signal(int signum) {
  (void)signum;
  copyout_calls++;
  static const int offsets[] = {0, 4, 8, 16, 20, 24};
  for (int i = 0; i < 6; i++) {
    int word;
    memcpy(&word, copyout_buffer + offsets[i], 4);
    copyout_saw[i] = word;
  }
  copyout_saw[6] = copyout_buffer[12];
  copyout_saw[7] = copyout_buffer[127];
  if (copyout_release >= 0) {
    char byte = 1;
    ssize_t written = write(copyout_release, &byte, 1);
    (void)written;
    copyout_release = -1;
  }
}

static int signal_is_blocked_now(int signum) {
  sigset_t mask;
  sigprocmask(SIG_BLOCK, NULL, &mask);
  return sigismember(&mask, signum) == 1;
}

static pid_t copyout_gated_child(int* release) {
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

static int waitid_copyout_mask(void) {
  long page = sysconf(_SC_PAGESIZE);
  sigset_t blocked;
  sigemptyset(&blocked);
  sigaddset(&blocked, SIGUSR1);
  sigprocmask(SIG_BLOCK, &blocked, NULL);
  /*
   * infop at RSP-144, where a ptrace scratch frame keeps the saved mask
   * for an ordinary raw syscall. No children, so the blocking wait
   * answers ECHILD at once; the copyout zeroes that word, and the guest
   * must still have SIGUSR1 blocked afterwards.
   */
  long result = -ECHILD;
  unsigned char fields[32];
  memset(fields, 0xa5, sizeof(fields));
#if defined(__x86_64__)
  /* The sentinel goes in inside the same block, so no call can clobber
   * the frame between filling it and the syscall, and every word has
   * something to lose. */
  __asm__ volatile(
      "lea -144(%%rsp), %%rdi\n\t"
      "mov $32, %%rcx\n\t"
      "mov $0xa5, %%al\n\t"
      "rep stosb\n\t"
      "lea -144(%%rsp), %%rdx\n\t"
      "movl $247, %%eax\n\t" /* SYS_waitid on x86_64 */
      "xorl %%edi, %%edi\n\t" /* P_ALL */
      "xorl %%esi, %%esi\n\t"
      "movl $4, %%r10d\n\t" /* WEXITED */
      "xorl %%r8d, %%r8d\n\t"
      "syscall\n\t"
      : "=a"(result)
      :
      : "rcx", "r11", "rdi", "rsi", "rdx", "r10", "r8", "memory");
  unsigned char* destination = fields;
  size_t length = sizeof(fields);
  __asm__ volatile(
      "lea -144(%%rsp), %%rsi\n\t"
      "rep movsb\n\t"
      : "+D"(destination), "+c"(length)
      :
      : "rsi", "memory");
#else
  /* The aliasing frame is an x86_64 stack layout. Elsewhere the fault
   * case below still runs, and the unit test covers the slot search. */
  memset(fields, 0, sizeof(fields));
#endif
  static const int offsets[] = {0, 4, 8, 16, 20, 24};
  int zeroed = 1;
  for (int i = 0; i < 6; i++) {
    zeroed &= *(int*)(fields + offsets[i]) == 0;
  }
  printf(
      "waitid-copyout-mask-alias errno=%ld blocked=%d zeroed=%d\n", -result,
      signal_is_blocked_now(SIGUSR1), zeroed);
  if (result != -ECHILD || !signal_is_blocked_now(SIGUSR1) || !zeroed) {
    return 2;
  }
  /* The fault path restores the mask too. */
  char* none =
      mmap(NULL, page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  errno = 0;
  long faulted = syscall(SYS_waitid, P_ALL, 0, none, WEXITED, NULL);
  printf(
      "waitid-copyout-mask-efault rc=%ld errno=%d blocked=%d\n", faulted, errno,
      signal_is_blocked_now(SIGUSR1));
  if (faulted != -1 || errno != EFAULT || !signal_is_blocked_now(SIGUSR1)) {
    return 3;
  }
  munmap(none, page);
  sigprocmask(SIG_UNBLOCK, &blocked, NULL);
  return 0;
}

static int waitid_copyout_signals(void) {
  long page = sysconf(_SC_PAGESIZE);
  /* 0: EINTR. 1: SA_RESTART, handler releases the child. 2: EFAULT. */
  for (int trial = 0; trial < 3; trial++) {
    int release;
    pid_t child = copyout_gated_child(&release);
    if (child < 0) {
      return 1;
    }
    memset(copyout_buffer, 0xa5, sizeof(copyout_buffer));
    copyout_calls = 0;
    for (int i = 0; i < 8; i++) {
      copyout_saw[i] = 12345;
    }
    copyout_release = trial == 1 ? release : -1;
    struct sigaction action;
    memset(&action, 0, sizeof action);
    action.sa_handler = on_copyout_signal;
    sigemptyset(&action.sa_mask);
    action.sa_flags = trial == 0 ? 0 : SA_RESTART;
    sigaction(SIGALRM, &action, NULL);
    unsigned char* infop = copyout_buffer;
    char* mapping = NULL;
    if (trial == 2) {
      mapping = mmap(
          NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS,
          -1, 0);
      memset(mapping, 0xa5, page);
      mprotect(mapping + page, page, PROT_NONE);
      infop = (unsigned char*)mapping + page - 2;
    }
    alarm(1);
    errno = 0;
    long result = syscall(SYS_waitid, P_PID, child, infop, WEXITED, NULL);
    int error = errno;
    alarm(0);
    printf(
        "waitid-copyout-signal trial=%d rc=%ld errno=%d calls=%d saw-zero=%d padding=%d tail=%d pid-match=%d status=%d split=%02x\n",
        trial, result, error, (int)copyout_calls,
        !copyout_saw[0] && !copyout_saw[1] && !copyout_saw[2] &&
            !copyout_saw[3] && !copyout_saw[4] && !copyout_saw[5],
        (int)copyout_saw[6], (int)copyout_saw[7],
        *(int*)(copyout_buffer + 16) == child, *(int*)(copyout_buffer + 24),
        infop[0]);
    int correct =
        trial == 0
        ? result == -1 && error == EINTR && copyout_calls == 1 &&
            !copyout_saw[0] && !copyout_saw[3] && !copyout_saw[5] &&
            copyout_saw[6] == 0xa5 && copyout_saw[7] == 0xa5
        : trial == 1
        ? result == 0 && copyout_calls == 1 && !copyout_saw[0] &&
            !copyout_saw[3] && *(int*)(copyout_buffer + 16) == child &&
            *(int*)(copyout_buffer + 24) == 42
        : result == -1 && error == EFAULT && copyout_calls == 1 &&
            infop[0] == 0xa5 && infop[1] == 0xa5;
    if (!correct) {
      return 10 + trial;
    }
    if (trial != 1) {
      char byte = 1;
      if (write(release, &byte, 1) != 1 || waitpid(child, NULL, 0) != child) {
        return 20;
      }
    }
    close(release);
    if (mapping) {
      munmap(mapping, 2 * page);
    }
  }
  return 0;
}

static int waitid_copyout_end_of_file(void) {
  long page = sysconf(_SC_PAGESIZE);
  for (int shared = 0; shared < 2; shared++) {
    int fd = memfd_create("waitid-copyout", 0);
    if (fd < 0 || ftruncate(fd, page) != 0) {
      return 1;
    }
    char* mapping = mmap(
        NULL, 2 * page, PROT_READ | PROT_WRITE,
        shared ? MAP_SHARED : MAP_PRIVATE, fd, 0);
    if (mapping == MAP_FAILED) {
      return 1;
    }
    memset(mapping, 0xa5, page);
    errno = 0;
    long result = syscall(
        SYS_waitid, 3 /* P_PIDFD */, -1, mapping + page - 1, WEXITED | WNOHANG,
        NULL);
    int error = errno;
    int bad = result != -1 || error != EFAULT ||
        (unsigned char)mapping[page - 1] != 0xa5;
    /* The first word fits, so it lands; the split second word does not. */
    errno = 0;
    result = syscall(
        SYS_waitid, 3, -1, mapping + page - 5, WEXITED | WNOHANG, NULL);
    bad |= result != -1 || errno != EFAULT || mapping[page - 5] != 0 ||
        (unsigned char)mapping[page - 1] != 0xa5;
    printf("waitid-copyout-eof shared=%d errno=%d last=%02x\n", shared, error,
           (unsigned char)mapping[page - 1]);
    munmap(mapping, 2 * page);
    close(fd);
    if (bad) {
      return 30 + shared;
    }
  }
  return 0;
}

static int copyout_pidfd;
static int copyout_gate;
static int copyout_ready;

static void* copyout_closer(void* unused) {
  (void)unused;
  /* The waiter writes this byte immediately before it waits, so this
   * thread can't run ahead of the wait itself. There's nothing better to
   * synchronize on: a thread Hermit has parked in a child wait sits in a
   * ptrace stop after rt_sigprocmask rather than in the kernel's do_wait,
   * so /proc would never name SYS_waitid here. The sleep then does what
   * it does in live_sibling_signal, since virtual time doesn't advance
   * across it until the waiter parks, and natively it only has to cover
   * the gap between that byte and the syscall. */
  char ready = 0;
  ssize_t seen = read(copyout_ready, &ready, 1);
  (void)seen;
  close(copyout_ready);
  const struct timespec delay = {.tv_sec = 0, .tv_nsec = 50 * 1000 * 1000};
  nanosleep(&delay, NULL);
  close(copyout_pidfd);
  int pair[2];
  if (pipe(pair) == 0) {
    dup2(pair[0], copyout_pidfd);
    /* The pipe may have taken the freed number itself, in which case
     * pair[0] is the reused descriptor and has to stay open. */
    if (pair[0] != copyout_pidfd) {
      close(pair[0]);
    }
    if (pair[1] != copyout_pidfd) {
      close(pair[1]);
    }
  }
  char byte = 1;
  ssize_t written = write(copyout_gate, &byte, 1);
  (void)written;
  return NULL;
}

/*
 * A sibling closes the pidfd and reuses its number for a pipe while the
 * blocking wait is parked. Linux held the process at entry, so the wait
 * still reports the original child.
 */
static int waitid_copyout_reuse(void) {
  int release;
  pid_t child = copyout_gated_child(&release);
  copyout_pidfd = (int)syscall(SYS_pidfd_open, child, 0);
  copyout_gate = release;
  int ready[2];
  if (child < 0 || copyout_pidfd < 0 || pipe(ready) != 0) {
    return 1;
  }
  copyout_ready = ready[0];
  pthread_t closer;
  if (pthread_create(&closer, NULL, copyout_closer, NULL) != 0) {
    close(ready[0]);
    close(ready[1]);
    return 1;
  }
  unsigned char info[128];
  memset(info, 0xa5, sizeof(info));
  char byte = 1;
  ssize_t written = write(ready[1], &byte, 1);
  (void)written;
  close(ready[1]);
  errno = 0;
  long result =
      syscall(SYS_waitid, 3 /* P_PIDFD */, copyout_pidfd, info, WEXITED, NULL);
  int error = errno;
  pthread_join(closer, NULL);
  printf(
      "waitid-copyout-reuse rc=%ld errno=%d pid-match=%d status=%d padding=%02x\n",
      result, error, *(int*)(info + 16) == child, *(int*)(info + 24), info[12]);
  close(release);
  close(copyout_pidfd);
  return result == 0 && *(int*)(info + 16) == child &&
          *(int*)(info + 24) == 42 && info[12] == 0xa5
      ? 0
      : 40;
}

static int waitid_copyout(void) {
  int result = waitid_copyout_mask();
  if (result == 0) {
    result = waitid_copyout_signals();
  }
  if (result == 0) {
    result = waitid_copyout_end_of_file();
  }
  if (result == 0) {
    result = waitid_copyout_reuse();
  }
  printf("waitid-copyout-done\n");
  return result;
}

/* Keep the run alive: read one byte from the FIFO at `fifo`. The caller holds
 * the FIFO open for reading and writing and never writes it, so the open does
 * not wait and the read waits in the kernel until the run is killed. Reaching
 * the end is a failure. */
static int hold(const char* fifo) {
  int fd = open(fifo, O_RDONLY);
  if (fd < 0) {
    printf("hold-setup-failed open errno=%d\n", errno);
    return 1;
  }
  char byte;
  ssize_t count = read(fd, &byte, 1);
  printf("hold-released count=%zd errno=%d\n", count, count < 0 ? errno : 0);
  return 2;
}

int main(int argc, char** argv) {
  if (argc == 1) {
    return signal_interrupt(0);
  }
  if (argc == 3 && strcmp(argv[1], "--hold") == 0) {
    return hold(argv[2]);
  }
  if (argc == 2 && strcmp(argv[1], "--child-ready-wins") == 0) {
    return child_ready_wins(0);
  }
  if (argc == 2 && strcmp(argv[1], "--signal-restart") == 0) {
    return signal_restart(0);
  }
  if (argc == 2 && strcmp(argv[1], "--wait4-signal-interrupt") == 0) {
    return signal_interrupt(1);
  }
  if (argc == 2 && strcmp(argv[1], "--wait4-child-ready-wins") == 0) {
    return child_ready_wins(1);
  }
  if (argc == 2 && strcmp(argv[1], "--wait4-signal-restart") == 0) {
    return signal_restart(1);
  }
  if (argc == 2 && strcmp(argv[1], "--signal-restart-handler") == 0) {
    return signal_restart_handler_makes_child_waitable(0);
  }
  if (argc == 2 && strcmp(argv[1], "--wait4-signal-restart-handler") == 0) {
    return signal_restart_handler_makes_child_waitable(1);
  }
  if (argc == 2 && strcmp(argv[1], "--signal-restart-then-interrupt") == 0) {
    return signal_restart_then_interrupt(0);
  }
  if (argc == 2 &&
      strcmp(argv[1], "--wait4-signal-restart-then-interrupt") == 0) {
    return signal_restart_then_interrupt(1);
  }
  if (argc == 2 && strcmp(argv[1], "--signal-restart-context") == 0) {
    return signal_restart_handler_changes_context(0);
  }
  if (argc == 2 && strcmp(argv[1], "--wait4-signal-restart-context") == 0) {
    return signal_restart_handler_changes_context(1);
  }
  if (argc == 2 && strcmp(argv[1], "--signal-restart-target") == 0) {
    return signal_restart_handler_changes_wait_target(0);
  }
  if (argc == 2 && strcmp(argv[1], "--wait4-signal-restart-target") == 0) {
    return signal_restart_handler_changes_wait_target(1);
  }
  if (argc == 3 && strcmp(argv[1], "--waitid-default-disposition") == 0) {
    return default_disposition_does_not_interrupt(0, atoi(argv[2]));
  }
  if (argc == 3 && strcmp(argv[1], "--wait4-default-disposition") == 0) {
    return default_disposition_does_not_interrupt(1, atoi(argv[2]));
  }
  if (argc == 2 &&
      strcmp(argv[1], "--waitid-wcontinued-signal-interrupt") == 0) {
    return legacy_waitid_signal(WCONTINUED);
  }
  if (argc == 2 && strcmp(argv[1], "--waitid-wstopped-signal-interrupt") == 0) {
    return legacy_waitid_signal(WSTOPPED);
  }
  if (argc == 2 && strcmp(argv[1], "--waitid-wcontinued-signal-context") == 0) {
    return legacy_waitid_signal_context(WCONTINUED);
  }
  if (argc == 2 && strcmp(argv[1], "--waitid-wstopped-signal-context") == 0) {
    return legacy_waitid_signal_context(WSTOPPED);
  }
  if (argc == 2 && strcmp(argv[1], "--live-sibling-signal") == 0) {
    return live_sibling_signal(0);
  }
  if (argc == 2 && strcmp(argv[1], "--live-sibling-signal-restart") == 0) {
    return live_sibling_signal(1);
  }
  if (argc == 2 && strcmp(argv[1], "--live-sibling-signal-blocked") == 0) {
    return live_sibling_signal(2);
  }
  if (argc == 2 && strcmp(argv[1], "--live-sibling-thread-signal") == 0) {
    return live_sibling_thread_signal();
  }
  if (argc == 2 &&
      strcmp(argv[1], "--wait4-live-sibling-signal-blocked") == 0) {
    return live_sibling_signal(3);
  }
  if (argc == 2 && strcmp(argv[1], "--waitid-copyout") == 0) {
    return waitid_copyout();
  }
  fprintf(
      stderr,
      "usage: %s [--child-ready-wins|--signal-restart|--wait4-signal-interrupt|--wait4-child-ready-wins|--wait4-signal-restart|--signal-restart-handler|--wait4-signal-restart-handler|--signal-restart-then-interrupt|--wait4-signal-restart-then-interrupt|--signal-restart-context|--wait4-signal-restart-context|--signal-restart-target|--wait4-signal-restart-target|--waitid-default-disposition SIGNAL|--wait4-default-disposition SIGNAL|--waitid-wcontinued-signal-interrupt|--waitid-wstopped-signal-interrupt|--waitid-wcontinued-signal-context|--waitid-wstopped-signal-context|--live-sibling-signal|--live-sibling-signal-restart|--live-sibling-signal-blocked|--live-sibling-thread-signal|--wait4-live-sibling-signal-blocked|--waitid-copyout]\n",
      argv[0]);
  return 64;
}
