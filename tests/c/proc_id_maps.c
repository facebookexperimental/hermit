/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A process's uid_map and gid_map as the guest reads them
// (https://github.com/facebookexperimental/hermit/issues/439). Prints one
// line per observation, KEY=[BYTES] with a newline as \n, or KEY=ERRNO:
//   self_uid, self_gid, thread_uid  /proc/self/uid_map, /proc/self/gid_map
//                                   and /proc/thread-self/uid_map, read here;
//   zero_writev                     /proc/self/uid_map opened O_RDWR: one byte
//                                   read, then writev of no vectors and of one
//                                   empty vector (0 each: vfs_writev reaches
//                                   no map_write and leaves the position at
//                                   1), then the rest of the row read;
//   readv_split, preadv_at5,        readv into 5 and 64 bytes, and preadv at 5
//   preadv_kept_pos, preadv2_cur,   into 10 and 64: the file's plain read runs
//   preadv2_at5_hipri,              once per vector at the advancing position
//   preadv2_nowait                  (do_loop_readv_writev), so each vector
//                                   continues the one before; preadv leaves
//                                   the file position where lseek(7) put it;
//                                   preadv2 at the
//                                   file position (-1) after lseek(0), and at
//                                   5 with RWF_HIPRI, read as readv and preadv
//                                   do; any other flag is EOPNOTSUPP;
//   pwritev2_cur, pwritev2_at0      /proc/self/uid_map opened O_RDWR, read to
//                                   its end and moved to 0: pwritev2 at the
//                                   file position meets 0, where map_write
//                                   refuses a second write (EPERM); at a
//                                   position of its own it is ESPIPE (seq_open
//                                   clears FMODE_PWRITE);
//   fdinfo_pos                      the position /proc/self/fdinfo/N shows for
//                                   a /proc/self/uid_map descriptor after a
//                                   5-byte read, lseek(10) and a pread at 0:
//                                   the file position, which the pread leaves;
//   scm_rights, scm_parent_after    /proc/self/uid_map read 5 bytes here and
//                                   passed over SCM_RIGHTS to a child forked
//                                   before the open: the child reads on from
//                                   byte 5 of the one open file description,
//                                   to its end, so the read here after it
//                                   finds the end. (A backend that cannot join
//                                   the receipt to the open file refuses the
//                                   child's read by name, which ends the run
//                                   there.);
//   fork_parent_head, fork_child,   /proc/self/uid_map read 5 bytes here, then
//   fork_parent_after               read to its end by a forked child, then
//                                   read here again: the two processes share
//                                   one open file description, so the parent
//                                   reads its end;
//   exec_kept                       /proc/self/uid_map read 5 bytes here, then
//                                   read on by a forked child that exec'd this
//                                   program again, through the descriptor the
//                                   exec kept: from byte 5. (A backend that
//                                   forwards no execve refuses it by name,
//                                   which ends the run there.);
//   inherited_uid                   /proc/self/uid_map opened here, first read
//                                   by a child in a user namespace of its own
//                                   (clone(CLONE_NEWUSER)). Linux prints the
//                                   map for the OPENER, the file's f_cred;
//   seek_end, seek_data, seek_hole  lseek on /proc/self/uid_map after a read:
//                                   seq_lseek gives EINVAL for all three;
//   child_first, child_write,       /proc/<child>/uid_map of a child in a
//   child_pread5, child_after_write namespace of its own: read while unwritten,
//   child_pread0, child_rewind,     written "0 0 1" through the same
//   child_partial_head,             descriptor, then read by pread at 5, by a
//   child_partial_tail,             read where the write left the position
//   child_seek10                    (the count written), by pread at 0, after
//                                   lseek(0), in two partial reads, and after
//                                   lseek(10). seq_file starts the file again
//                                   at a read at 0 and wherever a read or a
//                                   seek does not continue where the last read
//                                   stopped;
//   fresh_first, fresh_write1,      another unwritten child map: a write after
//   fresh_write0,                   lseek(1) is EINVAL (map_write wants 0), one
//   fdinfo_after_write,             at 0 is taken and leaves the position at
//   fresh_read, fresh_second_write  its count, 6, as fdinfo shows; a second
//                                   one at 0, after a read and lseek(0), is
//                                   EPERM;
//   unwritten_pread5,               two descriptions A and B of an unwritten
//   unwritten_read,                 child map: pread(A, 5) reads nothing, and
//   unwritten_seek5, install,       B is read (nothing) and moved to 5; then a
//   installed_pread5,               third description writes the map, and
//   installed_after_seek5           pread(A, 5) and a read of B each read the
//                                   whole first row: the traversals of the
//                                   empty map left both iterators at its first
//                                   extent, at position 5;
//   nested_uid, nested_gid          /proc/self/uid_map and gid_map read in N2,
//                                   two namespaces below this one: N1 maps
//                                   "1000 0 1", N2 maps "0 1000 1". Its outside
//                                   id is the guest's own choice, 1000.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

static const char* errno_name(int error) {
  switch (error) {
    case EINVAL:
      return "EINVAL";
    case EPERM:
      return "EPERM";
    case EACCES:
      return "EACCES";
    case ENOENT:
      return "ENOENT";
    case ENOSYS:
      return "ENOSYS";
    case ESPIPE:
      return "ESPIPE";
    case EOPNOTSUPP:
      return "EOPNOTSUPP";
    default:
      return "OTHER";
  }
}

static void print_bytes(const char* key, const char* bytes, ssize_t length) {
  printf("%s=[", key);
  for (ssize_t i = 0; i < length; i++) {
    unsigned char c = (unsigned char)bytes[i];
    if (c == '\n') {
      fputs("\\n", stdout);
    } else if (c >= 0x20 && c < 0x7f) {
      putchar(c);
    } else {
      printf("\\x%02x", c);
    }
  }
  puts("]");
}

static void print_errno(const char* key, int error) {
  printf("%s=%s\n", key, errno_name(error));
}

// Reads `fd` from its position to end of file, and prints it under `key`.
static void print_read(const char* key, int fd) {
  char buffer[512];
  ssize_t total = 0;
  for (;;) {
    ssize_t got = read(fd, buffer + total, sizeof(buffer) - (size_t)total);
    if (got < 0) {
      print_errno(key, errno);
      return;
    }
    if (got == 0 || total + got == (ssize_t)sizeof(buffer)) {
      total += got;
      break;
    }
    total += got;
  }
  print_bytes(key, buffer, total);
}

// Reads at most `count` bytes from `fd`'s position, and prints them under
// `key`.
static void print_read_at_most(const char* key, int fd, size_t count) {
  char buffer[512];
  ssize_t got = read(fd, buffer, count < sizeof(buffer) ? count : sizeof(buffer));
  if (got < 0) {
    print_errno(key, errno);
  } else {
    print_bytes(key, buffer, got);
  }
}

// Reads `fd` at `offset` without moving its position (pread), and prints it
// under `key`.
static void print_pread(const char* key, int fd, off_t offset) {
  char buffer[512];
  ssize_t got = pread(fd, buffer, sizeof(buffer), offset);
  if (got < 0) {
    print_errno(key, errno);
  } else {
    print_bytes(key, buffer, got);
  }
}

// Writes `text` through `fd` at its position (write, not pwrite: seq_open
// clears FMODE_PWRITE, so a pwrite is ESPIPE), and prints OK or the errno
// under `key`.
static void print_write(const char* key, int fd, const char* text) {
  ssize_t length = (ssize_t)strlen(text);
  if (write(fd, text, (size_t)length) == length) {
    printf("%s=OK\n", key);
  } else {
    print_errno(key, errno);
  }
}

// Moves `fd` to `offset` and prints the rest of the file under `key`, or the
// errno of a seek that did not land there.
static void print_read_from(const char* key, int fd, off_t offset) {
  if (lseek(fd, offset, SEEK_SET) != offset) {
    print_errno(key, errno);
  } else {
    print_read(key, fd);
  }
}

// Prints, under `key`, the `got` bytes a vectored read left in `vectors`, in
// order, or the errno of a read that failed. Called right after the read.
static void print_vectored(
    const char* key,
    ssize_t got,
    const struct iovec* vectors,
    int count) {
  if (got < 0) {
    print_errno(key, errno);
    return;
  }
  char joined[512];
  size_t at = 0;
  for (int i = 0; i < count && at < (size_t)got; i++) {
    size_t take = vectors[i].iov_len;
    if (take > (size_t)got - at) {
      take = (size_t)got - at;
    }
    if (at + take > sizeof(joined)) {
      take = sizeof(joined) - at;
    }
    memcpy(joined + at, vectors[i].iov_base, take);
    at += take;
  }
  print_bytes(key, joined, (ssize_t)at);
}

static void print_file(const char* key, const char* path) {
  int fd = open(path, O_RDONLY);
  if (fd < 0) {
    print_errno(key, errno);
    return;
  }
  print_read(key, fd);
  close(fd);
}

// A writev of no bytes moves nothing: vfs_writev answers it 0 before any
// map_write, and the position stays where a one-byte read left it, so the
// next read returns the rest of the row. Both forms of no bytes: no vectors,
// and one empty vector.
static void zero_writev(void) {
  const char* path = "/proc/self/uid_map";
  int fd = open(path, O_RDWR);
  if (fd < 0) {
    print_errno("zero_writev", errno);
    return;
  }
  char byte;
  struct iovec empty = {.iov_base = &byte, .iov_len = 0};
  if (read(fd, &byte, 1) != 1) {
    print_errno("zero_writev", errno);
  } else if (writev(fd, NULL, 0) != 0 || writev(fd, &empty, 1) != 0) {
    print_errno("zero_writev", errno);
  } else {
    print_read("zero_writev", fd);
  }
  close(fd);
}

// readv and preadv: the file's plain read runs once per vector, at the
// advancing position, so each vector continues the one before; preadv leaves
// the file position alone.
static void vectored(void) {
  int fd = open("/proc/self/uid_map", O_RDONLY);
  if (fd < 0) {
    print_errno("readv_split", errno);
    return;
  }
  char head[5];
  char first[10];
  char tail[64];
  struct iovec split[2] = {
      {.iov_base = head, .iov_len = sizeof(head)},
      {.iov_base = tail, .iov_len = sizeof(tail)},
  };
  ssize_t got = readv(fd, split, 2);
  print_vectored("readv_split", got, split, 2);
  struct iovec at5[2] = {
      {.iov_base = first, .iov_len = sizeof(first)},
      {.iov_base = tail, .iov_len = sizeof(tail)},
  };
  // The file position at 7, so a preadv that moved it to its offset plus its
  // count (5 + 28) would show.
  if (lseek(fd, 7, SEEK_SET) != 7) {
    print_errno("preadv_at5", errno);
    close(fd);
    return;
  }
  got = preadv(fd, at5, 2, 5);
  print_vectored("preadv_at5", got, at5, 2);
  // preadv left the file position at 7.
  off_t kept = lseek(fd, 0, SEEK_CUR);
  if (kept < 0) {
    print_errno("preadv_kept_pos", errno);
  } else {
    printf("preadv_kept_pos=%lld\n", (long long)kept);
  }
  if (lseek(fd, 0, SEEK_SET) != 0) {
    print_errno("preadv2_cur", errno);
  } else {
    got = preadv2(fd, split, 2, -1, 0);
    print_vectored("preadv2_cur", got, split, 2);
  }
  got = preadv2(fd, at5, 2, 5, RWF_HIPRI);
  print_vectored("preadv2_at5_hipri", got, at5, 2);
  got = preadv2(fd, at5, 2, 5, RWF_NOWAIT);
  print_vectored("preadv2_nowait", got, at5, 2);
  close(fd);
}

// Prints, under `key`, OK for a write of all `length` bytes, or its errno.
static void print_written(const char* key, ssize_t written, size_t length) {
  if (written == (ssize_t)length) {
    printf("%s=OK\n", key);
  } else if (written < 0) {
    print_errno(key, errno);
  } else {
    printf("%s=%zd\n", key, written);
  }
}

// pwritev2 at the file position (-1) meets it as write does: after a read to
// the end and lseek(0), the written map's answer at 0 is EPERM, map_write
// refusing a second write. At a position of its own it is ESPIPE, as seq_open
// clears FMODE_PWRITE.
static void written_v2(void) {
  const char* path = "/proc/self/uid_map";
  int fd = open(path, O_RDWR);
  if (fd < 0) {
    print_errno("pwritev2_cur", errno);
    return;
  }
  char map[] = "0 0 1\n";
  struct iovec row = {.iov_base = map, .iov_len = sizeof(map) - 1};
  char buffer[64];
  if (read(fd, buffer, sizeof(buffer)) < 0 || lseek(fd, 0, SEEK_SET) != 0) {
    print_errno("pwritev2_cur", errno);
  } else {
    print_written("pwritev2_cur", pwritev2(fd, &row, 1, -1, 0), row.iov_len);
  }
  print_written("pwritev2_at0", pwritev2(fd, &row, 1, 0, 0), row.iov_len);
  close(fd);
}

// The position /proc/self/fdinfo/<fd> shows, or -1.
static long long fdinfo_pos(int fd) {
  char path[64];
  snprintf(path, sizeof(path), "/proc/self/fdinfo/%d", fd);
  FILE* info = fopen(path, "r");
  if (info == NULL) {
    return -1;
  }
  char line[256];
  long long pos = -1;
  while (fgets(line, sizeof(line), info) != NULL) {
    if (sscanf(line, "pos: %lld", &pos) == 1) {
      break;
    }
  }
  fclose(info);
  return pos;
}

// fdinfo shows the file position: after a 5-byte read, lseek(10), and a pread
// at 0, which leaves it.
static void fdinfo_positions(void) {
  int fd = open("/proc/self/uid_map", O_RDONLY);
  if (fd < 0) {
    print_errno("fdinfo_pos", errno);
    return;
  }
  char buffer[64];
  long long after_read = read(fd, buffer, 5) == 5 ? fdinfo_pos(fd) : -1;
  long long after_seek = lseek(fd, 10, SEEK_SET) == 10 ? fdinfo_pos(fd) : -1;
  long long after_pread =
      pread(fd, buffer, sizeof(buffer), 0) >= 0 ? fdinfo_pos(fd) : -1;
  printf("fdinfo_pos=%lld,%lld,%lld\n", after_read, after_seek, after_pread);
  close(fd);
}

// A forked child shares the parent's open file description, its position and
// its seq_file iterator: the child reads on from where the parent's partial
// read stopped, and the parent then reads the end of the file. A plain fork,
// which every backend runs.
// A descriptor passed over SCM_RIGHTS is the same open file description in
// the receiver: a child forked before the open receives the descriptor after
// the sender read 5 bytes, and reads on from byte 5.
static void passed(void) {
  int pair[2];
  if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair) != 0) {
    print_errno("scm_rights", errno);
    return;
  }
  fflush(stdout);
  pid_t child = fork();
  if (child < 0) {
    print_errno("scm_rights", errno);
    close(pair[0]);
    close(pair[1]);
    return;
  }
  if (child == 0) {
    close(pair[0]);
    char byte;
    char control[CMSG_SPACE(sizeof(int))];
    struct iovec data = {.iov_base = &byte, .iov_len = 1};
    struct msghdr message = {
        .msg_iov = &data,
        .msg_iovlen = 1,
        .msg_control = control,
        .msg_controllen = sizeof(control),
    };
    if (recvmsg(pair[1], &message, 0) != 1) {
      print_errno("scm_rights", errno);
      fflush(stdout);
      _exit(1);
    }
    struct cmsghdr* header = CMSG_FIRSTHDR(&message);
    if (header == NULL || header->cmsg_type != SCM_RIGHTS) {
      puts("scm_rights=NO_DESCRIPTOR");
      fflush(stdout);
      _exit(1);
    }
    int received;
    memcpy(&received, CMSG_DATA(header), sizeof(received));
    print_read("scm_rights", received);
    fflush(stdout);
    _exit(0);
  }
  close(pair[1]);
  int fd = open("/proc/self/uid_map", O_RDONLY);
  char head[5];
  if (fd < 0 || read(fd, head, sizeof(head)) != (ssize_t)sizeof(head)) {
    print_errno("scm_rights", errno);
  } else {
    char byte = 'x';
    char control[CMSG_SPACE(sizeof(int))];
    memset(control, 0, sizeof(control));
    struct iovec data = {.iov_base = &byte, .iov_len = 1};
    struct msghdr message = {
        .msg_iov = &data,
        .msg_iovlen = 1,
        .msg_control = control,
        .msg_controllen = sizeof(control),
    };
    struct cmsghdr* header = CMSG_FIRSTHDR(&message);
    header->cmsg_level = SOL_SOCKET;
    header->cmsg_type = SCM_RIGHTS;
    header->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(header), &fd, sizeof(fd));
    if (sendmsg(pair[0], &message, 0) != 1) {
      print_errno("scm_rights", errno);
    }
  }
  close(pair[0]);
  int status = 0;
  waitpid(child, &status, 0);
  if (fd >= 0) {
    // The child read the open file to its end, so this read finds its end.
    print_read("scm_parent_after", fd);
    close(fd);
  }
}

// The descriptor an exec keeps is the same open file description: a forked
// child that exec'd this program again (main's --exec-kept mode) reads on
// from byte 5, where the read here left it.
static void exec_kept(void) {
  int fd = open("/proc/self/uid_map", O_RDONLY);
  char head[5];
  if (fd < 0 || read(fd, head, sizeof(head)) != (ssize_t)sizeof(head)) {
    print_errno("exec_kept", errno);
    if (fd >= 0) {
      close(fd);
    }
    return;
  }
  // A descriptor no exec closes (open gave none of O_CLOEXEC).
  char number[16];
  snprintf(number, sizeof(number), "%d", fd);
  fflush(stdout);
  pid_t child = fork();
  if (child < 0) {
    print_errno("exec_kept", errno);
  } else if (child == 0) {
    execl("/proc/self/exe", "proc_id_maps", "--exec-kept", number, (char*)NULL);
    print_errno("exec_kept", errno);
    fflush(stdout);
    _exit(1);
  } else {
    int status = 0;
    waitpid(child, &status, 0);
  }
  close(fd);
}

static void forked(void) {
  int fd = open("/proc/self/uid_map", O_RDONLY);
  if (fd < 0) {
    print_errno("fork_parent_head", errno);
    return;
  }
  print_read_at_most("fork_parent_head", fd, 5);
  fflush(stdout);
  pid_t child = fork();
  if (child < 0) {
    print_errno("fork_child", errno);
    close(fd);
    return;
  }
  if (child == 0) {
    print_read("fork_child", fd);
    fflush(stdout);
    _exit(0);
  }
  int status = 0;
  waitpid(child, &status, 0);
  print_read("fork_parent_after", fd);
  close(fd);
}

// A child in a user namespace of its own, fork-like (no CLONE_VM).
static pid_t clone_newuser(void) {
  return (pid_t)syscall(SYS_clone, CLONE_NEWUSER | SIGCHLD, NULL, NULL, NULL, NULL);
}

static void inherited(void) {
  int fd = open("/proc/self/uid_map", O_RDONLY);
  if (fd < 0) {
    print_errno("inherited_uid", errno);
    return;
  }
  fflush(stdout);
  pid_t child = clone_newuser();
  if (child < 0) {
    print_errno("inherited_uid", errno);
    close(fd);
    return;
  }
  if (child == 0) {
    print_read("inherited_uid", fd);
    fflush(stdout);
    _exit(0);
  }
  int status = 0;
  waitpid(child, &status, 0);
  close(fd);
}

static void seeks(void) {
  static const struct {
    int whence;
    const char* key;
  } cases[] = {
      {SEEK_END, "seek_end"},
      {SEEK_DATA, "seek_data"},
      {SEEK_HOLE, "seek_hole"},
  };
  int fd = open("/proc/self/uid_map", O_RDONLY);
  if (fd < 0) {
    print_errno("seek_end", errno);
    return;
  }
  char buffer[512];
  if (read(fd, buffer, sizeof(buffer)) < 0) {
    print_errno("seek_end", errno);
    close(fd);
    return;
  }
  for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
    off_t at = lseek(fd, 0, cases[i].whence);
    if (at < 0) {
      print_errno(cases[i].key, errno);
    } else {
      printf("%s=%lld\n", cases[i].key, (long long)at);
    }
  }
  close(fd);
}

static void rebuilt(void) {
  int release[2];
  if (pipe(release) != 0) {
    print_errno("child_first", errno);
    return;
  }
  fflush(stdout);
  pid_t child = clone_newuser();
  if (child < 0) {
    print_errno("child_first", errno);
    return;
  }
  if (child == 0) {
    char byte;
    close(release[1]);
    (void)read(release[0], &byte, 1);
    _exit(0);
  }
  close(release[0]);
  char path[64];
  snprintf(path, sizeof(path), "/proc/%d/uid_map", (int)child);
  int fd = open(path, O_RDWR);
  if (fd < 0) {
    print_errno("child_first", errno);
  } else {
    print_read("child_first", fd);
    // write, not pwrite: seq_open clears FMODE_PWRITE, so a pwrite is
    // ESPIPE. The read of the unwritten map left the position at 0, where
    // map_write wants it.
    static const char map[] = "0 0 1\n";
    if (write(fd, map, sizeof(map) - 1) == (ssize_t)(sizeof(map) - 1)) {
      puts("child_write=OK");
    } else {
      print_errno("child_write", errno);
    }
    // Before any other read: a pread at 5 does not start where the sequence
    // is (0, where the read of the unwritten map left it), so seq_read_iter
    // traverses there and shows the map as written.
    print_pread("child_pread5", fd, 5);
    // map_write left the position at the count written (*ppos = count).
    print_read("child_after_write", fd);
    print_pread("child_pread0", fd, 0);
    print_read_from("child_rewind", fd, 0);
    // Partial reads continue the sequence; a seek elsewhere traverses.
    if (lseek(fd, 0, SEEK_SET) != 0) {
      print_errno("child_partial_head", errno);
    } else {
      print_read_at_most("child_partial_head", fd, 5);
      print_read("child_partial_tail", fd);
    }
    print_read_from("child_seek10", fd, 10);
    close(fd);
  }
  close(release[1]);
  int status = 0;
  waitpid(child, &status, 0);
}

// A child in a user namespace of its own that waits for one byte on
// `release`, so its maps can be written while it lives. -1 on failure.
static pid_t waiting_child(int release[2]) {
  if (pipe(release) != 0) {
    return -1;
  }
  fflush(stdout);
  pid_t child = clone_newuser();
  if (child == 0) {
    char byte;
    close(release[1]);
    (void)read(release[0], &byte, 1);
    _exit(0);
  }
  close(release[0]);
  return child;
}

static void positioned_writes(void) {
  int release[2];
  pid_t child = waiting_child(release);
  if (child < 0) {
    print_errno("fresh_first", errno);
    return;
  }
  char path[64];
  snprintf(path, sizeof(path), "/proc/%d/uid_map", (int)child);
  int fd = open(path, O_RDWR);
  if (fd < 0) {
    print_errno("fresh_first", errno);
  } else {
    print_read("fresh_first", fd);
    // map_write takes a write only at position 0.
    if (lseek(fd, 1, SEEK_SET) != 1) {
      print_errno("fresh_write1", errno);
    } else {
      print_write("fresh_write1", fd, "0 0 1\n");
    }
    if (lseek(fd, 0, SEEK_SET) != 0) {
      print_errno("fresh_write0", errno);
    } else {
      print_write("fresh_write0", fd, "0 0 1\n");
    }
    // map_write left the position at the count written, which fdinfo shows.
    printf("fdinfo_after_write=%lld\n", fdinfo_pos(fd));
    print_read_from("fresh_read", fd, 0);
    // Only one write to a map succeeds: a second one at 0 is EPERM.
    if (lseek(fd, 0, SEEK_SET) != 0) {
      print_errno("fresh_second_write", errno);
    } else {
      print_write("fresh_second_write", fd, "0 0 1\n");
    }
    close(fd);
  }
  close(release[1]);
  int status = 0;
  waitpid(child, &status, 0);
}

// Two descriptions A and B of an unwritten child map: pread(A, 5) traverses
// the empty map, and so do a read of B and lseek(B, 5). Once a third
// description writes the map, each continues the iterator its traversal left
// at the first extent, at position 5: pread(A, 5) and a read of B each read
// the whole first row. seq_file keeps the record index apart from the
// position, and seq_lseek traverses at the seek, not at the next read.
static void installed(void) {
  int release[2];
  pid_t child = waiting_child(release);
  if (child < 0) {
    print_errno("unwritten_pread5", errno);
    return;
  }
  char path[64];
  snprintf(path, sizeof(path), "/proc/%d/uid_map", (int)child);
  int a = open(path, O_RDONLY);
  int b = open(path, O_RDONLY);
  int writer = open(path, O_WRONLY);
  if (a < 0 || b < 0 || writer < 0) {
    print_errno("unwritten_pread5", errno);
  } else {
    print_pread("unwritten_pread5", a, 5);
    print_read("unwritten_read", b);
    if (lseek(b, 5, SEEK_SET) != 5) {
      print_errno("unwritten_seek5", errno);
    } else {
      puts("unwritten_seek5=OK");
    }
    print_write("install", writer, "0 0 1\n");
    print_pread("installed_pread5", a, 5);
    print_read("installed_after_seek5", b);
  }
  if (a >= 0) {
    close(a);
  }
  if (b >= 0) {
    close(b);
  }
  if (writer >= 0) {
    close(writer);
  }
  close(release[1]);
  int status = 0;
  waitpid(child, &status, 0);
}

// Writes `map` to `/proc/<pid>/<name>`, with "deny" to its setgroups first
// for a gid map, as an unprivileged map writer must. Whether all succeeded.
static int write_child_map(pid_t pid, const char* name, const char* map) {
  char path[64];
  if (strcmp(name, "gid_map") == 0) {
    snprintf(path, sizeof(path), "/proc/%d/setgroups", (int)pid);
    int setgroups = open(path, O_WRONLY);
    if (setgroups < 0 || write(setgroups, "deny", 4) != 4) {
      return 0;
    }
    close(setgroups);
  }
  snprintf(path, sizeof(path), "/proc/%d/%s", (int)pid, name);
  int fd = open(path, O_WRONLY);
  if (fd < 0) {
    return 0;
  }
  ssize_t length = (ssize_t)strlen(map);
  int written = write(fd, map, (size_t)length) == length;
  close(fd);
  return written;
}

static void nested(void) {
  int outer_ready[2];
  if (pipe(outer_ready) != 0) {
    print_errno("nested_uid", errno);
    return;
  }
  fflush(stdout);
  pid_t outer = clone_newuser();
  if (outer < 0) {
    print_errno("nested_uid", errno);
    return;
  }
  if (outer == 0) {
    // N1: wait for its maps, then make N2 below it and write N2's maps,
    // which send N2's root to N1's 1000.
    char byte;
    close(outer_ready[1]);
    (void)read(outer_ready[0], &byte, 1);
    int inner_ready[2];
    if (pipe(inner_ready) != 0) {
      _exit(1);
    }
    fflush(stdout);
    pid_t inner = clone_newuser();
    if (inner < 0) {
      print_errno("nested_uid", errno);
      fflush(stdout);
      _exit(1);
    }
    if (inner == 0) {
      // N2 reads its own maps.
      close(inner_ready[1]);
      if (read(inner_ready[0], &byte, 1) != 1) {
        puts("nested_uid=OTHER");
        fflush(stdout);
        _exit(1);
      }
      print_file("nested_uid", "/proc/self/uid_map");
      print_file("nested_gid", "/proc/self/gid_map");
      fflush(stdout);
      _exit(0);
    }
    close(inner_ready[0]);
    if (write_child_map(inner, "uid_map", "0 1000 1\n") &&
        write_child_map(inner, "gid_map", "0 1000 1\n")) {
      (void)write(inner_ready[1], "x", 1);
    }
    close(inner_ready[1]);
    int status = 0;
    waitpid(inner, &status, 0);
    _exit(0);
  }
  close(outer_ready[0]);
  // N1 sends its 1000 to the container's root.
  if (write_child_map(outer, "uid_map", "1000 0 1\n") &&
      write_child_map(outer, "gid_map", "1000 0 1\n")) {
    (void)write(outer_ready[1], "x", 1);
  } else {
    print_errno("nested_uid", errno);
  }
  close(outer_ready[1]);
  int status = 0;
  waitpid(outer, &status, 0);
}

int main(int argc, char** argv) {
  // exec_kept's child: read on through the descriptor the exec kept.
  if (argc == 3 && strcmp(argv[1], "--exec-kept") == 0) {
    print_read("exec_kept", atoi(argv[2]));
    return 0;
  }
  // The SCM_RIGHTS transfer alone, for a record and its replay.
  if (argc == 2 && strcmp(argv[1], "--passed-only") == 0) {
    passed();
    return 0;
  }
  print_file("self_uid", "/proc/self/uid_map");
  print_file("self_gid", "/proc/self/gid_map");
  print_file("thread_uid", "/proc/thread-self/uid_map");
  // These and the seeks before the checks that need a joined SCM_RIGHTS
  // receipt, an exec or clone(CLONE_NEWUSER), which a backend may refuse by
  // name.
  zero_writev();
  vectored();
  written_v2();
  fdinfo_positions();
  forked();
  seeks();
  passed();
  exec_kept();
  inherited();
  rebuilt();
  positioned_writes();
  installed();
  nested();
  return 0;
}
