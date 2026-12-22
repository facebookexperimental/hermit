/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// A task's start time, field 22 of /proc/<pid>/stat (clock ticks since boot,
// which tools pair with the pid to tell a process from a later one that reuses
// its number), agrees with the other views of boot-relative time a guest has:
// /proc/uptime, /proc/stat's btime and CLOCK_REALTIME. Each check prints only
// whether it held, so the output is the same natively and under Hermit:
//
// - the process's start time is above 0, and reads the same before and after
//   a sleep;
// - the start time of the process, of a forked child and of a thread is no
//   later than /proc/uptime read after it, in ticks (/proc/uptime prints
//   centiseconds, and a tick is a centisecond);
// - btime * HZ + the child's start time is the child's creation in
//   CLOCK_REALTIME ticks: the parent reads CLOCK_REALTIME just before fork(2)
//   (t0) and just after it returns (t1), and the child was created between
//   them, so the sum lies in [floor(t0), floor(t1)] ticks. Linux's btime is
//   the whole seconds of the boot instant (show_stat prints getboottime64's
//   tv_sec), which itself has a fraction of a second, so natively the sum can
//   be up to HZ ticks low: the check allows [floor(t0) - HZ, floor(t1)].
//   Under Hermit the virtual boot instant is a whole second (the epoch less
//   --sysinfo-uptime-offset), and `values` mode also checks the window to the
//   tick, [floor(t0), floor(t1)], with no allowance;
// - the child's start time is no earlier than its parent's, and the thread's
//   no earlier than its process's; the parent reads the same start time in
//   the child's /proc/<pid>/stat as the child read in its own;
// - the parent's /proc/self/stat, opened before the fork and read first by
//   the child, shows the parent's start time: Linux resolves `self` when the
//   file is opened;
// - /proc/uptime advances by at least the ticks of a 250 ms sleep;
// - the process's stat opened through a symbolic link and through a `..`
//   spelling, which the kernel opens rather than Detcore, shows the same start
//   time as /proc/self/stat.
//
// `proc_stat_starttime values` also prints what each check read, which
// differs from run to run natively and is the same in every run under Hermit.
//
// `proc_stat_starttime nested [values]` checks the start time of tasks in a
// nested PID namespace instead: a clone(CLONE_NEWPID) child, pid 1 in its own
// namespace, reads its /proc/self/stat and, from a thread, the thread's
// /proc/thread-self/stat, and its parent reads the child's /proc/<pid>/stat
// and the thread's /proc/<pid>/task/<tid>/stat by the numbers its own
// namespace gives them. Both reads of each task must show the same start
// time, above 0, ordered by creation, and the init's child (pid 3 there) must
// start between the init's /proc/uptime reads around its fork. A stat file
// opened by one task and read first by another shows the opener: the init's
// /proc/self/stat read first by its child (its start, and the pid and parent,
// fields 1 and 4, that the init's own read shows), and the thread's
// /proc/thread-self/stat read first by the init. So does a stat opened below
// a directory another task opened, whose task Linux fixed at that directory's
// open: below the init's /proc/self and /proc/<its number in its parent's
// namespace> by the child, and below the thread's /proc/thread-self by the
// init. And a stat file shows its task's parent as it is when the file is
// read: a process the init adopted after it opened its /proc/self/stat and
// /proc/thread-self/stat shows the init as its parent in each, to its own
// first read and to its child's.
// Natively it needs `unshare --user --map-root-user`.
//
// `proc_stat_starttime swap replaced|once SPIN` opens "task/../stat" below a
// /proc/self directory descriptor over which another directory is moved
// (dup2), and prints what the open returned. The kernel resolves the `..`,
// so the open is the kernel's, not one Detcore renders. In `replaced` the
// directory is moved before the open; in `once`, by a second thread that
// busy-waits about SPIN iterations after the open starts (under Hermit, the
// procfs_spelling_resolved race probe holds the open after Detcore read its
// spelling and before the kernel's open, so that the move lands in between).
// Two directories, in turn, each target's lines flushed before the next:
// - a forked child's /proc/<pid>, the child named "swapchild": `child=yes`
//   where the stat read shows that name (field 2), then whether its pid,
//   parent and start time (fields 1, 4 and 22) are the child's, as
//   /proc/<pid>/stat read directly shows them;
// - an ordinary one holding a "task" directory and a regular file "stat"
//   ("not a stat\n"): `opened=ordinary` where the open returned that file
//   (`procfs` otherwise, by fstatfs), then its first read as
//   `bytes=[...]`, each newline as the two characters \n, or the errno's
//   name.
// The child comes first so that a run a refusal ends at the ordinary file
// still prints what the child's stat showed.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/magic.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/vfs.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define FAILED (-1LL)

// The regular file `swap` mode's ordinary directory holds as "stat".
#define SWAP_ORDINARY "not a stat\n"

static int print_values;
static int checks;
static int failures;
static long long hz;

static void check(const char *name, int held) {
    checks++;
    if (!held) {
        failures++;
    }
    printf("%s: %s\n", name, held ? "yes" : "NO");
}

// In `values` mode, print one value a check read.
static void value(const char *name, long long reading) {
    if (print_values) {
        printf("value %s %lld\n", name, reading);
    }
}

static int read_file(const char *path, char *buffer, size_t size) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        return -1;
    }
    ssize_t length = read(fd, buffer, size - 1);
    close(fd);
    if (length <= 0) {
        return -1;
    }
    buffer[length] = '\0';
    return 0;
}

// Field 22 of the stat file at `path`, or FAILED.
static long long starttime_of_line(char *line);

static long long starttime(const char *path) {
    char line[4096];
    if (read_file(path, line, sizeof(line)) != 0) {
        return FAILED;
    }
    return starttime_of_line(line);
}

// Field 22 of the stat file open as `fd`, by its first read, or FAILED.
static long long starttime_of_open_file(int fd) {
    char line[4096];
    ssize_t length = read(fd, line, sizeof(line) - 1);
    if (length <= 0) {
        return FAILED;
    }
    line[length] = '\0';
    return starttime_of_line(line);
}

// Field 22 of the stat line `line`, or FAILED.
static long long starttime_of_line(char *line) {
    // The name ends field 2; field 22 follows 20 more separators.
    char *field = strrchr(line, ')');
    for (int skipped = 0; skipped < 20 && field != NULL; skipped++) {
        field = strchr(field + 1, ' ');
    }
    long long start = FAILED;
    if (field == NULL || sscanf(field, " %lld", &start) != 1) {
        return FAILED;
    }
    return start;
}

// What one read of a stat file showed of its task: its pid (field 1), its
// parent (field 4) and its start time (field 22), each FAILED where the read
// or the line failed.
struct stat_reading {
    long long pid;
    long long ppid;
    long long start;
};

static struct stat_reading stat_reading_of_line(char *line) {
    struct stat_reading reading = {FAILED, FAILED, FAILED};
    long long number = FAILED;
    if (sscanf(line, "%lld", &number) == 1) {
        reading.pid = number;
    }
    // The name ends field 2; the state (field 3) and the parent follow.
    char *name_end = strrchr(line, ')');
    char state = 0;
    if (name_end != NULL && sscanf(name_end + 1, " %c %lld", &state, &number) == 2) {
        reading.ppid = number;
    }
    reading.start = starttime_of_line(line);
    return reading;
}

// The first read of the stat file open as `fd`.
static struct stat_reading stat_reading_of_open_file(int fd) {
    struct stat_reading failed = {FAILED, FAILED, FAILED};
    char line[4096];
    ssize_t length = fd >= 0 ? read(fd, line, sizeof(line) - 1) : -1;
    if (length <= 0) {
        return failed;
    }
    line[length] = '\0';
    return stat_reading_of_line(line);
}

// A read of the stat file `name` opened relative to the directory open as
// `dirfd` (or the working directory, `AT_FDCWD`).
static struct stat_reading stat_reading_at(int dirfd, const char *name) {
    struct stat_reading failed = {FAILED, FAILED, FAILED};
    int fd = dirfd >= 0 || dirfd == AT_FDCWD ? openat(dirfd, name, O_RDONLY | O_CLOEXEC) : -1;
    if (fd < 0) {
        return failed;
    }
    struct stat_reading reading = stat_reading_of_open_file(fd);
    close(fd);
    return reading;
}

// A read of the stat file at `path`.
static struct stat_reading stat_reading_of(const char *path) {
    return stat_reading_at(AT_FDCWD, path);
}

// /proc/uptime's first field in ticks (seconds and two digits of
// centiseconds), or FAILED.
static long long uptime_ticks(void) {
    char line[256];
    long long seconds = 0;
    long long centiseconds = 0;
    if (read_file("/proc/uptime", line, sizeof(line)) != 0 ||
        sscanf(line, "%lld.%2lld", &seconds, &centiseconds) != 2) {
        return FAILED;
    }
    return seconds * 100 + centiseconds;
}

// /proc/stat's btime, or FAILED.
static long long btime(void) {
    char text[1 << 16];
    if (read_file("/proc/stat", text, sizeof(text)) != 0) {
        return FAILED;
    }
    char *line = strstr(text, "\nbtime ");
    long long seconds = FAILED;
    if (line == NULL || sscanf(line, "\nbtime %lld", &seconds) != 1) {
        return FAILED;
    }
    return seconds;
}

// CLOCK_REALTIME now, in whole ticks.
static long long realtime_ticks(void) {
    struct timespec now;
    if (syscall(SYS_clock_gettime, CLOCK_REALTIME, &now) != 0) {
        return FAILED;
    }
    return (long long)now.tv_sec * hz + now.tv_nsec / (1000000000LL / hz);
}

struct thread_reading {
    long long start;
    long long uptime;
};

static void *thread_main(void *arg) {
    struct thread_reading *reading = arg;
    char path[64];
    snprintf(path, sizeof(path), "/proc/self/task/%ld/stat", (long)syscall(SYS_gettid));
    reading->start = starttime(path);
    reading->uptime = uptime_ticks();
    return NULL;
}

// What the nested namespace's tasks read of themselves, and the numbers
// their namespace gives them. Every field starts FAILED (-1, all bits set).
struct nested_report {
    // The init's and the thread's reads of their own /proc/self/stat and
    // /proc/thread-self/stat.
    struct stat_reading init_own;
    long long init_pid;
    struct stat_reading thread_own;
    long long thread_tid;
    long long grandchild_start;
    long long grandchild_pid;
    // The init's /proc/uptime just before it forks the child and just after
    // fork(2) returns: the child was created between them.
    long long fork_uptime_before;
    long long fork_uptime_after;
    // The first read, by the child, of the init's /proc/self/stat, which the
    // init opened before it forked and never read: Linux resolved `self` at
    // the open, so it shows the init's line, start, pid and parent alike.
    struct stat_reading inherited_self;
    // The first read, by the init, of the thread's /proc/thread-self/stat,
    // which the thread opened and never read: the thread's start.
    long long thread_self_read_by_init;
    // `stat` opened relative to a directory another task opened, whose task
    // Linux fixed at that directory's open: by the child below the init's
    // /proc/self and below the init's /proc/<pid> (the container's number),
    // and by the init below the thread's /proc/thread-self.
    struct stat_reading below_self_directory;
    struct stat_reading below_pid_directory;
    struct stat_reading below_thread_self_directory;
    // A process C whose parent B exits after C opened its /proc/self/stat
    // and its /proc/thread-self/stat twice each, unread, so that the init
    // adopts it: C's first read of one of each, then its own child D's first
    // read of the others, which D inherited, and C's fresh read of its
    // /proc/self/stat after all four.
    struct stat_reading reparented_read_by_itself;
    struct stat_reading reparented_read_by_its_child;
    struct stat_reading reparented_thread_read_by_itself;
    struct stat_reading reparented_thread_read_by_its_child;
    struct stat_reading reparented_fresh;
};

// What C and D, of the reparenting above, read and send the init.
struct reparented_report {
    struct stat_reading by_itself;
    struct stat_reading by_its_child;
    struct stat_reading thread_by_itself;
    struct stat_reading thread_by_its_child;
    struct stat_reading fresh;
};

// What D reads first: C's /proc/self/stat and /proc/thread-self/stat.
struct reparented_child_report {
    struct stat_reading process;
    struct stat_reading thread;
};

static int nested_report_pipe[2];
static int nested_go_pipe[2];
static int nested_ready_pipe[2];
// The init's number in its parent's namespace, which its parent sends it.
static int nested_pid_pipe[2];
// The thread's /proc/thread-self/stat and /proc/thread-self directory, opened
// by the thread and unread.
static int nested_thread_self_fd = -1;
static int nested_thread_self_directory = -1;

// A quarter second, more than 25 clock ticks, natively and in virtual time.
static void quarter_second(void) {
    struct timespec pause = {0, 250000000};
    nanosleep(&pause, NULL);
}

// The nested init's thread: reads its own /proc/thread-self/stat, opens it
// again and opens its /proc/thread-self directory, both for the init to use
// first, tells the init, and stays alive until the init's parent has read its
// stat.
static void *nested_thread_main(void *arg) {
    struct nested_report *report = arg;
    report->thread_tid = (long long)syscall(SYS_gettid);
    report->thread_own = stat_reading_of("/proc/thread-self/stat");
    nested_thread_self_fd = open("/proc/thread-self/stat", O_RDONLY);
    nested_thread_self_directory = open("/proc/thread-self", O_RDONLY | O_DIRECTORY);
    if (write(nested_ready_pipe[1], "r", 1) != 1) {
        return NULL;
    }
    char byte;
    if (read(nested_go_pipe[0], &byte, 1) != 1) {
        return NULL;
    }
    return NULL;
}

// The init's reparenting: it forks B, which forks C, which opens its
// /proc/self/stat and its /proc/thread-self/stat twice each, unread, forks
// D, which inherits all four, and sends the init its pid; the init then lets
// B exit and reaps it, so that it adopts C, as a namespace's init adopts an
// orphan, and lets C go. C reads one of each first, D then reads the others
// first, and C reads its stat afresh and reports all five. Linux shows a
// task's parent as it is when the file is read, so all five name the init as
// C's parent.
static struct reparented_report nested_reparent(void) {
    struct reparented_report report;
    memset(&report, 0xff, sizeof(report));
    int ready[2], b_exit[2], c_go[2], d_go[2], d_report[2], done[2];
    if (pipe(ready) != 0 || pipe(b_exit) != 0 || pipe(c_go) != 0 || pipe(d_go) != 0 ||
        pipe(d_report) != 0 || pipe(done) != 0) {
        return report;
    }
    char byte;
    pid_t b = fork();
    if (b == 0) {
        pid_t c = fork();
        if (c == 0) {
            int by_itself = open("/proc/self/stat", O_RDONLY);
            int by_its_child = open("/proc/self/stat", O_RDONLY);
            int thread_by_itself = open("/proc/thread-self/stat", O_RDONLY);
            int thread_by_its_child = open("/proc/thread-self/stat", O_RDONLY);
            pid_t d = fork();
            if (d == 0) {
                struct reparented_child_report reading;
                memset(&reading, 0xff, sizeof(reading));
                if (read(d_go[0], &byte, 1) == 1) {
                    reading.process = stat_reading_of_open_file(by_its_child);
                    reading.thread = stat_reading_of_open_file(thread_by_its_child);
                }
                ssize_t written = write(d_report[1], &reading, sizeof(reading));
                _exit(written == (ssize_t)sizeof(reading) ? 0 : 1);
            }
            long long own_pid = getpid();
            if (write(ready[1], &own_pid, sizeof(own_pid)) != (ssize_t)sizeof(own_pid) ||
                read(c_go[0], &byte, 1) != 1) {
                _exit(1);
            }
            struct reparented_report reading;
            memset(&reading, 0xff, sizeof(reading));
            reading.by_itself = stat_reading_of_open_file(by_itself);
            reading.thread_by_itself = stat_reading_of_open_file(thread_by_itself);
            struct reparented_child_report child_reading;
            if (d > 0 && write(d_go[1], "g", 1) == 1 &&
                read(d_report[0], &child_reading, sizeof(child_reading)) ==
                    (ssize_t)sizeof(child_reading)) {
                reading.by_its_child = child_reading.process;
                reading.thread_by_its_child = child_reading.thread;
            }
            if (d > 0) {
                waitpid(d, NULL, 0);
            }
            reading.fresh = stat_reading_of("/proc/self/stat");
            ssize_t written = write(done[1], &reading, sizeof(reading));
            _exit(written == (ssize_t)sizeof(reading) ? 0 : 1);
        }
        // B leaves C to the init when the init says so.
        if (read(b_exit[0], &byte, 1) != 1) {
            _exit(1);
        }
        _exit(c > 0 ? 0 : 1);
    }
    long long c_pid = FAILED;
    if (b < 0 || read(ready[0], &c_pid, sizeof(c_pid)) != (ssize_t)sizeof(c_pid)) {
        return report;
    }
    // B's exit hands C to the init before B can be reaped.
    if (write(b_exit[1], "x", 1) != 1 || waitpid(b, NULL, 0) != b ||
        write(c_go[1], "g", 1) != 1 ||
        read(done[0], &report, sizeof(report)) != (ssize_t)sizeof(report)) {
        memset(&report, 0xff, sizeof(report));
    }
    if (c_pid > 0) {
        waitpid((pid_t)c_pid, NULL, 0);
    }
    return report;
}

// What the init's child reads: the init's unread /proc/self/stat first, then
// stat below the init's /proc/self and /proc/<pid> directories, then its own.
struct grandchild_report {
    struct stat_reading inherited_self;
    struct stat_reading below_self_directory;
    struct stat_reading below_pid_directory;
    long long start;
    long long pid;
};

// The nested namespace's init: learns its number in its parent's namespace,
// reads its own /proc/self/stat, then opens it again, its /proc/self directory
// and its /proc/<that number> directory, all unread; a quarter second later
// starts the thread (pid 2 of the namespace) and uses first the
// /proc/thread-self/stat and the /proc/thread-self directory the thread
// opened; a quarter second after that forks a child, pid 3 of the namespace,
// a number another task of the container may hold, between two reads of
// /proc/uptime, which uses first what the init opened and then reads its own
// stat; then reports.
static int nested_init_main(void) {
    struct nested_report report;
    memset(&report, 0xff, sizeof(report));
    report.init_pid = getpid();
    long long number_outside = FAILED;
    if (read(nested_pid_pipe[0], &number_outside, sizeof(number_outside)) !=
        (ssize_t)sizeof(number_outside)) {
        number_outside = FAILED;
    }
    report.init_own = stat_reading_of("/proc/self/stat");
    int self_stat_fd = open("/proc/self/stat", O_RDONLY);
    int self_directory = open("/proc/self", O_RDONLY | O_DIRECTORY);
    char pid_path[64];
    snprintf(pid_path, sizeof(pid_path), "/proc/%lld", number_outside);
    int pid_directory = number_outside > 0 ? open(pid_path, O_RDONLY | O_DIRECTORY) : -1;
    quarter_second();
    pthread_t handle;
    if (pthread_create(&handle, NULL, nested_thread_main, &report) != 0) {
        return 2;
    }
    char byte;
    if (read(nested_ready_pipe[0], &byte, 1) != 1) {
        return 3;
    }
    report.thread_self_read_by_init =
        nested_thread_self_fd >= 0 ? starttime_of_open_file(nested_thread_self_fd) : FAILED;
    report.below_thread_self_directory = stat_reading_at(nested_thread_self_directory, "stat");
    quarter_second();
    int grandchild_pipe[2];
    if (pipe(grandchild_pipe) != 0) {
        return 4;
    }
    report.fork_uptime_before = uptime_ticks();
    pid_t grandchild = fork();
    if (grandchild > 0) {
        report.fork_uptime_after = uptime_ticks();
    }
    if (grandchild == 0) {
        struct grandchild_report reading;
        reading.inherited_self = stat_reading_of_open_file(self_stat_fd);
        reading.below_self_directory = stat_reading_at(self_directory, "stat");
        reading.below_pid_directory = stat_reading_at(pid_directory, "stat");
        reading.start = starttime("/proc/self/stat");
        reading.pid = getpid();
        ssize_t written = write(grandchild_pipe[1], &reading, sizeof(reading));
        _exit(written == (ssize_t)sizeof(reading) ? 0 : 1);
    }
    struct grandchild_report reading;
    memset(&reading, 0xff, sizeof(reading));
    if (grandchild < 0 ||
        read(grandchild_pipe[0], &reading, sizeof(reading)) != (ssize_t)sizeof(reading)) {
        memset(&reading, 0xff, sizeof(reading));
    }
    if (grandchild > 0) {
        waitpid(grandchild, NULL, 0);
    }
    report.inherited_self = reading.inherited_self;
    report.below_self_directory = reading.below_self_directory;
    report.below_pid_directory = reading.below_pid_directory;
    report.grandchild_start = reading.start;
    report.grandchild_pid = reading.pid;
    struct reparented_report reparented = nested_reparent();
    report.reparented_read_by_itself = reparented.by_itself;
    report.reparented_read_by_its_child = reparented.by_its_child;
    report.reparented_thread_read_by_itself = reparented.thread_by_itself;
    report.reparented_thread_read_by_its_child = reparented.thread_by_its_child;
    report.reparented_fresh = reparented.fresh;
    if (write(nested_report_pipe[1], &report, sizeof(report)) != (ssize_t)sizeof(report)) {
        return 5;
    }
    pthread_join(handle, NULL);
    return 0;
}

// The one task of `/proc/<process>/task` other than the process's leader,
// or -1.
static long long other_task(pid_t process) {
    char path[64];
    snprintf(path, sizeof(path), "/proc/%d/task", (int)process);
    DIR *directory = opendir(path);
    if (directory == NULL) {
        return FAILED;
    }
    long long found = FAILED;
    struct dirent *entry;
    while ((entry = readdir(directory)) != NULL) {
        long long tid = strtoll(entry->d_name, NULL, 10);
        if (tid > 0 && tid != process) {
            found = tid;
        }
    }
    closedir(directory);
    return found;
}

// `nested` mode: the start times of a nested PID namespace's init, its thread
// and its child, read by each task itself, and the init's and the thread's by
// the init's parent. Each task starts a quarter second after the one before,
// so a start read for the wrong task shows.
static int nested_main(void) {
    long long own = starttime("/proc/self/stat");
    if (pipe(nested_report_pipe) != 0 || pipe(nested_go_pipe) != 0 ||
        pipe(nested_ready_pipe) != 0 || pipe(nested_pid_pipe) != 0) {
        perror("pipe");
        return 1;
    }
    quarter_second();
    fflush(stdout);
    long child = syscall(SYS_clone, (long)(CLONE_NEWPID | SIGCHLD), 0L, 0L, 0L, 0L);
    if (child < 0) {
        printf("clone(CLONE_NEWPID) failed: %s\n", strerror(errno));
        return 1;
    }
    if (child == 0) {
        _exit(nested_init_main());
    }
    // The init's number here, which the procfs this process and the init
    // both reach numbers it by.
    long long number_outside = child;
    if (write(nested_pid_pipe[1], &number_outside, sizeof(number_outside)) !=
        (ssize_t)sizeof(number_outside)) {
        perror("write");
    }
    struct nested_report report;
    memset(&report, 0xff, sizeof(report));
    if (read(nested_report_pipe[0], &report, sizeof(report)) != (ssize_t)sizeof(report)) {
        memset(&report, 0xff, sizeof(report));
    }
    char path[96];
    snprintf(path, sizeof(path), "/proc/%ld/stat", child);
    long long init_by_parent = starttime(path);
    long long thread = other_task((pid_t)child);
    snprintf(path, sizeof(path), "/proc/%ld/task/%lld/stat", child, thread);
    long long thread_by_parent = thread > 0 ? starttime(path) : FAILED;
    if (write(nested_go_pipe[1], "g", 1) != 1) {
        perror("write");
    }
    int status = 0;
    waitpid((pid_t)child, &status, 0);
    long long parent_pid = getpid();
    value("parent-start", own);
    value("nested-init-pid-in-its-namespace", report.init_pid);
    value("nested-init-start-read-by-itself", report.init_own.start);
    value("nested-init-stat-pid-read-by-itself", report.init_own.pid);
    value("nested-init-stat-ppid-read-by-itself", report.init_own.ppid);
    value("nested-init-start-read-by-its-parent", init_by_parent);
    value("nested-thread-start-read-by-itself", report.thread_own.start);
    value("nested-thread-stat-pid-read-by-itself", report.thread_own.pid);
    value("nested-thread-stat-ppid-read-by-itself", report.thread_own.ppid);
    value("nested-thread-start-read-by-the-init's-parent", thread_by_parent);
    value("nested-child-pid-in-its-namespace", report.grandchild_pid);
    value("nested-child-start-read-by-itself", report.grandchild_start);
    value("nested-init-uptime-before-fork", report.fork_uptime_before);
    value("nested-init-uptime-after-fork", report.fork_uptime_after);
    value("nested-init's-unread-self-stat-read-first-by-its-child", report.inherited_self.start);
    value("nested-init's-unread-self-stat-pid-read-first-by-its-child", report.inherited_self.pid);
    value("nested-init's-unread-self-stat-ppid-read-first-by-its-child",
          report.inherited_self.ppid);
    value("nested-thread's-unread-thread-self-stat-read-first-by-the-init",
          report.thread_self_read_by_init);
    value("nested-stat-below-the-init's-self-directory-start", report.below_self_directory.start);
    value("nested-stat-below-the-init's-self-directory-pid", report.below_self_directory.pid);
    value("nested-stat-below-the-init's-self-directory-ppid", report.below_self_directory.ppid);
    value("nested-stat-below-the-init's-pid-directory-start", report.below_pid_directory.start);
    value("nested-stat-below-the-init's-pid-directory-pid", report.below_pid_directory.pid);
    value("nested-stat-below-the-init's-pid-directory-ppid", report.below_pid_directory.ppid);
    value("nested-stat-below-the-thread's-thread-self-directory-start",
          report.below_thread_self_directory.start);
    value("nested-stat-below-the-thread's-thread-self-directory-pid",
          report.below_thread_self_directory.pid);
    value("nested-stat-below-the-thread's-thread-self-directory-ppid",
          report.below_thread_self_directory.ppid);
    value("nested-reparented-first-read-by-itself-start", report.reparented_read_by_itself.start);
    value("nested-reparented-first-read-by-itself-pid", report.reparented_read_by_itself.pid);
    value("nested-reparented-first-read-by-itself-ppid", report.reparented_read_by_itself.ppid);
    value("nested-reparented-first-read-by-its-child-start",
          report.reparented_read_by_its_child.start);
    value("nested-reparented-first-read-by-its-child-pid", report.reparented_read_by_its_child.pid);
    value("nested-reparented-first-read-by-its-child-ppid",
          report.reparented_read_by_its_child.ppid);
    value("nested-reparented-thread-first-read-by-itself-start",
          report.reparented_thread_read_by_itself.start);
    value("nested-reparented-thread-first-read-by-itself-tid",
          report.reparented_thread_read_by_itself.pid);
    value("nested-reparented-thread-first-read-by-itself-ppid",
          report.reparented_thread_read_by_itself.ppid);
    value("nested-reparented-thread-first-read-by-its-child-start",
          report.reparented_thread_read_by_its_child.start);
    value("nested-reparented-thread-first-read-by-its-child-tid",
          report.reparented_thread_read_by_its_child.pid);
    value("nested-reparented-thread-first-read-by-its-child-ppid",
          report.reparented_thread_read_by_its_child.ppid);
    value("nested-reparented-fresh-start", report.reparented_fresh.start);
    value("nested-reparented-fresh-pid", report.reparented_fresh.pid);
    value("nested-reparented-fresh-ppid", report.reparented_fresh.ppid);
    check("nested init exited 0", WIFEXITED(status) && WEXITSTATUS(status) == 0);
    check("nested init is pid 1 in its namespace", report.init_pid == 1);
    check("nested thread is pid 2 and nested child pid 3 in their namespace",
          report.thread_tid == 2 && report.grandchild_pid == 3);
    check("nested init's /proc/self/stat start time is the one its parent reads",
          report.init_own.start > 0 && report.init_own.start == init_by_parent);
    check("nested thread's /proc/thread-self/stat start time is the one the init's parent reads",
          report.thread_own.start > 0 && report.thread_own.start == thread_by_parent);
    check("nested init starts at least 25 ticks after its parent",
          own != FAILED && report.init_own.start != FAILED && report.init_own.start >= own + 25);
    check("nested thread starts at least 25 ticks after its process",
          report.init_own.start != FAILED && report.thread_own.start != FAILED &&
              report.thread_own.start >= report.init_own.start + 25);
    // Two quarter seconds after the init, whose start its parent's read
    // gives, and created between the init's /proc/uptime reads around
    // fork(2), to the tick (field 22 and /proc/uptime count the same clock
    // from the same boot): not the start of the container's task that holds
    // number 3, nor of any task created before or after the fork.
    check("nested child's /proc/self/stat starts at least 50 ticks after the init, between the "
          "init's /proc/uptime reads around fork",
          init_by_parent != FAILED && report.grandchild_start != FAILED &&
              report.grandchild_start >= init_by_parent + 50 &&
              report.fork_uptime_before != FAILED && report.fork_uptime_after != FAILED &&
              report.fork_uptime_before <= report.grandchild_start &&
              report.grandchild_start <= report.fork_uptime_after);
    // A stat file names the task its open found: `self` and `thread-self`
    // are resolved when the file is opened, whoever reads it first. Its pid
    // and parent (fields 1 and 4) are compared with what the opener's own
    // read shows, whatever namespace numbers them.
    check("nested child's first read of the init's unread /proc/self/stat shows the init's "
          "start time",
          init_by_parent > 0 && report.inherited_self.start == init_by_parent);
    check("nested child's first read of the init's unread /proc/self/stat shows the pid and "
          "parent (fields 1 and 4) the init's own read shows",
          report.init_own.pid != FAILED && report.init_own.ppid != FAILED &&
              report.inherited_self.pid == report.init_own.pid &&
              report.inherited_self.ppid == report.init_own.ppid);
    check("nested init's first read of its thread's unread /proc/thread-self/stat shows the "
          "thread's start time",
          thread_by_parent > 0 && report.thread_self_read_by_init == thread_by_parent);
    // And a stat opened below a directory names the task that directory's
    // open found: Linux resolved `self` and `thread-self` then, for the
    // directory's opener, and a number names its task.
    check("nested child's stat opened below the init's /proc/self directory shows the init's "
          "start time, pid and parent",
          init_by_parent > 0 && report.init_own.pid != FAILED && report.init_own.ppid != FAILED &&
              report.below_self_directory.start == init_by_parent &&
              report.below_self_directory.pid == report.init_own.pid &&
              report.below_self_directory.ppid == report.init_own.ppid);
    check("nested init's stat opened below its thread's /proc/thread-self directory shows the "
          "thread's start time, tid and parent",
          thread_by_parent > 0 && report.thread_own.pid != FAILED &&
              report.thread_own.ppid != FAILED &&
              report.below_thread_self_directory.start == thread_by_parent &&
              report.below_thread_self_directory.pid == report.thread_own.pid &&
              report.below_thread_self_directory.ppid == report.thread_own.ppid);
    check("nested child's stat opened below the init's /proc/<pid> directory shows the init's "
          "start time, and its number and parent's as the parent's namespace numbers them",
          init_by_parent > 0 && report.below_pid_directory.start == init_by_parent &&
              report.below_pid_directory.pid == child &&
              report.below_pid_directory.ppid == parent_pid);
    // A stat file names its task from the open, but shows the task's parent
    // as it is when the file is read: a process the init adopted after it
    // opened its /proc/self/stat shows the init as its parent (the init's
    // number as the init's own read shows it), with the pid and start a
    // fresh read shows, whether it or its child reads first.
    check("nested process the init adopted after opening its /proc/self/stat shows the init as "
          "its parent (field 4) at its first read, with its own pid and start time",
          report.init_own.pid != FAILED && report.reparented_fresh.pid != FAILED &&
              report.reparented_read_by_itself.ppid == report.init_own.pid &&
              report.reparented_fresh.ppid == report.init_own.pid &&
              report.reparented_read_by_itself.pid == report.reparented_fresh.pid &&
              report.reparented_read_by_itself.start == report.reparented_fresh.start);
    check("nested process the init adopted after opening its /proc/self/stat shows the init as "
          "its parent to its child's first read of the inherited descriptor",
          report.init_own.pid != FAILED && report.reparented_fresh.pid != FAILED &&
              report.reparented_read_by_its_child.ppid == report.init_own.pid &&
              report.reparented_read_by_its_child.pid == report.reparented_fresh.pid &&
              report.reparented_read_by_its_child.start == report.reparented_fresh.start);
    // So does its /proc/thread-self/stat, opened before the reparenting too:
    // its single thread's tid is its pid, and the thread's start its own.
    check("nested process the init adopted after opening its /proc/thread-self/stat shows the "
          "init as its parent (field 4) at its first read, with its own tid and start time",
          report.init_own.pid != FAILED && report.reparented_fresh.pid != FAILED &&
              report.reparented_thread_read_by_itself.ppid == report.init_own.pid &&
              report.reparented_thread_read_by_itself.pid == report.reparented_fresh.pid &&
              report.reparented_thread_read_by_itself.start == report.reparented_fresh.start);
    check("nested process the init adopted after opening its /proc/thread-self/stat shows the "
          "init as its parent to its child's first read of the inherited descriptor",
          report.init_own.pid != FAILED && report.reparented_fresh.pid != FAILED &&
              report.reparented_thread_read_by_its_child.ppid == report.init_own.pid &&
              report.reparented_thread_read_by_its_child.pid == report.reparented_fresh.pid &&
              report.reparented_thread_read_by_its_child.start == report.reparented_fresh.start);
    printf("proc_stat_starttime nested: %d checks, %d failed\n", checks, failures);
    return failures == 0 ? 0 : 1;
}

// `swap` mode (see the header): the descriptor the second thread moves, what
// it moves over it, and when.
static int swap_descriptor = -1;
static int swap_replacement = -1;
static atomic_int swap_go;
static unsigned long long swap_spin;

static void *swap_replace_once(void *unused) {
    (void)unused;
    while (!atomic_load(&swap_go)) {
    }
    for (volatile unsigned long long i = 0; i < swap_spin; i++) {
    }
    if (dup2(swap_replacement, swap_descriptor) != swap_descriptor) {
        perror("dup2");
        exit(2);
    }
    return NULL;
}

// Opens "task/../stat" below a /proc/self directory descriptor over which
// `replacement` is moved: before the open where `spin` is NULL, else by a
// second thread that busy-waits `spin` iterations after the open starts.
// Returns the open's descriptor, or -1 with its errno.
static int swap_open(int replacement, const char *spin) {
    swap_descriptor = open("/proc/self", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (swap_descriptor < 0) {
        perror("open /proc/self");
        exit(2);
    }
    swap_replacement = replacement;
    if (spin == NULL) {
        if (dup2(replacement, swap_descriptor) != swap_descriptor) {
            perror("dup2");
            exit(2);
        }
        int fd = openat(swap_descriptor, "task/../stat", O_RDONLY | O_CLOEXEC);
        int saved = errno;
        close(swap_descriptor);
        errno = saved;
        return fd;
    }
    swap_spin = strtoull(spin, NULL, 10);
    atomic_store(&swap_go, 0);
    pthread_t thread;
    int error = pthread_create(&thread, NULL, swap_replace_once, NULL);
    if (error != 0) {
        errno = error;
        perror("pthread_create");
        exit(2);
    }
    atomic_store(&swap_go, 1);
    int fd = openat(swap_descriptor, "task/../stat", O_RDONLY | O_CLOEXEC);
    int saved = errno;
    pthread_join(thread, NULL);
    close(swap_descriptor);
    errno = saved;
    return fd;
}

static const char *swap_errno_name(int error) {
    switch (error) {
    case EIO:
        return "EIO";
    case ENOENT:
        return "ENOENT";
    case ENOTDIR:
        return "ENOTDIR";
    case EACCES:
        return "EACCES";
    case EPERM:
        return "EPERM";
    case EOVERFLOW:
        return "EOVERFLOW";
    default:
        return "other";
    }
}

// The regular file "stat" of an ordinary directory, which also holds a "task"
// directory, moved over the /proc/self descriptor: the open must return that
// file, which must read as its bytes.
static int swap_ordinary(const char *spin) {
    char directory[] = "/tmp/proc-stat-swap.XXXXXX";
    if (mkdtemp(directory) == NULL) {
        perror("mkdtemp");
        exit(2);
    }
    char path[sizeof(directory) + 8];
    snprintf(path, sizeof(path), "%s/task", directory);
    if (mkdir(path, 0700) != 0) {
        perror("mkdir task");
        exit(2);
    }
    snprintf(path, sizeof(path), "%s/stat", directory);
    int file = open(path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    if (file < 0 || write(file, SWAP_ORDINARY, strlen(SWAP_ORDINARY)) !=
                        (ssize_t)strlen(SWAP_ORDINARY)) {
        perror("write stat");
        exit(2);
    }
    close(file);
    int replacement = open(directory, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (replacement < 0) {
        perror("open the ordinary directory");
        exit(2);
    }
    int fd = swap_open(replacement, spin);
    if (fd < 0) {
        printf("ordinary=open %s\n", swap_errno_name(errno));
    } else {
        struct statfs filesystem;
        if (fstatfs(fd, &filesystem) != 0) {
            perror("fstatfs");
            exit(2);
        }
        printf("opened=%s\n", filesystem.f_type == PROC_SUPER_MAGIC ? "procfs" : "ordinary");
        char bytes[64];
        ssize_t length = read(fd, bytes, sizeof(bytes));
        if (length < 0) {
            printf("bytes=%s\n", swap_errno_name(errno));
        } else {
            printf("bytes=[");
            for (ssize_t i = 0; i < length; i++) {
                if (bytes[i] == '\n') {
                    fputs("\\n", stdout);
                } else {
                    putchar(bytes[i]);
                }
            }
            printf("]\n");
        }
        close(fd);
    }
    close(replacement);
    unlink(path);
    snprintf(path, sizeof(path), "%s/task", directory);
    rmdir(path);
    rmdir(directory);
    return 0;
}

// A forked child's /proc/<pid> directory moved over the /proc/self
// descriptor: the open must return the child's stat, which must show the
// child's pid (field 1), parent (field 4) and start time (field 22), as
// /proc/<pid>/stat read directly shows them. The child names itself
// "swapchild", so that its name (field 2), which the kernel's line keeps,
// shows that the open returned its stat.
static int swap_child(const char *spin) {
    int ready[2], go[2];
    if (pipe(ready) != 0 || pipe(go) != 0) {
        perror("pipe");
        exit(2);
    }
    // The child starts at least 25 ticks after this process, so a start read
    // for the wrong one of the two shows.
    quarter_second();
    pid_t child = fork();
    if (child < 0) {
        perror("fork");
        exit(2);
    }
    if (child == 0) {
        char byte = 0;
        if (prctl(PR_SET_NAME, "swapchild") != 0 || write(ready[1], "r", 1) != 1) {
            _exit(2);
        }
        _exit(read(go[0], &byte, 1) == 1 ? 0 : 2);
    }
    char byte = 0;
    if (read(ready[0], &byte, 1) != 1) {
        perror("read ready");
        exit(2);
    }
    char path[64];
    snprintf(path, sizeof(path), "/proc/%d", (int)child);
    int replacement = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (replacement < 0) {
        perror("open the child's directory");
        exit(2);
    }
    snprintf(path, sizeof(path), "/proc/%d/stat", (int)child);
    struct stat_reading direct = stat_reading_of(path);
    int fd = swap_open(replacement, spin);
    char line[4096];
    ssize_t length = fd >= 0 ? read(fd, line, sizeof(line) - 1) : -1;
    if (length <= 0) {
        printf("child=read %s\n", swap_errno_name(errno));
    } else {
        line[length] = '\0';
        struct stat_reading reading = stat_reading_of_line(line);
        printf("child=%s\n", strstr(line, " (swapchild) ") != NULL ? "yes" : "no");
        printf("pid=%s\n", reading.pid == (long long)child ? "yes" : "no");
        printf("parent=%s\n", reading.ppid == (long long)getpid() ? "yes" : "no");
        printf("start=%s\n",
               reading.start != FAILED && reading.start == direct.start ? "yes" : "no");
        value("child-start-read-directly", direct.start);
        value("child-start-read-below-the-moved-descriptor", reading.start);
    }
    if (fd >= 0) {
        close(fd);
    }
    close(replacement);
    int status = 0;
    if (write(go[1], "g", 1) != 1 || waitpid(child, &status, 0) != child) {
        perror("release the child");
        exit(2);
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc >= 3 && strcmp(argv[1], "swap") == 0) {
        const char *spin = NULL;
        if (strcmp(argv[2], "once") == 0 && argc >= 4) {
            spin = argv[3];
        } else if (strcmp(argv[2], "replaced") != 0) {
            fprintf(stderr, "usage: %s swap replaced|once SPIN\n", argv[0]);
            return 2;
        }
        swap_child(spin);
        fflush(stdout);
        swap_ordinary(spin);
        fflush(stdout);
        return 0;
    }
    int nested = 0;
    for (int i = 1; i < argc; i++) {
        print_values |= strcmp(argv[i], "values") == 0;
        nested |= strcmp(argv[i], "nested") == 0;
    }
    if (nested) {
        return nested_main();
    }
    hz = sysconf(_SC_CLK_TCK);
    check("clock ticks per second are 100", hz == 100);
    if (hz <= 0) {
        hz = 100;
    }

    // The process: above 0, and no later than the uptime read after it.
    long long own = starttime("/proc/self/stat");
    long long own_uptime = uptime_ticks();
    value("process-start", own);
    value("process-uptime", own_uptime);
    check("process start time is above 0", own > 0);
    check("process start time is no later than /proc/uptime",
          own != FAILED && own_uptime != FAILED && own <= own_uptime);

    // /proc/uptime advances across a 250 ms sleep by at least its ticks.
    struct timespec pause = {0, 250000000};
    long long before_sleep = uptime_ticks();
    nanosleep(&pause, NULL);
    long long after_sleep = uptime_ticks();
    value("uptime-before-sleep", before_sleep);
    value("uptime-after-sleep", after_sleep);
    check("/proc/uptime advances by the ticks of a 250 ms sleep",
          before_sleep != FAILED && after_sleep != FAILED && after_sleep - before_sleep >= 25);

    // A child: its creation lies between the parent's clock reads around
    // fork, and its start time is read by it and by its parent.
    int pipe_fds[2];
    if (pipe(pipe_fds) != 0) {
        perror("pipe");
        return 1;
    }
    // The parent's /proc/self/stat, opened now and never read by the parent:
    // the child reads it first, and it shows the parent, which the open found.
    int parent_stat_fd = open("/proc/self/stat", O_RDONLY);
    long long boot = btime();
    long long t0 = realtime_ticks();
    pid_t child = fork();
    long long t1 = realtime_ticks();
    if (child < 0) {
        perror("fork");
        return 1;
    }
    if (child == 0) {
        // The start time first, then the uptime after it.
        long long reading[3];
        reading[0] = starttime("/proc/self/stat");
        reading[1] = uptime_ticks();
        reading[2] = parent_stat_fd >= 0 ? starttime_of_open_file(parent_stat_fd) : FAILED;
        ssize_t written = write(pipe_fds[1], reading, sizeof(reading));
        _exit(written == (ssize_t)sizeof(reading) ? 0 : 1);
    }
    close(pipe_fds[1]);
    long long reading[3] = {FAILED, FAILED, FAILED};
    if (read(pipe_fds[0], reading, sizeof(reading)) != (ssize_t)sizeof(reading)) {
        reading[0] = reading[1] = reading[2] = FAILED;
    }
    close(pipe_fds[0]);
    char child_path[64];
    snprintf(child_path, sizeof(child_path), "/proc/%d/stat", (int)child);
    long long child_by_parent = starttime(child_path);
    int status = 0;
    waitpid(child, &status, 0);
    long long child_start = reading[0];
    long long child_uptime = reading[1];
    long long creation = boot != FAILED && child_start != FAILED ? boot * hz + child_start : FAILED;
    value("btime", boot);
    value("child-start", child_start);
    value("child-uptime", child_uptime);
    value("child-start-read-by-parent", child_by_parent);
    value("fork-window-start", t0);
    value("fork-window-end", t1);
    value("btime-plus-child-start", creation);
    value("parent's-unread-self-stat-read-first-by-the-child", reading[2]);
    check("child exited 0", WIFEXITED(status) && WEXITSTATUS(status) == 0);
    check("child's first read of its parent's unread /proc/self/stat shows the parent's start "
          "time",
          own > 0 && reading[2] == own);
    check("child start time is no later than /proc/uptime",
          child_start != FAILED && child_uptime != FAILED && child_start <= child_uptime);
    check("btime * HZ + child start time is its creation in CLOCK_REALTIME ticks",
          creation != FAILED && t0 != FAILED && t1 != FAILED && t0 - hz <= creation &&
              creation <= t1);
    if (print_values) {
        check("btime * HZ + child start time is its creation to the tick",
              creation != FAILED && t0 != FAILED && t1 != FAILED && t0 <= creation &&
                  creation <= t1);
    }
    check("child start time is no earlier than its parent's",
          child_start != FAILED && own != FAILED && child_start >= own);
    check("parent reads the child's start time the child read",
          child_by_parent != FAILED && child_by_parent == child_start);

    // A thread: no earlier than its process, no later than the uptime.
    struct thread_reading thread = {FAILED, FAILED};
    pthread_t handle;
    if (pthread_create(&handle, NULL, thread_main, &thread) != 0 ||
        pthread_join(handle, NULL) != 0) {
        perror("pthread");
        return 1;
    }
    value("thread-start", thread.start);
    value("thread-uptime", thread.uptime);
    check("thread start time is no later than /proc/uptime",
          thread.start != FAILED && thread.uptime != FAILED && thread.start <= thread.uptime);
    check("thread start time is no earlier than its process's",
          thread.start != FAILED && own != FAILED && thread.start >= own);

    // The process's stat through spellings the kernel opens, not Detcore.
    char directory[] = "/tmp/proc-stat-starttime.XXXXXX";
    long long through_link = FAILED;
    char link_path[sizeof(directory) + 8];
    if (mkdtemp(directory) != NULL) {
        snprintf(link_path, sizeof(link_path), "%s/stat", directory);
        if (symlink("/proc/self/stat", link_path) == 0) {
            through_link = starttime(link_path);
            unlink(link_path);
        }
        rmdir(directory);
    }
    long long through_dotdot = starttime("/proc/self/task/../stat");
    value("process-start-through-a-symbolic-link", through_link);
    value("process-start-through-dotdot", through_dotdot);
    check("start time through a symbolic link is /proc/self/stat's",
          through_link != FAILED && through_link == own);
    check("start time through a .. spelling is /proc/self/stat's",
          through_dotdot != FAILED && through_dotdot == own);

    // The start time a pid's process keeps for its life.
    long long later = starttime("/proc/self/stat");
    value("process-start-later", later);
    check("process start time reads the same after a sleep and a fork", later == own);

    printf("proc_stat_starttime: %d checks, %d failed\n", checks, failures);
    return failures == 0 ? 0 : 1;
}
