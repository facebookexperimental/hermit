# Hermit Syscall Coverage

This audit describes syscall coverage for normal optimized `hermit run` on
x86_64. It is source-derived from the current tree, using audit commit
`6c3854f` as its baseline, and the 373 syscall names in the pinned `syscalls`
0.6.18 x86_64 table. It assesses Detcore policy, not whether a particular host kernel implements every table
entry.

The headline result is:

| Disposition in a default optimized run | Count | Share |
| --- | ---: | ---: |
| Trapped by Reverie and dispatched through Detcore | 87 | 23.3% |
| Allowed directly to Linux without a Detcore syscall event | 286 | 76.7% |
| Total x86_64 names in the pinned table | 373 | 100% |

This is not the same as saying that 87 syscalls are fully deterministic. Some
trapped handlers only order an injected Linux call, rewrite selected output
fields, maintain Detcore bookkeeping, or explicitly pass the call through.
Conversely, a direct syscall can repeat when all of its inputs and host state
are frozen, but Hermit does not enforce that property.

### Post-Snapshot `madvise` Policy

The historical counts below predate Detcore's `madvise(2)` handler. Current
optimized run mode and record/replay subscriptions trap `madvise` and apply this
explicit policy:

- Normal ptrace/DBT runs forward `MADV_NORMAL`, `MADV_RANDOM`,
  `MADV_SEQUENTIAL`, `MADV_WILLNEED`, `MADV_DONTNEED`, and supported advice
  with guest-visible fork, dump, or guard semantics. Record/replay treats pure
  hints as fixed-success no-ops and runs guest-semantic advice live in both
  recording and replay. Because replay replaces file mappings with anonymous
  mappings, the recording also stores the file-backed contents left after
  `MADV_DONTNEED`, `MADV_DONTNEED_LOCKED` and `MADV_GUARD_REMOVE`, which replay
  writes over its zero pages, and the prefix of the range that
  `MADV_WIPEONFORK` covered before Linux refused a private file mapping, which
  is the only part replay advises.
- Host-pressure-dependent reclaim, KSM, and THP controls (`MADV_FREE`, `MADV_COLD`,
  `MADV_PAGEOUT`, and related advice) return fixed success after alignment and
  overflow validation without consulting backend-specific mapping state.
- `MADV_REMOVE` and synchronous population/collapse return fixed `EINVAL`;
  hardware-failure injection returns fixed `EPERM`; unknown advice returns
  fixed `EINVAL`. Aligned, known zero-length probes succeed; unaligned calls
  return `EINVAL`.

KVM accepts pure access-pattern/prefetch hints as deterministic no-ops. Advice
whose memory, fork, dump, backing-store, or guard semantics the pinned KVM
executor cannot reproduce returns deterministic `ENOSYS`.

### Post-Snapshot `CLONE_UNTRACED` Policy

`CLONE_UNTRACED` keeps a tracer from attaching to the new child. No guest task
has a tracer of its own (Detcore answers every guest `ptrace` with `EPERM`), so
the flag changes nothing for the guest, but under ptrace Hermit must trace
every guest task to schedule it. Detcore therefore clears the flag in the
`clone` or `clone3` call it makes, and the child is traced like every other.
The guest's `struct clone_args` is left as it made it: `clone3`'s copy is
staged in the guest stack scratch (below the red zone on ptrace) and the bytes
under it are put back. On ptrace, Reverie gives parent and child the guest's
own argument registers back; e9patch's frame mode gives the child the
injected ones. Before, the child ran untraced and the clone never returned.

LeakSanitizer's exit-time check makes such a clone. With the check on (Hermit
turns it off by default), its helper now runs, cannot attach to threads that
are already traced, and LeakSanitizer reports that it does not work under
ptrace, as under any tracer.

### `clone3` Arguments Are Read Once

Linux reads a `clone3`'s `struct clone_args`, and the `set_tid` array it names,
once (`copy_clone_args_from_user`, kernel/fork.c) and acts on those copies.
Detcore does the same: it reads the struct once, and the array right after it,
takes every check, plan and record of the call from those reads (the flags a
child's initialization consumes, its exit signal, its tid addresses, the id the
reused-id refusal asks about), and issues the call from copies of those bytes,
staged in the backend's stack scratch as the `CLONE_UNTRACED` copy above is (on
ptrace that is the guest's own stack below its red zone; another backend lends
an arena of its own) or, for the calls named below, as an image in the
reserved-input page: the copy of the struct names the copy of the array.
Before, the backend read the guest's struct and array again, so a sibling
thread that rewrote them in between (possible without sequentialized threads)
left Detcore recording a child that the backend did not make (the first task of
a new PID namespace, say, for a plain fork), or let the kernel give a child an
id that the reused-id refusal never saw.

No `clone3` is issued from the guest's own struct, since the backend would read
it a second time, and that holds whatever the plan for the child's ID: the call
a plan makes, the guest's own call that a chosen-ID plan falls back to when it
cannot be given its ID, the call made as made for a host ID, and the sample of
that call which a plan takes as evidence all use the one copy.

A struct that every kernel fails before it creates anything is answered with
Linux's errno from the one read, in the kernel's order: E2BIG over a page,
EINVAL under 64 bytes, then the read of the struct, whose first failure
decides. The tail past the 88 bytes the kernel knows is scanned from its start,
page by page, as `check_zeroed_user` does, so a nonzero byte that the guest's
own access reads before the first range it cannot is E2BIG, and a fault that
comes first is EFAULT (`copy_struct_from_user`, include/linux/uaccess.h and
lib/usercopy.c). A struct whose last nonzero byte lies at offset 512 or beyond
(the copy holds 512 bytes) is E2BIG too, since the kernel's struct is 88 bytes.

What Detcore cannot do, it refuses by name, whatever the call's flags and plan,
and nothing reaches the backend: with `--allow-unsupported-syscalls` the guest
gets EFAULT for what it cannot read and ENOMEM, what a clone that Linux could
not complete gets, for what it cannot stage.

- Cannot read, though the kernel may (a page mapped writable and not readable):
  the struct, and a `set_tid` array that Linux would read.
- Cannot stage: a pointer of the struct that the call's flags make the kernel
  use leads into the copies (`pidfd` with `CLONE_PIDFD`, `child_tid` with
  `CLONE_CHILD_SETTID` or `CLONE_CHILD_CLEARTID`, `parent_tid` with
  `CLONE_PARENT_SETTID`; at the addresses the backend's scratch gave them,
  wherever that scratch is) or to them through a second mapping of the same
  shared memory (a memfd mapped twice, say, which the host's mappings of the
  guest thread show on ptrace, and which are refused if they cannot be read);
  the stack of a child that shares the caller's memory reaches them; the
  stack pointer is below the 1024 bytes of scratch that ptrace's stack checks
  out below it; the stack below it cannot be read or written; or the backend's
  scratch states a capacity below what the copies take (512 bytes for the
  struct, 640 with an array; ptrace's holds 896).

A pointer whose flag is not set is never used by Linux, so it is not checked,
and nor is any pointer of a call that Linux fails before it uses its pointers
(a shape, flags, exit signal or stack that it refuses, or a nonzero tail): such
a call is staged and issued, and the kernel's answer is the guest's. Its
`set_tid` array is another matter, because Linux copies the array after the
size, tail, shape and exit-signal-bits checks and before it tests the flags and
the stack (kernel/fork.c at v7.1.3: the copy at 2926, `clone3_args_valid` at
3022): a call that fails only by its flags has had its array read, so an array
that Detcore could not read although the kernel may is refused by name for it
too, and one that Detcore proved unreadable gives the kernel's EFAULT. A
`set_tid` array that Detcore holds none of stays the guest's own, named by the
copy of the struct, where every kernel fails the call before it reads one (a
nonzero tail, a shape or an exit signal's bits that `copy_clone_args_from_user`
refuses first), or fails the read, or where the reused-id refusal has refused by
name any call that could create a task under an id it cannot check. An array
that Detcore proved
unreadable (the host's mappings show that every kernel's read of it faults) is
staged as one that cannot be read, an address in the kernel's half of the
address space, so that a mapping that a task sharing the caller's memory makes
at the guest's array meanwhile cannot make the kernel read an array that
Detcore never saw: the
kernel's read still fails with EFAULT, at its place among its checks.

Where a run has the backend's reserved-input page (a run that chooses the
guest's IDs, as `--no-namespace` does, on a backend that gives one: ptrace
does, KVM does not), a call planned for a chosen ID is issued from an image in
that page, and so is the guest's own call, in a run that takes host IDs, where
its chosen ID cannot be used: the page is the backend's sealed, read-only
mapping (the ptrace backend checks that, `r--p` and sealed, before every use),
so nothing is read back, and no byte of the guest's stack is written. The
guest's own call is passed with the size its image holds, at most the 88 bytes
that Detcore knows (the tail of a longer struct was read, and is zero): the
guest's own size would make the kernel read on through the page, and past its
end for a struct of more than 3968 bytes. Every other call is issued from
copies in the backend's stack scratch, where threads are sequentialized, and is
answered `ENOSYS` where they are not (below): a run's calls that are issued as
made from the start (a call that names its own IDs, one whose task takes a host
ID), a `CLONE_VFORK` call that falls back to its own, a call the page cannot
hold (a pointer of it, its own struct or its own `set_tid` array names the page,
or an earlier call left it exposed), and every call of a run without a page.

The copies in the stack scratch lie in memory that a sibling thread may be able
to write, so a call is issued from them only where no sibling thread can run
between the commit of the copies and the kernel's read of them, which is where
threads are sequentialized: the caller holds its turn, and a `CLONE_VFORK`
parent, which gives its turn up before it issues the call, waits in the
scheduler's vfork barrier, which commits no turn until the child has
registered; the child is created after the kernel's read. A `CLONE_VFORK` call
is read back after the call, as a check on that barrier: a call that failed
with a changed copy (a store, or the page made inaccessible) is refused by name
(ENOMEM with `--allow-unsupported-syscalls`), and a call that created a task
with one ends the run with Hermit's policy-refusal status, since what Detcore
recorded for that task is not known to be what the backend ran. A copy that was
changed is not written over by the restore, and a restore that fails ends the
run by policy, by name.

Where threads are not sequentialized (`--no-sequentialize-threads`, which
`--strace-only` lowers to) a sibling can store into a copy before the kernel
reads it and put the old bytes back before the call returns, which nothing read
after the call can see, so no `clone3` is issued from the stack there. The call
is answered `ENOSYS`, as a kernel without `clone3` (before Linux 5.3) answers,
nothing is written to the stack, and the log names the answer once per run at
warn level and later at debug level. The run goes on: glibc 2.34 and later call
`clone`, whose arguments are in registers, when `clone3` answers `ENOSYS`, so a
guest that makes its threads with `pthread_create` runs as it does natively. A
program that calls `clone3` itself and has no fallback sees `ENOSYS` in those
modes. What Hermit answers or refuses itself from its one read of the arguments,
before it stages anything, keeps its answer in every mode. A call planned for a
chosen ID, in a run that has the reserved-input page, is issued from the sealed
page with or without sequentialized threads, unless the page cannot hold it; the
other calls of such a run are answered `ENOSYS` there as above.

A child that shares the caller's own stack (`CLONE_VM` with no stack of its
own) writes below the stack pointer as it runs, where ptrace's copies are, so
once a call has created it a change of the copies cannot be told from a
sibling's. That is the `CLONE_VFORK` call of a run whose threads are
sequentialized, as ordinary Linux makes it, which runs on its parent's stack:
once it has created its child, its copies are not read back. That is a named
limit of the check: what the child writes to the shared stack after the kernel's
read cannot be told from a sibling's store. It is bounded by the scheduling:
only one task runs at a time, and the kernel reads the copies before the child
runs, so no sibling's store can precede that read. A call that failed created no
child, and is read back. On a backend that lends an arena of its own the child
does not reach the copies, and they are read back whatever the child shares.

A child that does not share the caller's memory (a fork) starts from a private
copy of it, taken while the copies lay where the guest's bytes were, and puts
those bytes back before it runs a guest instruction, so it sees what native
Linux shows it. Storage that is the tool's own in every mode, which the guest
cannot write or unmap, would let the calls of the modes that answer `ENOSYS`
run; the reserved-input page is such storage, and only a run that chooses the
guest's IDs has one.

### Post-Snapshot Timer And Accounting Policy

The historical counts below also predate Detcore's interval/POSIX timer
handlers. Timers do not use host time in a normal serialized run:

- `alarm` and `ITIMER_REAL` register with the scheduler on logical time
  (`handle_alarm` and `handle_setitimer` in `detcore/src/syscalls/signal.rs`,
  through `register_alarm`), and `getitimer` reads that logical state back
  (`handle_getitimer`, through `alarm_remaining`). With thread serialization
  disabled these calls instead inject the host operation, as before.
- `setitimer` for `ITIMER_VIRTUAL` or `ITIMER_PROF` returns `ENOSYS`;
  `getitimer` for either returns a zero (disarmed) snapshot.
- POSIX timers get a deterministic id from `timer_create`
  (`handle_timer_create` in `detcore/src/syscalls/time.rs`) and are armed
  against the virtual clock by `timer_settime` (`handle_timer_settime`, with
  `timer_gettime` reporting the remaining virtual time). Expiry is a scheduler
  event; on ptrace the scheduler makes the physical send itself at that
  deterministic point, with a host `pidfd_send_signal`, `tgkill` or
  `rt_(tg)sigqueueinfo` as transport only (`Scheduler::send_guest_signal` in
  `detcore/src/scheduler.rs`). The cases still short of Linux: a timer on a
  CPU clock counts its relative expirations — a periodic relative one is
  accepted — on the shared virtual clock, not on the task's CPU time, while
  an absolute arming is refused when its expiry is still ahead of the clock's
  reading or it would reload (`refuse_cpu_clock` in `handle_timer_settime`);
  `SIGEV_THREAD_ID` creation is refused in a nested PID namespace
  (`handle_timer_create`). A `SIGEV_THREAD_ID` expiry whose signal is already
  pending in the target thread is queued behind the pending copy on the
  coalescing ptrace path when the signal is observable, as on Linux (and if
  the pending copy is this timer's own earlier expiry it is only an
  overrun); it refuses the run only off that model — a backend that does not
  model signal targets, or the fallback when the signal does not coalesce or
  is unobservable (`fire_thread_timer` in `detcore/src/scheduler.rs`,
  reached from `detcore/src/scheduler/posix_timer_coalesce.rs`).
- `timerfd` expirations likewise count on the virtual clock: Detcore keeps
  each timerfd's setting and leaves the host timerfd disarmed, and before a
  probe that can observe readiness it counts the expirations at or before the
  guest clock and only then makes the host descriptor readable (module
  comment and `enabled` in `detcore/src/syscalls/timerfd.rs`). Where no
  shared model exists (a strict SaBRe run) the timerfd is refused by name
  instead; under record/replay or without serialized threads it stays on the
  host, as in the snapshot.
- A POSIX timer that would notify with a real-time signal (32 to 64; glibc's
  `SIGEV_THREAD` timers use one, delivered through its internal
  `SIGEV_THREAD_ID`, so they all count as such a timer) still creates, arms,
  reads and deletes as on Linux, but Detcore cannot deliver that signal from
  a timer. A fail-closed run registers the expiry
  (`posix_timer_expiry_is_registered`); one Linux would discard is dropped
  and one every thread blocks stays pending, and the scheduler refuses the
  run by name only when an expiry would become observable
  (`real_time_expiration_fate` in `detcore/src/scheduler/parked.rs`,
  `refuse_real_time_expiration`). A permissive
  `--allow-unsupported-syscalls` run leaves it unregistered, so it never
  fires.
- `times` and the user/system times of `getrusage` come from one logical CPU
  accounting, not host scheduler counters (`handle_times` and
  `handle_getrusage` in `detcore/src/syscalls/sysinfo.rs`). `getrusage`'s
  `ru_maxrss` is still a best-effort host procfs read, and its page-fault and
  context-switch counts stay zero.

## Terminology And Scope

- **Emulated** means Detcore returns a result without executing the guest's
  original syscall.
- **Normalized** means Linux executes the operation and Detcore rewrites or
  controls part of the observable result.
- **Ordered/observed** means Detcore schedules the operation or updates a model,
  but Linux still supplies guest-visible state.
- **Trapped passthrough** means Detcore sees the event and injects the call with
  no determinization of its result.
- **Direct passthrough** means release-mode seccomp does not trap the call at
  all. Detcore's common hooks, logical syscall counter, scheduler check-in,
  diagnostics, and `--panic-on-unsupported-syscalls` do not run.

Debug builds use `Subscription::all()`, so unsupported calls reach Detcore's
fallback. Optimized subscriptions explicitly include every Unsupported syscall,
so fail-closed policy does not depend on build profile. Reverie always allows
`rt_sigreturn` for signal-frame restoration; `restart_syscall` follows the Tool
subscription and is therefore observable when Detcore requests it.

Normal `hermit run` enables serialized scheduling, deterministic I/O, virtual
time, and virtual metadata. Disabling those options reduces both handling and
subscriptions. `--strace-only`, for example, is a compatibility diagnostic and
not a determinism configuration.

Record/replay has a separate 49-name subscription. Its union with the optimized
run set contains 108 names: it additionally traps `access`, `fadvise64`,
`fchdir`, `getpeername`, `getsockname`, `getsockopt`, `ioctl`, `lseek`, `mkdir`,
`mprotect`, `pread64`, `pwrite64`, `pwritev`, `pwritev2`, `readlink`, `sendmsg`,
`sendto`, `setsockopt`, `settimeofday`, `unlink`, and `unlinkat`.
Recording those calls does not expand normal run-mode determinization.

## Trapped Coverage Matrix

The following rows exhaust the 87 optimized subscriptions.

| Area | Syscalls | Treatment | Determinism assessment |
| --- | --- | --- | --- |
| Virtual time and sleeps (8) | `gettimeofday`, `time`, `clock_gettime`, `clock_getres`, `nanosleep`, `clock_nanosleep`, `alarm`, `pause` | Time queries are emulated or overwritten from logical time. Sleeps and alarms use scheduler resources when serialization is enabled. | Strong for supported clocks/flags under default settings. Unsupported `clock_nanosleep` flags and scheduler-disabled paths inject host operations. `gettimeofday` still invokes Linux before overwriting the timeval. |
| Virtual identity/random/system data (4) | `getrandom`, `getcpu`, `uname`, `sysinfo` | PRNG bytes, CPU/node zero, normalized UTS fields, and mostly synthetic system data. | `getrandom` and `getcpu` are deterministic from configuration/seed. `uname` retains some kernel-provided fields. `sysinfo` reports configured total/free memory with zero buffer, shared, swap, and high-memory values, matching virtual `/proc/meminfo`. |
| File metadata and directory order (7) | `stat`, `lstat`, `fstat`, `newfstatat`, `statx`, `getdents`, `getdents64` | Linux resolves the object; Detcore replaces inode/timestamps and sorts directory entries. | Partial. Object existence, permissions, type, size, contents, and I/O errors remain filesystem inputs. `fstat` has a source FIXME noting incomplete normalization. |
| File, memory, and descriptor state (19) | `open`, `openat`, `creat`, `close`, `read`, `write`, `writev`, `mmap`, `munmap`, `mremap`, `fcntl`, `dup`, `dup2`, `dup3`, `pipe`, `pipe2`, `utime`, `utimes`, `utimensat` | Operations are injected with path/FD resource ordering and bookkeeping; random-device reads are emulated; scalar deterministic I/O retries short reads/writes; writev retains an immutable vector snapshot for atomic pipe retries and advances larger blocking-pipe remainders in order. | Partial. Stable regular files are conditionally repeatable. File contents/errors remain inputs, memory mapping is explicitly incomplete, and most `fcntl` commands are passthrough. Deterministic I/O controls transfer length, not external data. |
| Process/thread lifecycle (10) | `clone`, `clone3`, `fork`, `vfork`, `execve`, `execveat`, `exit`, `exit_group`, `wait4`, `setsid` | Detcore registers children, orders exit/wait, updates FD state across exec, and injects lifecycle calls. | Partial. PID/TID values are not virtualized. `vfork` is implemented as `fork`; `CLONE_VFORK` is unsupported. Executable/filesystem errors remain external. |
| Synchronization and CPU policy (4) | `futex`, `sched_yield`, `sched_getaffinity`, `sched_setaffinity` | Supported futex WAIT/WAKE and BITSET operations are modeled; yield is a scheduler turn; affinity is virtualized to CPU 0. | Strong only for supported futex operations under the precise default mode. Other futex commands panic; scheduler-disabled and alternate debug modes inject or poll Linux. |
| Signal API (5) | `rt_sigaction`, `rt_sigprocmask`, `rt_sigtimedwait`, `signalfd`, `signalfd4` | Protects Reverie's reserved signal, deterministically polls timed waits, and tracks signal FDs. | Partial. The kernel still owns masks/actions and signal-FD contents; signal sources and untrapped signal syscalls can remain external. |
| Special FD creation/management (11) | `eventfd`, `eventfd2`, `timerfd_create`, `timerfd_settime`, `timerfd_gettime`, `inotify_init`, `inotify_init1`, `inotify_add_watch`, `inotify_rm_watch`, `memfd_create`, `userfaultfd` | Linux executes the creation; Detcore records FD type/flags, answers `timerfd_settime`/`timerfd_gettime` from its virtual-clock model where enabled (see the post-snapshot timer policy above), and delegates inotify operations. | Mostly bookkeeping, except timerfd expiry, which follows the post-snapshot timer policy above. Event counts, inotify events, userfault activity, and subsequent unmodeled FD operations can expose host timing or mutable state. |
| Polling and networking (13) | `socket`, `socketpair`, `bind`, `connect`, `accept`, `accept4`, `recvfrom`, `poll`, `epoll_create`, `epoll_create1`, `epoll_ctl`, `epoll_pwait`, `epoll_wait` | Sockets are made physically nonblocking, local blocking operations are retried through scheduler turns, and port zero is assigned from a deterministic range. | Conditional for isolated, guest-internal communication. External endpoints are a record/replay boundary. Poll cannot currently distinguish internal from external FD sets, and `epoll_pwait` is injected as a blocking call. |
| Key management (3) | `add_key`, `request_key`, `keyctl` | Trapped, then explicitly passed through. | Not deterministic. Kernel key serial numbers and keyring state are not virtualized. |
| Intentional rejection (3) | `futimesat`, `epoll_ctl_old`, `epoll_wait_old` | `futimesat` returns `ENOSYS`; obsolete epoll ABIs panic. | Deterministic failure, not compatibility. |

### Dispatch/Subscription Drift

The dispatch match contains handlers for `recvmsg`, `sendto`, `sendmsg`, and
`sendmmsg`, but optimized run mode subscribes only to `recvfrom`. Those four
calls therefore bypass their nonblocking scheduler handler in normal release
builds. `recvmmsg` is explicitly TODO and has neither a run subscription nor a
handler.

The match also has named passthrough arms for common runtime calls (`brk`,
`access`, `mprotect`, `arch_prctl`, `set_tid_address`, `set_robust_list`,
`prlimit64`, `readlink`, `readlinkat`, `madvise`, `prctl`, and `sigaltstack`).
None is subscribed by default run mode. The arms are reachable in debug builds
or when another sub-tool adds a subscription. In an optimized normal run,
`--panic-on-unsupported-syscalls` cannot diagnose them.

## Direct Passthrough Matrix

Every name below bypasses Detcore in a default optimized run. The classification
is conservative and exhaustive: the four classes contain 286 unique names.

| Class | Count | Meaning |
| --- | ---: | --- |
| C: conditional | 110 | Usually repeats only when paths, files, descriptors, credentials, limits, address layout, and concurrent mutation are fixed. Hermit does not enforce those preconditions for the call. |
| N: nondeterministic/model-breaking | 137 | Commonly exposes time, IDs, scheduling, readiness, mutable kernel state, host topology, or external input; may block outside Detcore or create/mutate objects absent from Detcore's model. |
| P: privileged/legacy | 37 | Usually fails under the guest's namespace/capability policy or is obsolete, but errno/support still varies by host kernel and policy. |
| S: backend-special | 2 | Direct execution is required by Reverie's restart/signal protocol; determinism depends on the surrounding trapped event path. |

### C: Conditional On Frozen Inputs

These are not security guarantees. For example, `pread64` from an immutable
regular file at a fixed offset is repeatable; the same family used against a
device, procfs entry, pipe, or externally modified file is not. Vectored and
zero-copy calls are similarly descriptor-dependent.

```text
access arch_prctl brk capget capset chdir chmod chown copy_file_range faccessat faccessat2
fadvise64 fallocate fchdir fchmod fchmodat fchmodat2 fchown fchownat fdatasync fgetxattr
flistxattr fremovexattr fsetxattr fsync ftruncate get_robust_list getcwd getegid geteuid getgid
getgroups getresgid getresuid getrlimit getuid getxattr lchown lgetxattr link linkat listxattr
llistxattr lremovexattr lseek lsetxattr madvise map_shadow_stack mkdir mkdirat mknod mknodat
mlock mlock2 mlockall modify_ldt mprotect msync munlock munlockall personality pkey_alloc
pkey_free pkey_mprotect pread64 preadv preadv2 prlimit64 pwrite64 pwritev pwritev2 readahead
readlink readlinkat readv remap_file_pages removexattr rename renameat renameat2 rmdir sendfile
set_robust_list set_tid_address setdomainname setfsgid setfsuid setgid setgroups sethostname
setregid setresgid setresuid setreuid setrlimit setuid setxattr sigaltstack splice symlink
symlinkat sync sync_file_range syncfs tee truncate umask unlink unlinkat vmsplice
```

### N: Nondeterministic Or Model-Breaking

This class includes calls that can sleep without a Detcore scheduler resource,
observe asynchronous readiness, return non-virtual IDs or host statistics,
access external networking, or create FDs/state that Detcore never records.
`openat2`, `close_range`, `pidfd_*`, `io_uring_*`, `fanotify_*`, and
`memfd_secret` are especially dangerous because later trapped FD calls can see
a descriptor table different from Detcore's model.

```text
adjtimex bpf cachestat clock_adjtime clock_settime close_range epoll_pwait2 fanotify_init
fanotify_mark flock fsconfig fsmount fsopen fspick fstatfs futex_requeue futex_wait futex_waitv
futex_wake get_mempolicy getitimer getpeername getpgid getpgrp getpid getppid getpriority getrusage
getsid getsockname getsockopt gettid io_cancel io_destroy io_getevents io_pgetevents io_setup
io_submit io_uring_enter io_uring_register io_uring_setup ioctl ioprio_get ioprio_set kcmp kill
landlock_add_rule landlock_create_ruleset landlock_restrict_self listen listmount lsm_get_self_attr
lsm_list_modules lsm_set_self_attr mbind membarrier memfd_secret migrate_pages mincore mount
mount_setattr move_mount move_pages mq_getsetattr mq_notify mq_open mq_timedreceive mq_timedsend
mq_unlink msgctl msgget msgrcv msgsnd name_to_handle_at open_tree openat2 perf_event_open
pidfd_getfd pidfd_open pidfd_send_signal ppoll prctl process_madvise process_mrelease
process_vm_readv process_vm_writev pselect6 recvmmsg recvmsg rseq rt_sigpending rt_sigqueueinfo
rt_sigsuspend rt_tgsigqueueinfo sched_get_priority_max sched_get_priority_min sched_getattr
sched_getparam sched_getscheduler sched_rr_get_interval sched_setattr sched_setparam
sched_setscheduler seccomp select semctl semget semop semtimedop sendmmsg sendmsg sendto
set_mempolicy set_mempolicy_home_node setitimer setns setpgid setpriority setsockopt settimeofday
shmat shmctl shmdt shmget shutdown statfs statmount tgkill timer_create timer_delete
timer_getoverrun timer_gettime timer_settime times tkill unshare waitid
```

### P: Privileged Or Legacy

Deterministic `EPERM`/`ENOSYS` on one CI host is not a portable guarantee. A
different kernel, capability set, or user namespace may execute these calls and
expose or mutate host-dependent state.

```text
_sysctl acct afs_syscall chroot create_module delete_module finit_module get_kernel_syms
get_thread_area getpmsg init_module ioperm iopl kexec_file_load kexec_load lookup_dcookie
nfsservctl open_by_handle_at pivot_root ptrace putpmsg query_module quotactl quotactl_fd reboot
security set_thread_area swapoff swapon sysfs syslog tuxcall umount2 uselib ustat vhangup vserver
```

### S: Backend-Special

```text
restart_syscall rt_sigreturn
```

## Highest-Risk Gaps

| Priority | Gap | Consequence | Suggested first boundary |
| --- | --- | --- | --- |
| P0 | Optimized subscriptions do not cover handled `recvmsg`/send-family calls. | Socket calls can block or complete according to host timing without a scheduler event; debug tests exercise different behavior. | Subscribe the implemented calls and add an optimized-build subscription test. Implement `recvmmsg` timeout semantics. |
| P0 | Modern FD creators/mutators are untracked: `openat2`, `close_range`, `pidfd_open`, `pidfd_getfd`, `memfd_secret`, `fanotify_init`, `io_uring_setup`, and mount-FD APIs. | Detcore's FD type/flags/resource map diverges; later trapped `read`, `write`, `close`, `fcntl`, or polling may fail or use the wrong model. | Trap and update FD bookkeeping, or return a documented deterministic error until modeled. |
| P0 | `select`, `pselect6`, `ppoll`, `epoll_pwait2`, new futex calls, and `waitid` bypass blocking control. | A guest thread can block in Linux outside Detcore's timed-wait/run-queue model, causing hangs and timing-dependent wake order. | Add nonblocking retry/scheduler adapters matching `poll`, `epoll_wait`, futex, and `wait4`. |
| P1 | Positioned/vectored and zero-copy I/O bypass deterministic I/O and resource ordering. | Common runtimes, databases, and file servers expose short-I/O, file-offset, pipe, and socket timing differences. | Cover `pread*`, `pwrite*`, `readv`, `sendfile`, `copy_file_range`, `splice`, `tee`, and `vmsplice`, classifying the FD type. |
| P1 | Timer and accounting residuals outside virtual time (see the post-snapshot policy above). | A POSIX timer notifying with a real-time signal cannot be delivered, `ITIMER_VIRTUAL`/`ITIMER_PROF` are unsupported, CPU-clock POSIX timers count relative expirations (periodic included) on the shared clock instead of task CPU time (an absolute arming is refused only while its expiry is still ahead or it would reload), `SIGEV_THREAD_ID` creation is refused in a nested PID namespace, off the coalescing ptrace path a `SIGEV_THREAD_ID` expiry is refused when another copy of its signal (not its own, which is only an overrun) is pending in the target thread, where Linux queues a second copy, and `getrusage`'s `ru_maxrss` still reads host procfs. | Deliver real-time-signal timer expiries or keep the named refusals; count CPU-clock timers on task CPU time and model the CPU-time interval timers and `ru_maxrss` only for demonstrated workloads. |
| P1 | PID/TID and signal-target APIs are not virtualized. | IDs vary across namespace/host conditions and feed `kill`, pidfd, `/proc`, logs, and application protocols. | Define stable virtual IDs and translate syscall arguments/results consistently. |
| P1 | `ioctl` and `prctl` are command-dependent catch-all holes. | Individual commands expose devices, terminals, CPU features, clocks, namespace state, or alter execution policy. | Inventory commands from representative workloads; explicitly model/allowlist deterministic commands and reject or record the rest. |
| P2 | System V/POSIX IPC, AIO, and io_uring have no deterministic model. | Blocking, wake order, completion order, IDs, and shared kernel state are uncontrolled. | Start with deterministic rejection for unsupported async engines; add IPC models only for demonstrated workloads. |
| P2 | Filesystem namespace and metadata operations are mostly direct. | Stable images often repeat, but external mutation, allocation, xattrs, statfs, and filesystem-specific errors escape Hermit. | Document immutable-filesystem requirements, then add resource ordering and output normalization for high-frequency calls. |

## Prioritized Roadmap And Effort

Effort assumes one engineer familiar with Reverie/Detcore and includes focused
tests plus optimized-build coverage checks.

1. **Make coverage testable (2-3 days).** Expose or unit-test the optimized
   subscription set; assert that every intentionally handled syscall is either
   subscribed or annotated as debug/record-only. Add a generated count/list
   check so debug builds cannot mask release omissions.
2. **Close existing handler drift (2-4 days).** Subscribe `recvmsg`, `sendto`,
   `sendmsg`, and `sendmmsg`; validate local socket scheduling; implement or
   deterministically reject `recvmmsg`.
3. **Protect FD-model integrity (1-2 weeks).** Add `openat2` and `close_range`
   first, then pidfd/memfd/fanotify/mount-FD creators. A deterministic rejection
   is safer than silent model divergence when full support is not ready.
4. **Cover mainstream blocking multiplexers (1-2 weeks).** Implement
   `select`, `pselect6`, `ppoll`, `epoll_pwait2`, `waitid`, and new futex wait
   APIs using existing scheduler/timed-wait helpers.
5. **Cover mainstream I/O families (1-2 weeks).** Generalize deterministic
   read/write logic to positioned, vectored, and zero-copy operations, with
   regular-file versus pipe/socket policy.
6. **Close the timer/accounting residuals.** Interval/POSIX timers and
   process accounting already run on virtual time (see the post-snapshot
   policy above); what remains includes real-time-signal timer delivery,
   `ITIMER_VIRTUAL`/`ITIMER_PROF`, CPU-clock timers counted on task CPU
   time, the nested-PID-namespace and off-coalescing-model
   `SIGEV_THREAD_ID` refusals, the coalescing scheduler's named refusals
   when a signal with pending timer entries stops being observable
   (`detcore/src/scheduler/posix_timer_coalesce.rs`), and the
   host-derived `ru_maxrss`.
7. **Virtualize process identity (3-6 weeks).** Introduce PID/TID translation
   across getters, signal targets, wait/pidfd, `/proc` interactions, and logs.
   This is broad and should be designed before incremental syscall patches.
8. **Define explicit policy for open-ended APIs (1 week initially).** Add
   allowlist/reject/record decisions for `ioctl`, `prctl`, `seccomp`, BPF,
   io_uring/AIO, IPC, and privileged administration. Full emulation is
   workload-driven and can take multiple additional weeks per subsystem.

The first four steps unblock the largest set of modern libc, language runtime,
network service, and database workloads while also preventing silent
determinism failures. Full Linux syscall parity is not a useful Phase 1 target;
an explicit deterministic rejection is preferable to an invisible direct
passthrough for unsupported stateful or blocking operations.

## Verification And Maintenance

The matrix was produced by comparing:

- `Detcore::subscriptions` and `Detcore::handle_syscall_event` in
  `detcore/src/lib.rs`;
- behavior in `detcore/src/syscalls/`;
- record/replay additions in `hermit-record/src/recorder.rs`;
- the pinned x86_64 enum in `syscalls` 0.6.18.

Re-run the audit whenever the syscall crate, subscription list, dispatch match,
or record/replay subscription changes. The mechanically checkable invariants
for this snapshot are `87 + 286 = 373` and `110 + 137 + 37 + 2 = 286`.
