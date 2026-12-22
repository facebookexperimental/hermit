// utimensat(2) file-timestamp determinization parity probe.
//
// A file's stored timestamps are host-derived state, so Hermit's stat reports
// virtual ones: the mtime moves with virtual time on writes. An explicit time
// passed to utimensat is not host state, though. The guest chose it, so it is
// as deterministic as the program, and Linux reports it back exactly: first
// the mtime, and now the atime too, which Hermit used to replace with the
// epoch. `tar`, `cp -p`, `touch -r` and `make` depend on that
// (https://github.com/rrnewton/hermit/issues/3565). This file used to assert
// the opposite for both fields, which pinned that defect as policy.
//
// The checks never hard-code Hermit's internal time base. All nine pass
// natively and under Hermit (ok=9).
//
// Every requested time is before 2038-01-19T03:14:07Z (2^31 - 1 seconds).
// Linux clamps a timestamp to the range the filesystem can store, and a
// filesystem without 64-bit timestamps (ext4 with 128-byte inodes, XFS without
// bigtime) stores at most 2^31 - 1. Asking such a filesystem for a later mtime
// makes Linux itself report 2147483647, not the request, so a post-2038 value
// would test the host's filesystem rather than Hermit. The positive values
// below are far from both the epoch and the present, so neither a canonical
// mtime nor a virtual write time can satisfy a check by accident.
//
// Linux keeps a time before 1970 too: tv_sec is signed, and even a 32-bit
// filesystem timestamp reaches back to 1901. Hermit used to clamp such a time
// to the epoch, so the last four checks set {-1, 500000000}, half a second
// before the epoch, on each field in turn with the other omitted. Its
// nanosecond part assumes /tmp keeps nanosecond timestamps (tmpfs, ext4 with
// large inodes, XFS and btrfs do). Neither a canonical mtime (0 or 1 second,
// 0 nanoseconds) nor a virtual time, which is never before the epoch, can
// equal it.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#define REQUESTED_ATIME 1111111111L  // 2005-03-18
#define FIRST_MTIME 1222222222L      // 2008-09-24
#define SECOND_MTIME 1333333333L     // 2012-04-02
#define BEFORE_1970_SEC (-1L)        // 1969-12-31T23:59:59Z
#define BEFORE_1970_NSEC 500000000L  // plus half a second

int main(void) {
  enum { EXPECTED_CHECKS = 9 };
  char dir[] = "/tmp/utimensat_determinism.XXXXXX";
  if (!mkdtemp(dir)) {
    printf("utimensat MKDTEMP_FAIL\n");
    return 1;
  }
  char path[256];
  snprintf(path, sizeof(path), "%s/f", dir);
  int fd = open(path, O_CREAT | O_RDWR, 0600);
  if (fd < 0) {
    printf("utimensat OPEN_FAIL\n");
    return 1;
  }

  int ok = 0;

  // Request two distinct explicit timestamps.
  struct timespec ts[2] = {{REQUESTED_ATIME, 0}, {FIRST_MTIME, 0}};
  // (1) utimensat is accepted (native and all backends).
  if (utimensat(AT_FDCWD, path, ts, 0) == 0)
    ok++;

  struct stat st;
  if (fstat(fd, &st) != 0) {
    close(fd);
    unlink(path);
    rmdir(dir);
    printf("utimensat FSTAT1_FAIL\n");
    return EXIT_FAILURE;
  }
  long a = st.st_atim.tv_sec;
  long m = st.st_mtim.tv_sec;
  // (2) The requested mtime is reported exactly, as on Linux.
  if (m == FIRST_MTIME && st.st_mtim.tv_nsec == 0)
    ok++;
  // (3) The requested atime is reported exactly, as on Linux.
  if (a == REQUESTED_ATIME && st.st_atim.tv_nsec == 0)
    ok++;

  // Omit atime, request a fresh distinct mtime.
  struct timespec ts2[2] = {{0, UTIME_OMIT}, {SECOND_MTIME, 0}};
  // (4) utimensat with UTIME_OMIT is accepted.
  if (utimensat(AT_FDCWD, path, ts2, 0) == 0)
    ok++;

  struct stat st2;
  if (fstat(fd, &st2) != 0) {
    close(fd);
    unlink(path);
    rmdir(dir);
    printf("utimensat FSTAT2_FAIL\n");
    return EXIT_FAILURE;
  }
  long a2 = st2.st_atim.tv_sec;
  long m2 = st2.st_mtim.tv_sec;
  // (5) The new mtime lands and the omitted atime is unchanged.
  if (m2 == SECOND_MTIME && a2 == a)
    ok++;

  // Request a pre-1970 atime, omit the mtime.
  struct timespec ts3[2] = {{BEFORE_1970_SEC, BEFORE_1970_NSEC},
                            {0, UTIME_OMIT}};
  // (6) utimensat with a pre-1970 atime is accepted.
  if (utimensat(AT_FDCWD, path, ts3, 0) == 0)
    ok++;

  struct stat st3;
  if (fstat(fd, &st3) != 0) {
    close(fd);
    unlink(path);
    rmdir(dir);
    printf("utimensat FSTAT3_FAIL\n");
    return EXIT_FAILURE;
  }
  // (7) The pre-1970 atime is reported exactly, as on Linux, and the omitted
  // mtime is unchanged.
  if (st3.st_atim.tv_sec == BEFORE_1970_SEC &&
      st3.st_atim.tv_nsec == BEFORE_1970_NSEC &&
      st3.st_mtim.tv_sec == st2.st_mtim.tv_sec &&
      st3.st_mtim.tv_nsec == st2.st_mtim.tv_nsec)
    ok++;

  // Omit the atime, request a pre-1970 mtime.
  struct timespec ts4[2] = {{0, UTIME_OMIT},
                            {BEFORE_1970_SEC, BEFORE_1970_NSEC}};
  // (8) utimensat with a pre-1970 mtime is accepted.
  if (utimensat(AT_FDCWD, path, ts4, 0) == 0)
    ok++;

  struct stat st4;
  if (fstat(fd, &st4) != 0) {
    close(fd);
    unlink(path);
    rmdir(dir);
    printf("utimensat FSTAT4_FAIL\n");
    return EXIT_FAILURE;
  }
  // (9) The pre-1970 mtime is reported exactly, as on Linux, and the omitted
  // atime is unchanged.
  if (st4.st_mtim.tv_sec == BEFORE_1970_SEC &&
      st4.st_mtim.tv_nsec == BEFORE_1970_NSEC &&
      st4.st_atim.tv_sec == st3.st_atim.tv_sec &&
      st4.st_atim.tv_nsec == st3.st_atim.tv_nsec)
    ok++;

  close(fd);
  unlink(path);
  rmdir(dir);
  printf("utimensat ok=%d\n", ok);
  return ok == EXPECTED_CHECKS ? EXIT_SUCCESS : EXIT_FAILURE;
}
