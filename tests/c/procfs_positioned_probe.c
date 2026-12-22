/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * AUTONOMOUS-BOT-IMPLEMENTED
 * TODO-HUMAN-REVIEW(PR-973): Review positioned/copy procfs bypass coverage.
 *
 * Exercises the offset-based procfs read paths that used to bypass the
 * deterministic ProcfsFile snapshot:
 *
 *   1. pread64(/proc/self/stat) must return Detcore's snapshot, so the
 *      volatile "starttime" field (proc stat field 22) reads back as the
 *      virtual start Detcore renders, the one a read() of the file shows, in
 *      clock ticks since the virtual boot and so no later than /proc/uptime,
 *      rather than a live, run-varying kernel value (ticks since the host's
 *      boot).
 *   2. sendfile() with a procfs input must be refused with ENOSYS so callers
 *      fall back to the mediated read()/write() path.
 *
 * The probe prints only fixed strings, so a --strict --verify run is bitwise
 * identical across the two executions.
 */

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sendfile.h>
#include <unistd.h>

/* Returns the 1-based proc stat field `index` (>= 3), or NULL on parse error.
 * The comm field (2) may contain spaces and parentheses, so scan past the
 * final ") " terminator and split the remainder on whitespace. */
static char* stat_field(char* buf, int index) {
  char* comm_end = strstr(buf, ") ");
  if (comm_end == NULL || index < 3) {
    return NULL;
  }
  char* rest = comm_end + 2;
  char* save = NULL;
  char* tok = strtok_r(rest, " \t\n", &save);
  for (int field = 3; tok != NULL; field++) {
    if (field == index) {
      return tok;
    }
    tok = strtok_r(NULL, " \t\n", &save);
  }
  return NULL;
}

/* Field 22 (starttime) of /proc/self/stat, read whole from its start with
 * pread (positioned) or read, or -1. */
static long long starttime_of_self(int positioned) {
  int fd = open("/proc/self/stat", O_RDONLY);
  if (fd < 0) {
    perror("open /proc/self/stat");
    return -1;
  }

  char buf[8192];
  ssize_t n = positioned ? pread(fd, buf, sizeof(buf) - 1, 0)
                         : read(fd, buf, sizeof(buf) - 1);
  if (n <= 0) {
    fprintf(
        stderr,
        "%s /proc/self/stat: n=%zd errno=%d\n",
        positioned ? "pread" : "read",
        n,
        errno);
    close(fd);
    return -1;
  }
  buf[n] = '\0';
  close(fd);

  char* starttime = stat_field(buf, 22);
  if (starttime == NULL) {
    fprintf(stderr, "could not locate stat field 22 in: %s\n", buf);
    return -1;
  }
  return strtoll(starttime, NULL, 10);
}

/* The first field of /proc/uptime in clock ticks (centiseconds), or -1. */
static long long uptime_ticks(void) {
  FILE* file = fopen("/proc/uptime", "r");
  if (file == NULL) {
    perror("open /proc/uptime");
    return -1;
  }
  long long seconds = 0;
  long long centiseconds = 0;
  int fields = fscanf(file, "%lld.%2lld", &seconds, &centiseconds);
  fclose(file);
  return fields == 2 ? seconds * 100 + centiseconds : -1;
}

static int check_pread_sanitized(void) {
  /* Detcore's snapshot shows the start Detcore renders: the same through
   * pread as through read, nonzero, and no later than the virtual uptime read
   * after it. Live kernel bytes would show ticks since the host's boot. */
  long long positioned = starttime_of_self(1);
  long long sequential = starttime_of_self(0);
  long long uptime = uptime_ticks();
  if (positioned < 0 || sequential < 0 || uptime < 0) {
    return 1;
  }
  if (positioned == 0 || positioned != sequential || positioned > uptime) {
    fprintf(
        stderr,
        "pread bypassed procfs snapshot: starttime=%lld, read's %lld, "
        "uptime %lld ticks\n",
        positioned,
        sequential,
        uptime);
    return 1;
  }

  puts("procfs-pread-sanitized-ok");
  return 0;
}

static int check_sendfile_refused(void) {
  int in_fd = open("/proc/self/stat", O_RDONLY);
  int out_fd = open(
      "/tmp/hermit-procfs-sendfile-destination",
      O_WRONLY | O_CREAT | O_TRUNC,
      0600);
  if (in_fd < 0 || out_fd < 0) {
    perror("open sendfile endpoints");
    return 1;
  }

  errno = 0;
  ssize_t copied = sendfile(out_fd, in_fd, NULL, 4096);
  int saved = errno;
  close(in_fd);
  close(out_fd);

  if (copied == -1 && saved == ENOSYS) {
    puts("procfs-sendfile-refused-ok");
    return 0;
  }

  fprintf(
      stderr,
      "sendfile: expected ENOSYS, got copied=%zd errno=%d\n",
      copied,
      saved);
  return 1;
}

int main(void) {
  if (check_pread_sanitized() != 0) {
    return 1;
  }
  if (check_sendfile_refused() != 0) {
    return 1;
  }
  return 0;
}
