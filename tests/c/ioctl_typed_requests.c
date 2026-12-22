/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/* Typed ioctl requests whose record or replay panicked in Reverie's decoder
 * (https://github.com/facebookexperimental/hermit/issues/546), one per mode:
 *
 *   ioctl_typed_requests MODE
 *
 * Every mode prints what Linux answered, so a run under Hermit is compared
 * with a native run of the same mode. A fixed-size output is written into a
 * buffer that ends at a page boundary, before a PROT_NONE page, and is
 * prefilled with a pattern: a decoder that copies fewer bytes than Linux does
 * leaves pattern bytes, and one that copies more faults, except that a copy of
 * 8 bytes or fewer in all may not: Hermit's ptrace path can move such a copy
 * with PTRACE_PEEKDATA or PTRACE_POKEDATA, which reach a PROT_NONE page. So an
 * int row catches an under-copy, but not an over-copy to 8 bytes. A mode
 * whose call fails natively, where the row needs Linux's success, prints
 * UNAVAILABLE and exits 77, so the test reports no result instead of a pass. */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pty.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <termios.h>
#include <unistd.h>

#define UNAVAILABLE_EXIT 77
#define PATTERN 0xa5

/* TCGETA's argument: the kernel's struct termio, as its UAPI defines it
 * (include/uapi/asm-generic/termios.h): four unsigned shorts, c_line, and
 * c_cc[NCC] with NCC 8, 18 bytes. glibc 2.42 removed <termio.h> and its
 * struct termio, and <asm/termios.h> cannot be included beside <termios.h>
 * and <sys/ioctl.h> (both sides define struct winsize and struct termios),
 * so the layout is written here, under a name no C library defines. */
struct kernel_termio {
    unsigned short c_iflag;
    unsigned short c_oflag;
    unsigned short c_cflag;
    unsigned short c_lflag;
    unsigned char c_line;
    unsigned char c_cc[8];
};
_Static_assert(sizeof(struct kernel_termio) == 18,
               "TCGETA copies the kernel's 18-byte struct termio");

#ifndef TIOCGPTPEER
#define TIOCGPTPEER 0x5441
#endif

/* SIOCATMARK's number: <linux/sockios.h> names it, <sys/ioctl.h> may not. */
#ifndef SIOCATMARK
#define SIOCATMARK 0x8905
#endif

/* SIZE bytes ending at a page boundary, before a PROT_NONE page (mapped, so
 * an 8-byte PTRACE_PEEKDATA of a correct read near the end still works), and
 * prefilled with PATTERN. */
static unsigned char *guarded(size_t size) {
    long page = sysconf(_SC_PAGESIZE);
    unsigned char *base = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (base == MAP_FAILED || mprotect(base + page, (size_t)page, PROT_NONE) != 0) {
        perror("guard page");
        exit(2);
    }
    unsigned char *buffer = base + page - size;
    memset(buffer, PATTERN, size);
    return buffer;
}

/* Prints the result of a call that writes SIZE bytes into BUFFER, or exits
 * UNAVAILABLE when Linux refused it, as the row then has no success path. */
static void print_output(const char *name, int rc, const unsigned char *buffer, size_t size) {
    if (rc != 0) {
        printf("UNAVAILABLE %s errno=%d\n", name, errno);
        exit(UNAVAILABLE_EXIT);
    }
    printf("%s rc=0 bytes=", name);
    for (size_t i = 0; i < size; i++) {
        printf("%02x", buffer[i]);
    }
    printf("\n");
}

static void print_result(const char *name, long rc) {
    if (rc < 0) {
        printf("%s rc=-1 errno=%s\n", name, strerrorname_np(errno));
    } else {
        printf("%s rc=%ld\n", name, rc);
    }
}

/* A pseudoterminal's slave, opened by path: posix_openpt, grantpt, unlockpt,
 * then open(ptsname), with no TIOCGPTPEER. */
static int pty_slave(void) {
    int master = posix_openpt(O_RDWR | O_NOCTTY);
    if (master < 0 || grantpt(master) != 0 || unlockpt(master) != 0) {
        printf("UNAVAILABLE pty errno=%d\n", errno);
        exit(UNAVAILABLE_EXIT);
    }
    const char *name = ptsname(master);
    int slave = name == NULL ? -1 : open(name, O_RDWR | O_NOCTTY);
    if (slave < 0) {
        printf("UNAVAILABLE pty slave errno=%d\n", errno);
        exit(UNAVAILABLE_EXIT);
    }
    return slave;
}

static void stream_pair(int pair[2]) {
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair) != 0) {
        perror("socketpair");
        exit(2);
    }
}

static void a_pipe(int pipe_fds[2]) {
    if (pipe(pipe_fds) != 0) {
        perror("pipe");
        exit(2);
    }
}

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: %s MODE\n", argv[0]);
        return 2;
    }
    const char *mode = argv[1];
    int fds[2];
    if (strcmp(mode, "fioasync") == 0) {
        /* FIOASYNC(0) on a pipe; Linux answers 0 and changes nothing. */
        a_pipe(fds);
        int off = 0;
        print_result("FIOASYNC", ioctl(fds[0], FIOASYNC, &off));
    } else if (strcmp(mode, "fioasync-alias") == 0) {
        /* The same through the high-word alias, which Linux's unsigned
         * int command reads as FIOASYNC. */
        a_pipe(fds);
        int off = 0;
        print_result("FIOASYNC alias",
                     syscall(SYS_ioctl, fds[0], 0xffffffff00005452UL, &off));
    } else if (strcmp(mode, "fionread") == 0) {
        /* FIONREAD, a request the decoder always armed. */
        a_pipe(fds);
        if (write(fds[1], "hello", 5) != 5) {
            perror("write");
            return 2;
        }
        int count = -1;
        int rc = ioctl(fds[0], FIONREAD, &count);
        printf("FIONREAD rc=%d count=%d\n", rc, count);
    } else if (strcmp(mode, "fionread-stdout") == 0) {
        /* FIONREAD on standard output, reported on standard error, whose
         * count depends on the reader; standard output is the payload. */
        static const char payload[] = "0123456789abcde\n";
        for (int i = 0; i < 50; i++) {
            if (write(1, payload, 16) != 16) {
                return 2;
            }
            int count = -1;
            int rc = ioctl(1, FIONREAD, &count);
            fprintf(stderr, "FIONREAD stdout rc=%d count=%d\n", rc, count);
        }
    } else if (strcmp(mode, "fiogetown") == 0) {
        /* FIOGETOWN and SIOCGPGRP after F_SETOWN to this process. */
        stream_pair(fds);
        if (fcntl(fds[0], F_SETOWN, getpid()) != 0) {
            perror("F_SETOWN");
            return 2;
        }
        int *owner = (int *)guarded(sizeof(int));
        int rc = ioctl(fds[0], FIOGETOWN, owner);
        if (rc != 0) {
            printf("UNAVAILABLE FIOGETOWN errno=%d\n", errno);
            return UNAVAILABLE_EXIT;
        }
        printf("FIOGETOWN rc=0 owner_is_self=%d\n", *owner == getpid());
        int *group = (int *)guarded(sizeof(int));
        rc = ioctl(fds[0], SIOCGPGRP, group);
        if (rc != 0) {
            printf("UNAVAILABLE SIOCGPGRP errno=%d\n", errno);
            return UNAVAILABLE_EXIT;
        }
        printf("SIOCGPGRP rc=0 owner_is_self=%d\n", *group == getpid());
    } else if (strcmp(mode, "tcgeta-pty") == 0) {
        /* TCGETA copies a struct termio, 18 bytes, not a termios. */
        int slave = pty_slave();
        unsigned char *termio = guarded(sizeof(struct kernel_termio));
        print_output("TCGETA", ioctl(slave, TCGETA, termio), termio, sizeof(struct kernel_termio));
    } else if (strcmp(mode, "tcgeta-pipe") == 0) {
        /* TCGETA on a pipe; Linux answers ENOTTY. */
        a_pipe(fds);
        struct kernel_termio termio;
        print_result("TCGETA pipe", ioctl(fds[0], TCGETA, &termio));
    } else if (strcmp(mode, "tioclinux") == 0) {
        /* TIOCLINUX on a pipe (ENOTTY), then on descriptor -1 (EBADF). */
        a_pipe(fds);
        char subcommand = 6; /* TIOCL_GETSHIFTSTATE */
        print_result("TIOCLINUX pipe", ioctl(fds[0], TIOCLINUX, &subcommand));
        subcommand = 6;
        print_result("TIOCLINUX -1", ioctl(-1, TIOCLINUX, &subcommand));
    } else if (strcmp(mode, "tioclinux-alias") == 0) {
        /* The same through a command with high bits set, which Linux reads as
         * TIOCLINUX: its command is an unsigned int. Prints what the canonical
         * mode prints. */
        a_pipe(fds);
        char subcommand = 6; /* TIOCL_GETSHIFTSTATE */
        print_result("TIOCLINUX pipe",
                     syscall(SYS_ioctl, fds[0], 0x10000541cUL, &subcommand));
        subcommand = 6;
        print_result("TIOCLINUX -1", syscall(SYS_ioctl, -1, 0x10000541cUL, &subcommand));
    } else if (strcmp(mode, "tiocoutq") == 0) {
        /* An int. */
        int slave = pty_slave();
        unsigned char *count = guarded(sizeof(int));
        print_output("TIOCOUTQ", ioctl(slave, TIOCOUTQ, count), count, sizeof(int));
    } else if (strcmp(mode, "tiocgsoftcar") == 0) {
        /* An int. */
        int slave = pty_slave();
        unsigned char *flag = guarded(sizeof(int));
        print_output("TIOCGSOFTCAR", ioctl(slave, TIOCGSOFTCAR, flag), flag, sizeof(int));
    } else if (strcmp(mode, "tiocgetd") == 0) {
        /* An int. */
        int slave = pty_slave();
        unsigned char *discipline = guarded(sizeof(int));
        print_output("TIOCGETD", ioctl(slave, TIOCGETD, discipline), discipline,
                     sizeof(int));
    } else if (strcmp(mode, "tiocglcktrmios") == 0) {
        /* The kernel's struct termios, 36 bytes. */
        int slave = pty_slave();
        unsigned char *locked = guarded(36);
        print_output("TIOCGLCKTRMIOS", ioctl(slave, TIOCGLCKTRMIOS, locked), locked, 36);
    } else if (strcmp(mode, "siocatmark") == 0) {
        /* Needs CONFIG_AF_UNIX_OOB, and a stream socket. */
        stream_pair(fds);
        unsigned char *mark = guarded(sizeof(int));
        print_output("SIOCATMARK", ioctl(fds[0], SIOCATMARK, mark), mark, sizeof(int));
    } else if (strcmp(mode, "siocgpgrp") == 0) {
        /* SIOCGPGRP of a socket with no owner set. */
        stream_pair(fds);
        unsigned char *group = guarded(sizeof(int));
        print_output("SIOCGPGRP", ioctl(fds[0], SIOCGPGRP, group), group, sizeof(int));
    } else if (strcmp(mode, "tiocgptpeer") == 0) {
        /* TIOCGPTPEER on a pty master, then the lowest free slot. */
        int master = posix_openpt(O_RDWR | O_NOCTTY);
        if (master < 0 || grantpt(master) != 0 || unlockpt(master) != 0) {
            printf("UNAVAILABLE ptmx errno=%d\n", errno);
            return UNAVAILABLE_EXIT;
        }
        print_result("TIOCGPTPEER", ioctl(master, TIOCGPTPEER, O_RDWR | O_NOCTTY));
        int null = open("/dev/null", O_RDONLY);
        printf("next descriptor=%d\n", null);
    } else if (strcmp(mode, "tiocgptpeer-alias") == 0) {
        /* The same through a command with high bits set, which Linux reads as
         * TIOCGPTPEER. Prints what the canonical mode prints. */
        int master = posix_openpt(O_RDWR | O_NOCTTY);
        if (master < 0 || grantpt(master) != 0 || unlockpt(master) != 0) {
            printf("UNAVAILABLE ptmx errno=%d\n", errno);
            return UNAVAILABLE_EXIT;
        }
        print_result("TIOCGPTPEER",
                     syscall(SYS_ioctl, master, 0x100005441UL, (long)(O_RDWR | O_NOCTTY)));
        int null = open("/dev/null", O_RDONLY);
        printf("next descriptor=%d\n", null);
    } else if (strcmp(mode, "openpty") == 0) {
        /* openpty(), which tries TIOCGPTPEER first, then moves a line
         * through the pair, read in exactly its length. A host with no
         * usable pty has no success path here: UNAVAILABLE, as above. */
        int master;
        int slave;
        if (openpty(&master, &slave, NULL, NULL, NULL) != 0) {
            printf("UNAVAILABLE openpty errno=%s\n", strerrorname_np(errno));
            return UNAVAILABLE_EXIT;
        }
        printf("openpty rc=0\n");
        print_result("write master", write(master, "ab\n", 3));
        char line[3] = {0};
        long got = read(slave, line, sizeof line);
        if (got == 3) {
            printf("read slave rc=3 data=%.2s\n", line);
        } else {
            print_result("read slave", got);
        }
        close(slave);
        close(master);
    } else {
        fprintf(stderr, "unknown mode %s\n", mode);
        return 2;
    }
    return 0;
}
