# Hermit

Notable changes for users. Versions 0.5.0, 0.5.2, 0.5.5, 0.5.6, 0.5.7 and
0.5.8 describe releases; 0.5.1 and 0.5.3 describe selected development
snapshots, and 0.5.4 is a package-version alignment. The 0.5.2 release
branches from 0.5.0.

## Unreleased

- Images from the local podman store no longer keep files the image
  deleted, and `hermit run --image` takes `--entrypoint`. The store
  materializer looked only for a tar layer's `.wh.` markers, while
  overlay storage writes a same-name character device 0:0 for a
  deletion and marks an opaque directory with an extended attribute,
  so deleted files came back — loudly where a later layer re-added the
  path and met the device node, quietly otherwise. The merge now runs
  inside podman's user namespace, honours whiteouts and opaque
  directories, settles every destination the copy creates so a lower
  layer's symlink or FIFO can't aim a later layer's file outside the
  tree or hang it, clears a partial tree an interrupted run left, and
  refuses a layer it can't read whole; store cache keys name the
  merge, so trees built the old way are rebuilt rather than reused. `--entrypoint` follows podman's flag for the shapes that
  mean something: an empty value or `[]` clears the image's
  `Entrypoint`, a plain value is one program, a JSON array is a
  program with arguments, and touching it resets the image's `Cmd`.
  A value podman would misparse, such as malformed JSON, is refused by
  name instead.

- An absolute `clock_nanosleep` under record on a clock with no
  host-clock deadline now returns at once when that clock has
  reached the deadline, as Linux does. Record used to refuse
  every such sleep before reading any clock, including the
  passed CPU-clock deadline guests use precisely because a
  waiting one isn't available. One recorded read of the clock
  itself decides, so replay serves the same reading, and a
  deadline that would have to wait keeps its named refusal.
  Clocks Linux gives no sleep, and ids with no clock, get
  Linux's own errno instead of ending the run.

- A recorded pathname `truncate` now stays bound to the file it
  acted on. The recorder used to truncate the name and then
  resolve the name again, so a file replaced -- or a symlink
  retargeted -- between the two could make replay truncate a
  different file's backing, and a failed probe crashed the
  recording. The recorder resolves the name once into a held
  descriptor and truncates through that descriptor, pinning the
  same object from the tracer when the guest's table is full.
  When it can't bind the call, the guest's own `truncate` still
  runs exactly as Linux would run it, and a success marks the
  recording as one replay refuses instead of guessing. Replay's
  descriptor-table exit accounting also belongs to one replay
  now, so overlapping replays in a process no longer charge
  each other for an anomaly.

- `hermit analyze` and `hermit bisect` admit `--cpu-profile` as
  `hermit run` does, once for the invocation, and every trial presents
  that CPU. Auto used to reach each trial's launch unresolved, where
  only the program's declarations decided it, so on a host that
  qualifies analyze replayed an x86-64-v3 recording as x86-64-v2 and
  the strict checkpoint refused a guest that had taken different libc
  branches. A named x86-64-v3 now runs in trials where the host
  qualifies, and is refused by the host checks where it does not.
  Host CPUID still cannot reach a trial, because no preemption record
  binds the host's CPUID state.
- The pinned Rust toolchain moves to stable 1.100.0, the release the
  internal build already uses, and the hermetic validation image is
  rebuilt and repinned with it from two clean isolated Nix stores that
  agreed byte for byte. The five composed mini images didn't change.
- Staging the LiteInst runtime no longer refuses valid work just because
  the host is busy. Its source resolution and constructor qualification each
  had an absolute 60-second wall deadline, so neighbours could spend the
  whole deadline before a command such as `objdump` was even spawned. Both
  phases now share one budget for the CPU the producer itself uses, checked
  at every command and again after qualification and verification, since in
  the gitless layout nothing spawns after the proof and most of its CPU sits
  in that tail. A generous wall backstop stays to stop a child that hangs,
  sized for an eightfold slowdown; it can't interrupt qualification code
  that never returns, and a slower host can still refuse a late command in
  the Git layout. Where the build environment can't account CPU, the build
  says so and runs under the backstop alone.
- `/proc/locks`: a guest whose list is longer than a page gets the list as
  of one moment. The kernel prints the file a page per `read` and restarts
  its walk at every `read`, so a lock the host took or released between two
  reads could make a row appear twice or go missing, at moments the host
  chose, and the guest's list could differ between two runs. Detcore now
  reads such a list again from offset 0 until two passes show the guest the
  same rows, none of them twice (the locks of other processes, which it
  drops from the file, may change as they like), and refuses the read by
  name (exit 122, or `EOPNOTSUPP` with `--allow-unsupported-syscalls`) when
  eight passes never do, when it cannot tell which rows of a pass are the
  guest's, or when the descriptor cannot seek back to offset 0 to read the
  file again (every later read through that open file description is then
  refused too). A list that one read returns is read once, as before; a pass
  of one read that follows another pass is checked for a row shown twice, as
  any later pass is. A recording keeps every read and every rewind of every
  pass, so a replay takes the same passes and ends where the recording did.
  Two passes that both skip the same row still agree, since a skipped row
  leaves nothing to see; and a list that itself shows one of the guest's rows
  twice, over several reads, is refused.
- `hermit run --kernel-release=RELEASE` presents a kernel with that
  release instead of Hermit's fixed 5.2.0. `uname`, `/proc/version`,
  `/proc/sys/kernel/osrelease` and `/proc/cmdline` all name it, while the
  version string's date stays at the epoch. A release longer than the 64
  bytes `uname` holds is refused rather than truncated. The option runs
  on the ptrace backend only; `--namespace-only`, the other backends and
  `hermit record` do not take it, and replaying a preemption record under
  another release is not refused yet.
- `hermit run --chaos-passover-bound=N` sets how many chaos slice ends
  may pass a runnable thread over before the thread that keeps winning
  moves behind it (default 2, the bound Hermit shipped before this
  option; the longer bound a thread that has not yet run gets under
  short slices scales with it).
  Race hunting may need a larger bound: at the default some races are
  effectively unfindable, so the help and user guide give the measured
  detection rates and recommend 8 or 16 there.
  - Recordings made before this change are refused: the recording version
    moves from 0x1aa to 0x1ba, and a replay requires an exact match
    (`Version mismatch`, exit 122, before any guest runs). Record again with
    this build; an older Hermit refuses a recording this build made.
- Record and replay no longer panic on ioctl requests Hermit's decoder did not
  model (https://github.com/facebookexperimental/hermit/issues/546). Recording
  a successful call to one of 40 common terminal or socket requests, such as
  `FIOASYNC`, `TCGETA` or `FIOGETOWN`, crashed the recorder, and replaying a
  failed one crashed the replayer; they now record and replay as Linux
  answered them.
  - Under `hermit record` and `hermit replay`, `ioctl(TIOCGPTPEER)`, which
    glibc's `openpty()` issues, stops the run by name with exit 122 and
    `HERMIT_POLICY_REFUSAL class=policy-refusal`
    (https://github.com/facebookexperimental/hermit/issues/555). `hermit run`
    is unchanged.
  - A successful `TIOCLINUX` during recording marks the recording as one
    replay must refuse, and says so at the end of the recording. Replaying it
    refuses before the guest starts. A recording without that mark refuses at
    the event. Both exit 122. Its failures record and replay exactly.
  - Replaying any recording marked as not replayable now exits 122 with the
    policy class, where it exited with an ordinary error before.
  - The recording version moves, so recordings made before this change are
    refused by name, and older Hermit binaries refuse recordings made after it
    by name instead of crashing.
  - Library callers: `hermit_replay::spawn_tracer` refuses a configuration
    that is not a replay configuration, before the guest starts.

## 0.5.8

Released 2026-12-04. It summarizes the changes since 0.5.7, about 400
commits.

- Availability: Meta's internal builds pick up 0.5.8 when this change
  lands. A GitHub release tag follows the Reverie repin below. No crates.io
  release is planned yet.
- Until the repin: this release still pins Reverie `dad45e56`, whose static
  Detcore leaf is 0.5.7. Until a follow-up change repins Hermit to Reverie
  0.5.8, the private-static packaging tool refuses Hermit's 0.5.8 leaf
  ("static leaf package identity mismatch"). The workspace build is
  unaffected. Meta's internal build compiles the current Reverie, so it
  already has the Reverie changes that landed after `dad45e56`; a build
  from GitHub gets them when the pin moves.

- The Buck and release builds now compile the opt-in in-guest exec-stop
  launcher (`--in-guest-exec-stop` on the in-guest-trap backend), matching
  the Cargo build. Installations still ship no private runtime package,
  so the flag continues to refuse by name until a qualified package is
  installed.
- `hermit run --no-pin-threads` keeps a run with a timeslice unpinned: Linux
  places the tracer and guest threads and may migrate them, and no CPU is
  reserved. It is for measuring whether a run stays deterministic unpinned.
  Hermit refuses it beside `--pin-threads`, an explicit `--pinned-cpu`, and
  `--cpu-profile host-no-rdrand`. `hermit record start --no-pin-threads` does
  the same for a recording and the replays it runs for `--verify` and
  `--verify-run`.
- Experimental: `hermit run --chaos` can take its timeslice and priority
  draws from an external search tool. `--choice-tape FILE` answers each chaos
  choice point (timeslice lengths, priority redraws, and new threads' and
  processes' starting priorities) from a byte tape, where byte 0 or the end
  of the tape keeps the seeded choice. `--choice-controller SOCKET`
  asks a controller over a Unix socket, one JSON line each way.
  `--choice-record FILE` writes every request and answer as JSON lines
  (`"schema":1`). The same answers give the same run. A controller's refusal
  stops the run as a policy refusal (exit 122). ptrace backend only; the
  other backends refuse the options. See "Choice points for an external
  controller" in docs/USER_GUIDE.md.
- Determinism loss: a run that claims determinism (Hermit's default thread
  sequentialization, with or without `--strict`) and records a determinism
  loss is now refused with exit 122, after the guest's output, which is
  kept. Hermit prints `determinism loss recorded: <reason>` for each reason
  and `HERMIT_POLICY_REFUSAL class=policy-refusal cause=determinism-loss`.
  Before, a plain run exited with the guest's status and said nothing, for
  example after a cross-process `SIGKILL` on the in-guest backends
  (https://github.com/rrnewton/hermit/issues/5459).
  - `--verify` exits 122 with the same class line, where it exited 125 with
    `class=cli-error`. So does `log-diff --verify-json` for a saved
    `--verify-run` directory that recorded a loss, where it exited 125.
  - A `--verify-run` that recorded a loss and ended with a deadlock or a
    virtual timeout keeps that outcome's status, and its record saves the
    loss, so no `--verify-allow` lets `log-diff --verify-json` compare it.
  - A run with `--no-sequentialize-threads` keeps the guest's status and
    prints the losses it records, a partial list (the user guide names the
    known gaps); a run that already failed (`--timeout`, a
    scheduler deadlock) keeps its own status and class line and prints them.
  - `--summary-json` reports `determinism_loss` (`null`, or the reasons and
    their distinct total).

- CPU profile: with no profile named, `hermit run` presents x86-64-v3 where
  the run and host qualify for it and x86-64-v2 everywhere else; name
  `--cpu-profile x86-64-v2` to present the same CPU on every host.
  - A run qualifies on the ptrace backend, with virtual CPUID and no
    `--gdbserver`, on a host that passes `hermit host-capabilities
    --cpu-profile x86-64-v3`. Under a hypervisor, `auto` presents x86-64-v2
    without qualifying the host.
  - The choice puts nothing on stderr, which a run leaves to its guest: the
    profile and why are logged (`--log=debug`), including when a check that
    can change between runs takes x86-64-v3 away, and recorded in the run's
    manifest (`cpu_profile`). A profile chosen by the host is host-drawn, so
    the run leaves a manifest whose rerun presents the same profile, but the
    host-drawn warning does not name it. `--strict` allows it. Refusals of a
    profile a user asked for, or a program declares, are printed as before.
    A `--verify` match states x86-64-v3's residual on stderr only for an
    x86-64-v3 named or declared; for one auto chose by the host, the log has
    it and the manifest records it (`cpu_profile_residual`).
  - A manifest made before the x86-64-v2 change that names no profile
    reruns on the table it was made with, `x86-64-v2-legacy` (below).
  - The e2e runner records which profile each cell attempt's Hermit runs
    presented, copied from their manifests: `cpu-profile.json` per attempt,
    `cpu-profiles.jsonl` and `ci-environment.json` (with the CI image) per
    run, and a last summary line with the totals by profile and reason. An
    attempt without such a manifest is recorded as unresolved, never guessed;
    a replay cell's `record start --verify-run` writes none, so replay rows
    are unresolved by that name. A guest sees no new variable that differs
    between the attempts of its cell.
  - `hermit record start` does not choose by host: it presents x86-64-v2
    unless the program, its interpreter or its C library declares x86-64-v3
    (below). The library's launch functions are unchanged.
  - Hosts whose XCR0 enables MPX (0x1f, 0x21f, 0xff, 0x2ff; Skylake-SP,
    Cascade Lake and Cooper Lake, 0xff without PKU) now qualify for
    x86-64-v3 when the startup probe passes there, where they were refused
    before; default runs on bare-metal MPX hosts therefore present
    x86-64-v3 instead of x86-64-v2 once the probe passes.
- A glibc loader that aborts because the CPU lacks its x86-64 level
  ("Fatal glibc error: CPU does not support x86-64-v3", exit 127) is refused
  by name (exit 122) on the ptrace backend with virtual CPUID
  (<https://github.com/rrnewton/hermit/issues/4695>).
- Scheduling: a thread started by `vfork`, which includes `posix_spawn`,
  `system()`, `popen()`, Go's os/exec and Python's subprocess, is born at the
  default priority, like any other new thread. It used to keep a priority
  ahead of every other thread for its whole life, so a program it exec'd
  that never blocked, such as a helper polling a flag, starved every other
  thread and the run hung. The parent still waits, as on Linux, until the
  child execs or exits; after the exec the child takes its turn with the
  others, so output whose order depends on it can change, for example a
  `posix_spawn` child and its parent each writing a line.
  - Recordings made before this change are refused; see Recordings below.
- CPU profile `x86-64-v2` is now exactly the psABI x86-64-v2 level. Its old
  table, captured on a Broadwell host, also advertised AVX, BMI1, HLE, AVX2,
  BMI2, RTM and ADX, so a guest that trusted CPUID saw x86-64-v3 features
  under that name. The old table remains as `--cpu-profile
  x86-64-v2-legacy`. A manifest or saved run config made before this change
  that names x86-64-v2, or no profile, reruns on the old table; the rerun
  names `x86-64-v2-legacy`, and its manifest records
  `cpu_profile_migration`. A `--cpu-profile` on the command line always
  wins.
- CPU profile `auto` also reads the x86-64 level that the glibc C library
  beside the program's interpreter declares (`libc.so.6`, which no exec
  loads). Where only the C library declares x86-64-v3, as CentOS Stream
  10's does, `hermit run` and `hermit record start` treat it as the
  program's declaration: x86-64-v3 where the run and host can carry it, and
  a refusal by name (exit 122) where they cannot, instead of x86-64-v2 and
  glibc's own abort. Before, `hermit record start` could not record such a
  program under the default profile. Where the guest sees the host's CPU
  (`--no-virtualize-cpuid`, `--namespace-only`, a backend that does not trap
  CPUID), the declaration does not decide.
- x86-64-v3 host qualification:
  - Several Hermit processes started at once on a qualifying host, sharing
    a runtime directory, now share one qualification, where each could
    refuse and fall back to x86-64-v2. A refusal is shared for one minute,
    and a refusal that cannot change between runs is cached per host, as a
    pass is, so a refusing host no longer repeats the probe, which takes
    seconds, in every process.
  - The refusal "XINUSE is not stable across a host FPU reload" names the
    host's CPU and microcode revision.
  - `hermit host-capabilities --cpu-profile <profile> --json` prints one JSON
    verdict (`schema`, `profile`, `qualified`, `refusal`, and for a
    qualified x86-64-v3 host the probe's report). The exit status is
    unchanged: 0 when qualified, 122 when refused.
  - A replay-only `hermit record start --verify-run DIR --verify-replay-of
    FIRST` of an x86-64-v3 recording qualifies the host before the replay's
    container starts. Qualifying inside the container shifted the replay's
    thread ids, and the replay diverged.
- Unknown syscalls: a guest syscall number newer than Hermit's syscall
  table gets a deterministic `ENOSYS`, even where the host kernel implements
  it, and `--strict` refuses the run, naming the number (exit 122). Before,
  the ptrace backend let the host kernel run it, and the KVM backend failed
  the run. On kernels that handle 335 (`uretprobe`) and 336 (`uprobe`)
  before seccomp, the ptrace backend cannot intercept those two numbers, and
  the guest gets the kernel's answer.
- `--strict` refuses two options it used to accept, before the guest starts
  and with exit 122 (`HERMIT_POLICY_REFUSAL class=policy-refusal`):
  `--no-virtualize-time`, whose clock calls return host time, and
  `--debug-futex-mode=external`, which admits a sibling's `FUTEX_WAKE` at a
  host-timed instant. Every launch, the library's included, refuses
  `--untrap-passthrough-syscalls` off the ptrace backend and beside
  `--happens-before`. `hermit run` reports that option's four typed
  refusals (off the ptrace backend, beside `--happens-before`, without RCB
  time, beside a preemption record) with exit 122 and the policy-refusal
  line, where they exited 125 (`class=cli-error`). Its conflicts with
  `--strict`, `--namespace-only` and `--verify-run` still exit 125.
- Unmonitored startup: without the exec-stop loader route, the in-guest
  backends (`liteinst`, `in-guest-trap`) start the guest through
  `LD_PRELOAD`, so its loader and constructors run before Detcore is armed.
  Such a run now prints a `WARNING` saying so, and `--summary-json` and
  verification reports state `startup_unmonitored`. The new `hermit run
  --require-first-instruction` refuses (exit 122, `startup-unmonitored:
  ...`) every route not known to intercept the guest from its first
  instruction. ptrace, KVM and the exec-stop loader route on
  `in-guest-trap` are known to.
- `--verify`: when the two runs diverge because a host file was proven
  replaced during them, `hermit run --verify` reruns the pair once and
  reports the second pair's verdict, listing the first pair under
  `discarded_attempts` in its report. A second such change, and every other
  outcome, stands.
- Frozen `/etc` files: Hermit freezes `/etc/group` and `/etc/ld.so.cache`
  so that a guest reads one copy all run, but it bound each copy over the
  host's file. When the host's package manager renamed a new file over it,
  as `ldconfig` does many times an hour on managed hosts, the bind came
  loose and the guest silently read the host's new file. `hermit run`,
  `record` and `replay` now mount a private staged copy of `/etc`, which no
  host rename reaches. If a staged entry, such as the nscd directory, is
  replaced while the container is set up, setup retries with a fresh
  snapshot, up to five attempts, and prints a line for each retry.
- Image mode (`--image`) is supported, no longer a prototype. The user guide
  documents it and its gaps: no writable layer; only `Env`, `WorkingDir`,
  `Cmd` and `Entrypoint` are taken from the image config; no `/dev/shm` or
  sysfs.
  - `--bind` is a Docker `-v` bind at any guest target, in host and image
    mode: `SRC`, `SRC:DST`, and `SRC:DST:ro` or `:rw`. Before, a bind outside
    the guest's `/tmp` and private `/dev/shm` printed a warning and mounted
    nothing. An invalid bind is now an error.
  - `--mount` bind and tmpfs mounts work with `--image`, which refused them.
    A target is inside the read-only root. An unsupported type, a symbolic
    link on the way to the target, or a path Hermit manages is refused by
    name before the guest starts.
  - A run's manifest records the image that ran: its source, content
    identity, OCI manifest digest and image ID. A rerun refuses an image
    whose identity no longer matches.
  - An image layer whose tar entries have absolute names now loads, mapped
    under the image's root, where it was refused. A layer may expand to
    8 GiB, up from 4 GiB; the limit for the whole image stays 8 GiB.
- File times: creating, removing or renaming a name (`creat`, `open` with
  `O_CREAT`, `mkdir`, `mknod`, `symlink`, `link`, `unlink`, `rmdir`,
  `rename` and their `*at` forms) sets each changed directory's modification
  time to the virtual now, and gives the new object that time too, as Linux
  does. Before, a directory's mtime never moved and a new object read the
  epoch, which `make`, `rsync` and `find -newer` notice.
- `stat` block counts no longer come from the host's filesystem: a regular
  file has `ceil(size/4096)*8` blocks, a symbolic link follows ext4's rule
  (0 below 60 bytes, else 8), FIFOs, sockets and devices have 0, and
  `st_blksize` is 4096. On ext4 the host's count could differ between the
  two runs of one `--verify`. Sparse files now count as dense: `du` shows
  the rounded size, and GNU tar `--sparse` writes dense members.
- `FS_IOC_GETVERSION`: on the ptrace backend, with file metadata
  virtualized and guest threads sequentialized, a guest reads the inode
  generation of Hermit's virtual inode, so two runs read the same value and
  a recreated file gets a new one. It passed through to the host, so a
  program that reads it (rr's `ioctl_fs` test, for one) diverged under
  `--verify`. The call reaches the host only on ext, btrfs, XFS and tmpfs
  file systems; on any other, on other backends and with unsequentialized
  threads, it is refused. `FS_IOC_SETVERSION` fails with `ENOTTY` without
  reaching the host.
- `/proc`:
  - Detcore parses `/proc/<pid>/stat`, `statm`, `status`, `io`, `sched` and
    `fdinfo` and rewrites their fields, where it used to edit their text. A
    file it cannot parse stops the run by name (exit 122); with
    `--allow-unsupported-syscalls` the read fails with `EIO` instead. A
    `status` line newer than Hermit knows is dropped and counted in the run
    summary.
  - Run as root, Hermit no longer lets the guest own the host's `/proc`: an
    `O_NOATIME` open, `F_SETFL O_NOATIME` and `F_SET_RW_HINT` there answer
    `EPERM`, as on every other host.
  - `/proc/<pid>/fdinfo/<fd>` for a descriptor that holds a lock (a record
    lock, an OFD lock, a `flock` or a lease) shows the lock lines as Linux
    prints them, with the host's values replaced, where every strict ptrace
    run stopped by name. This covers the reader's own descriptors, under
    sequentialized threads (the default). Where Detcore cannot vouch for a
    line, the read still stops by name.
- sysfs: where Detcore answers CPUID from a virtual table (a default
  `hermit run`), `/sys/devices/system/cpu/cpuN` has no `cache` directory, as
  Linux has none for a CPU whose CPUID leaf 4 lists no cache. Before, the
  host's directory showed through, so builds that tune code from it differed
  between hosts. It stays the host's under `--cpu-profile host-no-rdrand`,
  `--no-virtualize-cpuid`, a backend that does not trap CPUID, and record
  and replay.
- Signals: `rt_sigpending` leaves out a signal copy that Linux discarded
  when it was sent, which the host still queued for the traced guest, and no
  longer writes past a short buffer. An invalid `rt_sigtimedwait` timeout
  returns `EINVAL`, as on Linux, where it crashed Hermit.
- Sockets: a blocking send or receive on a socket with `SO_SNDTIMEO` or
  `SO_RCVTIMEO` fails with `EAGAIN` when the timeout passes, where it could
  wait forever, and `recvmmsg` with a timeout Linux cannot use fails with
  `EINVAL`. A port-0 `bind` no longer fails with `EADDRINUSE` on a
  just-released ephemeral port that the host still holds in `TIME_WAIT`.
  `NETLINK_AUDIT` status replies have the host's auditd pid and counters
  zeroed, and audit write requests are refused by name.
- `pidfd_getfd`: on the ptrace and KVM backends, a call whose pidfd names
  another live process now returns a duplicate of that process's
  descriptor, captured from its live descriptor table, as Linux does.
  Hermit 0.5.7 returned `EOPNOTSUPP` there. Backends without that channel
  are under "Incompatible changes" below.
- autofs: since Linux 6.19, a lookup of a missing name under an autofs mount
  answered `EPERM` in Hermit's container. It answers `ENOENT`, as on Linux.
  A real key that only the host has mounted loops to `ELOOP`, which Hermit
  explains once on stderr.
- KVM:
  - `waitid(P_PIDFD)` for a child is answered from Detcore's own model.
  - A signal to another guest process, or a process-directed signal to the
    sender's own multithreaded process, is delivered in the sender's turn
    wherever Detcore can order the delivery Linux makes, and refused by name
    with no effect elsewhere. Before, every such signal was refused.
  - `execve` finds its file as Linux does: no `PATH` search, a relative name
    from the working directory itself, and Linux's errors for a file without
    execute permission, a directory, a FIFO or a device. The program
    interpreter, and paths below `/proc/self/fd/<n>`, resolve in the guest's
    view.
  - A forked child whose `rt_sigreturn` frame the backend refuses dies by
    `SIGSEGV` and its parent can reap it, where the whole run stopped with
    an internal error. In a multithreaded child it is refused by name
    (exit 122).
  - Hermit no longer waits for the kernel to destroy each guest process's VM
    (15 to 90 ms each, measured on one host): a helper process closes it.
  - An `madvise` that discards pages or changes their flags, and every
    `mlock`, `mlock2` and `mlockall`, no longer asks the backend for the
    whole memory map, which on KVM walks every guest page. That read raised
    a Rust hello-world's KVM verification from a median of 4.99 to 29.16
    CPU-seconds. Where some mapping cannot be described (a mapped file whose
    name cannot be read, for example), such a call still marks the range it
    touched, so `/proc/PID/smaps` renders once every mapping can be
    described again, where it was refused.
- aarch64 (ptrace): a restart code that Detcore answers (`ERESTARTSYS` and
  the like) no longer reaches the guest as errno 512-516. The kernel turns
  it into a restart or `EINTR`, as on x86-64. Where the kernel cannot, the
  run is refused by name (exit 122), or the guest gets `EINTR` under
  `--allow-unsupported-syscalls`. A signal that interrupts a call with a
  temporary signal mask (`ppoll`, `pselect6`, `rt_sigsuspend`) reaches
  Detcore at its own stop. The LSE atomics rewriter refuses a file whose
  executable section ends past the top of the address space, and protects
  rewritten code from reads through executable bytes that no section covers.
- Fixes:
  - A guest whose thread or process name is not valid UTF-8 no longer ends
    the run with an internal error when it blocks, and under
    `--namespace-only` its `kill(0, sig)` is no longer refused with `EPERM`.
  - A signal that interrupts Detcore's sizing of a new pipe no longer
    refuses the run ("cannot pin scheduler-managed pipe"); the call is
    retried.
  - `hermit analyze` no longer fails its replay self-check
    (`class=replay-not-reproducible`) on a capped record whose slices never
    ran past `--max-timeslice`.
  - `--pid-base` no longer refuses a free range because tasks in another PID
    namespace use those numbers.
  - With `--no-namespace`, Hermit's check of the host's legacy `clone` no
    longer fails with `EFAULT`. It gave the kernel an unwritable pidfd
    address, so a run that required chosen guest process IDs (`--pid-base`,
    `--strict`, or a replay of a record made with them) was refused, and
    other runs took host IDs with a warning.
  - `hermit run --image=IMAGE` with no program now runs the image's
    Entrypoint and Cmd, where it panicked while the default
    `--cpu-profile auto` chose a CPU profile. With neither a program nor an
    image, `hermit run` refuses by name ("no guest program given; pass a
    program after `--`"), where it panicked the same way. When the image
    sets an Entrypoint and a program is given, the automatic profile now
    reads the Entrypoint's binary, the one the guest runs first, so such a
    run's CPU profile, and its guest-visible CPUID, can differ from earlier
    releases.
  - `/proc/net/netlink` and `/proc/net/unix`: when the host kernel printed
    either table in a layout Hermit did not recognise (Linux 7.4-rc3 prints
    both differently), the guest read the host's table unchanged, socket
    addresses and inodes included. On Linux 7.1.3 the same happened for a
    unix socket with a reference count from 10 to 15, because upper-case
    hexadecimal was not accepted. Hermit now accepts the layouts both
    kernels print and serves socket addresses as zeros and inodes as 0,
    under the 7.1.3 header, so the guest sees the same table on either
    kernel. Any other row refuses the table by name, which stops the run;
    with `--allow-unsupported-syscalls`, reads of that table fail with
    `EIO`. The error catalogue names the two formats.
  - `poll`, `ppoll`, `dup2`, `dup3` and `fcntl` with `F_DUPFD` or
    `F_DUPFD_CLOEXEC` now check the guest's own `RLIMIT_NOFILE`, the limit
    its `getrlimit` reports, where the host's limit decided. On a host with
    a higher limit, a `poll` on more entries than the guest's limit got the
    host's answer where Linux gives `EINVAL`, and a `dup2` or `dup3` target,
    or an `F_DUPFD` minimum, at the guest's limit could succeed. They now
    fail as on Linux: `EINVAL` for the count and for `F_DUPFD`, `EBADF` for
    the `dup2` or `dup3` target.
  - `/proc/net/tcp`, `tcp6`, `udp` and `udp6`: a row Hermit did not
    recognise sent the whole table to the guest unchanged, host socket
    inodes and kernel socket pointers included. On Linux 7.1.3 one
    `TIME_WAIT` or `SYN_RECV` row was enough, and Linux 7.4-rc3's literal 0
    socket pointer did the same. Hermit now recognises each table by its
    exact header and accepts only the rows both kernels print, serving
    inodes as 0 and pointers as zeros as before. Any other row refuses the
    table by name, as for `/proc/net/netlink` above. The error catalogue
    names the four tables and the `inet` format. Read through
    `/proc/self/net` or another per-process spelling, these tables still
    reach the guest unchanged.
  - `--watch`: a task that reused the thread ID of a thread that had
    exited inherited that thread's watch state: its arm boundary, the hit
    budget it had spent and its armed coverage interval. Each thread's
    watch state now ends with the thread, and a task that reuses the ID
    starts afresh. A thread other than the leader that calls `execve` keeps
    its state when it takes the leader's ID, so its hit budget is not reset.
  - `unshare`: every call failed with `EPERM`, including `unshare(0)`,
    which succeeds on Linux and changes nothing, and a mask with a bit
    `unshare` does not accept, which Linux refuses with `EINVAL`. Hermit now
    checks the flags first, as Linux does; flags that ask for a new
    namespace still meet the container's named refusal.
  - aarch64 load/store-exclusive census: an executable section whose type
    is not `SHT_PROGBITS` lost its mapping-symbol split, so bytes marked as
    data (`$d`) were scanned as code and a loop-shaped constant table could
    count as an exclusive pair. The split is now kept whenever valid mapping
    symbols mark a section; outside `SHT_PROGBITS` the pairs found are
    labelled unverified.
- `hermit-verify chaos-stress --jobs N` runs up to N iterations at once
  (default 1, the sequential search). Each iteration draws its own seed, and
  output lines are tagged by iteration.
- Audited runs: `hermit run --audit=DIR --image=IMAGE -- PROGRAM` runs the
  program once as a strict image run on the ptrace backend and writes a
  record of its whole output to DIR: the run's manifest, a listing of
  every path the guest could write, and the written files themselves.
  `hermit reproduce DIR` checks that record, reruns it, and prints
  REPRODUCED or names the first difference. Without `--epoch`, the clock
  starts at 2026-01-01T00:00:00Z.
- Building from source: the Cargo manifests depend on the Reverie crates by
  path into the `reverie` submodule, whose commit is the one Reverie pin, so
  a build needs that submodule checked out. The open-source compiler pin
  moves from nightly-2026-07-12 to stable 1.97.1. A fresh open-source
  checkout can evaluate the shared BUCK files with public Buck2: the shim
  layer they load through is complete, and bootstrap carries a pinned
  Reindeer patch.
- The other 340 commits changed tests, CI, validation tooling,
  documentation, formatting, build plumbing, pins or internal code with no
  effect a user sees, or fixed or undid changes made earlier in this cycle.

Incompatible changes:

- In-guest runtime: Hermit and its in-guest runtime
  (`libdetcore_liteinst.so`) check one protocol revision, which moves from
  57 to 64, so a 0.5.7 runtime and a 0.5.8 Hermit refuse each other by
  name.
- Recordings: the recording version moves from 0x1a0 (0.5.7) to 0x1aa,
  and a replay requires an exact match. Hermit 0.5.8 refuses a recording
  made by 0.5.7 or by an earlier development build (`Version mismatch`),
  and Hermit 0.5.7 refuses a 0.5.8 recording by name. A manifest or saved
  run config made by 0.5.7 still reruns on the table it was made with
  (`x86-64-v2-legacy`).
- Manifests and saved run configs: Hermit writes
  `hermit-recording-manifest/v3` and `hermit-run-config/v2`, which Hermit
  0.5.7 refuses by name. Hermit 0.5.8 still reads the earlier schemas.
- Default CPU: with no `--cpu-profile`, `hermit run` now presents
  x86-64-v3 where the run and host qualify, and x86-64-v2 elsewhere, so the
  CPU a guest sees by default can differ between hosts. Hermit 0.5.7
  presented x86-64-v2 unless the program or its interpreter declared
  x86-64-v3. Name `--cpu-profile x86-64-v2` for the same CPU on every host;
  that name is now the psABI x86-64-v2 table (next item).
- CPU: `--cpu-profile x86-64-v2`, and `auto` where it presents x86-64-v2,
  no longer advertise AVX, BMI1, HLE, AVX2, BMI2, RTM or ADX. Name
  `x86-64-v2-legacy` for the old table.
- Image mode: when the image sets an Entrypoint and a program is given,
  `--cpu-profile auto` now reads the Entrypoint's binary, so the CPU
  profile, and the guest-visible CPUID, can differ from 0.5.7.
- Syscalls: on the ptrace backend, a number newer than Hermit's syscall
  table returns `ENOSYS`, where the host kernel ran it.
- Exit statuses: `--strict` beside `--no-virtualize-time` or
  `--debug-futex-mode=external` exits 122 before the guest starts, where the
  run went ahead. `hermit run --untrap-passthrough-syscalls` refused off the
  ptrace backend, beside `--happens-before`, without RCB time or beside a
  preemption record exits 122, where it exited 125.
- Library launches: `--untrap-passthrough-syscalls` off the ptrace backend
  or beside `--happens-before` is now refused; Hermit 0.5.7's library
  accepted both.
- Reports: `--summary-json` and verification reports gain fields
  (`determinism_loss`, `startup_unmonitored`, `discarded_attempts`), so a
  consumer that hashes their bytes sees a change for an unchanged run.
- `FS_IOC_GETVERSION` is refused off the ptrace backend, with
  unsequentialized threads, and on file systems other than ext, btrfs, XFS
  and tmpfs, where it reached the host. `FS_IOC_SETVERSION` fails with
  `ENOTTY`.
- `pidfd_getfd` on LiteInst and in-guest-trap, and on the DBT and SaBRe
  backends that hermit-dynamorio and hermit-3rdparty-patching register: a
  call whose pidfd names another live process now ends the run with a named
  refusal, where Hermit 0.5.7 returned `EOPNOTSUPP` to the guest. With
  `--allow-unsupported-syscalls`, the guest still gets `EOPNOTSUPP`.

Known limitations:

- pidfds on LiteInst and in-guest-trap, and on the DBT and SaBRe backends:
  0.5.8 checks that a pidfd still names the process it was opened for, but
  on these backends the check does not detect a process number that was
  reaped and then reused. This is no worse than 0.5.7, and a fix follows
  after this release.

## 0.5.7

Release for the 2026-11-11 fbsource import. It pins Reverie 0.5.7
(`8143cbd8`) and summarizes the changes since 0.5.6.

- KVM `smaps`: Detcore renders `/proc/<pid>/smaps` for every mapping in the
  backend's memory map. Before, it rendered the initial stack and refused
  the read at the first other mapping.
  - `VmFlags` come from the flags the backend gives each mapping, named in
    Linux's bit order.
  - `THPeligible` follows Linux's rules. For a file on overlayfs or tmpfs
    it is the host kernel's answer for a mapping of the same file, which
    Reverie 0.5.7 asks for. In an address space that called
    `PR_SET_THP_DISABLE` it is 0.
  - What no fact decides is still refused by name, for example a mapping
    that `madvise` advice or `mlock` changed.
- KVM speed: with Reverie 0.5.7, a guest's file `mmap` no longer makes the
  backend read its whole `/proc/self/mountinfo`. Two KVM runs of a git
  workload in a container with 886 mounts had spent 1.81 s of their 6.28 s
  on those reads.
- KVM signals: Detcore answers a signal sent to a target that is not live
  (a zombie, a reaped process or an exited thread) from its own model of
  the run, at the sender's turn, instead of forwarding it to the backend.
  `tgkill`, `tkill` and `rt_tgsigqueueinfo` to a zombie leader answer 0, as
  on Linux, where they answered `ESRCH`, and an invalid signal number sent
  to a reaped process answers `ESRCH`, where it answered `EINVAL`.
  `rt_sigqueueinfo` and `pidfd_send_signal` to a zombie now answer from the
  same model, after Linux's siginfo checks. ptrace still leaves these sends
  to the kernel.
- In-guest SIGALRM: on `--backend in-guest-trap` with guest SIGALRM handlers
  admitted (the per-run opt-in `REVERIE_LITEINST_SIGALRM_HANDLERS=1`, with
  site patching off), a handler without `SA_RESTART` now interrupts a
  blocking read of a pipe that only guest processes hold, as on Linux. The
  read returns `EINTR` after the handler runs; data or EOF that arrived
  first is returned first; a child's exit interrupts nothing. Before, every
  such read was refused with `EOPNOTSUPP`.
  - These reads are still refused with `EOPNOTSUPP`, and a warning names
    the reason: under an `SA_RESTART` handler; of a named FIFO or the
    container's stdio; under any recording or replay; after a descriptor
    may have left the guest; and wherever Hermit cannot prove the pipe's
    status flags current, such as after another process changed them
    through a forked copy, or after the pipe end was sent or received over
    `SCM_RIGHTS`.
  - If what admitted a read stops holding before the read ends, the run
    stops with exit 122 and `HERMIT_SIGALRM_PIPE_STATUS_DIVERGED` or
    `HERMIT_SIGALRM_PIPE_AUTHORITY_REVOKED`, and the guest sees no result.
- `--verify` and `--strict`: the CPU identity in verification reports and
  in the refusal of an inexact branch counter now comes from reading only
  the first processor's block of `/proc/cpuinfo`: one 4 KiB read, where the
  whole file on a 316-CPU host is 617,230 bytes and about 2 ms of CPU.
- Pinned CPUs: at `--log=info` a pinned run logs one `pinned CPU placement`
  line with its CPU, how it holds it (reserved, kept, shared or
  unreserved), and whether its reservation coordinates through a host lock
  directory or only within its network namespace.
- Buck: the 30 BUCK files and 3 `.bzl` files that Hermit shares with
  fbsource were brought in line with fbsource's copies; the open-source shim
  supplies stand-ins for the internal `.bzl` files they load. Release targets are defined in
  `hermit-cli/release_alias.bzl`, and targets that need internal-only inputs
  are marked broken-in-oss. The registry release projection now sets
  `build-identity` in hermit-cli's Cargo manifest only.
- Packaging: the `oss_cargo/` manifest copies are retired. Each crate's
  `Cargo.toml` exists once, at its crate path.
- Align every first-party package and internal requirement at 0.5.7, and
  pin Reverie 0.5.7.

Incompatible changes:

- In-guest runtime: Hermit and its in-guest runtime
  (`libdetcore_liteinst.so`) check one protocol revision, which moves from
  56 to 57, so a 0.5.6 runtime and a 0.5.7 Hermit refuse each other by
  name.

## 0.5.6

Release for the 2026-11-10 fbsource import. It pins Reverie 0.5.6
(`f2129d99`) and summarizes the changes since 0.5.5.

- No NUMA: Detcore presents a kernel built without NUMA on every backend.
  The deterministic virtual machine has one memory node.
  - The six memory-policy system calls (`set_mempolicy`, `get_mempolicy`,
    `mbind`, `migrate_pages`, `move_pages` and `set_mempolicy_home_node`)
    fail with `ENOSYS`.
  - These do not exist: `/proc/<pid>/numa_maps`, `/sys/devices/system/node`,
    `/sys/bus/node`, memory tiering's sysfs directories, and the NUMA and
    memory-policy tunables under `/sys/kernel/mm`.
  - A device on the pci, platform, cxl, dax, nd or vmbus bus has no
    `numa_node`, whatever path reaches it.
  - `/proc/vmstat` and `/proc/zoneinfo` leave out the NUMA counters.
  - `/proc/<pid>/sched` leaves out NUMA balancing's lines.
  - `Mems_allowed` prints as `1`.
- sysfs paths: Detcore walks each looked-up path as Linux does, and decides
  every pathname call by the object the walk reaches. A symbolic link or a
  `..` no longer reaches an object the machine does not have.
- sysfs seeks: a seek on a rendered sysfs attribute measures the end from the
  attribute's size, as Linux does. A seek past the largest file offset fails
  with `EINVAL`.
- LiteInst: on in-guest LiteInst, a `pause()` or `nanosleep()` wakes only for
  a signal the guest catches and has not blocked, as on Linux. Before, an
  ignored `SIGCHLD`, or a timer signal that the guest ignored or blocked,
  ended the sleep with `EINTR`, and no handler ran.
- Signals: suppose a `SIGALRM` comes due while a single-threaded process with
  a handler waits in a pipe read. Detcore now delivers it deterministically:
  - if no data has arrived, the read returns `EINTR`;
  - otherwise the read completes, and then the handler runs.
  Record and replay cover it. Before, the run recorded a determinism loss.
  This covers `SIGALRM` and pipe reads only.
- Signals: Detcore picks the thread that takes a kernel-sent process signal,
  such as a child's exit `SIGCHLD` or a timer's signal, by the mask each
  thread has in force, as Linux's `complete_signal` does. The temporary mask
  of a `ppoll`, `pselect6` or `sigsuspend` call counts as the thread's mask.
  - KVM: Detcore now makes this choice, as it already did on ptrace. Before,
    the backend chose the thread, or none. Detcore also reads each sleeper's
    signal mask and dispositions on KVM, so by default a queued plain sleep
    registers at the first scheduler pass, as on ptrace
    (`--sleep-registration`).
  - ptrace: a signal that Linux discards when it is sent, because the guest
    ignores it and has not blocked it, no longer reaches a handler the guest
    installs later. Under ptrace the kernel queues such a signal anyway.
  - `--debug-futex-mode=polling`: a futex wait that a caught `SIGCHLD`
    reaches ends with `EINTR` when the child exits, as in the default precise
    mode and on Linux. Before, Hermit held the signal until the wait returned.
  - Known gaps on KVM: a POSIX timer whose signal is not `SIGALRM` still
    reaches no thread (https://github.com/rrnewton/hermit/issues/4995), and
    one case with a busy worker thread differs from Linux
    (https://github.com/rrnewton/reverie/issues/1300).
- Chaos: `--chaos-timed-wait-spread=FACTOR` wakes each sleep, and each futex
  wait with a timeout, after a seeded fraction of the other threads'
  progress, drawn log-uniform between 1/FACTOR and FACTOR. A race decided by
  a sleep against concurrent work can then change order between seeds. The
  waiter never observes less than the time it asked for, and a fixed seed
  reproduces the run; recorded schedules store the value and the seed. It
  needs `--chaos` and the ptrace backend. Poll, epoll and select timeouts and
  signal timers are not spread.
- Pinned CPUs: a run pinned to one CPU now says so before the guest starts
  when that CPU is shared with another Hermit run, cannot be reserved, or is
  reserved only within its network namespace, with a `hermit: warning:
  cpu-shared:`, `cpu-unreserved:` or `cpu-netns-only:` notice.
  `hermit run --pinned-cpu=refuse` or `--pinned-cpu=wait[:SECONDS]` refuses
  or waits instead of sharing (`share` is the default). A reservation also
  locks a file under `/dev/shm/hermit-pinned-cpu`, so runs in different
  network namespaces that share that directory see each other's
  reservations. `hermit run`, `hermit replay` and `hermit record start` take
  `--pinned-cpu-dir` and `--pinned-cpu-notice=on|off`.
- LiteInst: the in-guest runtime no longer allocates on the guest's heap
  before `main`. Its dispatch-stack list had registered a glibc thread-exit
  destructor at the first dispatch.
- Build: Detcore and the hermit-run library compile for aarch64 Linux. This is
  compile support only; x86_64 behaviour is unchanged.
- Align every first-party package and internal requirement at 0.5.6, and pin
  Reverie 0.5.6.

Incompatible changes:

- Recordings: the record format moves from `0x19e` to `0x1a0` and must match
  exactly, so 0.5.5 recordings are refused.
- A guest's memory-policy system calls fail with `ENOSYS`. 0.5.5 emulated one
  node for `get_mempolicy` and `move_pages`.

## 0.5.5

Release for the 2026-11-09 fbsource import. It pins Reverie 0.5.5
(`e39f78dd`) and summarizes the changes since the 0.5.4 alignment.

- Packaging: the core keeps the ptrace, KVM, LiteInst and in-guest-trap
  backends. DynamoRIO (DBT) moved to hermit-dynamorio, and SaBRe and e9patch
  to hermit-3rdparty-patching. `--backend` refuses their names instead of
  substituting another backend, and an outside crate can register a backend
  through `hermit::app::backend_hook`.
- Record/replay: replay is strict by default. A schedule replay stops at its
  first desync with `ERROR HERMIT_REPLAY_DESYNC` and exit 125. A difference
  only in polling phase, with matching guest state, resyncs. Schedules and
  preemption records name their branch-counter identity, and they are refused
  before the guest starts where the run cannot execute them. A replay names
  the host files that changed since the recording.
- ptrace and Detcore: programs that contend priority-inheritance mutexes or
  signal a multithreaded process now run instead of being refused.
  Descriptors received over `SCM_RIGHTS` are tracked, recorded and replayed
  instead of failing with `EBADF`. The CPU-time clocks and `clock()` report
  Detcore's CPU accounting instead of virtual wall time.
- Isolation and /proc: every run gets a private `/dev/shm`, its own IPC
  namespace and a private `/dev/mqueue` (`--bind /dev/shm` keeps the host's).
  `/proc/<pid>/stat` and `schedstat` show Detcore's CPU accounting instead of
  zeros, and Detcore renders `statm`, `io`, `arch_status` and
  `/proc/diskstats` itself on every backend.
- KVM: the preemption timer is on, and a late timer event refuses the run, as
  on ptrace. Detcore serves other guest processes' `/proc/<pid>` directories,
  `stat`, `comm`, `cmdline` and `environ`, so `ps`, `pgrep` and `pkill` see
  them. Detcore now decides `flock(2)` itself on every backend: KVM no longer
  refuses it, and a blocking `flock` waits instead of being refused.
- CPU profile: `--cpu-profile` defaults to `auto`. That presents x86-64-v2
  unless the executable or its program interpreter declares x86-64-v3, and
  then v3 on a host that qualifies. A guest that declares more than its
  profile presents is refused (exit 122). Replays and manifest reruns use the
  recorded profile.
- Chaos: `hermit record start --chaos --seed=N` records chaos schedules.
  `--chaos-timeslice-range=MIN..MAX` draws each slice's mean log-uniformly
  from a range, `--chaos-instruction-offset=N` lets a preemption land inside
  straight-line code, and `--virtual-cpus=N` (1 to 128) presents N CPUs so
  that thread pools start N workers.
- `hermit analyze`: `--prefix-search` localizes failures that depend on
  events only the failing run made, and the report names the racing system
  calls whose order flips. `--time-budget` and `--trial-budget` stop with a
  partial report that `--resume` continues. The workspace is removed on exit
  unless `--keep-tmp` is given.
- OCI images: `hermit run --image` reads images from podman's local store
  instead of pulling them through buildah, and takes the default program from
  the image's Entrypoint and Cmd. It runs on KVM as well as ptrace, and it
  accepts digest-verified `oci-dir:` layouts and `docker-archive:` tarballs.
  `hermit oci prune` removes unreferenced rootfs caches.
- aarch64 and Android: Hermit builds and runs on aarch64 Linux with the
  ptrace backend. `--rewrite-exclusives` rewrites load/store-exclusive retry
  loops into single LSE atomics, whose retries would otherwise shift
  preemption points. As root, a `--no-namespace` run chooses its guest
  process IDs from a base (`--pid-base`), and an Android guest reads a frozen
  copy of the system property area.
- Removed `scripts/update_spreadsheet.rs`: its inputs no longer exist (no
  `hermit_syscalls.csv` in the tree, and the v1 `../detcore` layout it assumed
  is gone), and nothing referenced it. Restore with `git show
  37ac767f2fe0529eb936bf6771c760fbd3a1185c^:scripts/update_spreadsheet.rs`.
- Align every first-party package and internal requirement at 0.5.5, and pin
  Reverie 0.5.5.

Incompatible changes:

- Recordings: the record format moves from `0x186` to `0x19e` and must match
  exactly, so 0.5.4 recordings are refused. So are schedule and preemption
  files that carry no branch-counter identity.
- Replay: the first desync, including a soft one, ends the replay with exit
  125. `--die-on-desync` is now a hidden no-op that prints a warning.
- `--backend=dbt`, `sabre` and `e9patch` are refused, and the `dbt`, `sabre`,
  `e9patch` and `third-party-backends` Cargo features are gone.
- A guest that talks to host processes through `/dev/shm` now needs
  `--bind /dev/shm`. `--namespace-only` guests no longer reach host System V
  and POSIX message-queue objects.
- The CPU profile default, for the CLI and for `Config::default()`, is `auto`
  instead of x86-64-v2.
- `hermit run --image` never pulls. Fetch first with `hermit oci pull` or
  `podman pull`.

## 0.5.4

- Package-version alignment for the native import
  ([5f53234f](https://github.com/rrnewton/hermit/commit/5f53234fbb0129114a34de8cb06dfdd7cde5d194)).
  Changes made between the 0.5.3 snapshot and this alignment have no entries
  of their own.

## 0.5.3 (Development snapshot)

- Read the calling process's `/proc/.../cmdline` from its current argument
  memory on ptrace and KVM, including rewritten arguments, thread aliases and
  positioned reads. Reading another process's command line remains a KVM gap.
- Freeze `/etc/ld.so.cache` inside each container when the host has one, so a
  package installation cannot replace the dynamic linker's cache mid-run.
- Reduce temporary allocations in syscall forwarding when no record/replay
  tool is active, while retaining the record/replay tool path for recordings.
- Allow the Redis integration workloads to use explicitly declared
  `redis-server` and `redis-cli` executables through `HERMIT_PREPARED_REDIS`,
  rejecting invalid declarations before starting either executable.
- Preserve interruption and exit requests through cleanup in the experimental
  private-runtime build and packaging tools.
- Align Hermit's package requirements and runtime source identities with the
  matching Reverie 0.5.3 snapshot.

[Selected source](https://github.com/rrnewton/hermit/commit/8d924a294e49a941b3a9c19e08e6bc86363d04ce).

## 0.5.2

- Fix `cargo install hermit-run` when dependency resolution selects libc
  0.2.190 or later.
- Restore `hermit-detcore` builds for wait and queued-signal handlers with
  libc's new `siginfo_t` layout.
- Restore `hermit-replay` builds for SIGPIPE delivery with that layout.
- Republish only `hermit-detcore` and `hermit-replay` at 0.5.2; `hermit-run`
  and the other crates remain at 0.5.0 and accept the compatibility update.
- Keep the locked 0.5.0 installation path usable with libc 0.2.189 and
  preserve the signal bytes presented to the guest.

[Release details](https://github.com/rrnewton/hermit/blob/v0.5.2/docs/releases/0.5.2.md).

## 0.5.1 (Development snapshot)

- Add `--cpu-profile=host-no-rdrand` for intercepted host CPU features with
  hardware randomness hidden. This requires ptrace, CPUID faulting and virtual
  time; results depend on the host CPU model and it is refused for record/replay.
- Add `--signal-at=turn=N:SIGNAL` to send a catchable signal to the run's root
  process after a committed scheduler turn. Supported on ptrace, including
  e9patch preprocessing; unsupported execution modes refuse the option.
- Add `--work-span-report=<path>` to report schedule work and critical-path
  estimates, with the unmodelled dependencies listed in the report.
- Add `--strict-schedule-boundaries` for recording and checking software slice
  boundaries during strict trace replay. Refuse legacy schedules in this mode,
  mismatches, incomplete replays and unrecorded branch fragments.
- Recognize random devices by device identity, including aliases of
  `/dev/random` and `/dev/urandom`, so deterministic reads also cover those
  spellings during record/replay.
- Include stat-family output hashes and decoded metadata fields in INFO I/O
  logs, allowing a metadata divergence to be located at the producing syscall.
- Resolve relative guest program paths before `hermit-verify` changes working
  directory, while preserving bare program names as guest `PATH` lookups.
- Name the CLI Cargo package `hermit-run`, retaining `hermit` as the installed
  executable and Rust library name.

[Selected source](https://github.com/rrnewton/hermit/commit/02a85cc45279b9dbbf83f4decf680bc425918f34).

## 0.5.0

- Ship ptrace as the default and include KVM in the registry package. Optional
  SaBRe support and e9patch preprocessing need external runtimes; e9patch
  executes through ptrace. DBT, LiteInst, in-guest-trap and native-exec remain
  outside the registry release.
- Support `FUTEX_REQUEUE`, `FUTEX_CMP_REQUEUE` and `FUTEX_WAKE_OP` in precise
  futex mode with sequentialized execution. Priority inheritance remains
  unsupported.
- Preserve temporary signal masks across interrupted blocking calls during
  record/replay, and restart interrupted initial mask probes instead of
  exposing a spurious `EINTR`.
- Select filtered procfs views with `--proc=minimal|standard`, defaulting to
  `minimal`. Omitted names return `ENOENT`; exposed files retain their
  individual modelling limits.
- Add experimental `--record-networking=<path>` and
  `--replay-networking=<path>` for outbound TCP recording and offline replay,
  checking sent bytes. UDP sends and listening-server operations are refused;
  remaining host namespace access can still make a recording diverge on replay.
- Extend experimental ptrace syscall recording/replay to `accept` and
  `accept4`, including peer-address output and copyout errors. Recording format
  `0x17e` is incompatible with 0.4.1 recordings.
- Save and load options with `--save-config` and `--config`. Run manifests
  retain resolved epoch/seed inputs; recording commands accept IDs, unique
  prefixes, paths, `last` and `last-run`.
- Capture verification executions separately with `--verify-run` and compare
  them with `hermit log-diff --verify-json`. Verification refuses known
  determinism losses and log-write failures; canonical observation comparison
  requires `--verify-strict`.
- Require an explicit epoch and reproducible seed inputs under `--strict`.
  Strict ptrace runs refuse invalid branch counters when their counts would
  affect execution.
- Add syscall/descriptor occurrence and completion anchors to happens-before
  constraints. Add `--scheduler-turn-cost`, `--futex-wake-yields` and
  `--pipe-wake-latency` for the supported scheduling modes.
- Debug live ptrace runs through `--dap-listen`, the `hermit-dap` adapter and
  GDB, with early refusals for unsupported launch combinations.
- Offer `--cpu-profile=x86-64-v3` on qualified ptrace hosts, retaining
  x86-64-v2 as the default. Record/replay binds and checks host XSAVE facts;
  the qualification does not cover every VM-exit or firmware effect.

[Release source](https://github.com/rrnewton/hermit/tree/v0.5.0).

## 0.4.1

- Fix stable Rust installation of `hermit-run`, including Ubuntu
  libunwind/LZMA linking and default-feature dependency selection.
- Refuse disabled SaBRe and e9patch paths before artifact resolution or
  recording setup, including before captured-stdin preparation. Explain when
  DBT requires a source build.
- Report explicitly when a source revision was not embedded in version output,
  while retaining the published package version.
- Adopt Reverie's adaptive waits, qualified for ptrace on Ubuntu 24.04's Linux
  6.8 kernel. Generic sibling-thread waits need Linux 6.9 thread pidfds;
  Linux 5.15 remains an unqualified design target.
- Document stable installation, scoped AppArmor setup and reuse of reported
  epoch/seed inputs. Precise preemption needs usable performance counters;
  nested KVM qualification remains deferred.

[Release source](https://github.com/rrnewton/hermit/tree/v0.4.1).

## 0.4.0

The earliest tagged baseline covered here targets x86_64 Linux.

- Publish the CLI as the `hermit-run` Cargo package, preserving the `hermit`
  executable and Rust library names, with matching versioned support crates.
- Include ptrace and KVM by default. SaBRe, LiteInst and e9patch preprocessing
  are opt-in and need runtime artifacts; DBT is outside the registry package.
  e9patch preprocessing uses ptrace.
- Provide configurable scheduling, virtual time and randomness. An omitted
  epoch is captured from the host; preserve the reported epoch and seed for
  repeat time-dependent output. Strict mode refuses incompatible opt-outs.
- Compare two runs with `--verify`, including syscall output-buffer hashes by
  default. Use `--verify-strict` for canonical observation comparison; the
  default comparison is diagnostic.
- Provide experimental syscall recording and GDB or autopilot replay, sharing
  run/container configuration and retaining the recording's network mode.
  A replay match does not establish determinism between independent recordings.

[Release source](https://github.com/rrnewton/hermit/tree/v0.4.0).
