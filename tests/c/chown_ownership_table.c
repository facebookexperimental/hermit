/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * Regression guest for Detcore's ownership table (step M8 of the guest-mounts
 * design): Hermit's container maps one id, so a guest root's chown to any
 * other owner cannot be stored on the host filesystem, and Detcore keeps the
 * owner instead. Every expectation below is what Linux shows in a user
 * namespace that maps a full subordinate id range (podman's), where root's
 * chown to these ids succeeds; it was measured there with the same calls.
 *
 * Run with virtual metadata (Hermit's default). Success is printing
 * "chown-ownership-table-ok" and exiting 0; every failure names the call,
 * what was expected, and what was observed.
 */

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <unistd.h>

static int failures = 0;

static void expect_owner(const char* what, int rc, uid_t uid, gid_t gid,
                         uid_t want_uid, gid_t want_gid) {
  if (rc != 0) {
    printf("FAIL     %-48s rc=%d errno=%d\n", what, rc, errno);
    failures++;
  } else if (uid != want_uid || gid != want_gid) {
    printf("FAIL     %-48s expected %u:%u, got %u:%u\n", what,
           (unsigned)want_uid, (unsigned)want_gid, (unsigned)uid,
           (unsigned)gid);
    failures++;
  } else {
    printf("ok       %-48s %u:%u\n", what, (unsigned)uid, (unsigned)gid);
  }
}

static void expect_path(const char* what, const char* path, int follow,
                        uid_t want_uid, gid_t want_gid) {
  struct stat st;
  int rc = follow ? stat(path, &st) : lstat(path, &st);
  expect_owner(what, rc, st.st_uid, st.st_gid, want_uid, want_gid);
}

static void expect_fd(const char* what, int fd, uid_t want_uid,
                      gid_t want_gid) {
  struct stat st;
  int rc = fstat(fd, &st);
  expect_owner(what, rc, st.st_uid, st.st_gid, want_uid, want_gid);
}

static void expect_statx(const char* what, const char* path, uid_t want_uid,
                         gid_t want_gid) {
  struct statx stx;
  int rc = statx(AT_FDCWD, path, 0, STATX_UID | STATX_GID, &stx);
  expect_owner(what, rc, stx.stx_uid, stx.stx_gid, want_uid, want_gid);
}

static void expect_ok(const char* what, int rc) {
  if (rc != 0) {
    printf("FAIL     %-48s rc=%d errno=%d\n", what, rc, errno);
    failures++;
  }
}

static void expect_mode(const char* what, const char* path, mode_t want) {
  struct stat st;
  if (stat(path, &st) != 0) {
    printf("FAIL     %-48s stat errno=%d\n", what, errno);
    failures++;
  } else if ((st.st_mode & 07777) != want) {
    printf("FAIL     %-48s expected mode %04o, got %04o\n", what,
           (unsigned)want, (unsigned)(st.st_mode & 07777));
    failures++;
  } else {
    printf("ok       %-48s mode %04o\n", what, (unsigned)want);
  }
}

int main(int argc, char** argv) {
  /* The scratch directory's parent: the guest's private /tmp by default. */
  char dir[4096];
  snprintf(dir, sizeof(dir), "%s/chown-ownership-table-XXXXXX",
           argc > 1 ? argv[1] : "/tmp");
  if (mkdtemp(dir) == NULL || chdir(dir) != 0) {
    perror("mkdtemp/chdir");
    return 1;
  }

  /* A file the guest creates reads 0:0; chown to another owner is kept. */
  int fd = open("f", O_CREAT | O_RDWR, 0644);
  if (fd < 0) {
    perror("open f");
    return 1;
  }
  expect_path("new file", "f", 1, 0, 0);
  expect_ok("chown(f, 42, 42)", chown("f", 42, 42));
  expect_path("stat after chown(42, 42)", "f", 1, 42, 42);
  expect_fd("fstat after chown(42, 42)", fd, 42, 42);
  expect_statx("statx after chown(42, 42)", "f", 42, 42);

  /* -1 keeps an id. */
  expect_ok("chown(f, 1000, -1)", chown("f", 1000, (gid_t)-1));
  expect_path("stat after chown(1000, -1)", "f", 1, 1000, 42);

  /* Hard links share the owner, both ways. */
  expect_ok("link(f, g)", link("f", "g"));
  expect_path("stat of the hard link", "g", 1, 1000, 42);
  expect_ok("chown(g, -1, 7)", chown("g", (uid_t)-1, 7));
  expect_path("stat of f after chgrp through g", "f", 1, 1000, 7);

  /* lchown and AT_SYMLINK_NOFOLLOW change the link, chown its target. */
  expect_ok("symlink(f, l)", symlink("f", "l"));
  expect_ok("lchown(l, 5, 6)", lchown("l", 5, 6));
  expect_path("lstat of the link", "l", 0, 5, 6);
  expect_path("stat through the link", "l", 1, 1000, 7);
  expect_ok("fchownat(l, 8, 9, NOFOLLOW)",
            fchownat(AT_FDCWD, "l", 8, 9, AT_SYMLINK_NOFOLLOW));
  expect_path("lstat after fchownat NOFOLLOW", "l", 0, 8, 9);
  expect_ok("chown(l, 11, 12)", chown("l", 11, 12));
  expect_path("stat of f after chown through l", "f", 1, 11, 12);
  expect_path("lstat of l after chown through l", "l", 0, 8, 9);

  /* fchown and fchownat with AT_EMPTY_PATH name the descriptor's file. */
  expect_ok("fchown(fd, 21, 22)", fchown(fd, 21, 22));
  expect_fd("fstat after fchown", fd, 21, 22);
  expect_ok("fchownat(fd, \"\", AT_EMPTY_PATH)",
            fchownat(fd, "", 24, 25, AT_EMPTY_PATH));
  expect_path("stat after fchownat AT_EMPTY_PATH", "g", 1, 24, 25);

  /* An unlinked file keeps its owner through its descriptor, and a new
   * file does not inherit it, whatever inode the host gives the new file. */
  expect_ok("unlink(f)", unlink("f"));
  expect_ok("unlink(g)", unlink("g"));
  expect_fd("fstat of the unlinked file", fd, 24, 25);
  close(fd);
  int fresh = open("h", O_CREAT | O_RDWR, 0644);
  if (fresh < 0) {
    perror("open h");
    return 1;
  }
  expect_fd("a new file starts at the kernel's owner", fresh, 0, 0);
  close(fresh);

  /* A chown to the owner a file shows stores nothing and shows it. */
  expect_ok("chown(h, 0, 0)", chown("h", 0, 0));
  expect_path("stat after chown(0, 0)", "h", 1, 0, 0);

  /* The kernel still clears set-id bits: chown_common sets ATTR_KILL_SUID
   * for every non-directory, and ATTR_KILL_SGID for a group-executable one
   * (fs/open.c, fs/attr.c, Linux 7.1). */
  int s = open("s", O_CREAT | O_RDWR, 0644);
  if (s < 0 || fchmod(s, 06755) != 0) {
    perror("set-id canary");
    return 1;
  }
  close(s);
  expect_ok("chown(s, 7, 7)", chown("s", 7, 7));
  expect_mode("chown cleared S_ISUID and S_ISGID", "s", 0755);
  expect_path("set-id file owner", "s", 1, 7, 7);

  unlink("s");
  unlink("h");
  unlink("l");
  rmdir(dir);
  if (failures != 0) {
    printf("chown-ownership-table-FAILED %d\n", failures);
    return 1;
  }
  printf("chown-ownership-table-ok\n");
  return 0;
}
