/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Regression guest for Detcore's ownership table seen from a user namespace
 * the guest makes: ids are named, and shown, through that namespace's maps,
 * as Linux does on every entry and exit (kernel/user_namespace.c):
 *
 * - chown_common (fs/open.c) maps the requested ids with make_kuid, and an
 *   id the caller's namespace does not map is EINVAL;
 * - chown_ok and chgrp_ok (fs/attr.c) let CAP_CHOWN in the namespace change
 *   only a file whose owner and group the namespace maps
 *   (capable_wrt_inode_uidgid, kernel/capability.c), else EPERM;
 * - stat shows each id through the reader's namespace, an unmapped one as
 *   the overflow id 65534 (from_kuid_munged).
 *
 * The guest runs as root of a namespace that maps a full id range (Hermit's
 * container, with Detcore's table; natively, podman's). In it, it gives files
 * owners 42:42 and 0:42, then forks two children, each of which unshares a
 * user namespace of its own:
 *
 * - one writes no map, so every id is unmapped;
 * - one writes "5 0 1" to uid_map and gid_map (after "deny" to setgroups),
 *   so its 5 is the parent's 0.
 *
 * Every expectation below is Linux's. Success is printing
 * "chown-user-namespace-ok" and exiting 0; each failure names the call, what
 * was expected and what was observed.
 */

#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures = 0;

static void expect_owner(const char* what, const char* path, uid_t want_uid,
                         gid_t want_gid) {
  struct stat st;
  if (stat(path, &st) != 0) {
    printf("FAIL     %-52s stat errno=%d\n", what, errno);
    failures++;
  } else if (st.st_uid != want_uid || st.st_gid != want_gid) {
    printf("FAIL     %-52s expected %u:%u, got %u:%u\n", what,
           (unsigned)want_uid, (unsigned)want_gid, (unsigned)st.st_uid,
           (unsigned)st.st_gid);
    failures++;
  } else {
    printf("ok       %-52s %u:%u\n", what, (unsigned)st.st_uid,
           (unsigned)st.st_gid);
  }
}

static void expect_result(const char* what, int rc, int want_errno) {
  int got = rc == 0 ? 0 : errno;
  if (got != want_errno) {
    printf("FAIL     %-52s expected %s, got %s\n", what,
           want_errno ? strerror(want_errno) : "success",
           got ? strerror(got) : "success");
    failures++;
  } else {
    printf("ok       %-52s %s\n", what, got ? strerror(got) : "success");
  }
}

static void write_file(const char* path, const char* text) {
  int fd = open(path, O_WRONLY | O_CLOEXEC);
  if (fd < 0 || write(fd, text, strlen(text)) != (ssize_t)strlen(text)) {
    printf("FAIL     write %-46s errno=%d\n", path, errno);
    exit(2);
  }
  close(fd);
}

static void make_file(const char* path) {
  int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY | O_CLOEXEC, 0644);
  if (fd < 0) {
    printf("FAIL     create %-45s errno=%d\n", path, errno);
    exit(2);
  }
  close(fd);
}

/* A child in a new user namespace with no map: every id is unmapped. */
static int unmapped_child(void) {
  if (unshare(CLONE_NEWUSER) != 0) {
    printf("FAIL     unshare(CLONE_NEWUSER) errno=%d\n", errno);
    return 2;
  }
  expect_result("no map: chown(own, 5, 5)", chown("own", 5, 5), EINVAL);
  expect_result("no map: chown(own, -1, 0)", chown("own", (uid_t)-1, 0),
                EINVAL);
  expect_result("no map: chown(own, -1, -1)",
                chown("own", (uid_t)-1, (gid_t)-1), 0);
  expect_owner("no map: stat(own) shows the overflow id", "own", 65534, 65534);
  expect_owner("no map: stat(foreign) shows the overflow id", "foreign",
               65534, 65534);
  return failures ? 1 : 0;
}

/* A child in a new user namespace whose 5 is its parent's 0. */
static int mapped_child(void) {
  if (unshare(CLONE_NEWUSER) != 0) {
    printf("FAIL     unshare(CLONE_NEWUSER) errno=%d\n", errno);
    return 2;
  }
  write_file("/proc/self/setgroups", "deny");
  write_file("/proc/self/uid_map", "5 0 1\n");
  write_file("/proc/self/gid_map", "5 0 1\n");
  expect_owner("5 0 1: stat(own) shows the mapped ids", "own", 5, 5);
  expect_owner("5 0 1: stat(foreign) shows the overflow id", "foreign", 65534,
               65534);
  expect_owner("5 0 1: stat(half) maps the owner only", "half", 5, 65534);
  expect_result("5 0 1: chown(own, 6, -1), an unmapped id",
                chown("own", 6, (gid_t)-1), EINVAL);
  expect_result("5 0 1: chown(own, 0, 0), unmapped ids",
                chown("own", 0, 0), EINVAL);
  expect_result("5 0 1: chown(own, 5, 5), within the map",
                chown("own", 5, 5), 0);
  expect_result("5 0 1: chown(foreign, 5, 5), an unmapped owner",
                chown("foreign", 5, 5), EPERM);
  expect_result("5 0 1: chown(foreign, -1, 5), an unmapped owner",
                chown("foreign", (uid_t)-1, 5), EPERM);
  expect_result("5 0 1: chown(half, 5, 5), its own file",
                chown("half", 5, 5), 0);
  expect_owner("5 0 1: stat(half) after the chown", "half", 5, 5);
  expect_owner("5 0 1: stat(foreign) is unchanged", "foreign", 65534, 65534);
  return failures ? 1 : 0;
}

static void run_child(const char* what, int (*body)(void)) {
  fflush(stdout);
  pid_t pid = fork();
  if (pid < 0) {
    printf("FAIL     fork errno=%d\n", errno);
    failures++;
    return;
  }
  if (pid == 0) {
    int rc = body();
    fflush(stdout);
    _exit(rc);
  }
  int status = 0;
  if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 0) {
    printf("FAIL     %-52s status=0x%x\n", what, status);
    failures++;
  }
}

int main(void) {
  char dir[] = "/tmp/chown-user-namespace-XXXXXX";
  if (mkdtemp(dir) == NULL || chdir(dir) != 0) {
    printf("FAIL     mkdtemp/chdir errno=%d\n", errno);
    return 2;
  }
  make_file("own");
  make_file("foreign");
  make_file("half");
  expect_result("root: chown(foreign, 42, 42)", chown("foreign", 42, 42), 0);
  expect_result("root: chown(half, -1, 42)", chown("half", (uid_t)-1, 42), 0);

  run_child("the unmapped namespace's checks", unmapped_child);
  run_child("the mapped namespace's checks", mapped_child);

  /* Outside, the same files show the parent namespace's ids. */
  expect_owner("root: stat(own)", "own", 0, 0);
  expect_owner("root: stat(foreign)", "foreign", 42, 42);
  expect_owner("root: stat(half), changed inside to its 5:5", "half", 0, 0);

  unlink("own");
  unlink("foreign");
  unlink("half");
  rmdir(dir);
  if (failures) {
    printf("%d failure(s)\n", failures);
    return 1;
  }
  printf("chown-user-namespace-ok\n");
  return 0;
}
