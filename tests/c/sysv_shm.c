/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * System V shared memory between a process and its child (shmget(2),
 * shmat(2), shmdt(2), shmctl(2)). Usage: sysv_shm MODE, lines out:
 *
 *   share     a segment the parent attached is the child's too after a fork
 *             (shm_nattch 2), the child's write shows in the parent's view,
 *             and the child's exit detaches it (shm_nattch 1); the segment's
 *             times are the clock's own: ctime at creation, atime at the
 *             attach and at the fork, dtime at the child's exit and at the
 *             parent's shmdt.
 *   removed   a segment removed while attached stays until its last detach,
 *             under a private key: IPC_STAT shows it, shmget by its key no
 *             longer finds it, and after shmdt shmctl finds no segment.
 *   hugetlb   shmget with SHM_HUGETLB (Hermit refuses it by name).
 *   lock      shmctl SHM_LOCK (Hermit refuses it by name).
 */

#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/shm.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static void sleep_ms(long ms) {
  struct timespec t = {ms / 1000, (ms % 1000) * 1000 * 1000};
  while (nanosleep(&t, &t) != 0) {
  }
}

static const char* name(int error) {
  return error == EINVAL ? "EINVAL" : error == ENOENT ? "ENOENT" : error == EIDRM ? "EIDRM"
                                                                                   : strerror(error);
}

static int within_a_second(time_t a, time_t b) {
  return a - b <= 1 && b - a <= 1;
}

static struct shmid_ds status_of(int id) {
  struct shmid_ds status;
  memset(&status, 0, sizeof status);
  if (shmctl(id, IPC_STAT, &status)) {
    perror("IPC_STAT");
    exit(2);
  }
  return status;
}

static int share(void) {
  time_t made = time(NULL);
  int id = shmget(IPC_PRIVATE, 4096, IPC_CREAT | 0600);
  char* view = id < 0 ? (char*)-1 : shmat(id, NULL, 0);
  if (view == (char*)-1) {
    perror("setup");
    return 2;
  }
  strcpy(view, "parent");
  struct shmid_ds status = status_of(id);
  printf("attached: nattch %lu, ctime and atime are the clock's: %s, dtime %ld\n",
         (unsigned long)status.shm_nattch,
         within_a_second(status.shm_ctime, made) && within_a_second(status.shm_atime, made)
             ? "yes"
             : "no",
         (long)status.shm_dtime);
  sleep_ms(1500);
  time_t forked = time(NULL);
  int ready[2], go[2];
  if (pipe(ready) || pipe(go)) return 2;
  pid_t child = fork();
  if (child == 0) {
    strcpy(view, "child");
    if (write(ready[1], "r", 1) != 1) _exit(3);
    char byte;
    if (read(go[0], &byte, 1) != 1) _exit(4);
    _exit(0);
  }
  char byte;
  if (read(ready[0], &byte, 1) != 1) return 2;
  status = status_of(id);
  printf("after the fork: nattch %lu, the view shows %s, atime is the fork's: %s\n",
         (unsigned long)status.shm_nattch, view,
         within_a_second(status.shm_atime, forked) ? "yes" : "no");
  sleep_ms(1500);
  time_t exited = time(NULL);
  if (write(go[1], "g", 1) != 1) return 2;
  waitpid(child, NULL, 0);
  status = status_of(id);
  printf("after the child's exit: nattch %lu, dtime is the exit's: %s\n",
         (unsigned long)status.shm_nattch,
         within_a_second(status.shm_dtime, exited) ? "yes" : "no");
  sleep_ms(1500);
  time_t detached = time(NULL);
  if (shmdt(view)) {
    perror("shmdt");
    return 2;
  }
  status = status_of(id);
  printf("after shmdt: nattch %lu, dtime is the detach's: %s\n",
         (unsigned long)status.shm_nattch,
         within_a_second(status.shm_dtime, detached) ? "yes" : "no");
  shmctl(id, IPC_RMID, NULL);
  return 0;
}

static int removed(void) {
  key_t key = 0x5ea7;
  int id = shmget(key, 4096, IPC_CREAT | IPC_EXCL | 0600);
  char* view = id < 0 ? (char*)-1 : shmat(id, NULL, 0);
  if (view == (char*)-1) {
    perror("setup");
    return 2;
  }
  shmctl(id, IPC_RMID, NULL);
  struct shmid_ds status = status_of(id);
  printf("removed while attached: nattch %lu, marked for destruction: %s\n",
         (unsigned long)status.shm_nattch, status.shm_perm.mode & SHM_DEST ? "yes" : "no");
  printf("shmget by its key: %s\n", shmget(key, 4096, 0) < 0 ? name(errno) : "found");
  shmdt(view);
  printf("IPC_STAT after the last detach: %s\n",
         shmctl(id, IPC_STAT, &status) ? name(errno) : "no error");
  return 0;
}

int main(int argc, char** argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: %s share|removed|hugetlb|lock\n", argv[0]);
    return 2;
  }
  const char* mode = argv[1];
  if (!strcmp(mode, "share")) return share();
  if (!strcmp(mode, "removed")) return removed();
  if (!strcmp(mode, "hugetlb")) {
    int id = shmget(IPC_PRIVATE, 2 << 20, IPC_CREAT | SHM_HUGETLB | 0600);
    printf("shmget SHM_HUGETLB: %s\n", id < 0 ? name(errno) : "made");
    if (id >= 0) shmctl(id, IPC_RMID, NULL);
    return 0;
  }
  if (!strcmp(mode, "lock")) {
    int id = shmget(IPC_PRIVATE, 4096, IPC_CREAT | 0600);
    int locked = shmctl(id, SHM_LOCK, NULL);
    printf("shmctl SHM_LOCK: %s\n", locked < 0 ? name(errno) : "locked");
    shmctl(id, IPC_RMID, NULL);
    return 0;
  }
  fprintf(stderr, "unknown mode %s\n", mode);
  return 2;
}
