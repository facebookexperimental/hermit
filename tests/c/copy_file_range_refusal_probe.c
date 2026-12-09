/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// copy_file_range answers as Linux 5.19 and later does (fs/read_write.c,
// copy_file_range and vfs_copy_file_range). The file keeps the name it had
// while Detcore answered every call with ENOSYS: its test target,
// hermit-cli/tests/copy_file_range_refusal.rs, and the validation DAG name it.
//
// Usage: copy_file_range_refusal_probe [DIRECTORY]   (DIRECTORY: /tmp)
//   In DIRECTORY, on one filesystem, a 15-byte source and an empty
//   destination; then one line per case, each with Linux's answer:
//   - the descriptors' own offsets: the 15 bytes, both offsets moved to 15;
//   - explicit offsets (source 4, destination 0, 100 bytes asked): the 11
//     bytes to the source's end, the offsets written back (15 and 11), the
//     descriptors' own offsets unmoved;
//   - at the source's end: 0;
//   - flags 1: EINVAL;
//   - a destination open read-only: EBADF;
//   - a directory as the source: EISDIR;
//   - overlapping ranges of one file: EINVAL;
//   - /proc/self/status to the destination, two superblocks: EXDEV;
//   and failures=N, the cases whose answer was not Linux's. Exits 1 if any.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_copy_file_range
#define SYS_copy_file_range 326
#endif

static int failures;

static long copy(int in, off_t* in_off, int out, off_t* out_off, size_t len, unsigned flags) {
  errno = 0;
  return syscall(SYS_copy_file_range, in, in_off, out, out_off, len, flags);
}

// Prints `what: <errno name>` and counts it unless it is `want`.
static void expect_errno(const char* what, long rc, int want) {
  if (rc == -1) {
    printf("%s: %s\n", what, strerrorname_np(errno));
  } else {
    printf("%s: returned %ld\n", what, rc);
  }
  failures += !(rc == -1 && errno == want);
}

int main(int argc, char** argv) {
  const char* directory = argc > 1 ? argv[1] : "/tmp";
  char source_path[512], destination_path[512];
  snprintf(source_path, sizeof source_path, "%s/copy-file-range-source", directory);
  snprintf(destination_path, sizeof destination_path, "%s/copy-file-range-destination", directory);
  int source = open(source_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  int destination = open(destination_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  if (source < 0 || destination < 0 || write(source, "copy-file-range", 15) != 15 ||
      lseek(source, 0, SEEK_SET) != 0) {
    perror("prepare");
    return 2;
  }

  long rc = copy(source, NULL, destination, NULL, 4096, 0);
  char bytes[32] = {0};
  failures += pread(destination, bytes, sizeof bytes - 1, 0) < 0;
  long source_at = lseek(source, 0, SEEK_CUR), destination_at = lseek(destination, 0, SEEK_CUR);
  printf("own offsets: copied=%ld source offset=%ld destination offset=%ld bytes=%s\n", rc,
         source_at, destination_at, bytes);
  failures += !(rc == 15 && source_at == 15 && destination_at == 15 &&
                !strcmp(bytes, "copy-file-range"));

  off_t in_off = 4, out_off = 0;
  rc = copy(source, &in_off, destination, &out_off, 100, 0);
  memset(bytes, 0, sizeof bytes);
  failures += pread(destination, bytes, sizeof bytes - 1, 0) < 0;
  source_at = lseek(source, 0, SEEK_CUR);
  destination_at = lseek(destination, 0, SEEK_CUR);
  printf("explicit offsets: copied=%ld in_off=%ld out_off=%ld source offset=%ld "
         "destination offset=%ld bytes=%s\n",
         rc, (long)in_off, (long)out_off, source_at, destination_at, bytes);
  failures += !(rc == 11 && in_off == 15 && out_off == 11 && source_at == 15 &&
                destination_at == 15 && !strcmp(bytes, "-file-rangeange"));

  rc = copy(source, NULL, destination, NULL, 10, 0);
  printf("at the source's end: copied=%ld\n", rc);
  failures += rc != 0;

  in_off = 0;
  out_off = 0;
  expect_errno("flags 1", copy(source, &in_off, destination, &out_off, 4, 1), EINVAL);

  int read_only = open(destination_path, O_RDONLY);
  in_off = 0;
  expect_errno("read-only destination", copy(source, &in_off, read_only, NULL, 4, 0), EBADF);

  int dir = open(directory, O_RDONLY | O_DIRECTORY);
  expect_errno("directory source", copy(dir, NULL, destination, NULL, 4, 0), EISDIR);

  off_t from = 0, to = 2;
  expect_errno("overlapping ranges of one file", copy(source, &from, source, &to, 5, 0), EINVAL);

  int status = open("/proc/self/status", O_RDONLY);
  out_off = 0;
  expect_errno("procfs source on another filesystem",
               copy(status, NULL, destination, &out_off, 64, 0), EXDEV);

  printf("failures=%d\n", failures);
  return failures ? 1 : 0;
}
