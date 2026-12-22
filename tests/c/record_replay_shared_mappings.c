/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * MAP_SHARED mappings of one memfd, for the record/replay tests in
 * hermit-cli/tests/record_replay.rs. Linux backs every MAP_SHARED mapping of
 * a file with the file's own pages, so a store through one mapping is read
 * through every other mapping of the same page, however the mappings'
 * ranges overlap and however they were split, shrunk or moved since, and a
 * write(2) through a descriptor is read through the mappings too. Replay maps
 * no real file, so each mode checks one way its mappings must still share.
 *
 *   overlap: maps file pages [0, 2), then [1, 3); they share page 1.
 *   overlap-reverse: the same two mappings, made in the other order.
 *   adjacent-span: maps page 0 and page 1 apart, then [0, 2) across both.
 *   head-unmap: maps [0, 2), unmaps its first page, then maps page 1 again.
 *   tail-unmap: maps [0, 2), unmaps its last page, then maps [0, 2) again,
 *         and page 1 a third time.
 *   moved-source: maps [0, 2), moves it with mremap, then maps [0, 2) again.
 *   pwrite-remap: maps page 0, pwrites to it through the descriptor, then
 *         maps page 0 again and reads only the new mapping.
 *   pwrite-old-view: maps page 0, pwrites to it through the descriptor, and
 *         reads the old mapping.
 *   fork-child: a forked child maps the memfd again and writes through its
 *         own mapping; the parent reads through the mapping it made first.
 *   near-limit: fills its descriptor table up to its limit, then maps the
 *         memfd twice. Run it with a low limit (the record/replay test sets
 *         256); the table is filled with at most 65536 descriptors.
 *   private-table: a thread cloned without CLONE_FILES, whose descriptor
 *         table is its own, maps a memfd through a number that names another
 *         memfd in the leader's table, pwrites through it, and reads its
 *         mapping.
 *   nested-pidns: maps the memfd, then a child cloned into a new PID
 *         namespace reads the mapping it inherited, maps the memfd again and
 *         writes through the new mapping; the inherited one and the parent's
 *         see it. Natively it needs `unshare --user --map-root-user`.
 *   read-only-mprotect <directory>: maps a file in <directory> through a
 *         descriptor opened read-only
 *         and asks mprotect to make the mapping writable, which Linux refuses
 *         with EACCES, then does the same through a descriptor opened for
 *         reading and writing, which it allows.
 *   read-only-truncate-advice <directory>: truncates and regrows a file in
 *         <directory> seen through a
 *         read-only shared mapping, checks zeroes before and after advice,
 *         and checks that the mapping still cannot become writable.
 *   chroot: maps the memfd, chroots into a new directory below the working
 *         directory, maps the memfd again and writes through the new
 *         mapping; the old one sees it. Natively it needs `unshare --user
 *         --map-root-user`.
 *   seccomp-filter: installs a seccomp filter that kills the process at
 *         socketpair, sendmsg, recvmsg or prlimit64, then maps the memfd
 *         twice. Linux installs it; Hermit refuses every filter
 *         (EOPNOTSUPP), in record and in replay.
 *   placement-shared, placement-validate, placement-private: maps a 4 MiB
 *         + 5 page memfd read-only, MAP_SHARED, MAP_SHARED_VALIDATE or
 *         MAP_PRIVATE, and reads it. First it makes an anonymous mapping of
 *         the same size (the occupant) and leaves a free range of that size
 *         (the hole) between a fence page below and a MAP_GROWSDOWN mapping
 *         above, whose guard gap keeps Linux from placing a mapping there
 *         without a fixed address, prints both addresses, and checks that a
 *         mapping asking for the hole only as a hint is put elsewhere. The
 *         record/replay test rewrites the recorded address of the memfd
 *         mapping to one of them: replay must place the mapping in the free
 *         hole, and refuse by name over the occupant.
 *   dev-zero: maps one /dev/zero descriptor twice, with MAP_SHARED and
 *         with MAP_SHARED_VALIDATE. Linux gives each shared mapping of
 *         /dev/zero a new shmem object of its own, so neither mapping sees
 *         the other's stores.
 *   dev-zero-fork: maps /dev/zero once, then a forked child, whose copy of
 *         the mapping is the same object, writes through it and maps the
 *         descriptor again; the parent sees the write through its mapping,
 *         and the child's new mapping is zero-filled.
 *   dev-zero-offset: maps two pages of /dev/zero at an offset of one page
 *         and reads the first. The shmem object is as long as the mapping,
 *         so the second page, past its end, would fault SIGBUS.
 *   dev-zero-large: maps 32 MiB of /dev/zero and reads its first page and
 *         its last byte, leaving the rest of the new object unfaulted.
 *   dev-zero-map-files: maps /dev/zero, reads the name of the new object's
 *         own file through /proc/self/map_files and tries to open it for
 *         reading and writing, which Linux allows only with CAP_SYS_ADMIN or
 *         CAP_CHECKPOINT_RESTORE in the initial user namespace, and prints
 *         what each call gave. It checks nothing itself: natively an
 *         unprivileged run sees the link and gets EPERM, while Hermit's
 *         /proc, a known divergence, has no map_files and both calls fail
 *         with ENOENT (https://github.com/rrnewton/hermit/issues/5143).
 *
 * Usage: record_replay_shared_mappings <mode> [<directory>]
 * The two read-only modes make their file in <directory>, a directory of the
 * caller's own, so concurrent runs never share it; every other mode takes no
 * directory.
 * Prints one line per check and exits 0 only if every check saw what Linux
 * gives a native run.
 */

#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <stddef.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif
#ifndef SYS_pidfd_getfd
#define SYS_pidfd_getfd 438
#endif

static int failures;
static long page;

static void check(int ok, const char* what) {
  if (!ok) {
    printf("FAILED: %s (errno %s)\n", what, strerrorname_np(errno));
    failures++;
  }
}

/* A memfd of `pages` zero pages. */
static int memfd(int pages) {
  int fd = memfd_create("hermit-shared-mappings", 0);
  check(fd >= 0, "memfd_create");
  check(ftruncate(fd, pages * page) == 0, "ftruncate");
  return fd;
}

/* A read-write MAP_SHARED mapping of file pages [first, first + pages). */
static char* map_pages(int fd, int first, int pages) {
  char* address = mmap(NULL, pages * page, PROT_READ | PROT_WRITE, MAP_SHARED, fd, first * page);
  check(address != MAP_FAILED, "mmap");
  return address;
}

static void overlap(const char* mode, int reverse) {
  int fd = memfd(4);
  char *low, *high;
  if (reverse) {
    high = map_pages(fd, 1, 2);
    low = map_pages(fd, 0, 2);
  } else {
    low = map_pages(fd, 0, 2);
    high = map_pages(fd, 1, 2);
  }
  /* File page 1 is low's second page and high's first. */
  memcpy(low + page, "from low", 8);
  printf("%s: high sees %.8s\n", mode, high);
  memcpy(high + 8, "from high", 9);
  printf("%s: low sees %.9s\n", mode, low + page + 8);
}

static void adjacent_span(void) {
  int fd = memfd(2);
  char* left = map_pages(fd, 0, 1);
  char* right = map_pages(fd, 1, 1);
  char* span = map_pages(fd, 0, 2);
  memcpy(left, "left", 4);
  memcpy(right, "right", 5);
  printf("adjacent-span: span sees %.4s and %.5s\n", span, span + page);
  memcpy(span, "LEFT", 4);
  memcpy(span + page, "RIGHT", 5);
  printf("adjacent-span: pieces see %.4s and %.5s\n", left, right);
}

static void head_unmap(void) {
  int fd = memfd(2);
  char* source = map_pages(fd, 0, 2);
  check(munmap(source, page) == 0, "munmap head");
  char* again = map_pages(fd, 1, 1);
  memcpy(again, "new view", 8);
  printf("head-unmap: survivor sees %.8s\n", source + page);
  memcpy(source + page, "survivor", 8);
  printf("head-unmap: new view sees %.8s\n", again);
}

static void tail_unmap(void) {
  int fd = memfd(2);
  char* source = map_pages(fd, 0, 2);
  check(munmap(source + page, page) == 0, "munmap tail");
  char* again = map_pages(fd, 0, 2);
  memcpy(again, "new view", 8);
  printf("tail-unmap: survivor sees %.8s\n", source);
  memcpy(source, "survivor", 8);
  printf("tail-unmap: new view sees %.8s\n", again);
  memcpy(again + page, "page one", 8);
  char* third = map_pages(fd, 1, 1);
  printf("tail-unmap: third view sees %.8s\n", third);
}

static void moved_source(void) {
  int fd = memfd(2);
  char* source = map_pages(fd, 0, 2);
  void* target = mmap(NULL, 2 * page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  check(target != MAP_FAILED, "reserve the target");
  char* moved = mremap(source, 2 * page, 2 * page, MREMAP_MAYMOVE | MREMAP_FIXED, target);
  check(moved == target, "mremap");
  char* again = map_pages(fd, 0, 2);
  memcpy(again + page, "new view", 8);
  printf("moved-source: moved mapping sees %.8s\n", moved + page);
  memcpy(moved, "moved", 5);
  printf("moved-source: new view sees %.5s\n", again);
}

static void pwrite_remap(int read_old_view) {
  const char* mode = read_old_view ? "pwrite-old-view" : "pwrite-remap";
  int fd = memfd(1);
  check(pwrite(fd, "before", 6, 0) == 6, "pwrite before");
  char* first = map_pages(fd, 0, 1);
  printf("%s: first view sees %.6s\n", mode, first);
  check(pwrite(fd, "after!", 6, 0) == 6, "pwrite after");
  if (read_old_view) {
    printf("%s: first view then sees %.6s\n", mode, first);
  } else {
    char* second = map_pages(fd, 0, 1);
    printf("%s: second view sees %.6s\n", mode, second);
  }
}

static void fork_child(void) {
  int fd = memfd(1);
  char* parent = map_pages(fd, 0, 1);
  memcpy(parent, "parent", 6);
  pid_t child = fork();
  check(child >= 0, "fork");
  if (child == 0) {
    char* own = map_pages(fd, 0, 1);
    printf("fork-child: child's mapping sees %.6s\n", own);
    memcpy(own, "child!", 6);
    _exit(failures == 0 ? 0 : 1);
  }
  int status = 0;
  check(waitpid(child, &status, 0) == child, "waitpid");
  check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "child status");
  printf("fork-child: parent sees %.6s\n", parent);
}

static void near_limit(void) {
  /* Fills the descriptor table up to the limit the test started it with, so
   * the mappings are made with no slot free. */
  int fd = memfd(1);
  int filled = 0;
  while (filled < 65536 && dup(0) >= 0) {
    filled++;
  }
  check(errno == EMFILE, "the table fills up");
  char* first = map_pages(fd, 0, 1);
  char* second = map_pages(fd, 0, 1);
  memcpy(first, "at limit", 8);
  printf("near-limit: second sees %.8s\n", second);
  int full = dup(0) < 0 && errno == EMFILE;
  printf("near-limit: the table is %s\n", full ? "still full" : "no longer full");
}

/* The worker of private-table: its own descriptor table names `fds[1]` at
 * number 60, where the leader's names `fds[0]`. It shares the leader's
 * thread-local storage, so it makes raw calls only and leaves the printing
 * to the leader. */
#define PRIVATE_FD 60
static char worker_stack[64 * 1024] __attribute__((aligned(16)));
/* A second stack for a second sibling started after the first
 * publishes completion: that flag proves its close finished,
 * not that the thread has exited, so its stack may still be
 * live and must not be reused yet. */
static char worker_stack2[64 * 1024] __attribute__((aligned(16)));
static int private_fds[2];
static char* volatile worker_view;
static volatile long worker_wrote = -1;
static volatile int worker_done;

static int private_table_worker(void* unused) {
  (void)unused;
  if (syscall(SYS_dup2, private_fds[1], PRIVATE_FD) == PRIVATE_FD) {
    long view = syscall(SYS_mmap, 0L, page, (long)(PROT_READ | PROT_WRITE), (long)MAP_SHARED,
                        (long)PRIVATE_FD, 0L);
    if (view != -1) {
      worker_view = (char*)view;
      worker_wrote = syscall(SYS_pwrite64, PRIVATE_FD, "worker", 6L, 0L);
    }
  }
  worker_done = 1;
  syscall(SYS_exit, 0);
  return 0;
}

static void private_table(void) {
  private_fds[0] = memfd(1);
  private_fds[1] = memfd(1);
  check(dup2(private_fds[0], PRIVATE_FD) == PRIVATE_FD, "dup2 in the leader");
  int flags = CLONE_VM | CLONE_FS | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM;
  check(clone(private_table_worker, worker_stack + sizeof(worker_stack), flags, NULL) > 0, "clone");
  while (!worker_done) {
    sched_yield();
  }
  check(worker_view != NULL && worker_wrote == 6, "the worker's mapping and pwrite");
  if (worker_view != NULL) {
    printf("private-table: worker's mapping sees %.6s\n", worker_view);
  }
  char* leaders = map_pages(PRIVATE_FD, 0, 1);
  printf("private-table: leader's memfd is %s\n", leaders[0] == 0 ? "untouched" : "written");
}

static void nested_pidns(void) {
  int fd = memfd(1);
  char* parent = map_pages(fd, 0, 1);
  memcpy(parent, "parent", 6);
  long child = syscall(SYS_clone, (long)(CLONE_NEWPID | SIGCHLD), 0L, 0L, 0L, 0L);
  check(child >= 0, "clone(CLONE_NEWPID)");
  if (child == 0) {
    printf("nested-pidns: child is pid %d and sees %.6s\n", (int)getpid(), parent);
    char* own = map_pages(fd, 0, 1);
    memcpy(own, "child!", 6);
    printf("nested-pidns: child's inherited mapping sees %.6s\n", parent);
    _exit(failures == 0 ? 0 : 1);
  }
  int status = 0;
  check(waitpid((pid_t)child, &status, 0) == child, "waitpid");
  check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "child status");
  printf("nested-pidns: parent sees %.6s\n", parent);
}

/* <directory>/<name> in buffer, or exits if it does not fit. */
static const char* in_directory(
    char* buffer,
    size_t size,
    const char* directory,
    const char* name) {
  if (snprintf(buffer, size, "%s/%s", directory, name) >= (int)size) {
    fprintf(stderr, "path in %s too long\n", directory);
    exit(2);
  }
  return buffer;
}

static void read_only_mprotect(const char* directory) {
  char buffer[PATH_MAX];
  const char* path =
      in_directory(buffer, sizeof(buffer), directory, "read-only");
  int writable = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  check(writable >= 0, "create the file");
  check(pwrite(writable, "contents", 8, 0) == 8, "pwrite the file");
  int read_only = open(path, O_RDONLY);
  check(read_only >= 0, "open the file read-only");
  char* view = mmap(NULL, page, PROT_READ, MAP_SHARED, read_only, 0);
  check(view != MAP_FAILED, "mmap read-only");
  int refused = mprotect(view, page, PROT_READ | PROT_WRITE);
  printf("read-only-mprotect: read-only descriptor: %s\n",
         refused == 0 ? "made writable" : strerrorname_np(errno));
  char* other = mmap(NULL, page, PROT_READ, MAP_SHARED, writable, 0);
  check(other != MAP_FAILED, "mmap read-write");
  int allowed = mprotect(other, page, PROT_READ | PROT_WRITE);
  printf("read-only-mprotect: read-write descriptor: %s, sees %.8s\n",
         allowed == 0 ? "made writable" : strerrorname_np(errno), other);
  check(unlink(path) == 0, "unlink the file");
}

static void read_only_truncate_advice(const char* directory) {
  char buffer[PATH_MAX];
  const char* path =
      in_directory(buffer, sizeof(buffer), directory, "read-only-advice");
  int writable = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  check(writable >= 0, "create the advice file");
  if (writable < 0) return;
  check(ftruncate(writable, page) == 0, "size the advice file");
  check(pwrite(writable, "A", 1, 0) == 1, "seed the advice file");
  int read_only = open(path, O_RDONLY);
  check(read_only >= 0, "open the advice file read-only");
  if (read_only < 0) return;
  unsigned char* view = mmap(NULL, page, PROT_READ, MAP_SHARED, read_only, 0);
  check(view != MAP_FAILED, "map the advice file read-only");
  if (view == MAP_FAILED) return;
  check(view[0] == 'A', "read the initial advice file byte");
  int truncating = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  check(truncating >= 0, "truncate the mapped advice file by open");
  if (truncating < 0) return;
  check(ftruncate(truncating, page) == 0, "regrow the mapped advice file");
  const volatile unsigned char* observed = view;
  int zero_before = 1;
  for (long i = 0; i < page; i++) zero_before &= observed[i] == 0;
  check(zero_before, "the whole shared page is zero before advice");
  printf("read-only-truncate-advice: before advice: %s\n",
         zero_before ? "zero" : "stale");
  check(madvise(view, page, MADV_DONTNEED) == 0, "discard the shared page");
  int zero_after = 1;
  for (long i = 0; i < page; i++) zero_after &= observed[i] == 0;
  check(zero_after, "the whole shared page is zero after advice");
  printf("read-only-truncate-advice: after advice: %s\n",
         zero_after ? "zero" : "stale");
  errno = 0;
  int writable_result = mprotect(view, page, PROT_READ | PROT_WRITE);
  int writable_errno = errno;
  check(writable_result == -1 && writable_errno == EACCES,
        "the shared read-only mapping still refuses write permission");
  printf("read-only-truncate-advice: mprotect: %s\n",
         writable_result == 0 ? "made writable" : strerrorname_np(writable_errno));
  check(munmap(view, page) == 0, "unmap the advice file");
  check(close(truncating) == 0, "close the truncating descriptor");
  check(close(read_only) == 0, "close the read-only descriptor");
  check(close(writable) == 0, "close the writable descriptor");
  check(unlink(path) == 0, "unlink the advice file");
}

/* 6805 Astra B1/B2 (round 2): coherence is per recorded file and
 * per open file description, not per descriptor number. A second
 * independent open's pwrite reaches the first open's shared view;
 * the binding survives a sibling thread closing one alias and a
 * dup outliving the opener; a forked child's close does not end
 * the parent's alias; and closing the mapped descriptor then
 * reallocating through a fresh placeholder (whose
 * eventfd may recycle the freed id in replay) must not write
 * into the first file. */
static int sibling_close_fd = -1;
static volatile int sibling_closed;
static volatile long sibling_close_result = -1;

static int sibling_close_worker(void* unused) {
  (void)unused;
  sibling_close_result = syscall(SYS_close, (long)sibling_close_fd);
  sibling_closed = 1;
  syscall(SYS_exit, 0);
  return 0;
}

static void independent_open(void) {
  const char* path = "/tmp/hermit-shared-mappings-independent-open";
  const char* other = "/tmp/hermit-shared-mappings-independent-other";
  int first = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  check(first >= 0, "create the independent-open file");
  if (first < 0) return;
  check(ftruncate(first, page) == 0, "size the independent-open file");
  char* view = map_pages(first, 0, 1);
  memcpy(view, "before", 6);
  int second = open(path, O_RDWR);
  check(second >= 0, "open the same file again");
  if (second < 0) return;
  check(pwrite(second, "after!", 6, 0) == 6, "pwrite through the second open");
  printf("independent-open: view sees %.6s\n", view);

  /* A sibling thread sharing the table closes the second open;
   * a fresh open of the same file must still write through. */
  sibling_close_fd = second;
  sibling_closed = 0;
  int shared_flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND |
                     CLONE_THREAD | CLONE_SYSVSEM;
  check(clone(sibling_close_worker, worker_stack + sizeof(worker_stack),
              shared_flags, NULL) > 0,
        "clone the shared-table sibling closer");
  while (!sibling_closed) {
    sched_yield();
  }
  check(sibling_close_result == 0, "the shared-table sibling's close");
  int third = open(path, O_RDWR);
  check(third >= 0, "open the same file after the sibling close");
  if (third < 0) return;
  check(pwrite(third, "sibcls", 6, 0) == 6, "pwrite after the sibling close");
  printf("independent-open: after sibling close view sees %.6s\n", view);

  /* A sibling thread with a copied descriptor table (no
   * CLONE_FILES) closes its copy of that open. That close must
   * not end this thread's row: the surviving descriptor itself
   * writes through next. */
  sibling_close_fd = third;
  sibling_closed = 0;
  int copied_flags = CLONE_VM | CLONE_FS | CLONE_SIGHAND |
                     CLONE_THREAD | CLONE_SYSVSEM;
  check(clone(sibling_close_worker, worker_stack2 + sizeof(worker_stack2),
              copied_flags, NULL) > 0,
        "clone the copied-table sibling closer");
  while (!sibling_closed) {
    sched_yield();
  }
  check(sibling_close_result == 0, "the copied-table sibling's close");
  check(pwrite(third, "cpycls", 6, 0) == 6,
        "pwrite through the surviving descriptor after the copied close");
  printf("independent-open: after copied close view sees %.6s\n", view);

  /* The binding follows a dup alias of a descriptor that was
   * never itself mapped, past its source's close. */
  int alias = dup(third);
  check(alias >= 0, "dup the independent descriptor");
  if (alias < 0) return;
  check(close(third) == 0, "close the dup source");
  check(pwrite(alias, "dupdup", 6, 0) == 6, "pwrite through the dup alias");
  printf("independent-open: dup alias view sees %.6s\n", view);

  /* A forked child's close of its inherited alias must not end
   * the parent's. */
  pid_t child = fork();
  check(child >= 0, "fork");
  if (child == 0) {
    close(alias);
    _exit(0);
  }
  int status = 0;
  check(waitpid(child, &status, 0) == child, "wait for the forked child");
  check(pwrite(alias, "forked", 6, 0) == 6, "pwrite after the child's close");
  printf("independent-open: after fork close view sees %.6s\n", view);
  check(close(alias) == 0, "close the alias");
  check(close(first) == 0, "close the mapped descriptor");

  /* With every descriptor of the file closed, a fresh open of
   * another file (whose replay placeholder may recycle a freed
   * eventfd id) must not reach the still-mapped view. */
  long other2 = open(other, O_RDWR | O_CREAT | O_TRUNC, 0600);
  check(other2 >= 0, "open the other file again");
  if (other2 < 0) return;
  check(ftruncate((int)other2, page) == 0, "size the other file");
  check(pwrite((int)other2, "zzzzzz", 6, 0) == 6, "pwrite the other file");
  printf("independent-open: after realloc view sees %.6s\n", view);
  check(close((int)other2) == 0, "close the other file");
  check(unlink(path) == 0, "unlink the independent-open file");
  check(unlink(other) == 0, "unlink the other file");
}

/* A pidfd_getfd alias is another descriptor for the same open
 * file description. It must keep replay's placeholder backing
 * association after the source descriptor closes. */
static void pidfd_alias(void) {
  const char* path = "/tmp/hermit-shared-mappings-pidfd-alias";
  int first = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  check(first >= 0, "create the pidfd-alias file");
  if (first < 0) return;
  check(ftruncate(first, page) == 0, "size the pidfd-alias file");
  char* view = map_pages(first, 0, 1);
  memcpy(view, "before", 6);
  long pidfd = syscall(SYS_pidfd_open, (long)getpid(), 0L);
  check(pidfd >= 0, "pidfd_open self");
  if (pidfd < 0) return;
  long alias = syscall(SYS_pidfd_getfd, pidfd, (long)first, 0L);
  check(alias >= 0, "pidfd_getfd self");
  if (alias < 0) return;
  check(close(first) == 0, "close the pidfd_getfd source");
  check(close((int)pidfd) == 0, "close the pidfd");
  check(pwrite((int)alias, "pidfd!", 6, 0) == 6, "pwrite through the pidfd alias");
  printf("pidfd-alias: view sees %.6s\n", view);
  char* again = map_pages((int)alias, 0, 1);
  printf("pidfd-alias: alias mapping sees %.6s\n", again);
  check(close((int)alias) == 0, "close the pidfd alias");
  check(unlink(path) == 0, "unlink the pidfd-alias file");
}

static void exec_survivor_after(int fd) {
  const char* path = "/tmp/hermit-shared-mappings-exec-survivor";
  check(fcntl(fd, F_GETFD) >= 0, "the cleared descriptor survived exec");
  char* view = map_pages(fd, 0, 1);
  printf("exec-survivor: new mapping sees %.6s\n", view);
  /* Write through the inherited descriptor itself: its replay
   * binding, not only a fresh open's, must reach this mapping. */
  check(pwrite(fd, "after!", 6, 0) == 6, "pwrite through the survivor");
  printf("exec-survivor: survivor write sees %.6s\n", view);
  int second = open(path, O_RDWR);
  check(second >= 0, "open the exec-survivor file again");
  if (second < 0) return;
  check(pwrite(second, "second", 6, 0) == 6, "pwrite after exec");
  printf("exec-survivor: view then sees %.6s\n", view);
  check(close(second) == 0, "close the second exec-survivor descriptor");
  check(close(fd) == 0, "close the surviving descriptor");
  check(unlink(path) == 0, "unlink the exec-survivor file");
}

static void exec_survivor(void) {
  const char* path = "/tmp/hermit-shared-mappings-exec-survivor";
  int fd = open(path, O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
  check(fd >= 0, "create the exec-survivor file");
  if (fd < 0) return;
  check(ftruncate(fd, page) == 0, "size the exec-survivor file");
  check(pwrite(fd, "before", 6, 0) == 6, "seed the exec-survivor file");
  check(fcntl(fd, F_SETFD, 0) == 0, "clear close-on-exec with F_SETFD");
  char fd_text[16];
  snprintf(fd_text, sizeof(fd_text), "%d", fd);
  char* const next[] = {(char*)"/proc/self/exe", (char*)"exec-survivor-after",
                        fd_text, NULL};
  execv("/proc/self/exe", next);
  check(0, "exec the survivor image");
}

static int nonleader_exec_worker(void* unused) {
  (void)unused;
  char* const next[] = {(char*)"/proc/self/exe",
                        (char*)"nonleader-exec-after", NULL};
  char* const empty_env[] = {NULL};
  syscall(SYS_execve, "/proc/self/exe", next, empty_env);
  syscall(SYS_exit, 127);
  return 0;
}

static void nonleader_exec(void) {
  int flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND |
              CLONE_THREAD | CLONE_SYSVSEM;
  check(clone(nonleader_exec_worker, worker_stack + sizeof(worker_stack), flags,
              NULL) > 0,
        "clone the non-leader exec worker");
  for (;;) {
    sched_yield();
  }
}

static void nonleader_exec_after(void) {
  const char* path = "/tmp/hermit-shared-mappings-nonleader-exec";
  int first = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  check(first >= 0, "open a regular file after non-leader exec");
  if (first < 0) return;
  check(ftruncate(first, page) == 0, "size the non-leader-exec file");
  char* view = map_pages(first, 0, 1);
  memcpy(view, "before", 6);
  int second = open(path, O_RDWR);
  check(second >= 0, "open the non-leader-exec file again");
  if (second < 0) return;
  check(pwrite(second, "after!", 6, 0) == 6, "pwrite after non-leader exec");
  printf("nonleader-exec: view sees %.6s\n", view);
  check(close(second) == 0, "close the second non-leader descriptor");
  check(close(first) == 0, "close the first non-leader descriptor");
  check(unlink(path) == 0, "unlink the non-leader-exec file");
}

/* Captured stdout is supplied by the Rust harness as a regular
 * RDWR file. A punch/ftruncate through that alias must reach
 * both the captured endpoint and the shared backing its mapping
 * reads; diagnostics go to stderr so the endpoint stays data. */
static void captured_mapped(const char* mode, int use_fallocate) {
  check(ftruncate(STDOUT_FILENO, page) == 0, "size captured stdout");
  check(pwrite(STDOUT_FILENO, "before", 6, 0) == 6, "seed captured stdout");
  char* view = map_pages(STDOUT_FILENO, 0, 1);
  if (use_fallocate) {
    check(fallocate(STDOUT_FILENO,
                    FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, page) == 0,
          "punch captured stdout");
  } else {
    check(ftruncate(STDOUT_FILENO, 0) == 0, "truncate captured stdout");
    check(ftruncate(STDOUT_FILENO, page) == 0, "regrow captured stdout");
  }
  const volatile unsigned char* observed = (const volatile unsigned char*)view;
  int zero = 1;
  for (long i = 0; i < page; i++) zero &= observed[i] == 0;
  check(zero, "the captured mapped page is zero after the extent effect");
  char endpoint[6] = {0};
  check(pread(STDOUT_FILENO, endpoint, sizeof(endpoint), 0) ==
            (ssize_t)sizeof(endpoint),
        "read captured endpoint after the extent effect");
  int endpoint_zero = 1;
  for (size_t i = 0; i < sizeof(endpoint); i++) endpoint_zero &= endpoint[i] == 0;
  check(endpoint_zero, "the captured endpoint is zero after the extent effect");
  dprintf(STDERR_FILENO, "%s: view %s endpoint %s\n", mode,
          zero ? "zero" : "stale", endpoint_zero ? "zero" : "stale");
}

/* Pathname truncate identity follows a final symlink and stays
 * bound to the target even with no spare guest descriptor:
 * record it with the table full, then regrow with one slot spare
 * and read the mapped target. */
static void truncate_symlink_full(void) {
  const char* target = "/tmp/hermit-shared-mappings-truncate-target";
  const char* link = "/tmp/hermit-shared-mappings-truncate-link";
  unlink(link);
  unlink(target);
  int fd = open(target, O_RDWR | O_CREAT | O_TRUNC, 0600);
  check(fd >= 0, "create the truncate target");
  if (fd < 0) return;
  check(ftruncate(fd, page) == 0, "size the truncate target");
  char* view = map_pages(fd, 0, 1);
  memcpy(view, "before", 6);
  check(symlink(target, link) == 0, "symlink to the truncate target");

  struct rlimit limit;
  check(getrlimit(RLIMIT_NOFILE, &limit) == 0, "read the descriptor limit");
  struct rlimit capped = limit;
  if (capped.rlim_cur > 64) capped.rlim_cur = 64;
  check(setrlimit(RLIMIT_NOFILE, &capped) == 0, "cap the descriptor limit");
  int fillers[128];
  int filler_count = 0;
  while (filler_count < 128) {
    int filler = open("/dev/null", O_RDONLY);
    if (filler < 0) break;
    fillers[filler_count++] = filler;
  }
  check(filler_count > 0 && errno == EMFILE, "fill the descriptor table");
  check(truncate(link, 0) == 0, "truncate through a symlink with a full table");
  if (filler_count > 0) close(fillers[--filler_count]);
  check(truncate(link, page) == 0, "regrow through the symlink");
  const volatile unsigned char* observed = (const volatile unsigned char*)view;
  int zero = 1;
  for (long i = 0; i < page; i++) zero &= observed[i] == 0;
  check(zero, "the symlink-truncated page is zero");
  printf("truncate-symlink-full: view %s\n", zero ? "zero" : "stale");
  while (filler_count > 0) close(fillers[--filler_count]);
  setrlimit(RLIMIT_NOFILE, &limit);
  check(close(fd) == 0, "close the truncate target");
  check(unlink(link) == 0, "unlink the truncate symlink");
  check(unlink(target) == 0, "unlink the truncate target");
}

static void chroot_remap(void) {
  int fd = memfd(1);
  char* outside = map_pages(fd, 0, 1);
  memcpy(outside, "outside", 7);
  check(mkdir("hermit-shared-chroot", 0700) == 0 || errno == EEXIST, "mkdir");
  if (chroot("hermit-shared-chroot") != 0) {
    printf("chroot: chroot %s\n", strerrorname_np(errno));
    return;
  }
  char* inside = map_pages(fd, 0, 1);
  printf("chroot: the new mapping sees %.7s\n", inside);
  memcpy(inside, "inside!", 7);
  printf("chroot: the old mapping sees %.7s\n", outside);
}

static void seccomp_filter(void) {
  struct sock_filter filter[] = {
      BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, arch)),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_X86_64, 1, 0),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
      BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_socketpair, 4, 0),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_sendmsg, 3, 0),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_recvmsg, 2, 0),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_prlimit64, 1, 0),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
      BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
  };
  struct sock_fprog program = {sizeof(filter) / sizeof(filter[0]), filter};
  /* An unprivileged filter needs no_new_privs, which Hermit does not set. */
  int no_new_privs = prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
  const char* no_new_privs_result = no_new_privs == 0 ? "set" : strerrorname_np(errno);
  long installed = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &program);
  printf("seccomp-filter: no_new_privs %s, install %s\n", no_new_privs_result,
         installed == 0 ? "succeeded" : strerrorname_np(errno));
  int fd = memfd(1);
  char* first = map_pages(fd, 0, 1);
  char* second = map_pages(fd, 0, 1);
  memcpy(first, "filtered", 8);
  printf("seccomp-filter: second sees %.8s\n", second);
}

/* The length of the placement modes' memfd mapping, which no other mapping
 * of the workload has, so the record/replay test finds its event by it. */
#define PLACEMENT_PAGES (1024 + 5)

static void placement(const char* mode, int flags) {
  size_t len = PLACEMENT_PAGES * page;
  char* occupant = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  check(occupant != MAP_FAILED, "mmap occupant");
  size_t grows = 16 * page;
  char* region = mmap(NULL, page + len + grows, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  check(region != MAP_FAILED, "mmap region");
  char* hole = region + page;
  check(munmap(hole, len) == 0, "munmap hole");
  char* above = mmap(hole + len, grows, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_GROWSDOWN, -1, 0);
  check(above == hole + len, "mmap MAP_GROWSDOWN above the hole");
  printf("%s: occupant %p\n", mode, (void*)occupant);
  printf("%s: hole %p\n", mode, (void*)hole);
  /* The guard gap (stack_guard_gap, 256 pages unless the kernel is booted
   * with another) must refuse a hint at the hole. */
  char* hinted = mmap(hole, len, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  check(hinted != MAP_FAILED, "mmap with a hint at the hole");
  printf("%s: a hint at the hole is %s\n", mode, hinted == hole ? "taken" : "refused");
  check(munmap(hinted, len) == 0, "munmap the hinted mapping");

  int fd = memfd(PLACEMENT_PAGES);
  for (int i = 0; i < PLACEMENT_PAGES; i++) {
    unsigned char byte = (unsigned char)(i * 7 + 1);
    check(pwrite(fd, &byte, 1, (off_t)i * page) == 1, "pwrite");
  }
  unsigned char* mapping = mmap(NULL, len, PROT_READ, flags, fd, 0);
  check(mapping != MAP_FAILED, "mmap memfd");
  unsigned long sum = 0;
  for (int i = 0; i < PLACEMENT_PAGES; i++) {
    sum = sum * 31 + mapping[(size_t)i * page];
  }
  printf("%s: mapping reads %lx\n", mode, sum);
}

static int open_dev_zero(void) {
  int fd = open("/dev/zero", O_RDWR | O_CLOEXEC);
  check(fd >= 0, "open /dev/zero");
  return fd;
}

static const char* zero_or_not(const char* view) {
  return view[0] == 0 ? "zeros" : "another mapping's bytes";
}

static void dev_zero(void) {
  int fd = open_dev_zero();
  char* first = map_pages(fd, 0, 1);
  char* second = mmap(NULL, page, PROT_READ | PROT_WRITE, MAP_SHARED_VALIDATE, fd, 0);
  check(second != MAP_FAILED, "mmap MAP_SHARED_VALIDATE");
  memcpy(first, "first", 6);
  printf("dev-zero: second sees %s\n", zero_or_not(second));
  memcpy(second, "second", 7);
  printf("dev-zero: first sees %s\n", first);
}

static void dev_zero_fork(void) {
  int fd = open_dev_zero();
  char* inherited = map_pages(fd, 0, 1);
  memcpy(inherited, "parent", 7);
  pid_t child = fork();
  check(child >= 0, "fork");
  if (child == 0) {
    printf("dev-zero-fork: child's copy sees %s\n", inherited);
    memcpy(inherited, "child", 6);
    char* own = map_pages(fd, 0, 1);
    printf("dev-zero-fork: child's new mapping sees %s\n", zero_or_not(own));
    memcpy(own, "unseen", 7);
    _exit(failures == 0 ? 0 : 1);
  }
  int status = 0;
  check(waitpid(child, &status, 0) == child, "waitpid");
  check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "child status");
  printf("dev-zero-fork: parent sees %s\n", inherited);
}

static void dev_zero_offset(void) {
  int fd = open_dev_zero();
  char* view = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_SHARED, fd, page);
  check(view != MAP_FAILED, "mmap at an offset");
  printf("dev-zero-offset: first page sees %s\n", zero_or_not(view));
}

static void dev_zero_large(void) {
  const size_t len = 32 << 20;
  int fd = open_dev_zero();
  char* view = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  check(view != MAP_FAILED, "mmap 32 MiB");
  printf("dev-zero-large: first page sees %s, last byte %d\n", zero_or_not(view), view[len - 1]);
}

static void dev_zero_map_files(void) {
  int fd = open_dev_zero();
  char* view = map_pages(fd, 0, 1);
  memcpy(view, "zero", 5);
  char path[64];
  snprintf(path, sizeof(path), "/proc/self/map_files/%lx-%lx", (unsigned long)view,
           (unsigned long)(view + page));
  char target[64] = "";
  ssize_t length = readlink(path, target, sizeof(target) - 1);
  if (length < 0) {
    printf("dev-zero-map-files: readlink fails with %s\n", strerrorname_np(errno));
  } else {
    target[length] = 0;
    printf("dev-zero-map-files: link names %s\n", target);
  }
  int reopened = open(path, O_RDWR | O_CLOEXEC);
  if (reopened < 0) {
    printf("dev-zero-map-files: reopen fails with %s\n", strerrorname_np(errno));
    return;
  }
  char* again = mmap(NULL, page, PROT_READ | PROT_WRITE, MAP_SHARED, reopened, 0);
  check(again != MAP_FAILED, "mmap the reopened object");
  printf("dev-zero-map-files: reopened mapping sees %s\n", again);
}

int main(int argc, char** argv) {
  setvbuf(stdout, NULL, _IONBF, 0);
  page = sysconf(_SC_PAGESIZE);
  if (argc == 3 && strcmp(argv[1], "exec-survivor-after") == 0) {
    exec_survivor_after(atoi(argv[2]));
    return failures == 0 ? 0 : 1;
  }
  int takes_directory = argc > 1 &&
      (strcmp(argv[1], "read-only-mprotect") == 0 ||
       strcmp(argv[1], "read-only-truncate-advice") == 0);
  if (argc != (takes_directory ? 3 : 2)) {
    fprintf(stderr, "usage: %s <mode> [<directory>]\n", argv[0]);
    return 2;
  }
  const char* mode = argv[1];
  if (strcmp(mode, "overlap") == 0) {
    overlap(mode, 0);
  } else if (strcmp(mode, "overlap-reverse") == 0) {
    overlap(mode, 1);
  } else if (strcmp(mode, "adjacent-span") == 0) {
    adjacent_span();
  } else if (strcmp(mode, "head-unmap") == 0) {
    head_unmap();
  } else if (strcmp(mode, "tail-unmap") == 0) {
    tail_unmap();
  } else if (strcmp(mode, "moved-source") == 0) {
    moved_source();
  } else if (strcmp(mode, "pwrite-remap") == 0) {
    pwrite_remap(0);
  } else if (strcmp(mode, "pwrite-old-view") == 0) {
    pwrite_remap(1);
  } else if (strcmp(mode, "fork-child") == 0) {
    fork_child();
  } else if (strcmp(mode, "near-limit") == 0) {
    near_limit();
  } else if (strcmp(mode, "private-table") == 0) {
    private_table();
  } else if (strcmp(mode, "nested-pidns") == 0) {
    nested_pidns();
  } else if (strcmp(mode, "read-only-mprotect") == 0) {
    read_only_mprotect(argv[2]);
  } else if (strcmp(mode, "read-only-truncate-advice") == 0) {
    read_only_truncate_advice(argv[2]);
  } else if (strcmp(mode, "independent-open") == 0) {
    independent_open();
  } else if (strcmp(mode, "pidfd-alias") == 0) {
    pidfd_alias();
  } else if (strcmp(mode, "exec-survivor") == 0) {
    exec_survivor();
  } else if (strcmp(mode, "nonleader-exec") == 0) {
    nonleader_exec();
  } else if (strcmp(mode, "nonleader-exec-after") == 0) {
    nonleader_exec_after();
  } else if (strcmp(mode, "captured-fallocate") == 0) {
    captured_mapped(mode, 1);
  } else if (strcmp(mode, "captured-ftruncate") == 0) {
    captured_mapped(mode, 0);
  } else if (strcmp(mode, "truncate-symlink-full") == 0) {
    truncate_symlink_full();
  } else if (strcmp(mode, "chroot") == 0) {
    chroot_remap();
  } else if (strcmp(mode, "seccomp-filter") == 0) {
    seccomp_filter();
  } else if (strcmp(mode, "placement-shared") == 0) {
    placement(mode, MAP_SHARED);
  } else if (strcmp(mode, "placement-validate") == 0) {
    placement(mode, MAP_SHARED_VALIDATE);
  } else if (strcmp(mode, "placement-private") == 0) {
    placement(mode, MAP_PRIVATE);
  } else if (strcmp(mode, "dev-zero") == 0) {
    dev_zero();
  } else if (strcmp(mode, "dev-zero-fork") == 0) {
    dev_zero_fork();
  } else if (strcmp(mode, "dev-zero-offset") == 0) {
    dev_zero_offset();
  } else if (strcmp(mode, "dev-zero-large") == 0) {
    dev_zero_large();
  } else if (strcmp(mode, "dev-zero-map-files") == 0) {
    dev_zero_map_files();
  } else {
    fprintf(stderr, "unknown mode %s\n", mode);
    return 2;
  }
  return failures == 0 ? 0 : 1;
}
