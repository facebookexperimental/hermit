/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * A guest's own mount and user namespaces, row by row, with the calls
 * container tools make (util-linux unshare and mount, crun):
 *
 *   mountns DIR  unshare(CLONE_NEWNS), make / recursively private, bind a
 *                directory, mount a tmpfs, read /proc/self/mountinfo, and
 *                unmount both;
 *   userns       unshare(CLONE_NEWUSER), read the ids before a map is
 *                written (the overflow id) and after a "0 <uid> 1" map;
 *   pivot DIR    crun's pivot_root sequence into a bind-mounted directory,
 *                the old root made a slave and detached, then a file read
 *                through the new root.
 *
 * Every line is one Linux answers the same in any rootless fixture (run it
 * natively under `unshare -Ur`): paths are printed relative to DIR, and no
 * host device, mount ID, size or time is printed. A failing call prints its
 * errno's name and the mode stops.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <unistd.h>

static const char* errname(int err) {
  const char* name = strerrorname_np(err);
  return name ? name : "?";
}

/* Print "MODE: WHAT=0" or "MODE: WHAT=ERRNO" and return whether it worked. */
static int step(const char* mode, const char* what, int rc) {
  if (rc == 0) {
    printf("%s: %s=0\n", mode, what);
    return 1;
  }
  printf("%s: %s=%s\n", mode, what, errname(errno));
  return 0;
}

static int write_file(const char* path, const char* text) {
  int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
  if (fd < 0) {
    return -1;
  }
  ssize_t length = (ssize_t)strlen(text);
  ssize_t written = write(fd, text, (size_t)length);
  int saved = errno;
  close(fd);
  errno = saved;
  return written == length ? 0 : -1;
}

/* The first line of `path` without its newline, or the errno's name. */
static void read_line(const char* path, char* out, size_t size) {
  FILE* file = fopen(path, "r");
  if (file == NULL) {
    snprintf(out, size, "%s", errname(errno));
    return;
  }
  if (fgets(out, (int)size, file) == NULL) {
    out[0] = '\0';
  }
  out[strcspn(out, "\n")] = '\0';
  fclose(file);
}

/*
 * The rows of /proc/self/mountinfo mounted below `dir`, as
 * "row: <mountpoint below dir> <fstype or bind> <rw|ro> <propagation>", in
 * the kernel's order. A row is "bind" when its device is that of the mount
 * holding `source` (the longest mountpoint that is a prefix of it), else its
 * filesystem type. Returns how many rows it printed.
 */
static int print_rows(const char* dir, const char* source) {
  FILE* file = fopen("/proc/self/mountinfo", "r");
  if (file == NULL) {
    printf("rows: mountinfo=%s\n", errname(errno));
    return -1;
  }
  /* The whole table: a namespace copied from a host's holds hundreds of
   * rows. */
  size_t capacity = 1 << 16, used = 0;
  char* table = malloc(capacity);
  size_t got;
  while (table != NULL && (got = fread(table + used, 1, capacity - used - 1, file)) > 0) {
    used += got;
    if (capacity - used < 4096) {
      capacity *= 2;
      table = realloc(table, capacity);
    }
  }
  fclose(file);
  if (table == NULL) {
    printf("rows: mountinfo=ENOMEM\n");
    return -1;
  }
  table[used] = '\0';
  /* The device of the mount holding `source`. */
  char source_device[64] = "";
  size_t best = 0;
  size_t dir_length = strlen(dir);
  for (char* line = table; line != NULL && *line != '\0';) {
    char* next = strchr(line, '\n');
    if (next != NULL) {
      *next = '\0';
    }
    char device[64], mountpoint[1024];
    if (sscanf(line, "%*s %*s %63s %*s %1023s", device, mountpoint) == 2) {
      size_t length = strlen(mountpoint);
      int prefix = strcmp(mountpoint, "/") == 0 ||
          (strncmp(source, mountpoint, length) == 0 &&
           (source[length] == '/' || source[length] == '\0'));
      int below_dir = strncmp(mountpoint, dir, dir_length) == 0 &&
          (mountpoint[dir_length] == '/' || mountpoint[dir_length] == '\0');
      if (prefix && !below_dir && length >= best) {
        best = length;
        snprintf(source_device, sizeof(source_device), "%s", device);
      }
    }
    if (next != NULL) {
      *next = '\n';
      line = next + 1;
    } else {
      line = NULL;
    }
  }
  int printed = 0;
  for (char* line = table; line != NULL && *line != '\0';) {
    char* next = strchr(line, '\n');
    if (next != NULL) {
      *next = '\0';
    }
    char device[64], mountpoint[1024], options[1024];
    int consumed = 0;
    if (sscanf(line, "%*s %*s %63s %*s %1023s %1023s %n", device, mountpoint, options,
               &consumed) == 3 &&
        strncmp(mountpoint, dir, dir_length) == 0 && mountpoint[dir_length] == '/') {
      /* Optional fields up to the separator, then the filesystem type. */
      const char* rest = line + consumed;
      int optional = 0;
      char field[1024];
      char fstype[256] = "?";
      int more = 0;
      while (sscanf(rest, "%1023s %n", field, &more) == 1) {
        rest += more;
        if (strcmp(field, "-") == 0) {
          sscanf(rest, "%255s", fstype);
          break;
        }
        optional++;
      }
      const char* kind = strcmp(device, source_device) == 0 ? "bind" : fstype;
      char access_mode[3] = {options[0], options[1], '\0'};
      printf("row: %s %s %s %s\n", mountpoint + dir_length + 1, kind, access_mode,
             optional == 0 ? "private" : "propagating");
      printed++;
    }
    line = next != NULL ? next + 1 : NULL;
  }
  free(table);
  return printed;
}

static int mountns(const char* dir) {
  const char* mode = "mountns";
  char source[1024], bind[1024], tmpfs[1024], path[1200], text[256];
  snprintf(source, sizeof(source), "%s/source", dir);
  snprintf(bind, sizeof(bind), "%s/bind", dir);
  snprintf(tmpfs, sizeof(tmpfs), "%s/tmpfs", dir);
  mkdir(dir, 0755);
  mkdir(source, 0755);
  mkdir(bind, 0755);
  mkdir(tmpfs, 0755);
  snprintf(path, sizeof(path), "%s/file", source);
  if (write_file(path, "from-source\n") != 0) {
    printf("%s: setup=%s\n", mode, errname(errno));
    return 1;
  }
  if (!step(mode, "unshare", unshare(CLONE_NEWNS)) ||
      !step(mode, "rprivate", mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL)) ||
      !step(mode, "bind", mount(source, bind, NULL, MS_BIND, NULL))) {
    return 1;
  }
  snprintf(path, sizeof(path), "%s/file", bind);
  read_line(path, text, sizeof(text));
  printf("%s: bind-read=%s\n", mode, text);
  if (!step(mode, "tmpfs", mount("none", tmpfs, "tmpfs", 0, "size=1m,mode=755"))) {
    return 1;
  }
  snprintf(path, sizeof(path), "%s/new", tmpfs);
  step(mode, "tmpfs-write", write_file(path, "on-tmpfs\n"));
  read_line(path, text, sizeof(text));
  printf("%s: tmpfs-read=%s\n", mode, text);
  snprintf(path, sizeof(path), "%s/new", source);
  printf("%s: tmpfs-file-in-source=%s\n", mode,
         access(path, F_OK) == 0 ? "yes" : errname(errno));
  printf("%s: rows=%d\n", mode, print_rows(dir, source));
  if (!step(mode, "umount-tmpfs", umount2(tmpfs, 0)) ||
      !step(mode, "umount-bind", umount2(bind, 0))) {
    return 1;
  }
  snprintf(path, sizeof(path), "%s/file", bind);
  printf("%s: bind-after=%s\n", mode, access(path, F_OK) == 0 ? "present" : errname(errno));
  printf("%s: rows-after=%d\n", mode, print_rows(dir, source));
  return 0;
}

static int userns(void) {
  const char* mode = "userns";
  char map[64], line[256];
  uid_t outer_uid = geteuid();
  gid_t outer_gid = getegid();
  printf("%s: outer uid=%u gid=%u\n", mode, (unsigned)outer_uid, (unsigned)outer_gid);
  if (!step(mode, "unshare", unshare(CLONE_NEWUSER))) {
    return 1;
  }
  printf("%s: before-map uid=%u euid=%u gid=%u egid=%u\n", mode, (unsigned)getuid(),
         (unsigned)geteuid(), (unsigned)getgid(), (unsigned)getegid());
  read_line("/proc/self/uid_map", line, sizeof(line));
  printf("%s: before-map uid_map=[%s]\n", mode, line);
  step(mode, "setgroups-deny", write_file("/proc/self/setgroups", "deny\n"));
  snprintf(map, sizeof(map), "0 %u 1\n", (unsigned)outer_uid);
  step(mode, "uid_map", write_file("/proc/self/uid_map", map));
  snprintf(map, sizeof(map), "0 %u 1\n", (unsigned)outer_gid);
  step(mode, "gid_map", write_file("/proc/self/gid_map", map));
  printf("%s: after-map uid=%u euid=%u gid=%u egid=%u\n", mode, (unsigned)getuid(),
         (unsigned)geteuid(), (unsigned)getgid(), (unsigned)getegid());
  unsigned inside = 0, outside = 0, count = 0;
  read_line("/proc/self/uid_map", line, sizeof(line));
  if (sscanf(line, "%u %u %u", &inside, &outside, &count) == 3) {
    printf("%s: after-map uid_map=%u %u %u\n", mode, inside, outside, count);
  } else {
    printf("%s: after-map uid_map=[%s]\n", mode, line);
  }
  return 0;
}

static int pivot(const char* dir) {
  const char* mode = "pivot";
  char newroot[1024], path[1200], text[256];
  snprintf(newroot, sizeof(newroot), "%s/newroot", dir);
  mkdir(dir, 0755);
  mkdir(newroot, 0755);
  snprintf(path, sizeof(path), "%s/file", newroot);
  if (write_file(path, "through-the-new-root\n") != 0) {
    printf("%s: setup=%s\n", mode, errname(errno));
    return 1;
  }
  if (!step(mode, "unshare", unshare(CLONE_NEWNS)) ||
      !step(mode, "rprivate", mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL)) ||
      !step(mode, "bind-self", mount(newroot, newroot, NULL, MS_BIND | MS_REC, NULL))) {
    return 1;
  }
  /* crun's and runc's sequence (libcrun/linux.c do_pivot, libcontainer
   * rootfs_linux.go pivotRoot): pivot_root(".", ".") stacks the old root on
   * the new one, which the old root's descriptor then names. */
  int old_root = open("/", O_DIRECTORY | O_PATH | O_CLOEXEC);
  int new_root = open(newroot, O_DIRECTORY | O_RDONLY | O_CLOEXEC);
  if (old_root < 0 || new_root < 0) {
    printf("%s: open=%s\n", mode, errname(errno));
    return 1;
  }
  if (!step(mode, "fchdir-new", fchdir(new_root)) ||
      !step(mode, "pivot_root", (int)syscall(SYS_pivot_root, ".", ".")) ||
      !step(mode, "fchdir-old", fchdir(old_root)) ||
      !step(mode, "old-root-rslave", mount("", ".", "", MS_SLAVE | MS_REC, "")) ||
      !step(mode, "old-root-detach", umount2(".", MNT_DETACH)) ||
      !step(mode, "chdir-root", chdir("/"))) {
    return 1;
  }
  close(old_root);
  close(new_root);
  char cwd[1024];
  printf("%s: getcwd=%s\n", mode, getcwd(cwd, sizeof(cwd)) ? cwd : errname(errno));
  read_line("/file", text, sizeof(text));
  printf("%s: file=%s\n", mode, text);
  printf("%s: old-tree=%s\n", mode, access(dir, F_OK) == 0 ? "reachable" : errname(errno));
  return 0;
}

int main(int argc, char** argv) {
  setvbuf(stdout, NULL, _IONBF, 0);
  if (argc >= 2 && strcmp(argv[1], "userns") == 0) {
    return userns();
  }
  if (argc >= 3 && strcmp(argv[1], "mountns") == 0) {
    return mountns(argv[2]);
  }
  if (argc >= 3 && strcmp(argv[1], "pivot") == 0) {
    return pivot(argv[2]);
  }
  fprintf(stderr, "usage: %s mountns DIR | userns | pivot DIR\n", argv[0]);
  return 2;
}
