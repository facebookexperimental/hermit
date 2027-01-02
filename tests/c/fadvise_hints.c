/*
 * File-advice parity fixture (posix_fadvise / fadvise64).
 *
 * The file-advice analog of the memory_advice (madvise) row: it issues the five
 * standard POSIX_FADV_* hints against a temporary file and requires each to be
 * deterministically accepted. posix_fadvise returns 0 on success or a positive
 * errno directly (it does not set errno). Advice is a pure hint with no
 * observable side effect on file contents, so acceptance must be identical
 * across ptrace, DBT, and KVM. It also pins the refusals Linux gives, in
 * Linux's order: a pipe, an O_PATH or closed descriptor, bad advice, and
 * negative offsets and lengths.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(void) {
  char path[] = "/tmp/fadviseXXXXXX";
  int fd = mkstemp(path);
  int ok = 0;

  if (fd < 0) {
    /* Setup failed, so no check ran. Exiting 0 here would report success
       for a run that observed nothing. */
    printf("fadvise ok=-1 mkstemp\n");
    return 1;
  }

  char buf[8192];
  memset(buf, 'A', sizeof buf);
  if (write(fd, buf, sizeof buf) != (ssize_t)sizeof buf) {
    printf("fadvise ok=-1 write\n");
    close(fd);
    unlink(path);
    return 1;
  }

  /* Each hint is reported separately: summing five independent
   * posix_fadvise contracts into one scalar meant two backends rejecting
   * DIFFERENT hints compared equal. The advice values are guest-chosen
   * constants and the returns are booleans, so there is no host-independent
   * value to print and this fixture is de-aliased rather than value-printing.
   */
  int normal = posix_fadvise(fd, 0, 0, POSIX_FADV_NORMAL) == 0;
  int sequential = posix_fadvise(fd, 0, 0, POSIX_FADV_SEQUENTIAL) == 0;
  int willneed = posix_fadvise(fd, 0, 4096, POSIX_FADV_WILLNEED) == 0;
  int dontneed = posix_fadvise(fd, 0, 4096, POSIX_FADV_DONTNEED) == 0;
  int random_hint = posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM) == 0;
  ok = normal + sequential + willneed + dontneed + random_hint;

  int pipe_fds[2];
  int pipe_case = pipe(pipe_fds) == 0 &&
      posix_fadvise(pipe_fds[0], 0, -1, 99) == ESPIPE;
  if (pipe_case) {
    close(pipe_fds[0]);
    close(pipe_fds[1]);
  }
  int path_fd = open(path, O_PATH);
  int opath = path_fd >= 0 && posix_fadvise(path_fd, 0, 0, 99) == EBADF;
  if (path_fd >= 0) {
    close(path_fd);
  }
  int bad_advice = posix_fadvise(fd, 0, 0, 99) == EINVAL;
  int neglen = posix_fadvise(fd, 0, -1, POSIX_FADV_NORMAL);
  int negoff = posix_fadvise(fd, -1, 0, POSIX_FADV_NORMAL);
  int negative = neglen == EINVAL && negoff == EINVAL;
  close(fd);
  int closed = posix_fadvise(fd, 0, 0, 99) == EBADF;
  unlink(path);
  ok += pipe_case + opath + bad_advice + negative + closed;
  printf(
      "fadvise ok=%d normal=%d sequential=%d willneed=%d dontneed=%d "
      "random=%d pipe=%d opath=%d bad=%d negative=%d closed=%d neglen=%d negoff=%d\n",
      ok,
      normal,
      sequential,
      willneed,
      dontneed,
      random_hint, pipe_case, opath, bad_advice, negative, closed, neglen, negoff);
  return ok == 10 ? 0 : 1;
}
