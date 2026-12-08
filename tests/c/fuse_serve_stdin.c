/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A FUSE file system mounted outside a run and served from inside it, through
// the mounted /dev/fuse descriptor the server inherits as its standard input.
//
// Usage:
//   fuse_serve_stdin mount-exec DIRECTORY COMMAND [ARGS...]
//     (outside) open /dev/fuse, mount a FUSE file system at DIRECTORY with it,
//     and exec COMMAND with the device as standard input. The caller must be
//     able to mount FUSE (root, or a user and mount namespace of its own).
//   fuse_serve_stdin serve
//     (the server) print "serving", then read requests from standard input and
//     answer them: FUSE_INIT is accepted and every other request fails. It
//     stops at the first read that fails, printing the error.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/fuse.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <unistd.h>

static int reply(int fd, uint64_t unique, int error, const void* data, size_t len) {
  unsigned char buf[4096];
  struct fuse_out_header header = {
      .len = (uint32_t)(sizeof header + len), .error = -error, .unique = unique};
  memcpy(buf, &header, sizeof header);
  if (len > 0) {
    memcpy(buf + sizeof header, data, len);
  }
  return write(fd, buf, sizeof header + len) == (ssize_t)(sizeof header + len) ? 0 : -1;
}

static int serve(void) {
  static unsigned char buf[FUSE_MIN_READ_BUFFER * 2];
  printf("serving\n");
  fflush(stdout);
  for (;;) {
    ssize_t n = read(0, buf, sizeof buf);
    if (n < 0 && errno == EINTR) {
      continue;
    }
    if (n < 0) {
      printf("read: %s\n", strerror(errno));
      return 0;
    }
    if (n < (ssize_t)sizeof(struct fuse_in_header)) {
      printf("read: %zd bytes\n", n);
      return 0;
    }
    struct fuse_in_header* in = (struct fuse_in_header*)buf;
    if (in->opcode == FUSE_INIT) {
      struct fuse_init_in* init = (struct fuse_init_in*)(buf + sizeof *in);
      struct fuse_init_out out;
      memset(&out, 0, sizeof out);
      out.major = FUSE_KERNEL_VERSION;
      out.minor = init->minor < 31 ? init->minor : 31;
      out.max_write = 4096;
      reply(0, in->unique, 0, &out, sizeof out);
    } else if (in->opcode != FUSE_FORGET && in->opcode != FUSE_BATCH_FORGET) {
      reply(0, in->unique, in->opcode == FUSE_LOOKUP ? ENOENT : ENOSYS, NULL, 0);
    }
  }
}

int main(int argc, char** argv) {
  if (argc >= 4 && strcmp(argv[1], "mount-exec") == 0) {
    int fd = open("/dev/fuse", O_RDWR | O_CLOEXEC);
    if (fd < 0) {
      perror("open /dev/fuse");
      return 4;
    }
    char options[128];
    snprintf(options, sizeof options, "fd=%d,rootmode=40000,user_id=0,group_id=0", fd);
    if (mount("fuse_serve_stdin", argv[2], "fuse", MS_NOSUID | MS_NODEV, options) != 0) {
      perror("mount");
      return 4;
    }
    if (dup2(fd, 0) != 0) {
      perror("dup2");
      return 4;
    }
    execvp(argv[3], argv + 3);
    perror("exec");
    return 127;
  }
  if (argc == 2 && strcmp(argv[1], "serve") == 0) {
    return serve();
  }
  fprintf(stderr, "usage: %s mount-exec DIRECTORY COMMAND [ARGS...] | serve\n", argv[0]);
  return 2;
}
