/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * copy_file_range(2) parity probe. The file keeps the name it had while
 * Detcore refused every call with ENOSYS; its manifest row names it.
 *
 * copy_file_range performs an in-kernel byte copy between two file
 * descriptors. Detcore hands it to the kernel in the caller's turn, so every
 * backend must copy as Linux does (fs/read_write.c, vfs_copy_file_range): two
 * regular files on one filesystem (both in /tmp) are copied up to the
 * source's end.
 *
 * A single process creates a source file holding the six bytes "abcdef" and
 * an empty destination file, then calls copy_file_range with explicit
 * offsets to copy them. The contract requires:
 *
 *   - copy_file_range returns 6 and writes both offsets back as 6,
 *   - the destination now holds the six bytes (size 6, the same bytes),
 *   - the source is unchanged (size 6).
 *
 * The sizes come from fstat, a pure function of what was written. The
 * printed checksum is derived by reading the destination back and equals
 * 'a'+'b'+'c'+'d'+'e'+'f' = 597. Only invariants are printed:
 *
 *   copy_file_range src=6 dst=6 checksum=597 ok=4
 *
 * It is deliberately free of gated concerns: single process, no fork/thread,
 * and no pid, timestamp, cpu-time, inode, device, uid, gid, or address is
 * observed.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define PAYLOAD "abcdef"
#define PAYLOAD_LEN 6

static void fail(const char* message) {
  fprintf(stderr, "%s: %s\n", message, strerror(errno));
  exit(1);
}

static long fd_size(int fd) {
  struct stat st;
  if (fstat(fd, &st) != 0)
    fail("fstat");
  return (long)st.st_size;
}

int main(void) {
  char src_template[] = "/tmp/copy_file_range_src_XXXXXX";
  char dst_template[] = "/tmp/copy_file_range_dst_XXXXXX";

  int src_fd = mkstemp(src_template);
  if (src_fd < 0)
    fail("mkstemp src");
  int dst_fd = mkstemp(dst_template);
  if (dst_fd < 0)
    fail("mkstemp dst");

  if (write(src_fd, PAYLOAD, PAYLOAD_LEN) != PAYLOAD_LEN)
    fail("write payload");

  enum { EXPECTED_CHECKS = 4 };
  int ok = 0;

  /* copy_file_range copies the six bytes and writes both offsets back. */
  off_t in_off = 0;
  off_t out_off = 0;
  errno = 0;
  ssize_t copied =
      copy_file_range(src_fd, &in_off, dst_fd, &out_off, PAYLOAD_LEN, 0);
  if (copied == PAYLOAD_LEN && in_off == PAYLOAD_LEN && out_off == PAYLOAD_LEN)
    ok++;

  /* The destination now holds the payload's six bytes. */
  if (fd_size(dst_fd) == PAYLOAD_LEN)
    ok++;

  /* The source is unchanged and still holds the full payload. */
  if (fd_size(src_fd) == PAYLOAD_LEN)
    ok++;

  /* Derive a content checksum by reading the destination back. */
  char buf[PAYLOAD_LEN];
  if (pread(dst_fd, buf, PAYLOAD_LEN, 0) != PAYLOAD_LEN)
    fail("pread copy");
  if (memcmp(buf, PAYLOAD, PAYLOAD_LEN) == 0)
    ok++;
  long checksum = 0;
  for (size_t i = 0; i < PAYLOAD_LEN; i++)
    checksum += (unsigned char)buf[i];

  long src_size = fd_size(src_fd);
  long dst_size = fd_size(dst_fd);

  if (close(src_fd) != 0)
    fail("close src");
  if (close(dst_fd) != 0)
    fail("close dst");
  if (unlink(src_template) != 0)
    fail("unlink src");
  if (unlink(dst_template) != 0)
    fail("unlink dst");

  printf(
      "copy_file_range src=%ld dst=%ld checksum=%ld ok=%d\n",
      src_size,
      dst_size,
      checksum,
      ok);
  /* Route a behavioural failure into the exit status. Without this the guest
     exits 0 whatever `ok` reached, so a regression only lowered the printed
     number -- and under --verify both runs lower it identically, so the
     comparison still matches and the cell stays green. Every check above is
     unchanged; this only requires all of them. */
  if (ok != EXPECTED_CHECKS) {
    fprintf(
        stderr,
        "copy_file_range completed %d of %d checks\n",
        ok,
        EXPECTED_CHECKS);
    return 1;
  }
  return 0;
}
