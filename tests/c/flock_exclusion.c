/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * flock(2) probes for hermit-cli/tests/flock_exclusion.rs.
 *
 * Scenario is argv[1]; "exclusion" when absent. Every scenario prints a
 * scenario-specific `...-ok` marker on success and a line beginning `FAIL` on
 * failure, and exits 0 / 1 accordingly, so the Rust driver can distinguish a
 * product failure from a harness failure (exit 2).
 *
 *   exclusion  Mutual exclusion, the property the pre-#2373 no-op destroyed:
 *              a held LOCK_EX must exclude a second open file description in
 *              the same process AND a second process, and must become
 *              available again after LOCK_UN. Matches native Linux, so it is
 *              also meaningful under --verify and under record/replay.
 *
 *   upgrade-waits  A CONTENDED BLOCKING LOCK_SH -> LOCK_EX conversion,
 *              whose contender is another process that releases its shared
 *              lock later. Linux deletes the caller's shared lock before it
 *              finds the conflict, waits, and grants the exclusive lock at the
 *              contender's release; Detcore's flock model does the same in its
 *              schedule. Matches native Linux, so it is also meaningful under
 *              --verify and under record and replay.
 *
 *   received   Receive an already-locked open file description through
 *              SCM_RIGHTS: it holds the sender's shared lock, and a
 *              contended nonblocking upgrade through it deletes that lock
 *              before it fails, as Linux's conversion does. Matches native
 *              Linux.
 *
 *   kernel-upgrade  A contended BLOCKING LOCK_SH -> LOCK_EX conversion on
 *              a file the kernel decides (a description of it was shared with
 *              a child before its first flock, which Detcore's flock model
 *              cannot follow), through a description whose mode Detcore saw
 *              the kernel grant. Detcore probes with LOCK_NB, whose conversion
 *              deletes the shared lock before it finds the conflict, restores
 *              that lock, and refuses the call by name: the default policy
 *              ends the run; --allow-unsupported-syscalls answers ENOLCK, and
 *              the restored shared lock still excludes a fresh open. HERMIT
 *              ONLY: natively the call waits for a release that never comes.
 *
 *   kernel-unknown  A blocking LOCK_EX conversion through a description
 *              shared before its first flock, whose shared lock a child took
 *              through that same description: its mode is unknown to the
 *              caller's Detcore, so a LOCK_NB probe could delete a lock it
 *              cannot restore, and the call is refused by name before any
 *              probe; the child's shared lock still excludes a fresh open.
 *              HERMIT ONLY.
 *
 *   outside-holder  With a process outside the run holding LOCK_EX on
 *              argv[2]: a LOCK_EX|LOCK_NB the flock model grants is refused by
 *              name when its host mirror finds that lock (ENOLCK under
 *              --allow-unsupported-syscalls), after which the model holds no
 *              lock for the description, so a second description's
 *              LOCK_SH|LOCK_NB is refused the same way rather than answered
 *              EWOULDBLOCK. HERMIT ONLY.
 *
 *   vfork-refusal  A vfork child of a parent that holds no lock: DBT's
 *              copied vfork child cannot reach Detcore's flock model, which
 *              decides every lock operation, so it refuses each valid one
 *              (LOCK_EX|LOCK_NB, a blocking LOCK_SH, LOCK_UN) by name, through
 *              the unsupported-operation policy: the default policy ends the
 *              run at the first; --allow-unsupported-syscalls answers ENOLCK,
 *              the kernel's EINVAL stays for a malformed one, and no lock
 *              changes, so the parent's second description then takes
 *              LOCK_EX|LOCK_NB. DBT only: on Linux, and wherever a vfork child
 *              reaches Detcore, the valid calls succeed.
 *
 *   fork-safe-operations  A DBT fork child, whose flock calls reach
 *              Detcore's flock model, gets Linux's answers: EINVAL for a
 *              malformed operation, EWOULDBLOCK for a contended LOCK_NB, 0 for
 *              the same mode again, and 0 for an unlock, which releases the
 *              lock of the open file description it shares with its parent.
 *
 *   fork-vfork-blocking  A copied fork child's vfork child must route a
 *              blocking flock through the copied-syscall guard. Native Linux
 *              blocks; DBT returns ENOLCK before the kernel.
 *
 *   failed-clone  A rejected process-clone syscall must not discard known
 *              flock state; the next uncontended blocking lock succeeds.
 *
 *   pidfd-getfd  A successful self pidfd_getfd creates another alias of the
 *              source open file description. Unlocking through the returned
 *              fd must invalidate the source alias's cached flock authority;
 *              failed duplication and duplication of an unrelated fd must not
 *              discard still-authoritative state.
 *
 *   pidfd-getfd-record  Record/replay reissues a self pidfd_getfd alias and
 *              preserves both its shared OFD and reserved-flags errors.
 *
 *   sent-after-fork  Transfer a lock acquired after fork, let the receiver
 *              unlock it, and prove the sender holds no stale lock: its
 *              nonblocking upgrade finds only a contender's.
 *
 *   vfork-upgrade  A copied vfork child must not enter a blocking flock that
 *              bypasses Detcore while its parent is suspended.
 *
 *   pipe-fork-vfork  A pipe, an ordinary fork whose child exits, then vfork
 *              and exec. Matches native Linux and runs under --verify. No lock
 *              was ever taken, so DBT's vfork flock guard must not refuse it:
 *              every DBT `make -jN` reaches exactly this shape.
 *
 *   locked-pipe-fork-vfork  The same with a LOCK_EX taken on the pipe before
 *              the fork. HERMIT/DBT ONLY: the lock may still be held after the
 *              fork, so DBT refuses the vfork.
 *
 *   pipe-fork-locked-vfork  The same with a LOCK_EX|LOCK_NB taken on the
 *              pipe after the fork, while Detcore no longer knows its mode.
 *              HERMIT/DBT ONLY: DBT refuses the vfork.
 *
 *   copied-pidfd-getfd  A forked holder takes LOCK_SH on a fresh open file
 *              description; the parent vforks, and the copied child duplicates
 *              the holder's descriptor with pidfd_getfd and unlocks it.
 *              HERMIT/DBT ONLY: DBT refuses the copied child's pidfd_getfd
 *              before the holder's claim can go stale: by name, ending the
 *              run, by default; with EPERM under --allow-unsupported-syscalls,
 *              which this scenario reports.
 *
 *   copied-recvmsg-import  The parent opens /dev/urandom (a description
 *              DBT promotes to its shared model at the fork) and forks a
 *              holder, which takes LOCK_SH on it and sends it over a
 *              socketpair; the parent closes its own copy and vforks, and the
 *              copied child receives the description with recvmsg and unlocks
 *              it. HERMIT/DBT ONLY: DBT refuses the copied child's recvmsg,
 *              by name, ending the run by default; with EPERM under
 *              --allow-unsupported-syscalls, which this scenario reports.
 *
 *   copied-native-locks  A copied vfork child queries an OFD lock with
 *              F_OFD_GETLK and takes and drops a POSIX lock with F_SETLK. Both
 *              stay native in a DBT copied child: neither changes an OFD or
 *              flock lock the /proc/locks ledger records.
 *
 *   holder     Take LOCK_EX|LOCK_NB, print, release. Deliberately minimal, so
 *              a record/replay driver can tell "replay re-took the kernel
 *              lock" from "replay only replayed the return value".
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/sched.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* Harness failure: something unrelated to flock semantics broke. */
#define HARNESS_FAILURE 2

/* argv[0], for a scenario that execs this program again. */
static const char* self_path = NULL;

/* argv[2], when present, overrides the lock file path. Hermit replaces guest
 * /tmp with a per-run isolated directory, so a driver that needs the host and
 * the guest to contend for ONE inode -- the record/replay side-effect probe --
 * must name a path outside /tmp. */
static const char* lock_override = NULL;

static const char* lock_path(const char* scenario) {
  static char buffer[512];
  if (lock_override != NULL) {
    return lock_override;
  }
  snprintf(buffer, sizeof(buffer), "/tmp/hermit-flock-%s.lock", scenario);
  return buffer;
}

static int open_lock(const char* path) {
  return open(path, O_CREAT | O_RDWR, 0600);
}

static int send_fd(int socket_fd, int fd) {
  char payload = 'f';
  struct iovec iov = {.iov_base = &payload, .iov_len = sizeof(payload)};
  char control[CMSG_SPACE(sizeof(fd))];
  memset(control, 0, sizeof(control));
  struct msghdr message = {
      .msg_iov = &iov,
      .msg_iovlen = 1,
      .msg_control = control,
      .msg_controllen = sizeof(control),
  };
  struct cmsghdr* header = CMSG_FIRSTHDR(&message);
  header->cmsg_level = SOL_SOCKET;
  header->cmsg_type = SCM_RIGHTS;
  header->cmsg_len = CMSG_LEN(sizeof(fd));
  memcpy(CMSG_DATA(header), &fd, sizeof(fd));
  return sendmsg(socket_fd, &message, 0) == 1 ? 0 : -1;
}

static int send_fd_mmsg(int socket_fd, int fd) {
  char payload = 'f';
  struct iovec iov = {.iov_base = &payload, .iov_len = sizeof(payload)};
  char control[CMSG_SPACE(sizeof(fd))];
  memset(control, 0, sizeof(control));
  struct mmsghdr message = {0};
  message.msg_hdr.msg_iov = &iov;
  message.msg_hdr.msg_iovlen = 1;
  message.msg_hdr.msg_control = control;
  message.msg_hdr.msg_controllen = sizeof(control);
  struct cmsghdr* header = CMSG_FIRSTHDR(&message.msg_hdr);
  header->cmsg_level = SOL_SOCKET;
  header->cmsg_type = SCM_RIGHTS;
  header->cmsg_len = CMSG_LEN(sizeof(fd));
  memcpy(CMSG_DATA(header), &fd, sizeof(fd));
  return sendmmsg(socket_fd, &message, 1, 0) == 1 ? 0 : -1;
}

static int receive_fd(int socket_fd) {
  char payload = 0;
  struct iovec iov = {.iov_base = &payload, .iov_len = sizeof(payload)};
  char control[CMSG_SPACE(sizeof(int))];
  memset(control, 0, sizeof(control));
  struct msghdr message = {
      .msg_iov = &iov,
      .msg_iovlen = 1,
      .msg_control = control,
      .msg_controllen = sizeof(control),
  };
  if (recvmsg(socket_fd, &message, 0) != 1) {
    return -1;
  }
  struct cmsghdr* header = CMSG_FIRSTHDR(&message);
  if (header == NULL || header->cmsg_level != SOL_SOCKET ||
      header->cmsg_type != SCM_RIGHTS ||
      header->cmsg_len != CMSG_LEN(sizeof(int))) {
    errno = EBADMSG;
    return -1;
  }
  int fd = -1;
  memcpy(&fd, CMSG_DATA(header), sizeof(fd));
  return fd;
}

static int scenario_exclusion(void) {
  const char* path = lock_path("exclusion");
  int first = open_lock(path);
  int second = open_lock(path);
  if (first < 0 || second < 0) {
    printf("FAIL: could not open %s (errno=%d)\n", path, errno);
    return HARNESS_FAILURE;
  }

  if (flock(first, LOCK_EX | LOCK_NB) != 0) {
    printf("FAIL: LOCK_EX on an unlocked file was refused (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-first-holder-acquired\n");

  /* A second open of the same file is an independent flock contender, even
   * inside one process. */
  errno = 0;
  if (flock(second, LOCK_EX | LOCK_NB) == 0) {
    printf("FAIL: a second open file description acquired a held LOCK_EX\n");
    return 1;
  }
  if (errno != EWOULDBLOCK) {
    printf(
        "FAIL: second open file description got errno=%d, wanted EWOULDBLOCK\n",
        errno);
    return 1;
  }
  printf("flock-second-open-excluded\n");

  fflush(stdout);
  pid_t child = fork();
  if (child < 0) {
    printf("FAIL: fork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    int contender = open_lock(path);
    if (contender < 0) {
      _exit(HARNESS_FAILURE);
    }
    errno = 0;
    int taken = flock(contender, LOCK_EX | LOCK_NB);
    _exit((taken == -1 && errno == EWOULDBLOCK) ? 0 : 1);
  }
  int status = 0;
  if (waitpid(child, &status, 0) < 0) {
    printf("FAIL: waitpid failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (!WIFEXITED(status)) {
    printf(
        "FAIL: contending process did not exit normally (status=%d)\n", status);
    return HARNESS_FAILURE;
  }
  if (WEXITSTATUS(status) == HARNESS_FAILURE) {
    printf("FAIL: contending process could not open %s\n", path);
    return HARNESS_FAILURE;
  }
  if (WEXITSTATUS(status) != 0) {
    printf("FAIL: a second process acquired a LOCK_EX this process holds\n");
    return 1;
  }
  printf("flock-second-process-excluded\n");

  if (flock(first, LOCK_UN) != 0) {
    printf("FAIL: LOCK_UN was refused (errno=%d)\n", errno);
    return 1;
  }
  if (flock(second, LOCK_EX | LOCK_NB) != 0) {
    printf("FAIL: LOCK_EX after LOCK_UN was refused (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-released-and-reacquired\n");
  printf("flock-exclusion-ok\n");
  close(first);
  close(second);
  return 0;
}

static int scenario_upgrade_waits(void) {
  const char* path = lock_path("upgrade-waits");
  int held = open_lock(path);
  if (held < 0) {
    printf("FAIL: could not open %s (errno=%d)\n", path, errno);
    return HARNESS_FAILURE;
  }
  if (flock(held, LOCK_SH | LOCK_NB) != 0) {
    printf("FAIL: LOCK_SH on an unlocked file was refused (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-upgrade-parent-holds-shared\n");
  int ready[2];
  int release[2];
  if (pipe(ready) != 0 || pipe(release) != 0) {
    return HARNESS_FAILURE;
  }
  fflush(stdout);
  pid_t child = fork();
  if (child < 0) {
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    int contender = open_lock(path);
    char token = 0;
    if (contender < 0 || flock(contender, LOCK_SH | LOCK_NB) != 0 ||
        write(ready[1], "r", 1) != 1 || read(release[0], &token, 1) != 1) {
      _exit(HARNESS_FAILURE);
    }
    /* Released only after the parent's conversion has had time to block. */
    usleep(100 * 1000);
    flock(contender, LOCK_UN);
    _exit(0);
  }
  char token = 0;
  if (read(ready[0], &token, 1) != 1 || write(release[1], "g", 1) != 1) {
    return HARNESS_FAILURE;
  }
  printf("flock-upgrade-contender-holds-shared\n");

  /* The contended blocking conversion: it waits for the contender's release. */
  errno = 0;
  if (flock(held, LOCK_EX) != 0) {
    printf("FAIL: the contended blocking LOCK_EX upgrade failed (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-upgrade-acquired-after-the-release\n");
  int status = 0;
  if (waitpid(child, &status, 0) < 0 || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
    printf("FAIL: the contender failed (status=%d)\n", status);
    return HARNESS_FAILURE;
  }
  int probe = open_lock(path);
  if (probe < 0) {
    return HARNESS_FAILURE;
  }
  errno = 0;
  if (flock(probe, LOCK_SH | LOCK_NB) == 0 || errno != EWOULDBLOCK) {
    printf("FAIL: the upgraded lock did not exclude a fresh open (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-upgrade-holds-exclusive\n");
  printf("flock-upgrade-ok\n");
  close(probe);
  close(held);
  return 0;
}

/* Whether a fresh open file description of `path` is refused LOCK_EX|LOCK_NB:
 * whether some description still holds a lock on the file. */
static int fresh_open_excluded(const char* path) {
  int probe = open_lock(path);
  if (probe < 0) {
    return -1;
  }
  errno = 0;
  int excluded = flock(probe, LOCK_EX | LOCK_NB) != 0 && errno == EWOULDBLOCK;
  close(probe);
  return excluded;
}

static int reap_child(pid_t child) {
  int status = 0;
  return waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

/* A description shared with a child before its first flock, which Detcore's
 * flock model cannot follow: where the backend's descriptions are the host's,
 * the kernel decides its file from its first lock on, for every description
 * of it. */
static int open_shared_before_its_first_flock(const char* path) {
  int shared = open_lock(path);
  if (shared < 0) {
    return -1;
  }
  fflush(stdout);
  pid_t copy = fork();
  if (copy == 0) {
    _exit(0);
  }
  if (copy < 0 || !reap_child(copy)) {
    return -1;
  }
  return shared;
}

/* A contended blocking LOCK_SH -> LOCK_EX conversion on a file the kernel
 * decides, through a description whose mode Detcore saw the kernel grant.
 * Hermit only: natively the call waits, and here nothing releases. */
static int scenario_kernel_upgrade(void) {
  const char* path = lock_path("kernel-upgrade");
  int contender = open_shared_before_its_first_flock(path);
  if (contender < 0) {
    printf("FAIL: could not open %s (errno=%d)\n", path, errno);
    return HARNESS_FAILURE;
  }
  if (flock(contender, LOCK_SH | LOCK_NB) != 0) {
    printf("FAIL: the contender's LOCK_SH|LOCK_NB was refused (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-kernel-upgrade-contender-holds-shared\n");
  int held = open_lock(path);
  if (held < 0 || flock(held, LOCK_SH | LOCK_NB) != 0) {
    printf("FAIL: LOCK_SH|LOCK_NB beside a shared lock was refused (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-kernel-upgrade-holds-shared\n");
  errno = 0;
  if (flock(held, LOCK_EX) == 0) {
    printf("FAIL: the contended blocking LOCK_EX upgrade was granted against the contender\n");
    return 1;
  }
  printf("flock-kernel-upgrade-refused errno=%d\n", errno);
  if (flock(contender, LOCK_UN) != 0) {
    return HARNESS_FAILURE;
  }
  /* Only the shared lock the refusal restored can exclude now. */
  if (fresh_open_excluded(path) != 1) {
    printf("FAIL: the refused upgrade destroyed this description's shared lock\n");
    return 1;
  }
  printf("flock-kernel-upgrade-preserved-shared-lock\n");
  printf("flock-kernel-upgrade-ok\n");
  close(held);
  close(contender);
  return 0;
}

/* A blocking conversion through a description shared before its first flock,
 * whose shared lock its child took through that same description: Detcore
 * cannot know the description's mode, so a LOCK_NB probe could delete a lock
 * it cannot restore, and the call is refused before any probe. Hermit only:
 * natively the call waits. */
static int scenario_kernel_unknown(void) {
  const char* path = lock_path("kernel-unknown");
  int shared = open_lock(path);
  if (shared < 0) {
    printf("FAIL: could not open %s (errno=%d)\n", path, errno);
    return HARNESS_FAILURE;
  }
  int ready[2];
  int finish[2];
  if (pipe(ready) != 0 || pipe(finish) != 0) {
    return HARNESS_FAILURE;
  }
  fflush(stdout);
  pid_t holder = fork();
  if (holder == 0) {
    char token = 0;
    if (flock(shared, LOCK_SH | LOCK_NB) != 0 || write(ready[1], "r", 1) != 1 ||
        read(finish[0], &token, 1) != 1) {
      _exit(HARNESS_FAILURE);
    }
    _exit(0);
  }
  char token = 0;
  if (holder < 0 || read(ready[0], &token, 1) != 1) {
    return HARNESS_FAILURE;
  }
  printf("flock-kernel-unknown-child-holds-shared\n");
  int contender = open_lock(path);
  if (contender < 0 || flock(contender, LOCK_SH | LOCK_NB) != 0) {
    printf("FAIL: the contender's LOCK_SH|LOCK_NB was refused (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-kernel-unknown-contender-holds-shared\n");
  errno = 0;
  if (flock(shared, LOCK_EX) == 0) {
    printf("FAIL: the blocking LOCK_EX upgrade was granted against the contender\n");
    return 1;
  }
  printf("flock-kernel-unknown-refused errno=%d\n", errno);
  if (flock(contender, LOCK_UN) != 0) {
    return HARNESS_FAILURE;
  }
  /* The child's shared lock, on the description the refused call named,
   * still excludes: no probe deleted it. */
  if (fresh_open_excluded(path) != 1) {
    printf("FAIL: the refused upgrade destroyed the description's shared lock\n");
    return 1;
  }
  printf("flock-kernel-unknown-preserved-shared-lock\n");
  if (write(finish[1], "x", 1) != 1 || !reap_child(holder)) {
    return HARNESS_FAILURE;
  }
  printf("flock-kernel-unknown-ok\n");
  close(contender);
  close(shared);
  return 0;
}

static int scenario_received(void) {
  const char* path = lock_path("received");
  int holder = open_lock(path);
  if (holder < 0 || flock(holder, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: could not establish the shared lock to transfer (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }

  int sockets[2];
  if (socketpair(AF_UNIX, SOCK_DGRAM, 0, sockets) != 0) {
    printf("FAIL: socketpair failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }

  fflush(stdout);
  pid_t child = fork();
  if (child < 0) {
    printf("FAIL: fork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    close(sockets[0]);
    close(holder);
    int received = receive_fd(sockets[1]);
    if (received < 0) {
      _exit(HARNESS_FAILURE);
    }
    errno = 0;
    if (flock(received, 0) != -1 || errno != EINVAL) {
      printf(
          "FAIL: invalid flock operation on received fd did not return EINVAL (errno=%d)\n",
          errno);
      _exit(1);
    }

    int contender = open_lock(path);
    if (contender < 0 || flock(contender, LOCK_SH | LOCK_NB) != 0) {
      _exit(HARNESS_FAILURE);
    }

    /* The received description holds the sender's shared lock: a probe
     * through a fresh open cannot take the exclusive lock. */
    int probe = open_lock(path);
    errno = 0;
    if (probe < 0 || flock(probe, LOCK_EX | LOCK_NB) == 0 || errno != EWOULDBLOCK) {
      printf("FAIL: the received description's shared lock was lost (errno=%d)\n", errno);
      _exit(1);
    }
    printf("flock-received-holds-the-shared-lock\n");

    /* A nonblocking conversion through it deletes that lock before it finds
     * the contender's (flock_lock_inode), as Linux does. */
    errno = 0;
    int upgraded = flock(received, LOCK_EX | LOCK_NB);
    int upgrade_errno = errno;
    if (upgraded == 0 || upgrade_errno != EWOULDBLOCK) {
      printf(
          "FAIL: nonblocking upgrade on received fd returned %d errno=%d\n",
          upgraded,
          upgrade_errno);
      _exit(1);
    }
    printf("flock-received-upgrade-would-block errno=%d\n", upgrade_errno);

    flock(contender, LOCK_UN);
    close(contender);
    errno = 0;
    if (flock(probe, LOCK_EX | LOCK_NB) != 0) {
      printf("FAIL: the failed conversion left a lock behind (errno=%d)\n", errno);
      _exit(1);
    }
    printf("flock-received-upgrade-dropped-the-shared-lock\n");
    printf("flock-received-upgrade-ok\n");
    _exit(0);
  }

  close(sockets[1]);
  if (send_fd(sockets[0], holder) != 0) {
    printf(
        "FAIL: sendmsg could not transfer the locked fd (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  close(sockets[0]);

  int status = 0;
  if (waitpid(child, &status, 0) < 0 || !WIFEXITED(status)) {
    printf(
        "FAIL: received-fd child did not exit normally (status=%d errno=%d)\n",
        status,
        errno);
    return HARNESS_FAILURE;
  }
  close(holder);
  return WEXITSTATUS(status);
}

static int scenario_vfork_refusal(void) {
  const char* path = lock_path("vfork-refusal");
  int described = open_lock(path);
  if (described < 0) {
    printf("FAIL: could not open the lock file (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }

  fflush(stdout);
  pid_t child = vfork();
  if (child < 0) {
    printf("FAIL: vfork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    // A vfork child shares its parent's memory until it exits, so it calls
    // nothing but flock and _exit, and its exit status carries the verdict:
    // one bit per call that failed as the copied child's policy says.
    int refused = 0;
    if (flock(described, LOCK_EX | LOCK_NB) == -1 && errno == ENOLCK)
      refused |= 1;
    if (flock(described, LOCK_SH) == -1 && errno == ENOLCK)
      refused |= 2;
    if (flock(described, LOCK_UN) == -1 && errno == ENOLCK)
      refused |= 4;
    if (flock(described, LOCK_SH | LOCK_EX) == -1 && errno == EINVAL)
      refused |= 8;
    _exit(refused);
  }

  int status = 0;
  if (waitpid(child, &status, 0) != child || !WIFEXITED(status)) {
    printf("FAIL: vfork child did not exit (status=%d errno=%d)\n", status, errno);
    return HARNESS_FAILURE;
  }
  int refused = WEXITSTATUS(status);
  printf(
      "flock-vfork-child lock-ex-nb=%s lock-sh=%s lock-un=%s malformed=%s\n",
      refused & 1 ? "ENOLCK" : "other",
      refused & 2 ? "ENOLCK" : "other",
      refused & 4 ? "ENOLCK" : "other",
      refused & 8 ? "EINVAL" : "other");
  int second = open_lock(path);
  errno = 0;
  int taken = second < 0 ? -2 : flock(second, LOCK_EX | LOCK_NB);
  printf(
      "flock-vfork-parent-second-description lock-ex-nb=%d errno=%d\n",
      taken,
      taken == 0 ? 0 : errno);
  if (refused != 15 || taken != 0) {
    printf("FAIL: the vfork child's flock calls were not refused, or took a lock\n");
    return 1;
  }
  printf("flock-vfork-refusal-ok\n");
  flock(second, LOCK_UN);
  close(second);
  close(described);
  return 0;
}

static int scenario_fork_safe_operations(void) {
  const char* path = lock_path("fork-safe-operations");
  int inherited = open_lock(path);
  if (inherited < 0 || flock(inherited, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: could not establish inherited shared lock (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }

  fflush(stdout);
  pid_t child = fork();
  if (child < 0) {
    printf("FAIL: fork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    errno = 0;
    if (flock(inherited, 0) != -1 || errno != EINVAL) {
      dprintf(
          STDOUT_FILENO,
          "FAIL: copied child malformed flock returned errno=%d\n",
          errno);
      _exit(1);
    }
    dprintf(STDOUT_FILENO, "flock-fork-child-malformed-einval\n");
    int contender = open_lock(path);
    errno = 0;
    if (contender < 0 || flock(contender, LOCK_EX | LOCK_NB) != -1 ||
        (errno != EWOULDBLOCK && errno != EAGAIN)) {
      dprintf(
          STDOUT_FILENO,
          "FAIL: copied child nonblocking contention returned errno=%d\n",
          errno);
      _exit(1);
    }
    dprintf(
        STDOUT_FILENO,
        "flock-fork-child-nonblocking-contended errno=%d\n",
        errno);
    close(contender);
    if (flock(inherited, LOCK_SH | LOCK_NB) != 0) {
      dprintf(
          STDOUT_FILENO,
          "FAIL: copied child nonblocking flock failed errno=%d\n",
          errno);
      _exit(1);
    }
    dprintf(STDOUT_FILENO, "flock-fork-child-nonblocking-ok\n");
    if (flock(inherited, LOCK_UN) != 0) {
      dprintf(
          STDOUT_FILENO, "FAIL: copied child unlock failed errno=%d\n", errno);
      _exit(1);
    }
    dprintf(STDOUT_FILENO, "flock-fork-child-unlock-ok\n");
    _exit(0);
  }

  int status = 0;
  if (waitpid(child, &status, 0) < 0 || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 0) {
    printf(
        "FAIL: copied fork child safe-operation run failed (status=%d errno=%d)\n",
        status,
        errno);
    return HARNESS_FAILURE;
  }
  int probe = open_lock(path);
  if (probe < 0 || flock(probe, LOCK_EX | LOCK_NB) != 0) {
    printf(
        "FAIL: copied child unlock did not release inherited lock (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-fork-child-safe-operations-ok\n");
  flock(probe, LOCK_UN);
  close(probe);
  close(inherited);
  return 0;
}

static int scenario_fork_vfork_blocking(void) {
  const char* path = lock_path("fork-vfork-blocking");
  int inherited = open_lock(path);
  int contender = open_lock(path);
  if (inherited < 0 || contender < 0 ||
      flock(inherited, LOCK_SH | LOCK_NB) != 0 ||
      flock(contender, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: could not establish nested vfork contention (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }

  fflush(stdout);
  pid_t fork_child = fork();
  if (fork_child < 0) {
    printf("FAIL: outer fork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (fork_child == 0) {
    dprintf(STDOUT_FILENO, "flock-fork-vfork-child-entered\n");
    pid_t vfork_child = vfork();
    if (vfork_child < 0) {
      dprintf(
          STDOUT_FILENO,
          "FAIL: copied fork child vfork returned errno=%d\n",
          errno);
      _exit(1);
    }
    if (vfork_child == 0) {
      // The exit status carries this child's verdict and the driver checks the
      // marker, so neither write result is inspected. Each is stored because
      // GCC ignores a (void) cast on a warn_unused_result call, which glibc
      // applies to write under _FORTIFY_SOURCE (default at -O on Ubuntu).
      ssize_t written;
      errno = 0;
      int flock_result = flock(inherited, LOCK_EX);
      if (flock_result != -1 || errno != ENOLCK) {
        static const char failure[] =
            "FAIL: nested vfork child blocking flock did not return ENOLCK\n";
        written = write(STDOUT_FILENO, failure, sizeof(failure) - 1);
        (void)written;
        _exit(1);
      }
      static const char refused[] =
          "flock-nested-vfork-blocking-refused errno=37\n";
      written = write(STDOUT_FILENO, refused, sizeof(refused) - 1);
      (void)written;
      _exit(0);
    }
    int vfork_status = 0;
    if (waitpid(vfork_child, &vfork_status, 0) != vfork_child ||
        !WIFEXITED(vfork_status) || WEXITSTATUS(vfork_status) != 0) {
      dprintf(
          STDOUT_FILENO,
          "FAIL: nested vfork child did not fail closed (status=%d errno=%d)\n",
          vfork_status,
          errno);
      _exit(1);
    }
    _exit(0);
  }

  int status = 0;
  if (waitpid(fork_child, &status, 0) != fork_child || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 0) {
    printf(
        "FAIL: copied fork child failed (status=%d errno=%d)\n", status, errno);
    return HARNESS_FAILURE;
  }
  printf("flock-fork-vfork-copied-policy-ok\n");
  flock(inherited, LOCK_UN);
  flock(contender, LOCK_UN);
  close(inherited);
  close(contender);
  return 0;
}

static int scenario_failed_clone(void) {
  const char* path = lock_path("failed-clone");
  int fd = open_lock(path);
  if (fd < 0) {
    printf("FAIL: could not open %s (errno=%d)\n", path, errno);
    return HARNESS_FAILURE;
  }

  errno = 0;
  long result = syscall(SYS_clone, CLONE_SIGHAND, NULL, NULL, NULL, 0);
  if (result != -1 || errno != EINVAL) {
    printf(
        "FAIL: invalid process clone returned %ld errno=%d\n", result, errno);
    return 1;
  }
  printf("flock-failed-clone-rejected errno=%d\n", errno);

  errno = 0;
  if (flock(fd, LOCK_EX) != 0) {
    printf(
        "FAIL: uncontended blocking LOCK_EX after failed clone was refused (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-after-failed-clone-acquired\n");
  if (flock(fd, LOCK_UN) != 0) {
    printf("FAIL: LOCK_UN after failed clone was refused (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-failed-clone-ok\n");
  close(fd);
  return 0;
}

static int scenario_pidfd_getfd(void) {
  const char* path = lock_path("pidfd-getfd");
  int source = open_lock(path);
  int contender = open_lock(path);
  if (source < 0 || contender < 0 || flock(source, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: could not establish pidfd_getfd source lock (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }

  int pidfd = (int)syscall(SYS_pidfd_open, getpid(), 0);
  if (pidfd < 0) {
    printf("FAIL: pidfd_open self failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  int duplicate = (int)syscall(SYS_pidfd_getfd, pidfd, source, 0);
  if (duplicate < 0) {
    printf("FAIL: pidfd_getfd self failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (flock(duplicate, LOCK_UN) != 0) {
    printf("FAIL: pidfd_getfd duplicate unlock failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  printf("flock-pidfd-duplicate-unlocked\n");

  if (flock(contender, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: pidfd_getfd contender could not take LOCK_SH (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }
  /* The duplicate's unlock released the source's shared lock: a
   * nonblocking upgrade through the source finds only the contender's. */
  errno = 0;
  if (flock(source, LOCK_EX | LOCK_NB) != -1 || errno != EWOULDBLOCK) {
    printf(
        "FAIL: pidfd_getfd source nonblocking upgrade returned errno=%d\n", errno);
    return 1;
  }
  printf("flock-pidfd-source-upgrade-would-block errno=%d\n", errno);

  if (flock(contender, LOCK_UN) != 0) {
    printf("FAIL: pidfd_getfd contender unlock failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  int fresh = open_lock(path);
  if (fresh < 0 || flock(fresh, LOCK_EX | LOCK_NB) != 0) {
    printf(
        "FAIL: pidfd_getfd stale source cache restored a released lock (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-pidfd-stale-restore-absent\n");
  flock(fresh, LOCK_UN);
  close(fresh);
  close(duplicate);
  close(contender);
  close(source);

  const char* failed_path = lock_path("pidfd-getfd-failed");
  int failed_source = open_lock(failed_path);
  if (failed_source < 0 || flock(failed_source, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: could not establish failed-pidfd_getfd source lock (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }
  errno = 0;
  if (syscall(SYS_pidfd_getfd, pidfd, -1, 0) != -1 || errno != EBADF) {
    printf(
        "FAIL: invalid pidfd_getfd did not return EBADF (errno=%d)\n", errno);
    return 1;
  }
  if (flock(failed_source, LOCK_EX) != 0) {
    printf(
        "FAIL: failed pidfd_getfd discarded source authority (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-pidfd-failed-getfd-preserved errno=%d\n", EBADF);
  flock(failed_source, LOCK_UN);

  if (flock(failed_source, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: could not establish invalid-flags source lock (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }
  errno = 0;
  if (syscall(SYS_pidfd_getfd, pidfd, failed_source, 1) != -1 ||
      errno != EINVAL) {
    printf(
        "FAIL: nonzero-flags valid-pidfd/valid-targetfd pidfd_getfd did not return EINVAL (errno=%d)\n",
        errno);
    return 1;
  }
  printf(
      "flock-pidfd-valid-pidfd-valid-targetfd-flags-precedence errno=%d\n",
      EINVAL);

  errno = 0;
  if (syscall(SYS_pidfd_getfd, pidfd, -1, 1) != -1 || errno != EINVAL) {
    printf(
        "FAIL: nonzero-flags valid-pidfd/invalid-targetfd pidfd_getfd did not return EINVAL (errno=%d)\n",
        errno);
    return 1;
  }
  printf(
      "flock-pidfd-valid-pidfd-invalid-targetfd-flags-precedence errno=%d\n",
      EINVAL);

  errno = 0;
  if (syscall(SYS_pidfd_getfd, -1, failed_source, 1) != -1 || errno != EINVAL) {
    printf(
        "FAIL: nonzero-flags invalid-pidfd/valid-targetfd pidfd_getfd did not return EINVAL (errno=%d)\n",
        errno);
    return 1;
  }
  printf(
      "flock-pidfd-invalid-pidfd-valid-targetfd-flags-precedence errno=%d\n",
      EINVAL);

  errno = 0;
  if (syscall(SYS_pidfd_getfd, -1, -1, 1) != -1 || errno != EINVAL) {
    printf(
        "FAIL: nonzero-flags invalid-pidfd/invalid-targetfd pidfd_getfd did not preserve EINVAL precedence (errno=%d)\n",
        errno);
    return 1;
  }
  printf(
      "flock-pidfd-invalid-pidfd-invalid-targetfd-flags-precedence errno=%d\n",
      EINVAL);

  if (flock(failed_source, LOCK_EX) != 0) {
    printf(
        "FAIL: invalid-flags pidfd_getfd discarded source authority (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-pidfd-recorded-failure-preserved errno=%d\n", EINVAL);
  flock(failed_source, LOCK_UN);
  close(failed_source);

  const char* unrelated_path = lock_path("pidfd-getfd-unrelated");
  char duplicated_path[512];
  snprintf(
      duplicated_path, sizeof(duplicated_path), "%s-duplicate", unrelated_path);
  int authoritative = open_lock(unrelated_path);
  int unrelated = open_lock(duplicated_path);
  if (authoritative < 0 || unrelated < 0 ||
      flock(authoritative, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: could not establish unrelated-authority bracket (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }
  int unrelated_duplicate = (int)syscall(SYS_pidfd_getfd, pidfd, unrelated, 0);
  if (unrelated_duplicate < 0) {
    printf("FAIL: unrelated pidfd_getfd failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (flock(authoritative, LOCK_EX) != 0) {
    printf(
        "FAIL: unrelated pidfd_getfd discarded authoritative flock state (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-pidfd-unrelated-authority-preserved\n");
  flock(authoritative, LOCK_UN);
  close(unrelated_duplicate);
  close(unrelated);
  close(authoritative);

  int ready[2];
  int release[2];
  if (pipe(ready) != 0 || pipe(release) != 0) {
    printf(
        "FAIL: could not create foreign-pidfd synchronization pipes (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }
  pid_t child = fork();
  if (child < 0) {
    printf("FAIL: foreign-pidfd fork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    close(ready[0]);
    close(release[1]);
    int foreign = open_lock(lock_path("pidfd-getfd-foreign"));
    char token = 0;
    if (foreign < 0 || lseek(foreign, 23, SEEK_SET) != 23 ||
        flock(foreign, LOCK_EX) != 0 ||
        write(ready[1], &foreign, sizeof(foreign)) != sizeof(foreign) ||
        read(release[0], &token, sizeof(token)) != sizeof(token)) {
      _exit(HARNESS_FAILURE);
    }
    // The parent's duplicate shares this open file description: the
    // offset the parent moved through it shows here, and the LOCK_UN
    // the parent issued through it (before the release token) released
    // this description's lock, so a fresh description can take it.
    int second = open_lock(lock_path("pidfd-getfd-foreign"));
    if (second < 0 || lseek(foreign, 0, SEEK_CUR) != 41 ||
        flock(second, LOCK_EX | LOCK_NB) != 0) {
      _exit(1);
    }
    flock(second, LOCK_UN);
    close(second);
    close(foreign);
    _exit(0);
  }
  close(ready[1]);
  close(release[0]);
  int foreign = -1;
  if (read(ready[0], &foreign, sizeof(foreign)) != sizeof(foreign)) {
    printf(
        "FAIL: child did not publish its foreign descriptor (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }
  int child_pidfd = (int)syscall(SYS_pidfd_open, child, 0);
  if (child_pidfd < 0) {
    printf("FAIL: pidfd_open child failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  // Linux: a foreign pidfd_getfd succeeds. The result is the lowest
  // free descriptor, carries FD_CLOEXEC, and shares the child's open
  // file description (offset and flock state).
  int probe = open("/dev/null", O_RDONLY);
  if (probe < 0) {
    printf("FAIL: could not probe the lowest free descriptor (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  close(probe);
  errno = 0;
  int foreign_duplicate = (int)syscall(SYS_pidfd_getfd, child_pidfd, foreign, 0);
  if (foreign_duplicate < 0) {
    printf("FAIL: foreign pidfd_getfd failed (errno=%d)\n", errno);
    return 1;
  }
  if (foreign_duplicate != probe || (fcntl(foreign_duplicate, F_GETFD) & FD_CLOEXEC) == 0 ||
      lseek(foreign_duplicate, 0, SEEK_CUR) != 23) {
    printf(
        "FAIL: foreign duplicate is not the lowest cloexec alias at the child's offset (fd=%d errno=%d)\n",
        foreign_duplicate,
        errno);
    return 1;
  }
  printf("flock-pidfd-foreign-duplicate-ok\n");
  if (lseek(foreign_duplicate, 41, SEEK_SET) != 41 || flock(foreign_duplicate, LOCK_UN) != 0) {
    printf(
        "FAIL: foreign duplicate does not share the child's description (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-pidfd-foreign-shared-offset\n");
  close(foreign_duplicate);
  char token = 'x';
  if (write(release[1], &token, sizeof(token)) != sizeof(token)) {
    printf("FAIL: could not release foreign-pidfd child (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  int status = 0;
  if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 0) {
    printf(
        "FAIL: foreign-pidfd child failed (status=%d errno=%d)\n",
        status,
        errno);
    return HARNESS_FAILURE;
  }
  printf("flock-pidfd-foreign-flock-released\n");
  close(child_pidfd);
  close(ready[0]);
  close(release[1]);
  close(pidfd);
  printf("flock-pidfd-getfd-ok\n");
  return 0;
}

static int scenario_pidfd_getfd_record(void) {
  int source = open_lock(lock_path("pidfd-getfd-record"));
  if (source < 0 || lseek(source, 17, SEEK_SET) != 17) {
    printf(
        "FAIL: could not prepare recorded pidfd_getfd source (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }

  int pidfd = (int)syscall(SYS_pidfd_open, getpid(), 0);
  if (pidfd < 0) {
    printf("FAIL: recorded pidfd_open self failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  int duplicate = (int)syscall(SYS_pidfd_getfd, pidfd, source, 0);
  if (duplicate < 0 || lseek(duplicate, 0, SEEK_CUR) != 17 ||
      lseek(duplicate, 31, SEEK_SET) != 31 ||
      lseek(source, 0, SEEK_CUR) != 31) {
    printf(
        "FAIL: recorded pidfd_getfd did not reproduce one OFD (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }
  printf("flock-pidfd-record-success-shared-ofd\n");
  close(duplicate);

  errno = 0;
  if (syscall(SYS_pidfd_getfd, pidfd, -1, 0) != -1 || errno != EBADF) {
    printf(
        "FAIL: recorded invalid targetfd did not return EBADF (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-pidfd-record-validation-failure errno=%d\n", EBADF);

  const int pidfds[] = {pidfd, pidfd, -1, -1};
  const int targets[] = {source, -1, source, -1};
  for (size_t i = 0; i < sizeof(pidfds) / sizeof(pidfds[0]); ++i) {
    errno = 0;
    if (syscall(SYS_pidfd_getfd, pidfds[i], targets[i], 1) != -1 ||
        errno != EINVAL) {
      printf(
          "FAIL: recorded reserved flags case %zu did not return EINVAL (errno=%d)\n",
          i,
          errno);
      return 1;
    }
  }
  printf("flock-pidfd-record-flags-failures errno=%d count=4\n", EINVAL);

  close(pidfd);
  close(source);
  printf("flock-pidfd-record-ok\n");
  return 0;
}

static int scenario_pidfd_getfd_relaxed_refusal(void) {
  errno = 0;
  if (syscall(SYS_pidfd_getfd, -1, -1, 0) != -1 || errno != EOPNOTSUPP) {
    printf(
        "FAIL: relaxed pidfd_getfd did not fail before validation (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-pidfd-relaxed-refused errno=%d\n", errno);
  return 0;
}

static int scenario_sent_after_fork(const char* scenario, int batched) {
  const char* path = lock_path(scenario);
  int sockets[2];
  if (socketpair(AF_UNIX, SOCK_DGRAM, 0, sockets) != 0) {
    printf("FAIL: socketpair failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }

  fflush(stdout);
  pid_t child = fork();
  if (child < 0) {
    printf("FAIL: fork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    close(sockets[0]);
    int received = receive_fd(sockets[1]);
    if (received < 0 || flock(received, LOCK_UN) != 0) {
      _exit(HARNESS_FAILURE);
    }
    _exit(0);
  }

  close(sockets[1]);
  int sent = open_lock(path);
  if (sent < 0 || flock(sent, LOCK_SH | LOCK_NB) != 0) {
    printf("FAIL: sender could not establish shared lock (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  printf("flock-sender-locked-after-fork\n");
  if ((batched ? send_fd_mmsg(sockets[0], sent) : send_fd(sockets[0], sent)) !=
      0) {
    printf(
        "FAIL: sendmsg could not transfer post-fork lock (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  close(sockets[0]);

  int status = 0;
  if (waitpid(child, &status, 0) < 0 || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 0) {
    printf(
        "FAIL: receiver could not unlock transferred fd (status=%d errno=%d)\n",
        status,
        errno);
    return HARNESS_FAILURE;
  }
  printf("flock-receiver-unlocked-transferred-lock\n");

  int contender = open_lock(path);
  if (contender < 0 || flock(contender, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: could not establish post-transfer contender (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }
  /* The receiver's unlock released the description's shared lock: a
   * nonblocking upgrade through the sender finds only the contender's. */
  errno = 0;
  if (flock(sent, LOCK_EX | LOCK_NB) != -1 || errno != EWOULDBLOCK) {
    printf("FAIL: post-transfer nonblocking upgrade returned errno=%d\n", errno);
    return 1;
  }
  printf("flock-sender-upgrade-would-block errno=%d\n", errno);

  flock(contender, LOCK_UN);
  close(contender);
  int probe = open_lock(path);
  if (probe < 0 || flock(probe, LOCK_EX | LOCK_NB) != 0) {
    printf(
        "FAIL: sender restored stale lock after receiver unlocked it (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-transfer-release-remained-unlocked\n");
  printf("flock-sent-after-fork-ok\n");
  close(probe);
  close(sent);
  return 0;
}

static int scenario_failed_send_preserves_state(void) {
  const char* path = lock_path("failed-send");
  int fd = open_lock(path);
  if (fd < 0 || flock(fd, LOCK_SH | LOCK_NB) != 0) {
    printf("FAIL: could not establish failed-send lock (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }

  char payload = "f"[0];
  struct iovec iov = {.iov_base = &payload, .iov_len = sizeof(payload)};
  char control[CMSG_SPACE(sizeof(fd))];
  memset(control, 0, sizeof(control));
  struct msghdr message = {0};
  message.msg_iov = &iov;
  message.msg_iovlen = 1;
  message.msg_control = control;
  message.msg_controllen = sizeof(control);
  struct cmsghdr* header = CMSG_FIRSTHDR(&message);
  header->cmsg_level = SOL_SOCKET;
  header->cmsg_type = SCM_RIGHTS;
  header->cmsg_len = CMSG_LEN(sizeof(fd));
  memcpy(CMSG_DATA(header), &fd, sizeof(fd));

  errno = 0;
  if (sendmsg(-1, &message, 0) != -1 || errno != EBADF) {
    printf("FAIL: invalid sendmsg did not return EBADF (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-failed-send-rejected errno=%d\n", errno);
  if (flock(fd, LOCK_EX) != 0) {
    printf(
        "FAIL: failed sendmsg discarded known flock state (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-after-failed-send-acquired\n");
  flock(fd, LOCK_UN);
  close(fd);
  return 0;
}

static int scenario_partial_sendmmsg(void) {
  const char* first_path = lock_path("partial-sendmmsg-first");
  char second_path[512];
  snprintf(second_path, sizeof(second_path), "%s-second", first_path);
  int sockets[2];
  if (socketpair(AF_UNIX, SOCK_DGRAM, 0, sockets) != 0) {
    printf("FAIL: socketpair failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }

  fflush(stdout);
  pid_t child = fork();
  if (child < 0) {
    printf("FAIL: fork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    close(sockets[0]);
    int received = receive_fd(sockets[1]);
    if (received < 0 || flock(received, LOCK_UN) != 0)
      _exit(HARNESS_FAILURE);
    _exit(0);
  }

  close(sockets[1]);
  int first = open_lock(first_path);
  int second = open(second_path, O_CREAT | O_RDWR | O_TRUNC, 0600);
  if (first < 0 || second < 0 || flock(first, LOCK_SH | LOCK_NB) != 0 ||
      flock(second, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: could not establish partial-sendmmsg locks (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }

  char payloads[2] = {"a"[0], "b"[0]};
  struct iovec iov[2] = {
      {.iov_base = &payloads[0], .iov_len = 1},
      {.iov_base = &payloads[1], .iov_len = 1},
  };
  char control[CMSG_SPACE(sizeof(first))];
  memset(control, 0, sizeof(control));
  struct mmsghdr messages[2] = {0};
  messages[0].msg_hdr.msg_iov = &iov[0];
  messages[0].msg_hdr.msg_iovlen = 1;
  messages[0].msg_hdr.msg_control = control;
  messages[0].msg_hdr.msg_controllen = sizeof(control);
  struct cmsghdr* header = CMSG_FIRSTHDR(&messages[0].msg_hdr);
  header->cmsg_level = SOL_SOCKET;
  header->cmsg_type = SCM_RIGHTS;
  header->cmsg_len = CMSG_LEN(sizeof(first));
  memcpy(CMSG_DATA(header), &first, sizeof(first));
  messages[1].msg_hdr.msg_iov = &iov[1];
  messages[1].msg_hdr.msg_iovlen = 1;
  messages[1].msg_hdr.msg_control = (void*)1;
  messages[1].msg_hdr.msg_controllen = CMSG_SPACE(sizeof(second));

  int sent = sendmmsg(sockets[0], messages, 2, 0);
  if (sent != 1) {
    printf("FAIL: partial sendmmsg returned %d (errno=%d)\n", sent, errno);
    return HARNESS_FAILURE;
  }
  printf("flock-partial-sendmmsg-sent-one\n");
  close(sockets[0]);
  int status = 0;
  if (waitpid(child, &status, 0) < 0 || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 0) {
    printf(
        "FAIL: partial receiver failed (status=%d errno=%d)\n", status, errno);
    return HARNESS_FAILURE;
  }

  /* The receiver joined the delivered description and unlocked it: it
   * holds nothing, and nothing else holds its file. */
  errno = 0;
  if (flock(first, LOCK_EX) != 0) {
    printf("FAIL: the delivered description's uncontended upgrade failed (errno=%d)\n", errno);
    return 1;
  }
  /* The second message carried nothing Linux read (its control data is
   * unreadable), so the second description never left this process; its
   * uncontended blocking upgrade is granted, as Linux does. */
  errno = 0;
  if (flock(second, LOCK_EX) != 0) {
    printf(
        "FAIL: the unsent description's uncontended blocking upgrade failed (errno=%d)\n",
        errno);
    return 1;
  }
  printf("flock-partial-sendmmsg-both-granted\n");
  close(first);
  close(second);
  return 0;
}

static int scenario_vfork_no_flock_state(void) {
  close(STDIN_FILENO);
  close(STDOUT_FILENO);
  close(STDERR_FILENO);
  pid_t child = vfork();
  if (child < 0)
    return HARNESS_FAILURE;
  if (child == 0)
    _exit(0);
  int status = 0;
  return waitpid(child, &status, 0) == child && WIFEXITED(status) &&
          WEXITSTATUS(status) == 0
      ? 0
      : HARNESS_FAILURE;
}

enum vfork_form {
  VFORK_SYSCALL,
  CLONE_VFORK_SYSCALL,
  CLONE3_VFORK_SYSCALL,
};

enum clone_files_form {
  CLONE_FILES_SYSCALL,
  CLONE3_FILES_SYSCALL,
};

static pid_t start_clone_files_process(enum clone_files_form form) {
  if (form == CLONE_FILES_SYSCALL)
    return (pid_t)syscall(
        SYS_clone, (unsigned long)(CLONE_FILES | SIGCHLD), NULL, NULL, NULL, 0);
  struct clone_args args = {
      .flags = CLONE_FILES,
      .exit_signal = SIGCHLD,
  };
  return (pid_t)syscall(SYS_clone3, &args, sizeof(args));
}

static int scenario_clone_files_process(enum clone_files_form form) {
  const char* name = form == CLONE_FILES_SYSCALL ? "clone-files-process"
                                                 : "clone3-files-process";
  char target_path[256];
  char replacement_path[256];
  snprintf(target_path, sizeof(target_path), "/tmp/hermit-%s-target", name);
  snprintf(
      replacement_path,
      sizeof(replacement_path),
      "/tmp/hermit-%s-replacement",
      name);
  int target = open(target_path, O_CREAT | O_RDWR | O_TRUNC, 0600);
  int replacement = open(replacement_path, O_CREAT | O_RDWR | O_TRUNC, 0600);
  if (target < 0 || replacement < 0 || write(replacement, "R", 1) != 1 ||
      lseek(replacement, 0, SEEK_SET) != 0) {
    printf("FAIL: could not prepare %s descriptors (errno=%d)\n", name, errno);
    return HARNESS_FAILURE;
  }

  fflush(stdout);
  pid_t child = start_clone_files_process(form);
  if (child < 0) {
    printf("flock-%s-refused errno=%d\n", name, errno);
    return errno == EOPNOTSUPP ? 0 : HARNESS_FAILURE;
  }
  if (child == 0) {
    if (close(target) != 0 || dup2(replacement, target) != target)
      _exit(HARNESS_FAILURE);
    _exit(0);
  }

  int status = 0;
  if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 0) {
    printf("FAIL: %s child failed (status=%d errno=%d)\n", name, status, errno);
    return HARNESS_FAILURE;
  }
  char observed = 0;
  if (read(target, &observed, 1) != 1 || observed != 'R') {
    printf(
        "FAIL: %s did not share the replaced descriptor slot (byte=%d errno=%d)\n",
        name,
        observed,
        errno);
    return 1;
  }
  printf("flock-%s-shared-mutation-observed\n", name);
  close(target);
  close(replacement);
  return 0;
}

static pid_t start_vfork_form(enum vfork_form form) {
  if (form == VFORK_SYSCALL)
    return vfork();
  if (form == CLONE_VFORK_SYSCALL)
    return (pid_t)syscall(
        SYS_clone, (unsigned long)(CLONE_VFORK | SIGCHLD), NULL, NULL, NULL, 0);
  struct clone_args args = {
      .flags = CLONE_VFORK,
      .exit_signal = SIGCHLD,
  };
  return (pid_t)syscall(SYS_clone3, &args, sizeof(args));
}

static int scenario_vfork_upgrade(int make_unknown, enum vfork_form form) {
  const char* path = lock_path("vfork-upgrade");
  int inherited = open_lock(path);
  int contender = open_lock(path);
  if (inherited < 0 || contender < 0 ||
      flock(inherited, LOCK_SH | LOCK_NB) != 0 ||
      flock(contender, LOCK_SH | LOCK_NB) != 0) {
    printf(
        "FAIL: could not establish vfork upgrade contention (errno=%d)\n",
        errno);
    return HARNESS_FAILURE;
  }

  if (make_unknown) {
    fflush(stdout);
    pid_t fork_child = fork();
    if (fork_child < 0)
      return HARNESS_FAILURE;
    if (fork_child == 0)
      _exit(0);
    int fork_status = 0;
    if (waitpid(fork_child, &fork_status, 0) != fork_child ||
        !WIFEXITED(fork_status) || WEXITSTATUS(fork_status) != 0)
      return HARNESS_FAILURE;
  }

  fflush(stdout);
  pid_t child = start_vfork_form(form);
  if (child < 0) {
    printf("FAIL: vfork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    (void)flock(inherited, LOCK_EX);
    _exit(1);
  }
  printf(
      "FAIL: copied vfork child returned from blocking flock (status=%ld)\n",
      (long)child);
  return 1;
}

enum pipe_lock {
  PIPE_NEVER_LOCKED,
  PIPE_LOCKED_BEFORE_FORK,
  PIPE_LOCKED_AFTER_FORK,
};

/* A pipe, an ordinary fork whose child exits, then vfork + exec: the shape of
 * `make -jN`, which creates its job pipes, forks a job, and later spawns
 * another through vfork. `lock` adds a flock on the pipe before or after the
 * fork, for the two negative controls. */
static int scenario_pipe_fork_vfork(enum pipe_lock lock) {
  int pipe_fds[2];
  if (pipe(pipe_fds) != 0) {
    printf("FAIL: pipe failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (lock == PIPE_LOCKED_BEFORE_FORK && flock(pipe_fds[0], LOCK_EX) != 0) {
    printf("FAIL: LOCK_EX on the pipe was refused (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }

  fflush(stdout);
  pid_t fork_child = fork();
  if (fork_child < 0) {
    printf("FAIL: fork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (fork_child == 0)
    _exit(0);
  int fork_status = 0;
  if (waitpid(fork_child, &fork_status, 0) != fork_child ||
      !WIFEXITED(fork_status) || WEXITSTATUS(fork_status) != 0) {
    printf("FAIL: forked child did not exit 0 (status=%d)\n", fork_status);
    return HARNESS_FAILURE;
  }
  if (lock == PIPE_LOCKED_AFTER_FORK &&
      flock(pipe_fds[0], LOCK_EX | LOCK_NB) != 0) {
    printf("FAIL: LOCK_EX|LOCK_NB on the pipe was refused (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }

  fflush(stdout);
  pid_t child = vfork();
  if (child < 0) {
    printf("FAIL: vfork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    execl(self_path, self_path, "exit-zero", (char*)NULL);
    _exit(127);
  }
  int status = 0;
  if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 0) {
    printf("FAIL: vfork child did not exec and exit 0 (status=%d)\n", status);
    return 1;
  }
  printf("flock-pipe-fork-vfork-ok lock=%d\n", (int)lock);
  close(pipe_fds[0]);
  close(pipe_fds[1]);
  return 0;
}

/* The descriptor number the copied-pidfd-getfd holder locks, fixed so the
 * parent's copied child can name it without another channel. */
#define COPIED_PIDFD_HOLDER_FD 50

static int scenario_copied_pidfd_getfd(void) {
  const char* path = lock_path("copied-pidfd-getfd");
  int gate[2];
  int ready[2];
  if (pipe(gate) != 0 || pipe(ready) != 0) {
    printf("FAIL: pipe failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  fflush(stdout);
  pid_t holder = fork();
  if (holder < 0) {
    printf("FAIL: fork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (holder == 0) {
    /* A fresh description, opened after the fork, so Detcore in the holder
     * knows its mode: the blocking LOCK_SH leaves a held claim. */
    close(gate[1]);
    close(ready[0]);
    int fd = open_lock(path);
    char byte = 'r';
    if (fd < 0 || dup2(fd, COPIED_PIDFD_HOLDER_FD) != COPIED_PIDFD_HOLDER_FD ||
        flock(COPIED_PIDFD_HOLDER_FD, LOCK_SH) != 0 ||
        write(ready[1], &byte, 1) != 1)
      _exit(HARNESS_FAILURE);
    /* Wait until the parent closes the gate. */
    (void)read(gate[0], &byte, 1);
    _exit(0);
  }
  close(gate[0]);
  close(ready[1]);
  char byte = 0;
  if (read(ready[0], &byte, 1) != 1) {
    printf("FAIL: holder did not take its lock\n");
    return HARNESS_FAILURE;
  }
  int pidfd = (int)syscall(SYS_pidfd_open, holder, 0);
  if (pidfd < 0) {
    printf("FAIL: pidfd_open failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  fflush(stdout);
  pid_t child = vfork();
  if (child < 0) {
    printf("FAIL: vfork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    int duplicate =
        (int)syscall(SYS_pidfd_getfd, pidfd, COPIED_PIDFD_HOLDER_FD, 0);
    if (duplicate >= 0) {
      (void)flock(duplicate, LOCK_UN);
      _exit(0);
    }
    _exit(errno == EPERM ? 10 : 3);
  }
  int status = 0;
  (void)waitpid(child, &status, 0);
  close(gate[1]);
  (void)waitpid(holder, NULL, 0);
  if (WIFEXITED(status) && WEXITSTATUS(status) == 10) {
    /* --allow-unsupported-syscalls: DBT answered EPERM without running it. */
    printf("flock-copied-pidfd-getfd-refused errno=EPERM\n");
    return 0;
  }
  printf(
      "FAIL: copied vfork child reached pidfd_getfd (status=%d)\n", status);
  return 1;
}

static int scenario_copied_recvmsg_import(void) {
  int sockets[2];
  int gate[2];
  int ready[2];
  int rng = open("/dev/urandom", O_RDONLY);
  if (rng < 0 || socketpair(AF_UNIX, SOCK_STREAM, 0, sockets) != 0 ||
      pipe(gate) != 0 || pipe(ready) != 0) {
    printf("FAIL: could not prepare the import scenario (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  fflush(stdout);
  pid_t holder = fork();
  if (holder < 0) {
    printf("FAIL: fork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (holder == 0) {
    close(gate[1]);
    close(ready[0]);
    char byte = 'r';
    if (flock(rng, LOCK_SH) != 0 || send_fd(sockets[1], rng) != 0 ||
        write(ready[1], &byte, 1) != 1)
      _exit(HARNESS_FAILURE);
    /* Wait until the parent closes the gate. */
    (void)read(gate[0], &byte, 1);
    _exit(0);
  }
  close(gate[0]);
  close(ready[1]);
  char byte = 0;
  if (read(ready[0], &byte, 1) != 1) {
    printf("FAIL: holder did not lock and send its description\n");
    return HARNESS_FAILURE;
  }
  /* Only the holder (and the message in flight) holds it now. */
  close(rng);
  fflush(stdout);
  pid_t child = vfork();
  if (child < 0) {
    printf("FAIL: vfork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    int imported = receive_fd(sockets[0]);
    if (imported >= 0) {
      (void)flock(imported, LOCK_UN);
      _exit(0);
    }
    _exit(errno == EPERM ? 10 : 3);
  }
  int status = 0;
  (void)waitpid(child, &status, 0);
  close(gate[1]);
  (void)waitpid(holder, NULL, 0);
  if (WIFEXITED(status) && WEXITSTATUS(status) == 10) {
    /* --allow-unsupported-syscalls: DBT answered EPERM without running it. */
    printf("flock-copied-recvmsg-import-refused errno=EPERM\n");
    return 0;
  }
  printf("FAIL: copied vfork child reached recvmsg (status=%d)\n", status);
  return 1;
}

static int scenario_copied_native_locks(void) {
  int fd = open_lock(lock_path("copied-native-locks"));
  if (fd < 0) {
    printf("FAIL: could not open the lock file (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  fflush(stdout);
  pid_t child = vfork();
  if (child < 0) {
    printf("FAIL: vfork failed (errno=%d)\n", errno);
    return HARNESS_FAILURE;
  }
  if (child == 0) {
    struct flock query = {.l_type = F_WRLCK, .l_whence = SEEK_SET};
    if (fcntl(fd, F_OFD_GETLK, &query) != 0 || query.l_type != F_UNLCK)
      _exit(3);
    struct flock posix = {.l_type = F_WRLCK, .l_whence = SEEK_SET};
    if (fcntl(fd, F_SETLK, &posix) != 0)
      _exit(4);
    posix.l_type = F_UNLCK;
    if (fcntl(fd, F_SETLK, &posix) != 0)
      _exit(5);
    _exit(0);
  }
  int status = 0;
  if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 0) {
    printf("FAIL: copied child's native lock calls failed (status=%d)\n", status);
    return 1;
  }
  printf("flock-copied-native-locks-ok\n");
  close(fd);
  return 0;
}

/* A process outside the run holds LOCK_EX on argv[2]. The first description's
 * LOCK_EX|LOCK_NB, which Detcore's flock model grants, finds that lock when
 * Detcore mirrors it on the host, and is refused by name (ENOLCK under
 * --allow-unsupported-syscalls); the model then holds no lock for it, so a
 * second description's LOCK_SH|LOCK_NB is granted by the model too, and
 * refused the same way, never answered EWOULDBLOCK from a lock the first
 * description does not hold. HERMIT ONLY: natively both get EWOULDBLOCK. */
static int scenario_outside_holder(void) {
  const char* path = lock_path("outside-holder");
  int first = open(path, O_RDWR);
  int second = open(path, O_RDWR);
  if (first < 0 || second < 0) {
    printf("FAIL: could not open %s (errno=%d)\n", path, errno);
    return HARNESS_FAILURE;
  }
  errno = 0;
  if (flock(first, LOCK_EX | LOCK_NB) == 0) {
    printf("FAIL: LOCK_EX|LOCK_NB was granted against the outside holder\n");
    return 1;
  }
  printf("flock-outside-first errno=%d\n", errno);
  errno = 0;
  if (flock(second, LOCK_SH | LOCK_NB) == 0) {
    printf("FAIL: LOCK_SH|LOCK_NB was granted against the outside holder\n");
    return 1;
  }
  printf("flock-outside-second errno=%d\n", errno);
  printf("flock-outside-holder-ok\n");
  close(first);
  close(second);
  return 0;
}

static int scenario_holder(void) {
  const char* path = lock_path("holder");
  int fd = lock_override != NULL ? open(path, O_RDONLY) : open_lock(path);
  if (fd < 0) {
    printf("FAIL: could not open %s (errno=%d)\n", path, errno);
    return HARNESS_FAILURE;
  }
  errno = 0;
  if (flock(fd, LOCK_EX | LOCK_NB) != 0) {
    printf("FAIL: LOCK_EX was refused (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-holder-acquired\n");
  if (flock(fd, LOCK_UN) != 0) {
    printf("FAIL: LOCK_UN was refused (errno=%d)\n", errno);
    return 1;
  }
  printf("flock-holder-ok\n");
  close(fd);
  return 0;
}

int main(int argc, char** argv) {
  setvbuf(stdout, NULL, _IOLBF, 0);
  const char* scenario = (argc > 1) ? argv[1] : "exclusion";
  self_path = argv[0];
  if (argc > 2) {
    lock_override = argv[2];
  }
  if (strcmp(scenario, "exclusion") == 0) {
    return scenario_exclusion();
  }
  if (strcmp(scenario, "upgrade-waits") == 0) {
    return scenario_upgrade_waits();
  }
  if (strcmp(scenario, "received") == 0) {
    return scenario_received();
  }
  if (strcmp(scenario, "kernel-upgrade") == 0) {
    return scenario_kernel_upgrade();
  }
  if (strcmp(scenario, "kernel-unknown") == 0) {
    return scenario_kernel_unknown();
  }
  if (strcmp(scenario, "outside-holder") == 0) {
    return scenario_outside_holder();
  }
  if (strcmp(scenario, "vfork-refusal") == 0) {
    return scenario_vfork_refusal();
  }
  if (strcmp(scenario, "fork-safe-operations") == 0) {
    return scenario_fork_safe_operations();
  }
  if (strcmp(scenario, "fork-vfork-blocking") == 0) {
    return scenario_fork_vfork_blocking();
  }
  if (strcmp(scenario, "failed-clone") == 0) {
    return scenario_failed_clone();
  }
  if (strcmp(scenario, "pidfd-getfd") == 0) {
    return scenario_pidfd_getfd();
  }
  if (strcmp(scenario, "pidfd-getfd-record") == 0) {
    return scenario_pidfd_getfd_record();
  }
  if (strcmp(scenario, "pidfd-getfd-relaxed-refusal") == 0) {
    return scenario_pidfd_getfd_relaxed_refusal();
  }
  if (strcmp(scenario, "sent-after-fork") == 0) {
    return scenario_sent_after_fork(scenario, 0);
  }
  if (strcmp(scenario, "sent-after-fork-mmsg") == 0) {
    return scenario_sent_after_fork(scenario, 1);
  }
  if (strcmp(scenario, "failed-send") == 0) {
    return scenario_failed_send_preserves_state();
  }
  if (strcmp(scenario, "partial-sendmmsg") == 0) {
    return scenario_partial_sendmmsg();
  }
  if (strcmp(scenario, "vfork-no-flock-state") == 0) {
    return scenario_vfork_no_flock_state();
  }
  if (strcmp(scenario, "vfork-upgrade") == 0) {
    return scenario_vfork_upgrade(0, VFORK_SYSCALL);
  }
  if (strcmp(scenario, "vfork-unknown-upgrade") == 0) {
    return scenario_vfork_upgrade(1, VFORK_SYSCALL);
  }
  if (strcmp(scenario, "clone-vfork-upgrade") == 0) {
    return scenario_vfork_upgrade(0, CLONE_VFORK_SYSCALL);
  }
  if (strcmp(scenario, "clone3-vfork-upgrade") == 0) {
    return scenario_vfork_upgrade(0, CLONE3_VFORK_SYSCALL);
  }
  if (strcmp(scenario, "clone-files-process") == 0) {
    return scenario_clone_files_process(CLONE_FILES_SYSCALL);
  }
  if (strcmp(scenario, "clone3-files-process") == 0) {
    return scenario_clone_files_process(CLONE3_FILES_SYSCALL);
  }
  if (strcmp(scenario, "pipe-fork-vfork") == 0) {
    return scenario_pipe_fork_vfork(PIPE_NEVER_LOCKED);
  }
  if (strcmp(scenario, "locked-pipe-fork-vfork") == 0) {
    return scenario_pipe_fork_vfork(PIPE_LOCKED_BEFORE_FORK);
  }
  if (strcmp(scenario, "pipe-fork-locked-vfork") == 0) {
    return scenario_pipe_fork_vfork(PIPE_LOCKED_AFTER_FORK);
  }
  if (strcmp(scenario, "copied-pidfd-getfd") == 0) {
    return scenario_copied_pidfd_getfd();
  }
  if (strcmp(scenario, "copied-recvmsg-import") == 0) {
    return scenario_copied_recvmsg_import();
  }
  if (strcmp(scenario, "copied-native-locks") == 0) {
    return scenario_copied_native_locks();
  }
  if (strcmp(scenario, "exit-zero") == 0) {
    return 0;
  }
  if (strcmp(scenario, "holder") == 0) {
    return scenario_holder();
  }
  printf("FAIL: unknown scenario %s\n", scenario);
  return HARNESS_FAILURE;
}
