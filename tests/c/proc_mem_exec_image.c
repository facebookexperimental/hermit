/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A write through a /proc/<pid>/mem file after its opener exec'd.
 *
 * Linux pins the opener's mm struct to the file at its open (proc_mem_open:
 * mm_access, then mmgrab and mmput), and each write first takes a user
 * reference to it (mem_rw: mmget_not_zero). The exec drops the opener's old
 * image; once nothing else uses it, a write through the file moves nothing and
 * returns 0, wherever the file was held meanwhile.
 *
 * One scenario per run, named by argv[1]:
 *   s1  the opener keeps the descriptor across its exec;
 *   s2  the opener closes its own descriptor before its exec, a forked child
 *       keeps the file and returns it over SCM_RIGHTS to the new image;
 *   s3  the opener keeps the descriptor, and a second thread of its process,
 *       not the leader, execs;
 *   s5  the opener is the image a first exec started: it opens the file, and
 *       keeps the descriptor across a second exec.
 * In each, the new image writes three bytes into its own array through the
 * file. The guest requires only that the array is unchanged, and prints the
 * call's result and errno; its runner compares them with what each mode must
 * give.
 *   s4  no exec: the opener's forked child writes zero bytes through the file
 *       it inherited. Linux returns 0 for a zero-length write before it
 *       touches any memory (mem_rw's loop never runs);
 *   s6  no exec, beside s4: the same forked child writes three actual bytes
 *       through the inherited file. The opener stays alive waiting for the
 *       child, so Linux takes its user reference (mem_rw's mmget_not_zero)
 *       and writes the opener's array; the child's own copy-on-write copy of
 *       the array doesn't change. The guest prints the call's result and
 *       errno with both copies classified byte for byte, and its runner
 *       compares them with what each mode must give.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#define FILL 0x11

static volatile unsigned char target[16] = {
    FILL, FILL, FILL, FILL, FILL, FILL, FILL, FILL,
    FILL, FILL, FILL, FILL, FILL, FILL, FILL, FILL,
};

static void die(const char* what) {
  fprintf(stderr, "proc-mem-exec: %s: %s\n", what, strerror(errno));
  exit(2);
}

static const char* errno_name(int err) {
  static char other[32];
  switch (err) {
    case 0:
      return "0";
    case EIO:
      return "EIO";
    case EBADF:
      return "EBADF";
    default:
      snprintf(other, sizeof(other), "%d", err);
      return other;
  }
}

static int unchanged(void) {
  for (size_t i = 0; i < sizeof(target); i++) {
    if (target[i] != FILL) {
      return 0;
    }
  }
  return 1;
}

/* The three bytes a scenario writes at target[4], where it writes any. */
static const unsigned char write_bytes[3] = {0xaa, 0xbb, 0xcc};

/*
 * How one copy of the array stands, byte for byte: every byte still the
 * fill, or exactly the written bytes at 4 and the fill everywhere else.
 * Anything else is "other", which no mode's expectation admits.
 */
static const char* target_state(const unsigned char* copy) {
  int same = 1;
  int written = 1;
  for (size_t i = 0; i < sizeof(target); i++) {
    unsigned char expect =
        i >= 4 && i < 4 + sizeof(write_bytes) ? write_bytes[i - 4] : FILL;
    same = same && copy[i] == FILL;
    written = written && copy[i] == expect;
  }
  return same ? "unchanged" : written ? "written" : "other";
}

static void copy_target(unsigned char* copy) {
  for (size_t i = 0; i < sizeof(target); i++) {
    copy[i] = target[i];
  }
}

/* The new image's write through the file into its own array. */
static int write_new_image(int fd, const char* scenario) {
  errno = 0;
  ssize_t rc = pwrite(
      fd, write_bytes, sizeof(write_bytes), (off_t)(uintptr_t)&target[4]);
  int err = rc < 0 ? errno : 0;
  int same = unchanged();
  printf(
      "proc-mem-exec: %s rc=%zd errno=%s unchanged=%d\n",
      scenario,
      rc,
      errno_name(err),
      same);
  fflush(stdout);
  return same ? 0 : 1;
}

static void send_fd(int sock, int fd) {
  char byte = 'f';
  struct iovec iov = {.iov_base = &byte, .iov_len = 1};
  union {
    char buf[CMSG_SPACE(sizeof(int))];
    struct cmsghdr align;
  } control;
  struct msghdr msg;
  memset(&control, 0, sizeof(control));
  memset(&msg, 0, sizeof(msg));
  msg.msg_iov = &iov;
  msg.msg_iovlen = 1;
  msg.msg_control = control.buf;
  msg.msg_controllen = sizeof(control.buf);
  struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
  cmsg->cmsg_level = SOL_SOCKET;
  cmsg->cmsg_type = SCM_RIGHTS;
  cmsg->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(cmsg), &fd, sizeof(int));
  if (sendmsg(sock, &msg, 0) != 1) {
    die("sendmsg");
  }
}

static int recv_fd(int sock) {
  char byte;
  struct iovec iov = {.iov_base = &byte, .iov_len = 1};
  union {
    char buf[CMSG_SPACE(sizeof(int))];
    struct cmsghdr align;
  } control;
  struct msghdr msg;
  memset(&control, 0, sizeof(control));
  memset(&msg, 0, sizeof(msg));
  msg.msg_iov = &iov;
  msg.msg_iovlen = 1;
  msg.msg_control = control.buf;
  msg.msg_controllen = sizeof(control.buf);
  if (recvmsg(sock, &msg, 0) != 1) {
    die("recvmsg");
  }
  struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
  if (cmsg == NULL || cmsg->cmsg_level != SOL_SOCKET ||
      cmsg->cmsg_type != SCM_RIGHTS || cmsg->cmsg_len != CMSG_LEN(sizeof(int))) {
    fprintf(stderr, "proc-mem-exec: no descriptor received\n");
    exit(2);
  }
  int fd;
  memcpy(&fd, CMSG_DATA(cmsg), sizeof(int));
  return fd;
}

/* s1: open without O_CLOEXEC, so the descriptor survives the exec. */
static int s1_open_and_exec(char* self) {
  int fd = open("/proc/self/mem", O_RDWR);
  if (fd < 0) {
    die("open /proc/self/mem");
  }
  char fd_arg[16];
  snprintf(fd_arg, sizeof(fd_arg), "%d", fd);
  char* const args[] = {self, "s1-after", fd_arg, NULL};
  execv(self, args);
  die("execv");
  return 2;
}

/*
 * s2: the opener's descriptor is closed before the exec, so the opener's table
 * does not hold the file when it execs; the forked child keeps it.
 */
static int s2_open_fork_and_exec(char* self) {
  int sv[2];
  if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
    die("socketpair");
  }
  int fd = open("/proc/self/mem", O_RDWR | O_CLOEXEC);
  if (fd < 0) {
    die("open /proc/self/mem");
  }
  pid_t child = fork();
  if (child < 0) {
    die("fork");
  }
  if (child == 0) {
    char go;
    close(sv[0]);
    if (read(sv[1], &go, 1) != 1) {
      die("child: read");
    }
    send_fd(sv[1], fd);
    /* Hold the file until the new image is done with it. */
    while (read(sv[1], &go, 1) > 0) {
    }
    _exit(0);
  }
  close(sv[1]);
  if (close(fd) != 0) {
    die("close");
  }
  char sock_arg[16];
  char child_arg[16];
  snprintf(sock_arg, sizeof(sock_arg), "%d", sv[0]);
  snprintf(child_arg, sizeof(child_arg), "%d", (int)child);
  char* const args[] = {self, "s2-after", sock_arg, child_arg, NULL};
  execv(self, args);
  die("execv");
  return 2;
}

static int s2_after(int sock, pid_t child) {
  if (write(sock, "g", 1) != 1) {
    die("write");
  }
  int fd = recv_fd(sock);
  int status = write_new_image(fd, "s2");
  close(fd);
  close(sock);
  int wstatus;
  if (waitpid(child, &wstatus, 0) != child) {
    die("waitpid");
  }
  if (!WIFEXITED(wstatus) || WEXITSTATUS(wstatus) != 0) {
    fprintf(stderr, "proc-mem-exec: the child failed\n");
    return 2;
  }
  return status;
}

/* s3: the descriptor the leader opened, and the guest path, for the thread. */
static int s3_fd = -1;
static char* s3_self;

static void* s3_thread_execs(void* unused) {
  (void)unused;
  char fd_arg[16];
  snprintf(fd_arg, sizeof(fd_arg), "%d", s3_fd);
  char* const args[] = {s3_self, "s3-after", fd_arg, NULL};
  execv(s3_self, args);
  die("execv");
  return NULL;
}

/*
 * s3: the leader opens the file without O_CLOEXEC; a second thread execs, so
 * the exec's caller is not the thread group's leader.
 */
static int s3_open_and_exec_from_a_thread(char* self) {
  s3_fd = open("/proc/self/mem", O_RDWR);
  if (s3_fd < 0) {
    die("open /proc/self/mem");
  }
  s3_self = self;
  pthread_t thread;
  int err = pthread_create(&thread, NULL, s3_thread_execs, NULL);
  if (err != 0) {
    errno = err;
    die("pthread_create");
  }
  /* The exec ends the leader with every other thread of the group. */
  pthread_join(thread, NULL);
  fprintf(stderr, "proc-mem-exec: the thread's exec returned to the leader\n");
  return 2;
}

/* s4: the forked child writes zero bytes through the inherited file. */
static int s4_open_and_fork(void) {
  int fd = open("/proc/self/mem", O_RDWR);
  if (fd < 0) {
    die("open /proc/self/mem");
  }
  pid_t child = fork();
  if (child < 0) {
    die("fork");
  }
  if (child == 0) {
    static const unsigned char bytes[1] = {0xaa};
    errno = 0;
    ssize_t rc = pwrite(fd, bytes, 0, (off_t)(uintptr_t)&target[4]);
    int err = rc < 0 ? errno : 0;
    printf(
        "proc-mem-exec: s4 rc=%zd errno=%s unchanged=%d\n",
        rc,
        errno_name(err),
        unchanged());
    fflush(stdout);
    _exit(rc == 0 ? 0 : 1);
  }
  int wstatus;
  if (waitpid(child, &wstatus, 0) != child) {
    die("waitpid");
  }
  if (!WIFEXITED(wstatus)) {
    fprintf(stderr, "proc-mem-exec: the child did not exit\n");
    return 2;
  }
  return WEXITSTATUS(wstatus);
}

/* What s6's child reports: its write's result, and its own copy after it. */
struct s6_report {
  ssize_t rc;
  int err;
  unsigned char child[sizeof(target)];
};

static void write_all(int fd, const void* buf, size_t len) {
  const unsigned char* at = buf;
  while (len > 0) {
    ssize_t done = write(fd, at, len);
    if (done < 0 && errno == EINTR) {
      continue;
    }
    if (done <= 0) {
      die("write report");
    }
    at += done;
    len -= (size_t)done;
  }
}

static void read_all(int fd, void* buf, size_t len) {
  unsigned char* at = buf;
  while (len > 0) {
    ssize_t done = read(fd, at, len);
    if (done < 0 && errno == EINTR) {
      continue;
    }
    if (done <= 0) {
      die("read report");
    }
    at += done;
    len -= (size_t)done;
  }
}

/*
 * s6: the forked child writes three actual bytes through the inherited
 * file, where s4 writes none. The child reports its result and its own
 * copy of the array over a pipe; the opener, which stays alive throughout,
 * reads the report, waits for the child, and only then copies its own
 * array, so both copies stand as the write left them. The guest decides
 * nothing about the outcome: it prints the one line and exits 0 once the
 * protocol completes, because what the write must give differs by mode
 * and belongs to the runner.
 */
static int s6_open_and_fork_a_writer(void) {
  int report_pipe[2];
  if (pipe2(report_pipe, O_CLOEXEC) != 0) {
    die("pipe2");
  }
  int fd = open("/proc/self/mem", O_RDWR);
  if (fd < 0) {
    die("open /proc/self/mem");
  }
  pid_t child = fork();
  if (child < 0) {
    die("fork");
  }
  if (child == 0) {
    close(report_pipe[0]);
    /* Zeroed whole: no padding byte of the report is left to chance. */
    struct s6_report report;
    memset(&report, 0, sizeof(report));
    errno = 0;
    report.rc = pwrite(
        fd, write_bytes, sizeof(write_bytes), (off_t)(uintptr_t)&target[4]);
    report.err = report.rc < 0 ? errno : 0;
    copy_target(report.child);
    write_all(report_pipe[1], &report, sizeof(report));
    close(report_pipe[1]);
    _exit(0);
  }
  close(report_pipe[1]);
  struct s6_report report;
  read_all(report_pipe[0], &report, sizeof(report));
  close(report_pipe[0]);
  int wstatus;
  if (waitpid(child, &wstatus, 0) != child) {
    die("waitpid");
  }
  if (!WIFEXITED(wstatus) || WEXITSTATUS(wstatus) != 0) {
    fprintf(stderr, "proc-mem-exec: the child failed\n");
    return 2;
  }
  unsigned char parent[sizeof(target)];
  copy_target(parent);
  printf(
      "proc-mem-exec: s6 rc=%zd errno=%s child=%s parent=%s\n",
      report.rc,
      errno_name(report.err),
      target_state(report.child),
      target_state(parent));
  fflush(stdout);
  return 0;
}

/* s5: the first exec, to an image that opens the file itself. */
static int s5_exec(char* self) {
  char* const args[] = {self, "s5-mid", NULL};
  execv(self, args);
  die("execv");
  return 2;
}

/*
 * s5: the first exec's image opens the file without O_CLOEXEC, so the
 * descriptor names that image, and execs again.
 */
static int s5_open_and_exec_again(char* self) {
  int fd = open("/proc/self/mem", O_RDWR);
  if (fd < 0) {
    die("open /proc/self/mem");
  }
  char fd_arg[16];
  snprintf(fd_arg, sizeof(fd_arg), "%d", fd);
  char* const args[] = {self, "s5-after", fd_arg, NULL};
  execv(self, args);
  die("execv");
  return 2;
}

int main(int argc, char** argv) {
  if (argc == 2 && strcmp(argv[1], "s1") == 0) {
    return s1_open_and_exec(argv[0]);
  }
  if (argc == 3 && strcmp(argv[1], "s1-after") == 0) {
    return write_new_image(atoi(argv[2]), "s1");
  }
  if (argc == 2 && strcmp(argv[1], "s2") == 0) {
    return s2_open_fork_and_exec(argv[0]);
  }
  if (argc == 4 && strcmp(argv[1], "s2-after") == 0) {
    return s2_after(atoi(argv[2]), (pid_t)atoi(argv[3]));
  }
  if (argc == 2 && strcmp(argv[1], "s3") == 0) {
    return s3_open_and_exec_from_a_thread(argv[0]);
  }
  if (argc == 3 && strcmp(argv[1], "s3-after") == 0) {
    return write_new_image(atoi(argv[2]), "s3");
  }
  if (argc == 2 && strcmp(argv[1], "s4") == 0) {
    return s4_open_and_fork();
  }
  if (argc == 2 && strcmp(argv[1], "s6") == 0) {
    return s6_open_and_fork_a_writer();
  }
  if (argc == 2 && strcmp(argv[1], "s5") == 0) {
    return s5_exec(argv[0]);
  }
  if (argc == 2 && strcmp(argv[1], "s5-mid") == 0) {
    return s5_open_and_exec_again(argv[0]);
  }
  if (argc == 3 && strcmp(argv[1], "s5-after") == 0) {
    return write_new_image(atoi(argv[2]), "s5");
  }
  fprintf(stderr, "usage: %s s1|s2|s3|s4|s5|s6\n", argv[0]);
  return 2;
}
