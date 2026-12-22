/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * proc_id_map_directory_swap: an open of "uid_map" relative to the caller's
 * /proc/self directory descriptor, which another thread replaces with an
 * ordinary directory holding a regular file called uid_map, reads that file
 * as Linux does whenever the open returned it: its bytes and its position are
 * a regular file's, never a process's id map. The container namespace's own
 * map reads "0 0 1" under Hermit, which drops the host's id from its "0 <id>
 * 1", and its seq_file iterator refuses SEEK_END; a regular file "0 42 1\n"
 * keeps its bytes, and SEEK_END is its size.
 *
 * DIRECTORY is an ordinary directory that holds the regular file "uid_map",
 * whose contents are "0 42 1\n", and "self-uid-map", a symbolic link to
 * /proc/self/uid_map; the caller makes both.
 *
 * Modes:
 * - `replaced`: the ordinary directory is moved over the /proc/self
 *   descriptor (dup2) before the open: Linux's answer for the regular file.
 * - `swap-witnessed HOLD_DIRECTORY`: under Hermit, the procfs_spelling_resolved
 *   race probe holds the open after Detcore captured its spelling and before
 *   the kernel's open, while a second thread moves the ordinary directory
 *   over the /proc/self descriptor. HOLD_DIRECTORY is the probe's hold
 *   directory and holds its release file, procfs_spelling_resolved, which the
 *   caller makes. Just before the open the main thread parks that file (renames
 *   it to procfs_spelling_resolved.parked), so that this open, and no other,
 *   waits at the probe. The second thread reads one byte from standard input,
 *   which the caller writes only once Hermit reports the hold, moves the
 *   directory, and then puts the release back, which lets the open go on;
 *   neither rename is an open, so neither waits at the probe. Where the byte
 *   came and the move succeeded, the main thread prints SWAP_WITNESS before
 *   its report.
 * - `swap-race`: a second thread keeps moving the descriptor between the
 *   ordinary directory and /proc/self while the main thread opens uid_map
 *   relative to it, at least RACE_READS_MIN times and until it has met both
 *   (at most RACE_READS_MAX), and checks each regular file it opened as
 *   `replaced` reads it. It prints the counts: reads, wrong (a regular file
 *   that did not read so), replaced (regular files), procfs (id maps) and
 *   failed (opens that failed).
 * - `container-maps`: the caller's own maps through its /proc/self and
 *   /proc/thread-self directory descriptors, as /proc/self/uid_map and as
 *   /proc/<pid>/gid_map, and through the symbolic link; then SEEK_END after a
 *   one-byte read through the /proc/self directory (EINVAL, as seq_lseek).
 *
 * For an open that returned the regular file, `replaced` and `swap-witnessed`
 * print "replacement", then head=[its first 3 bytes], cur=<SEEK_CUR>,
 * tail=[the rest], end=<SEEK_END> and pread0=[a pread at 0]; for one that
 * returned procfs, "procfs". Bytes are printed with each newline as the two
 * characters \n, and a failed call as its errno's name.
 *
 * usage: proc_id_map_directory_swap DIRECTORY MODE [HOLD_DIRECTORY]
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/magic.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/vfs.h>
#include <unistd.h>

/* The regular file's contents (DIRECTORY/uid_map). */
#define ORDINARY "0 42 1\n"
#define ORDINARY_LENGTH 7

#define RACE_READS_MIN 200
#define RACE_READS_MAX 20000

static void die(const char *what) {
  perror(what);
  exit(2);
}

static const char *errno_name(int error) {
  switch (error) {
    case EINVAL:
      return "EINVAL";
    case ESPIPE:
      return "ESPIPE";
    case ENOENT:
      return "ENOENT";
    case EACCES:
      return "EACCES";
    case EPERM:
      return "EPERM";
    case EIO:
      return "EIO";
    default:
      return "other";
  }
}

/* NAME=[bytes], each newline as \n, or NAME=<errno> for a failed call. */
static void show_bytes(const char *name, const char *bytes, ssize_t length) {
  if (length < 0) {
    printf("%s=%s\n", name, errno_name(errno));
    return;
  }
  printf("%s=[", name);
  for (ssize_t i = 0; i < length; i++) {
    if (bytes[i] == '\n') {
      fputs("\\n", stdout);
    } else {
      putchar(bytes[i]);
    }
  }
  printf("]\n");
}

/* NAME=<offset>, or NAME=<errno> for a failed seek. */
static void show_offset(const char *name, off_t offset) {
  if (offset < 0) {
    printf("%s=%s\n", name, errno_name(errno));
  } else {
    printf("%s=%lld\n", name, (long long)offset);
  }
}

static int open_directory(const char *path) {
  int fd = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
  if (fd < 0) die(path);
  return fd;
}

static int on_procfs(int fd) {
  struct statfs filesystem;
  if (fstatfs(fd, &filesystem) != 0) die("fstatfs");
  return filesystem.f_type == PROC_SUPER_MAGIC;
}

/* What an open of uid_map returned (see the header). */
static void report(int fd) {
  if (on_procfs(fd)) {
    printf("procfs\n");
    return;
  }
  printf("replacement\n");
  char bytes[64] = {0};
  show_bytes("head", bytes, read(fd, bytes, 3));
  show_offset("cur", lseek(fd, 0, SEEK_CUR));
  show_bytes("tail", bytes, read(fd, bytes, sizeof bytes));
  show_offset("end", lseek(fd, 0, SEEK_END));
  show_bytes("pread0", bytes, pread(fd, bytes, sizeof bytes, 0));
}

/* Whether the regular file open on fd reads as `report` shows Linux reading
 * it: 3 bytes, the position 3, the other 4, the end at 7, and all 7 at 0. */
static int ordinary_intact(int fd) {
  char bytes[64] = {0};
  return read(fd, bytes, 3) == 3 && memcmp(bytes, ORDINARY, 3) == 0 &&
         lseek(fd, 0, SEEK_CUR) == 3 && read(fd, bytes, sizeof bytes) == ORDINARY_LENGTH - 3 &&
         memcmp(bytes, ORDINARY + 3, ORDINARY_LENGTH - 3) == 0 &&
         lseek(fd, 0, SEEK_END) == ORDINARY_LENGTH &&
         pread(fd, bytes, sizeof bytes, 0) == ORDINARY_LENGTH &&
         memcmp(bytes, ORDINARY, ORDINARY_LENGTH) == 0;
}

static int replaced(const char *directory) {
  int proc_self = open_directory("/proc/self");
  int ordinary = open_directory(directory);
  if (dup2(ordinary, proc_self) != proc_self) die("dup2");
  int fd = openat(proc_self, "uid_map", O_RDONLY | O_CLOEXEC);
  if (fd < 0) die("openat uid_map");
  report(fd);
  return 0;
}

/* The descriptors the second thread moves, and its flags. */
static int swap_directory = -1, swap_ordinary = -1, swap_proc = -1;
static atomic_int started, stop;

/* What `swap-witnessed` prints when its second thread read the go byte and
 * moved the ordinary directory over the descriptor. */
#define SWAP_WITNESS "witness: replaced on go, then released the held open"

/* The procfs_spelling_resolved race probe's release file in the hold
 * directory, the name it is parked under while it holds the open, and
 * whether the second thread read the go byte and moved the directory. */
static char hold_release[4096], hold_parked[4096];
static atomic_int witnessed;

static void *replace_on_go(void *unused) {
  (void)unused;
  char go = 0;
  ssize_t got;
  do {
    got = read(STDIN_FILENO, &go, 1);
  } while (got < 0 && errno == EINTR);
  int moved = got == 1 && dup2(swap_ordinary, swap_directory) == swap_directory;
  /* The release goes back whatever happened, so that a run whose go byte
   * never came still ends, without the witness. */
  if (rename(hold_parked, hold_release) != 0) die("rename the release back");
  atomic_store(&witnessed, moved);
  return NULL;
}

static int swap_witnessed(const char *directory, const char *hold_directory) {
  if (snprintf(hold_release, sizeof hold_release, "%s/procfs_spelling_resolved",
               hold_directory) >= (int)sizeof hold_release ||
      snprintf(hold_parked, sizeof hold_parked, "%s/procfs_spelling_resolved.parked",
               hold_directory) >= (int)sizeof hold_parked) {
    fprintf(stderr, "the hold directory's name is too long\n");
    exit(2);
  }
  swap_directory = open_directory("/proc/self");
  swap_ordinary = open_directory(directory);
  pthread_t thread;
  int error = pthread_create(&thread, NULL, replace_on_go, NULL);
  if (error != 0) {
    errno = error;
    die("pthread_create");
  }
  /* Arm the hold: the next open, the one below, waits at the probe until
   * the second thread puts the release back. */
  if (rename(hold_release, hold_parked) != 0) die("park the release");
  int fd = openat(swap_directory, "uid_map", O_RDONLY | O_CLOEXEC);
  int saved = errno;
  pthread_join(thread, NULL);
  if (fd < 0) {
    errno = saved;
    die("openat uid_map");
  }
  if (atomic_load(&witnessed)) printf("%s\n", SWAP_WITNESS);
  report(fd);
  return 0;
}

static void *keep_swapping(void *unused) {
  (void)unused;
  atomic_store(&started, 1);
  while (!atomic_load(&stop)) {
    if (dup2(swap_ordinary, swap_directory) != swap_directory) die("dup2 ordinary");
    if (dup2(swap_proc, swap_directory) != swap_directory) die("dup2 proc");
  }
  return NULL;
}

static int swap_race(const char *directory) {
  swap_proc = open_directory("/proc/self");
  swap_ordinary = open_directory(directory);
  swap_directory = fcntl(swap_proc, F_DUPFD_CLOEXEC, 30);
  if (swap_directory < 0) die("F_DUPFD_CLOEXEC");
  pthread_t thread;
  int error = pthread_create(&thread, NULL, keep_swapping, NULL);
  if (error != 0) {
    errno = error;
    die("pthread_create");
  }
  while (!atomic_load(&started)) sched_yield();
  int reads = 0, wrong = 0, replacements = 0, procfs = 0, failed = 0;
  while (reads < RACE_READS_MAX &&
         (reads < RACE_READS_MIN || replacements == 0 || procfs == 0)) {
    reads++;
    int fd = openat(swap_directory, "uid_map", O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
      failed++;
      continue;
    }
    if (on_procfs(fd)) {
      procfs++;
    } else {
      replacements++;
      if (!ordinary_intact(fd)) wrong++;
    }
    close(fd);
  }
  atomic_store(&stop, 1);
  pthread_join(thread, NULL);
  printf("swap race: reads=%d wrong=%d replaced=%d procfs=%d failed=%d\n", reads, wrong,
         replacements, procfs, failed);
  return 0;
}

/* NAME=[the map open on fd], read once, or NAME=open <errno>. */
static void show_map(const char *name, int fd) {
  if (fd < 0) {
    printf("%s=open %s\n", name, errno_name(errno));
    return;
  }
  char bytes[256] = {0};
  show_bytes(name, bytes, read(fd, bytes, sizeof bytes));
  close(fd);
}

static int container_maps(const char *directory) {
  int self = open_directory("/proc/self");
  int thread = open_directory("/proc/thread-self");
  show_map("self_directory", openat(self, "uid_map", O_RDONLY | O_CLOEXEC));
  show_map("thread_self_directory", openat(thread, "gid_map", O_RDONLY | O_CLOEXEC));
  show_map("absolute", open("/proc/self/uid_map", O_RDONLY | O_CLOEXEC));
  char path[4096];
  snprintf(path, sizeof path, "/proc/%d/gid_map", (int)getpid());
  show_map("numbered", open(path, O_RDONLY | O_CLOEXEC));
  snprintf(path, sizeof path, "%s/self-uid-map", directory);
  show_map("through_symlink", open(path, O_RDONLY | O_CLOEXEC));
  int fd = openat(self, "uid_map", O_RDONLY | O_CLOEXEC);
  char byte = 0;
  if (fd < 0 || read(fd, &byte, 1) != 1) die("read uid_map");
  show_offset("self_directory_seek_end", lseek(fd, 0, SEEK_END));
  return 0;
}

int main(int argc, char **argv) {
  if (argc < 3) {
    fprintf(stderr, "usage: %s DIRECTORY MODE [HOLD_DIRECTORY]\n", argv[0]);
    return 2;
  }
  const char *directory = argv[1];
  const char *mode = argv[2];
  int status;
  if (strcmp(mode, "replaced") == 0) {
    status = replaced(directory);
  } else if (strcmp(mode, "swap-witnessed") == 0 && argc > 3) {
    status = swap_witnessed(directory, argv[3]);
  } else if (strcmp(mode, "swap-race") == 0) {
    status = swap_race(directory);
  } else if (strcmp(mode, "container-maps") == 0) {
    status = container_maps(directory);
  } else {
    fprintf(stderr, "unknown mode %s\n", mode);
    return 2;
  }
  fflush(stdout);
  return status;
}
