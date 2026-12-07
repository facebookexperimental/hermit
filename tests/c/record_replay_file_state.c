/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <linux/fs.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static int fail(const char* operation) {
  fprintf(stderr, "%s failed: %s\n", operation, strerror(errno));
  return 1;
}

static int write_all(int fd, const char* bytes, size_t length) {
  while (length > 0) {
    const ssize_t written = write(fd, bytes, length);
    if (written < 0) {
      return -1;
    }
    bytes += written;
    length -= (size_t)written;
  }
  return 0;
}

int main(int argc, char** argv) {
  // The work directory is per-execution unique: the cargo record test
  // passes a fresh harness-owned path as argv[1] (a nonexistent name
  // inside its own tempdir, so the mkdir below creates it), because
  // `hermit record` does not privatise /tmp and concurrent copies of
  // this guest on one host used to race on the fixed directory below:
  // one copy's startup/cleanup unlink could remove another copy's
  // just-created data file between its close and its reopen, which
  // surfaced as open(reopen) ENOENT. The record/replay arguments are
  // recorded, so replay uses the same unique path. With no argument
  // (verify-mode manifest cells, where `hermit run` binds a fresh
  // private host directory over /tmp for each execution), the fixed
  // name under /tmp is used, which is private there by construction.
  // PRECONDITION: a caller without a per-execution private /tmp
  // (a future record/naked mode, --no-namespace, or --tmp naming a
  // shared directory) must pass argv[1]; the fixed name alone races.
  // FICLONE is still exercised when the filesystem holding the work
  // directory supports reflinks; where it does not, the existing
  // "clone unsupported" branch is taken. The relative working
  // directory is not used: the hermetic lane mounts it as a tmpfs,
  // where FICLONE is always unsupported.
  const char* dir =
      argc > 1 ? argv[1] : "/tmp/hermit-record-file-state";
  char file[4096];
  char source[4096];
  char clone[4096];
  char write_only_clone[4096];
  if (snprintf(file, sizeof(file), "%s/data", dir) >= (int)sizeof(file) ||
      snprintf(source, sizeof(source), "%s/source", dir) >=
          (int)sizeof(source) ||
      snprintf(clone, sizeof(clone), "%s/clone", dir) >= (int)sizeof(clone) ||
      snprintf(
          write_only_clone,
          sizeof(write_only_clone),
          "%s/write-only-clone",
          dir) >= (int)sizeof(write_only_clone)) {
    fprintf(stderr, "work directory path too long: %s\n", dir);
    return 1;
  }

  unlink(write_only_clone);
  unlink(clone);
  unlink(source);
  unlink(file);
  rmdir(dir);
  if (mkdir(dir, 0700) != 0) {
    return fail("mkdir");
  }

  int fd = open(file, O_CREAT | O_TRUNC | O_RDWR, 0600);
  if (fd < 0) {
    return fail("open(create)");
  }
  if (write_all(fd, "parent", 6) != 0) {
    return fail("write(parent)");
  }

  const pid_t child = fork();
  if (child < 0) {
    return fail("fork");
  }
  if (child == 0) {
    if (write_all(fd, "child", 5) != 0) {
      _exit(2);
    }
    _exit(0);
  }

  int status = 0;
  if (waitpid(child, &status, 0) != child || status != 0) {
    fprintf(stderr, "child write failed: status=%d\n", status);
    return 1;
  }
  if (close(fd) != 0) {
    return fail("close(created)");
  }

  fd = open(file, O_RDWR);
  if (fd < 0) {
    return fail("open(reopen)");
  }
  if (lseek(fd, 0, SEEK_END) < 0) {
    return fail("lseek(end)");
  }
  if (write_all(fd, "reopen", 6) != 0) {
    return fail("write(reopen)");
  }
  if (ftruncate(fd, 5) != 0) {
    return fail("ftruncate");
  }
  if (lseek(fd, 0, SEEK_SET) != 0) {
    return fail("lseek(start)");
  }

  char bytes[6] = {0};
  if (read(fd, bytes, 5) != 5) {
    return fail("read(truncated)");
  }
  if (strcmp(bytes, "paren") != 0) {
    fprintf(stderr, "unexpected file contents: %s\n", bytes);
    return 1;
  }

  if (unlink(file) != 0) {
    return fail("unlink(open file)");
  }
  if (lseek(fd, 0, SEEK_END) < 0 || write_all(fd, "B", 1) != 0) {
    return fail("write(unlinked file)");
  }
  off_t unlinked_offset = 0;
  if (sendfile(STDOUT_FILENO, fd, &unlinked_offset, 6) != 6) {
    return fail("sendfile(unlinked file)");
  }
  if (write_all(STDOUT_FILENO, "\n", 1) != 0) {
    return fail("write(unlinked separator)");
  }
  if (close(fd) != 0) {
    return fail("close(reopened)");
  }

  const int source_fd = open(source, O_CREAT | O_TRUNC | O_RDWR, 0600);
  if (source_fd < 0) {
    return fail("open(source)");
  }
  if (ftruncate(source_fd, 1024 * 1024) != 0 ||
      pwrite(source_fd, "payload", 7, 4096) != 7) {
    return fail("prepare sparse source");
  }
  const int clone_fd = open(clone, O_CREAT | O_TRUNC | O_RDWR, 0600);
  if (clone_fd < 0) {
    return fail("open(clone)");
  }

  const off_t source_position = lseek(source_fd, 0, SEEK_CUR);
  if (source_position < 0) {
    return fail("lseek(source before clone)");
  }
  int clone_supported = 0;
  if (ioctl(clone_fd, FICLONE, source_fd) == 0) {
    if (lseek(source_fd, 0, SEEK_CUR) != source_position) {
      fprintf(stderr, "clone changed source file offset\n");
      return 1;
    }
    clone_supported = 1;
    char payload[8] = {0};
    if (pread(clone_fd, payload, 7, 4096) != 7 ||
        strcmp(payload, "payload") != 0) {
      fprintf(stderr, "cloned payload mismatch\n");
      return 1;
    }
    const off_t data = lseek(clone_fd, 0, SEEK_DATA);
    const off_t hole = data < 0 ? -1 : lseek(clone_fd, data, SEEK_HOLE);
    if (data < 0 || hole < 0) {
      return fail("seek cloned extent");
    }
    printf("clone extent: %lld %lld\n", (long long)data, (long long)hole);
    off_t clone_offset = 4096;
    if (sendfile(STDOUT_FILENO, clone_fd, &clone_offset, 7) != 7) {
      return fail("sendfile(clone)");
    }
    if (write_all(STDOUT_FILENO, "\n", 1) != 0) {
      return fail("write(clone separator)");
    }
  } else if (
      errno == EOPNOTSUPP || errno == ENOTTY || errno == EXDEV ||
      errno == EINVAL) {
    printf("clone unsupported\n");
  } else {
    return fail("ioctl(FICLONE)");
  }

  if (close(clone_fd) != 0) {
    return fail("close(clone)");
  }

  if (clone_supported) {
    const int write_only_fd =
        open(write_only_clone, O_CREAT | O_TRUNC | O_WRONLY, 0200);
    if (write_only_fd < 0) {
      return fail("open(write-only clone)");
    }
    if (ioctl(write_only_fd, FICLONE, source_fd) != 0) {
      return fail("ioctl(write-only FICLONE)");
    }
    struct stat clone_stat;
    if (fstat(write_only_fd, &clone_stat) != 0) {
      return fail("fstat(write-only clone)");
    }
    if ((clone_stat.st_mode & 0777) != 0200) {
      fprintf(
          stderr,
          "write-only clone permissions changed: %#o\n",
          clone_stat.st_mode & 0777);
      return 1;
    }
    if (close(write_only_fd) != 0 || chmod(write_only_clone, 0600) != 0) {
      return fail("close/chmod(write-only clone)");
    }
    const int verify_fd = open(write_only_clone, O_RDONLY);
    if (verify_fd < 0) {
      return fail("open(write-only clone for verify)");
    }
    char payload[8] = {0};
    if (pread(verify_fd, payload, 7, 4096) != 7 ||
        strcmp(payload, "payload") != 0) {
      fprintf(stderr, "write-only cloned payload mismatch\n");
      return 1;
    }
    if (close(verify_fd) != 0) {
      return fail("close(write-only clone verify)");
    }
  }

  if (close(source_fd) != 0) {
    return fail("close(clone files)");
  }
  if ((clone_supported && unlink(write_only_clone) != 0) ||
      unlink(clone) != 0 || unlink(source) != 0 || rmdir(dir) != 0) {
    return fail("cleanup");
  }

  puts("file state preserved");
  return 0;
}
