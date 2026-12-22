// A process writes its own memory through /proc/self/mem, as rr's syscall_bp
// test plants a breakpoint: it opens the file read-write and writes through a
// read-only page. Linux allows both. mem_open asks PTRACE_MODE_ATTACH of the
// caller over itself, which a process always has, and mem_rw writes with
// FOLL_FORCE, so a private read-only mapping takes the write as a
// copy-on-write page (fs/proc/base.c).
//
// The program checks, against what Linux's mem_rw and fs/read_write.c do:
// pwrite at an address; write at the file position, which then advances; a
// breakpoint byte (int3) forced into a read-only text page; F_GETFL O_RDWR;
// writev, pwritev, and pwritev2 at -1 (the position) and with RWF_NOWAIT
// (EOPNOTSUPP: mem has no write_iter); pwrite at a negative offset (EINVAL);
// a write whose buffer faults after a page was written (EFAULT, the page
// written, the position unmoved); a writev whose second buffer faults after
// a page (the first segment's count, the position past the partial page); a
// write that reaches the end of mapped memory (short) and one past it (EIO);
// writev of no segments (0) and of more than IOV_MAX (EINVAL); a page the
// process may write (pwrite, and write at the position) and one pwrite across
// it into a read-only page, each keeping the other bytes of the words it
// covers in part; an O_WRONLY descriptor (reads EBADF, F_GETFL O_WRONLY,
// writes served); and an access-mode-3 descriptor (reads and writes EBADF).
// It prints one line, naming the first step that failed, or starting
// "proc-self-mem: ok", and exits 0 only on success.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <unistd.h>

#define PAGE 4096

// A page of its own in .rodata (two pages, so the first is wholly the
// array's), mapped read-only: the write must go through page protection.
static const unsigned char target[2 * PAGE] __attribute__((aligned(PAGE))) = {
    0x11};

static const char* errno_name(int err) {
  switch (err) {
    case EROFS:
      return "EROFS";
    case EBADF:
      return "EBADF";
    case EACCES:
      return "EACCES";
    case EPERM:
      return "EPERM";
    case EIO:
      return "EIO";
    case EFAULT:
      return "EFAULT";
    case ENOENT:
      return "ENOENT";
    case EINVAL:
      return "EINVAL";
    case EOPNOTSUPP:
      return "EOPNOTSUPP";
    case EOVERFLOW:
      return "EOVERFLOW";
    default:
      return "another errno";
  }
}

// Read through a volatile pointer, so the compiler cannot fold the constant.
static unsigned read_byte(const unsigned char* p) {
  return *(const volatile unsigned char*)p;
}

// A function the program never calls, in .text (mapped read-execute): the
// target of the breakpoint write, as rr's syscall_bp plants one in code.
__attribute__((noinline, used)) static void never_called(void) {
  __asm__ volatile("nop");
}

// pwritev2 as the raw system call, so no C library fallback can stand in for
// the kernel's answer. On x86-64 the offset is the low word; the high word is
// shifted out (pos_from_hilo).
static ssize_t raw_pwritev2(int fd, const struct iovec* iov, int count,
                            off_t offset, int flags) {
  return syscall(SYS_pwritev2, fd, iov, count, (long)offset, 0L, flags);
}

static int report(int code, const char* step, ssize_t n, int err) {
  printf("proc-self-mem: %s returned %zd: %s (%d)\n", step, n,
         n < 0 ? errno_name(err) : "unexpected count", n < 0 ? err : 0);
  return code;
}

int main(void) {
  const unsigned char* page = target;
  const off_t at = (off_t)(uintptr_t)page;
  const unsigned char byte = 0xcc;
  int fd = open("/proc/self/mem", O_RDWR | O_CLOEXEC);
  if (fd < 0) {
    int err = errno;
    printf("proc-self-mem: open O_RDWR failed: %s (%d)\n", errno_name(err), err);
    return 2;
  }
  ssize_t n = pwrite(fd, &byte, 1, at);
  if (n != 1) {
    int err = errno;
    printf("proc-self-mem: pwrite returned %zd: %s (%d)\n", n,
           n < 0 ? errno_name(err) : "short", n < 0 ? err : 0);
    return 3;
  }
  if (read_byte(page) != byte) {
    printf("proc-self-mem: after pwrite the read-only page reads %#x\n",
           read_byte(page));
    return 4;
  }
  if (lseek(fd, at + 1, SEEK_SET) != at + 1) {
    int err = errno;
    printf("proc-self-mem: lseek failed: %s (%d)\n", errno_name(err), err);
    return 5;
  }
  n = write(fd, &byte, 1);
  if (n != 1) {
    int err = errno;
    printf("proc-self-mem: write returned %zd: %s (%d)\n", n,
           n < 0 ? errno_name(err) : "short", n < 0 ? err : 0);
    return 6;
  }
  off_t pos = lseek(fd, 0, SEEK_CUR);
  if (pos != at + 2) {
    printf("proc-self-mem: write left the position at %+lld from the page\n",
           (long long)(pos - at));
    return 7;
  }
  if (read_byte(page + 1) != byte || read_byte(page + 2) != 0) {
    printf("proc-self-mem: after write the page reads %#x %#x\n",
           read_byte(page + 1), read_byte(page + 2));
    return 8;
  }
  // The breakpoint case: an int3 byte forced into a read-only TEXT page.
  const unsigned char* text = (const unsigned char*)(uintptr_t)&never_called;
  n = pwrite(fd, &byte, 1, (off_t)(uintptr_t)text);
  if (n != 1) {
    int err = errno;
    printf("proc-self-mem: pwrite into text returned %zd: %s (%d)\n", n,
           n < 0 ? errno_name(err) : "short", n < 0 ? err : 0);
    return 10;
  }
  if (read_byte(text) != byte) {
    printf("proc-self-mem: after the text write the code reads %#x\n",
           read_byte(text));
    return 11;
  }
  int flags = fcntl(fd, F_GETFL);
  if (flags < 0 || (flags & O_ACCMODE) != O_RDWR) {
    printf("proc-self-mem: F_GETFL reports access mode %d, not O_RDWR\n",
           flags < 0 ? -1 : flags & O_ACCMODE);
    return 9;
  }

  // Scratch memory. src: a readable page, then an inaccessible one (a buffer
  // that faults part way). dst: two read-only pages, then an unmapped one
  // (memory that ends part way). No mapping is made between here and the
  // last use, so the unmapped page stays unmapped.
  unsigned char* src = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  unsigned char* dst = mmap(NULL, 3 * PAGE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (src == MAP_FAILED || dst == MAP_FAILED) {
    printf("proc-self-mem: scratch mmap failed\n");
    return 12;
  }
  memset(src, 0x5a, PAGE);
  if (mprotect(src + PAGE, PAGE, PROT_NONE) != 0 ||
      mprotect(dst, 2 * PAGE, PROT_READ) != 0 ||
      munmap(dst + 2 * PAGE, PAGE) != 0) {
    printf("proc-self-mem: scratch mprotect or munmap failed\n");
    return 12;
  }
  const off_t d = (off_t)(uintptr_t)dst;
  int err;

  // writev at the position: one mem_write per segment; the position moves.
  unsigned char two[2] = {0xa1, 0xa2};
  struct iovec iov[2] = {{&two[0], 1}, {&two[1], 1}};
  if (lseek(fd, d, SEEK_SET) != d) {
    return report(13, "lseek to the scratch page", -1, errno);
  }
  n = writev(fd, iov, 2);
  err = errno;
  pos = lseek(fd, 0, SEEK_CUR);
  if (n != 2 || pos != d + 2 || read_byte(dst) != 0xa1 ||
      read_byte(dst + 1) != 0xa2) {
    printf("proc-self-mem: writev returned %zd (%s), position %+lld, bytes "
           "%#x %#x\n",
           n, n < 0 ? errno_name(err) : "-", (long long)(pos - d),
           read_byte(dst), read_byte(dst + 1));
    return 13;
  }

  // pwritev at an offset: the position does not move.
  n = pwritev(fd, iov, 2, d + 2);
  err = errno;
  pos = lseek(fd, 0, SEEK_CUR);
  if (n != 2 || pos != d + 2 || read_byte(dst + 2) != 0xa1 ||
      read_byte(dst + 3) != 0xa2) {
    printf("proc-self-mem: pwritev returned %zd (%s), position %+lld, bytes "
           "%#x %#x\n",
           n, n < 0 ? errno_name(err) : "-", (long long)(pos - d),
           read_byte(dst + 2), read_byte(dst + 3));
    return 14;
  }

  // pwritev2 at -1 is writev at the position.
  unsigned char two_b[2] = {0xb1, 0xb2};
  struct iovec iov_b[2] = {{&two_b[0], 1}, {&two_b[1], 1}};
  n = raw_pwritev2(fd, iov_b, 2, -1, 0);
  err = errno;
  pos = lseek(fd, 0, SEEK_CUR);
  if (n != 2 || pos != d + 4 || read_byte(dst + 2) != 0xb1 ||
      read_byte(dst + 3) != 0xb2) {
    printf("proc-self-mem: pwritev2 at -1 returned %zd (%s), position "
           "%+lld, bytes %#x %#x\n",
           n, n < 0 ? errno_name(err) : "-", (long long)(pos - d),
           read_byte(dst + 2), read_byte(dst + 3));
    return 15;
  }

  // pwritev2 with RWF_NOWAIT: EOPNOTSUPP (do_loop_readv_writev), nothing
  // written; with nothing to write, zero before the flags are looked at.
  n = raw_pwritev2(fd, iov, 2, d + 4, RWF_NOWAIT);
  err = errno;
  if (n != -1 || err != EOPNOTSUPP || read_byte(dst + 4) != 0) {
    return report(16, "pwritev2 with RWF_NOWAIT", n, err);
  }
  n = raw_pwritev2(fd, iov, 0, d + 4, RWF_NOWAIT);
  err = errno;
  if (n != 0) {
    return report(16, "pwritev2 of no segments with RWF_NOWAIT", n, err);
  }

  // pwrite at a negative offset: EINVAL, though mem's offsets are unsigned.
  n = pwrite(fd, &byte, 1, -(off_t)PAGE);
  err = errno;
  if (n != -1 || err != EINVAL) {
    return report(17, "pwrite at a negative offset", n, err);
  }

  // write whose buffer faults after one page: mem_rw wrote that page and
  // returns EFAULT, and write keeps the position only for a result >= 0.
  if (lseek(fd, d, SEEK_SET) != d) {
    return report(18, "lseek to the scratch page", -1, errno);
  }
  n = write(fd, src, 2 * PAGE);
  err = errno;
  pos = lseek(fd, 0, SEEK_CUR);
  if (n != -1 || err != EFAULT || pos != d || read_byte(dst) != 0x5a ||
      read_byte(dst + PAGE - 1) != 0x5a || read_byte(dst + PAGE) != 0) {
    printf("proc-self-mem: a write faulting after a page returned %zd (%s), "
           "position %+lld, bytes %#x %#x %#x\n",
           n, n < 0 ? errno_name(err) : "-", (long long)(pos - d),
           read_byte(dst), read_byte(dst + PAGE - 1), read_byte(dst + PAGE));
    return 18;
  }

  // writev whose second buffer faults after one page: the first segment's
  // count, and the position past both the first byte and the partial page.
  struct iovec faulting[2] = {{(void*)&byte, 1}, {src, 2 * PAGE}};
  n = writev(fd, faulting, 2);
  err = errno;
  pos = lseek(fd, 0, SEEK_CUR);
  if (n != 1 || pos != d + 1 + PAGE || read_byte(dst) != byte ||
      read_byte(dst + PAGE) != 0x5a || read_byte(dst + PAGE + 1) != 0) {
    printf("proc-self-mem: a writev faulting in its second segment returned "
           "%zd (%s), position %+lld, bytes %#x %#x %#x\n",
           n, n < 0 ? errno_name(err) : "-", (long long)(pos - d),
           read_byte(dst), read_byte(dst + PAGE), read_byte(dst + PAGE + 1));
    return 19;
  }

  // A write reaching the end of mapped memory is short; one past it is EIO.
  unsigned char sixteen[16];
  memset(sixteen, 0x6b, sizeof(sixteen));
  n = pwrite(fd, sixteen, sizeof(sixteen), d + 2 * PAGE - 8);
  err = errno;
  if (n != 8 || read_byte(dst + 2 * PAGE - 1) != 0x6b) {
    return report(20, "pwrite reaching the end of mapped memory", n, err);
  }
  n = pwrite(fd, sixteen, sizeof(sixteen), d + 2 * PAGE);
  err = errno;
  if (n != -1 || err != EIO) {
    return report(21, "pwrite into unmapped memory", n, err);
  }

  // writev of no segments is 0; of more than IOV_MAX, EINVAL.
  n = writev(fd, iov, 0);
  err = errno;
  if (n != 0) {
    return report(22, "writev of no segments", n, err);
  }
  // The raw call: the count is refused before the array is read
  // (iovec_from_user), which the C library's declaration cannot express.
  n = syscall(SYS_writev, fd, iov, 1025);
  err = errno;
  if (n != -1 || err != EINVAL) {
    return report(22, "writev of 1025 segments", n, err);
  }

  // A page the process may write, then a read-only one. mem_rw writes both
  // with FOLL_FORCE. Each write below covers part of an 8-byte word, whose
  // other bytes must keep their value.
  unsigned char* wr = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (wr == MAP_FAILED) {
    printf("proc-self-mem: writable scratch mmap failed\n");
    return 27;
  }
  memset(wr, 0x33, 2 * PAGE);
  if (mprotect(wr + PAGE, PAGE, PROT_READ) != 0) {
    printf("proc-self-mem: writable scratch mprotect failed\n");
    return 27;
  }
  const off_t w = (off_t)(uintptr_t)wr;
  const unsigned char three[3] = {0xc1, 0xc2, 0xc3};
  // pwrite into bytes 3-5 of the writable page's first word.
  n = pwrite(fd, three, sizeof(three), w + 3);
  err = errno;
  if (n != 3 || read_byte(wr + 2) != 0x33 || read_byte(wr + 3) != 0xc1 ||
      read_byte(wr + 4) != 0xc2 || read_byte(wr + 5) != 0xc3 ||
      read_byte(wr + 6) != 0x33) {
    printf("proc-self-mem: pwrite into a writable page returned %zd (%s), "
           "bytes %#x %#x %#x %#x %#x\n",
           n, n < 0 ? errno_name(err) : "-", read_byte(wr + 2),
           read_byte(wr + 3), read_byte(wr + 4), read_byte(wr + 5),
           read_byte(wr + 6));
    return 28;
  }
  // write at the position into bytes 9-11 (the second word); the position
  // advances.
  if (lseek(fd, w + 9, SEEK_SET) != w + 9) {
    return report(29, "lseek into the writable page", -1, errno);
  }
  n = write(fd, three, sizeof(three));
  err = errno;
  pos = lseek(fd, 0, SEEK_CUR);
  if (n != 3 || pos != w + 12 || read_byte(wr + 8) != 0x33 ||
      read_byte(wr + 9) != 0xc1 || read_byte(wr + 11) != 0xc3 ||
      read_byte(wr + 12) != 0x33) {
    printf("proc-self-mem: write into a writable page returned %zd (%s), "
           "position %+lld, bytes %#x %#x %#x %#x\n",
           n, n < 0 ? errno_name(err) : "-", (long long)(pos - w),
           read_byte(wr + 8), read_byte(wr + 9), read_byte(wr + 11),
           read_byte(wr + 12));
    return 29;
  }
  // One pwrite across the boundary: the writable page's last 3 bytes and the
  // read-only page's first 5, all written; the bytes beside them in the same
  // words keep their value.
  const unsigned char eight[8] = {0xd1, 0xd2, 0xd3, 0xd4,
                                  0xd5, 0xd6, 0xd7, 0xd8};
  n = pwrite(fd, eight, sizeof(eight), w + PAGE - 3);
  err = errno;
  if (n != 8 || read_byte(wr + PAGE - 4) != 0x33 ||
      read_byte(wr + PAGE - 3) != 0xd1 || read_byte(wr + PAGE - 1) != 0xd3 ||
      read_byte(wr + PAGE) != 0xd4 || read_byte(wr + PAGE + 4) != 0xd8 ||
      read_byte(wr + PAGE + 5) != 0x33) {
    printf("proc-self-mem: pwrite across a writable and a read-only page "
           "returned %zd (%s), bytes %#x %#x %#x %#x %#x %#x\n",
           n, n < 0 ? errno_name(err) : "-", read_byte(wr + PAGE - 4),
           read_byte(wr + PAGE - 3), read_byte(wr + PAGE - 1),
           read_byte(wr + PAGE), read_byte(wr + PAGE + 4),
           read_byte(wr + PAGE + 5));
    return 30;
  }

  // An O_WRONLY descriptor: reads are EBADF (a positional one with a negative
  // offset EINVAL first), F_GETFL reports O_WRONLY, writes are served.
  int wfd = open("/proc/self/mem", O_WRONLY | O_CLOEXEC);
  if (wfd < 0) {
    return report(23, "open O_WRONLY", -1, errno);
  }
  unsigned char got;
  n = read(wfd, &got, 1);
  err = errno;
  if (n != -1 || err != EBADF) {
    return report(24, "read of an O_WRONLY descriptor", n, err);
  }
  n = pread(wfd, &got, 1, at);
  err = errno;
  if (n != -1 || err != EBADF) {
    return report(24, "pread of an O_WRONLY descriptor", n, err);
  }
  n = pread(wfd, &got, 1, -1);
  err = errno;
  if (n != -1 || err != EINVAL) {
    return report(24, "pread at -1 of an O_WRONLY descriptor", n, err);
  }
  struct iovec into = {&got, 1};
  n = readv(wfd, &into, 1);
  err = errno;
  if (n != -1 || err != EBADF) {
    return report(24, "readv of an O_WRONLY descriptor", n, err);
  }
  flags = fcntl(wfd, F_GETFL);
  if (flags < 0 || (flags & O_ACCMODE) != O_WRONLY) {
    printf("proc-self-mem: F_GETFL of the O_WRONLY descriptor reports access "
           "mode %d\n",
           flags < 0 ? -1 : flags & O_ACCMODE);
    return 25;
  }
  n = pwrite(wfd, &byte, 1, at + 3);
  err = errno;
  if (n != 1 || read_byte(page + 3) != byte) {
    return report(26, "pwrite through the O_WRONLY descriptor", n, err);
  }

  // Access mode 3 (O_RDWR | O_WRONLY): the open checks read and write
  // permission and gives a descriptor that can do neither (OPEN_FMODE sets
  // neither FMODE_READ nor FMODE_WRITE), so every read and write is EBADF
  // (vfs_read, vfs_write, vfs_readv, vfs_writev), a positional one with a
  // negative offset EINVAL first, and nothing is written.
  int nfd = open("/proc/self/mem", O_ACCMODE | O_CLOEXEC);
  if (nfd < 0) {
    return report(31, "open with access mode 3", -1, errno);
  }
  n = pwrite(nfd, &byte, 1, at + 4);
  err = errno;
  if (n != -1 || err != EBADF || read_byte(page + 4) != 0) {
    return report(32, "pwrite through an access-mode-3 descriptor", n, err);
  }
  n = write(nfd, &byte, 1);
  err = errno;
  if (n != -1 || err != EBADF) {
    return report(32, "write through an access-mode-3 descriptor", n, err);
  }
  n = writev(nfd, iov, 2);
  err = errno;
  if (n != -1 || err != EBADF) {
    return report(32, "writev through an access-mode-3 descriptor", n, err);
  }
  n = pwrite(nfd, &byte, 1, -1);
  err = errno;
  if (n != -1 || err != EINVAL) {
    return report(32, "pwrite at -1 through an access-mode-3 descriptor", n,
                  err);
  }
  n = pread(nfd, &got, 1, at);
  err = errno;
  if (n != -1 || err != EBADF) {
    return report(33, "pread of an access-mode-3 descriptor", n, err);
  }
  n = read(nfd, &got, 1);
  err = errno;
  if (n != -1 || err != EBADF) {
    return report(33, "read of an access-mode-3 descriptor", n, err);
  }
  n = readv(nfd, &into, 1);
  err = errno;
  if (n != -1 || err != EBADF) {
    return report(33, "readv of an access-mode-3 descriptor", n, err);
  }

  printf(
      "proc-self-mem: ok: open O_RDWR, pwrite and write through a read-only "
      "page, position advanced, a breakpoint byte into read-only text, "
      "F_GETFL O_RDWR, writev/pwritev/pwritev2, RWF_NOWAIT EOPNOTSUPP, "
      "negative pwrite EINVAL, EFAULT after progress keeps the position, "
      "writev counts earlier segments, short at the end of memory, EIO past "
      "it, iovec counts, a writable page and a write across it into a "
      "read-only one keeping each word's other bytes, O_WRONLY reads EBADF, "
      "access mode 3 reads and writes EBADF\n");
  return 0;
}
