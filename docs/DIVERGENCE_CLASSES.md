# Classifying a `--verify` divergence

Read this before triaging a divergence. There are **three** classes, they need
different fixes, and the obvious discriminator misclassifies one of them.

## The discriminator that works

**Look at what differs AT the divergent record**, not at the summary counts:

| what differs at the divergent record | class |
| --- | --- |
| a time field | pure-clock |
| control flow, visible as different DETLOG counts | true guest divergence |
| payload bytes, with everything else identical | pure-observation |

> [!WARNING]
> **Identical DETLOG counts does NOT mean pure-clock.** Pure-observation
> divergence has identical counts on both sides and is not clock-related at all.
> Classifying on counts alone misroutes it to a clock fix that cannot work,
> because the clocks already agree byte-for-byte.

Apply it directly. The verify report names the record, and the retained logs let
you see what actually differs there:

```bash
hermit run --strict --epoch=2026-01-01T00:00:00Z --verify --verify-strict --verify-json report.json -- <prog>
# the report names the location; the run prints the two retained log paths
diff <(sed 's/^[0-9T:.-]*Z*//' PATH_PRINTED_FOR_RUN_1) \
     <(sed 's/^[0-9T:.-]*Z*//' PATH_PRINTED_FOR_RUN_2) > d.txt
grep -cE '^[<>]' d.txt                       # how many lines differ at all
grep -E '^[<>]' d.txt | grep -c '\[syscall\]'   # control flow?
grep -E '^[<>]' d.txt | grep -c 'iobuf'         # payload only?
```

A run whose differing lines are **all** `iobuf` and **zero** `[syscall]` is
pure-observation. That single ratio settles the class faster than reading either
log.

## The three classes

### 1. Pure-clock

Streams identical except for time fields.

### 2. True guest divergence

Different DETLOG counts **and** a real behavioural difference. Verified
instance, measured by `agent(hermit-006)`: counts 1030 versus 1032, with `wait4`
under `WNOHANG` returning 7 in one run and 0 in the other. The clock offset that also appears is *downstream* of
the behavioural split, not the cause — which is why counts, not clocks, are the
signal here.

### 3. Pure-observation

Identical control flow **and** identical stream shape — same DETLOG count, same
record index, same syscall, same return value, same buffer length, same exit
code — with the only difference being **the content of one buffer**.

The guest is deterministic. What it *read* was not.

Verified instance, `language-runtimes/python-dict-hash-iteration` and
`language-runtimes/python-io-subprocess-time`, both `verify/ptrace`:

```
compared_log_messages   left 35619 == right 35619      (and 35557 == 35557)
guest_exit_code 0, guest_signal null, both runs
whole-log diff          8 differing lines | 8 iobuf | 0 [syscall] | 0 other
```

Every differing line is a buffer hash. Not one syscall line differs — including
every `clock_gettime`, which returns `tv_nsec: 8311279…` identically in both
runs. The source is a host resource the guest can read:

```
#1069: socket(16, 524291, 0) = Ok(11)    <- AF_NETLINK, SOCK_RAW|CLOEXEC|NONBLOCK
#1073: sendto(11, …, 20, …)  = Ok(20)    <- netlink request
#1074: recvmsg(11, …)        = Ok(1468)  <- dump payload, hash differs
#1077: recvmsg(11, …)        = Ok(156)   <- hash differs
        561064f4ab1c29b1  vs  969b9620ad67e8af
```

That is glibc interface enumeration (`getifaddrs`/NSS), which CPython triggers
during startup. Confirmed natively by `agent(hermit-006)`: the differing bytes are interface
counters — twelve of twelve changed 64-bit fields increased and zero decreased,
which is what a monotonically-counting host interface table looks like.

Both cells share the fingerprint exactly: the same four buffers, at the same two
guest addresses, at the same two sizes. Two unrelated Python programs, one cause.

This class is the `/proc` family: **host state the guest can read**. It is fixed
by determinizing or excluding at the boundary the bytes enter through, not by
touching clocks and not by hunting guest behaviour.

## Not a class: a host input that changed during a run

A host file the guest opens can be replaced while a run is going; a package
manager rewriting `/etc/ld.so.cache` between the opens of two guest processes
is the measured case (`compat/sar-resource-tables`, 2026-10-05). Hermit numbers
inodes in the order it first sees them, so that run gets one inode more than the
other, and every later inode number differs by one. The first record that shows
it can be far from the file, such as the `d_ino` values of an unrelated directory
listing whose entries and order are otherwise identical.

`--verify` names this cause itself. Each run records the host identity (`dev`,
`ino`, size, mtime) of every file the guest opens, and which thread and syscall
opened it, in a side file outside the compared log that is written when the run
ends. A cause is named only when all of these hold:

- the two runs diverged, and the comparison was one strict enough for bitwise
  parity (`--verify-strict`), so everything before the divergence was compared;
- both side files are complete;
- the runs made the same opens, in the same order, up to an open where one run
  found a different host inode (`dev:ino`) at a path while the other found the
  one it had seen before: a replacement, the change that shifts Hermit's later
  inode numbers. A change of size or time alone is not named;
- in BOTH runs' logs, that open's finish record appears exactly once and before
  the first divergent record. A guest that replaces a file itself because it
  already behaves differently has diverged by then, so its divergence stays a
  failure. Positions are records in the log, so this holds where the log is
  not one stream in time order: SaBRe appends the records its guest forwards
  after the coordinator's own, each part is in time order, and the comparator
  reports the first difference in the earliest part;
- the guest did not itself rebind, or try to rebind, that path or a
  directory above it in either run: no rename to or from it, link, unlink,
  symlink, node, directory or file created there, whether or not the call
  succeeded (each is recorded before it runs), and the open's path could be
  made absolute. Those operations can replace a file without the
  compared log showing any difference: in a directory that keeps its state
  between the runs, a rename onto a name that already names the same file
  succeeds and changes nothing, so the runs agree until some later call.

Then the report's verdict is `infrastructure_error` with
`infrastructure_error.kind` `host_input_changed`, naming the run, the path and
both identities. The comparison and the divergence position are kept, stderr
carries a `HERMIT_HOST_INPUT_CHANGED` line, and the run still exits 1.
`hermit run --verify` itself then reruns the pair once (announced on
stderr); the published report and exit status are the second attempt's,
with the discarded pair recorded in the report's `discarded_attempts`,
so a single replacement no longer fails the invocation, while a change
in both attempts keeps the infrastructure verdict above. The
validation harness's own one-rerun policy for such a cell is a second,
independent layer. The row stays its own type, an infrastructure
ERROR, and is never counted as a pass.

Each open is reported to Detcore's global state with an observation request
that carries no logical time and is answered before any clock or scheduler
accounting; the global state keeps the run's records and writes them when the
run ends. Detcore sends the same request whether it runs in the tracer or
inside the guest, so capture reaches the ptrace, KVM and SaBRe backends.

A change is named as the cause only on a backend that observes every guest
process from its first instruction after exec: ptrace (with or without e9patch
preprocessing) and KVM. SaBRe's loader runs an exec'd program's
`.preinit_array` before Detcore starts and forwards those syscalls unobserved,
so a guest could have made the change in code Hermit never saw, and an
identical log prefix does not rule that out. There `--verify` prints
`HERMIT_HOST_INPUT_CHANGE_UNATTRIBUTED`, naming the change and the reason, and
the verdict stays a divergence. In-guest LiteInst records too, but refuses
`--verify` until it forwards its guest's records to Hermit. DBT has its own
launcher and verifier, which do not collect the records. On all three a
divergence stays red.

The same refusal holds on any backend under `--passthru-opt`. There Detcore
subscribes only to a short allow-list of syscalls and every other one, `rename`
and `link` among them, runs without Detcore seeing it, so the guest's own
rebinding of a path is never recorded. The opens are still recorded and show
such a rebinding exactly as a host replacement, so the change is reported as
`HERMIT_HOST_INPUT_CHANGE_UNATTRIBUTED` and not named.

ptrace has one window by design. Reverie's seccomp filter lets a syscall
through untraced when it is issued from the untraced stub of Reverie's private
page (`TRAMPOLINE_BASE`, 0x7100_0000), which Reverie needs to inject syscalls.
Ordinary guest code never runs there, but a guest can jump into it on purpose,
since the page's address is a public constant that `/proc/self/maps` also
shows. Such a syscall, of any number, is invisible to Detcore: it is not
determinized, recorded or refused. The instruction after the stub is `ud2`, so
the guest takes a SIGILL as soon as its syscall returns, and Reverie ends the
run there with the named `UntracedStubSyscall` failure, which hermit reports as
a policy refusal, instead of delivering the SIGILL. No signal handler sees that
SIGILL, and a forked child that makes the call ends the run the same way. The
syscall has still taken effect, in a file or shared memory, before the run
ends. Reverie refuses only that SIGILL, and two cases escape it, so a guest
that uses either deliberately can still defeat ptrace's determinism guarantee
itself, with no race needed (https://github.com/rrnewton/reverie/issues/1523):
a stub syscall that never returns to the `ud2` raises no SIGILL at all (for
example `exit`, `exit_group`, `execve` or `execveat`), and a signal delivered
at the stub syscall's return is not refused (see below). `rt_sigreturn` from
the stub resumes where its signal frame says, so it need not reach the `ud2`
either. When Detcore observes sigreturns, the private-page rule of Reverie's
seccomp filter, which seccomp checks first, lets it through untraced, so
Detcore's `handle_sigreturn` never sees it; otherwise `rt_sigreturn` is
untraced from every address anyway. For any other illegal instruction, Detcore
records a SIGILL a guest takes during a verify run as a namespace change at
`/`, which it could not establish, so no host input change is named in that
run. A false alarm only withholds a name. A guest can also avoid the fault by
changing the page first: making it writable with `mprotect` and replacing the
`ud2`, mapping a page over it with `MAP_FIXED`, or writing it through
`/proc/self/mem`. Detcore records each call
that may change the page as a change at `/` too: `mmap` with `MAP_FIXED`
(widened to the huge page size for `MAP_HUGETLB`), `mremap` with
`MREMAP_FIXED`, or `shmat` with `SHM_REMAP` onto it; `mprotect`,
`pkey_mprotect`, `madvise`, `munmap` or `mremap` of a range covering it; and
an open for writing whose descriptor is a procfs file named `mem`
(`/proc/<pid>/mem`, `/proc/<pid>/task/<tid>/mem`), however it was reached.
hermit-cli gives Detcore the page's range on the ptrace runtime
(`DetConfig::untraced_code_range`). Each rule is narrow enough that an
ordinary program never trips it, since a false alarm would withhold a real
host input change. Not covered, and each needing a guest that deliberately
rewrites the tool's own page, which no ordinary program does: a result Detcore
emulates and writes into guest memory from the tracer, which does not honor
page protections, through an output pointer into the page; a fixed `mremap` of
a huge-page mapping, whose extent the old mapping decides; `userfaultfd` and
other forwarded ioctls; and a process-memory descriptor received from outside
the container. A signal delivered at the stub syscall's return is not refused
either: Reverie refuses only the SIGILL at the `ud2` and handles any other
signal there as it would anywhere else, so the guest's handler can move the
saved instruction pointer past the `ud2` or `siglongjmp` elsewhere, and SIGKILL
ends the process with the syscall's effect in place. It need not come from a
race, since the stub syscall can itself be a `tgkill` to its own thread
(https://github.com/rrnewton/reverie/issues/1523).

The one remaining case is a coincidence: a host file replaced during an attempt
before the divergence, and an unrelated flaky product divergence in that same
attempt. That attempt earns the one retry.

### A host mount the host detached during a run

A run's mount namespace starts as a copy of the host's, so it holds host
mounts the guest is never shown. Removing a mount point on the host (a login
manager tearing down `/run/user/<uid>`, another tool unmounting under
`/data`) detaches the copies of the mounts there in every namespace,
whatever their propagation (`detach_mounts`). The guest-mount model sees the
detach at its next reading of the namespace, before each guest mount-family
call and once more at the exit of the guest's first process (milestone seat
A, finding A-M1), and decides:

- It applies the detach without counting it, when a mount locked for the
  guest covers the mount's location (ruling (A), below): no route of the
  guest's reaches it, so it is not host input to the run at all.
- It follows the detach as host input, without stopping, when a mount the
  guest could remove covers its location (a mount the guest made itself
  over a host directory). Its parent is marked as changed, and a later call
  that reads that parent's children stops then.
- It stops the run by name wherever a guest lookup or result can observe
  the detach: a mount the guest is shown, one the guest's call is about to
  use, any mount when a task of the namespace has its root moved by
  `chroot`, and every mount a guest path lookup reaches, whoever made it
  (ruling (B) as milestone seat A restated it, finding A-M1; until then a
  reachable host mount no guest call had touched, and a namespace copy's
  copy of one, were followed). The stop names what the guest did with it
  where it did anything (made, copied, named or consulted it).

#### Ruling (A): every mount Hermit places is locked for the guest

The container's setup makes a user namespace nested in the container's
own and, in it, the PID, IPC, UTS and network namespaces the guest runs in,
which that user namespace therefore owns, as a rootless runtime owns its
container's. Hermit's own process in the container (the tracer) is PID 1
of that PID namespace, so the guest's first process is still pid 3. The
setup's mounts are made before the lock, the container's `/proc` by a
process in that PID namespace and its `mqueue` in that IPC namespace; then
the container's init copies its mount namespace in the nested user
namespace (`reverie::process::Container::lock_mounts` for an image root,
before its `chroot`; `Container::lock_mounts_later` and
`lock_mounts_of_current_process` in the container's init for a host root,
right after the mount plan's record, whose IDs it restates in the copy's).
Linux locks every mount of a copy made for a less privileged user namespace
(`copy_mnt_ns`, `lock_mnt_tree`): `MNT_LOCKED`, and the `MNT_LOCK_*` flags
for the read-only, `nodev`, `nosuid`, `noexec` and atime settings each has.
The guest starts there, as root mapped to the same user, and Detcore's
model seeds every mount of that namespace but its root as locked
(`ContainerMountTable::mounts_locked`).

So a mount Hermit places over a host mount, `--mount type=tmpfs,target=/run`
over the host's `/run/user/<uid>`, covers it whatever the guest does. Route
by route, against Linux on this host's kernel
(`hermits_covers_are_locked_for_the_guest_as_in_a_rootless_container`
compares each with a rootless nested namespace; the measurements of
2026-12-08 at Hermit `dfbbafdb`, before the lock, are in the lane's
evidence `d1-cover-proof-dfbbafdb`):

| Route | Before the lock | With the lock |
|---|---|---|
| 1. unmount the cover | allowed: the guest listed the host's `/run/user/*` | EINVAL (`MNT_LOCKED`, `can_umount`) |
| 2. move the cover (`MS_MOVE`; `move_mount` is ENOSYS) | allowed, same | EINVAL (`do_move_mount`) |
| 3. `pivot_root` onto the cover | allowed, the old root's `/run/user/*` listed | EINVAL (a locked new root) |
| 4. unmount the cover's copy in an `unshare -m` namespace | allowed, same | EINVAL (copies keep the lock, `clone_mnt`) |
| 5. crun's `pivot_root(".", ".")` and lazy detach of the old root, with a working directory kept inside it | the cover was disconnected and the host's mounts reached | allowed, and the cover stays attached (`disconnect_mount` keeps locked mounts) |
| 6. the end of a namespace, with a descriptor kept on its root | the cover was disconnected, same | the cover stays attached (`umount_tree` from `put_mnt_ns`) |

`/sys` is the container's sysfs of the guest's network namespace, which
the guest's user namespace owns, as a rootless runtime's container owns its
own (lead-449's decision (b)). It is mounted writable before the lock,
where Linux allows it, and made read-only for its mount after the lock,
where nothing mounted later covers it (`NetworkSysfs` in
reverie-process). So it is locked like every other mount Hermit places, and
it covers the host's `/sys` and its submounts (cgroup2, bpf, debugfs,
tracefs, securityfs, pstore, configfs, fusectl, efivarfs) whatever the
guest does. Its read-only setting, made after the copy, is not locked: the
guest may still mount a writable sysfs of a network namespace it owns, as
crun does, and may make `/sys` writable again. Owning its PID, IPC and
network namespaces, the guest may also `setns` into them and mount a new
`proc` or `mqueue` of them, as in a rootless container
(`a_guest_proc_sysfs_or_mqueue_in_hermits_namespaces_answers_as_linux`).

Already closed before the lock: `/proc/<pid>/mountinfo` and `mounts` are
presented, from the static table or the model, and show no hidden mount
(the measurement: none of the 9 host rows below `/run` that Linux lists);
`mountstats` answers ENOENT; `statmount`, `listmount`, `open_tree`,
`move_mount`, `fspick`, `fsmount` and `mount_setattr` answer ENOSYS; a file
on a hidden mount reports its nearest shown ancestor's ID in `statx` and
fdinfo (`ContainerMountTable::hidden_ancestors`), and no lookup reaches one
while a cover stands; the descriptors the guest inherits are the host's
standard streams, opened in the host's namespace. A working directory below
a cover, which the guest inherited as a reference into the hidden copy,
is looked up again by its path, and Hermit refuses to start there
(`launch_cwd_through_mounts`).

What remains: a `chroot` before the guest's first mount-family call makes
Linux serve that task's `mountinfo`, which lists hidden mounts (dh-pg45ma;
once the model holds the namespace, a chroot's reading is the model's, and
any detach in a namespace with a chrooted task stops the run). A detach
inside a tree a lazy detach or a namespace's end left alive is in no
namespace's table, so the model never sees it (G2); the lock keeps such a
tree's covers attached, so this concerns only host mounts that were
reachable there. And a `pivot_root` from the root the guest started with in
its first namespace, which Hermit's own processes share and which Linux
would move with it (`chroot_fs_refs`), is refused by name (dh-5zz8j8); one
in a namespace of the guest's own is followed.

#### Evidence of what was followed

For the mounts it follows, L2 determinism holds relative to an unchanging
host filesystem, as for every other host-file input: a lookup the guest
makes there sees the host's change. Each one is named in the run's
evidence, so a host change is visible and can be attributed, and none of it
is in what `--verify` compares:

- a line on Hermit's own stderr with the stable prefix
  `HERMIT_HOST_MOUNT_FOLLOWED`, with the count, the model namespace and, for
  each mount, its kernel mount ID, why it was followed (`covered`) and its
  mount point. It is not a log record, and no log level hides it;
- the run summary's `host_mounts_followed` (`--summary-json`), and the
  full `--summary` report's line "The host detached N host mount(s) ...",
  report metadata outside the INFO view;
- each run's `runtime.runN.host_mounts_followed` in a `--verify-json`
  report, and a line of the `--verify` report with each run's count
  (`:: host mounts followed as host input (HERMIT_HOST_MOUNT_FOLLOWED) ...`)
  whenever either run followed one.

Keeping these out of the compared output hides nothing the guest can
observe. They state host events, with host identities (kernel mount IDs)
that differ from one run to the next; whatever the guest does observe of
the change, a lookup's result or what it prints, stays in the compared
syscall records and guest output. Measured case: during the second run of
a verify pair of a podman build, the host unmounted and remounted another
user's `/run/user/<uid>`, hidden under Hermit's `/run`. When the run
report's INFO view still carried the follow line, that line was the pair's
only difference; with the lock, that detach is not followed at all.

So a verification with follows can match, and `--verify` says so, but an L2
claim needs zero follows in both runs. The nested-containers harness's one
decider (`tests/nested-containers/scripts/l2-decide.sh`, which `accept.sh` and
`guest-l2.sh` call) claims L2 only then. Otherwise it blocks the claim and
names each run's count (`run2 host_mounts_followed=1`) and any
`HERMIT_HOST_MOUNT_FOLLOWED` line, among the other terms it checks.

### Between separate runs

Two separate invocations of the same command and seed have no shared side
file, so `--verify`'s check cannot name a host file that changed between them.
Measured case: a configuration loop on a build host reinstalled `llvm-libs`
every few minutes, each time rewriting `/etc/ld.so.cache` with one entry more
or less (36887 or 36839 bytes). The guest's dynamic loader searched a
different cache and mapped one page more or less, so under `--chaos` its
preemption points, its schedule and finally its outcome followed the cache.
One seed hung 100 of 100 times under one cache and exited 0 100 of 100 times
under the other, and `--verify --verify-strict` gave `bitwise_parity: true`
20 of 20 times under each. An earlier sweep had reported the seed as hanging
in 1 of 16 runs: that was the fraction of runs that started under the first
cache.

Hermit now records the set of host files a run read in its `--summary-json`
summary and in a `--record-preemptions-to` schedule (`host_inputs`, with a
digest of the set), and a schedule replay prints
`HERMIT_HOST_INPUT_CHANGED_SINCE_RECORDING` for each file whose bytes (or,
where they were not hashed, whose host identity) differ from the
recording's (docs/USER_GUIDE.md, "Chaos Mode"). Before comparing the
results of separate runs, compare their summaries' `host_inputs` digests; for
runs that read different host files, pin the files and rerun before calling
a difference a Hermit divergence.

## Not a class: a Linux answer Detcore gives otherwise, by name

Some answers differ from Linux's on purpose and say so. They are the same in
both runs of a `--verify`, so no comparison ever shows them; this list is where
they are documented beside the code that gives them.

- **seccomp's `SECCOMP_GET_ACTION_AVAIL`** answers `EOPNOTSUPP` for
  `SECCOMP_RET_TRAP`, `SECCOMP_RET_KILL_THREAD`, `SECCOMP_RET_KILL_PROCESS`
  and `SECCOMP_RET_USER_NOTIF`, which Linux offers (kernel/seccomp.c,
  `seccomp_get_action_avail`). Detcore keeps a guest's filters itself and
  gives effect to `ERRNO`, `TRACE`, `LOG` and `ALLOW`; a filter that returns
  one of the first three for a call is refused by name at that call, since
  Detcore does not yet raise seccomp's `SIGSYS`, and a filter that asks for a
  user-notification listener is refused by name at installation. A program
  that probes the actions first, as libseccomp does, takes its fallback for
  the withheld ones (`detcore/src/guest_seccomp.rs`, `action_available`).
- **`/proc/<pid>/oom_score_adj` and `oom_adj`** show and set Detcore's record
  of the guest's value, which starts at 0, never the kernel's, whose value is
  the launcher's; the kernel's OOM killer never sees the guest's value.
  `/proc/<pid>/oom_score`, which the kernel computes from host memory, is
  refused by name (`detcore/src/oom_score_adj.rs`).

## Why this class is only now visible

`compare_io_buffers` became the default in
[#2384](https://github.com/rrnewton/hermit/pull/2384). Before that, buffer
**content** was never compared, so a byte-unstable read left the syscall stream
identical and the cell passed.

> [!IMPORTANT]
> **Every one of these cells previously reported bitwise parity while
> diverging.** The class is not new; the ability to see it is. A cell that turns
> red at the io-buffer boundary after #2384 is not a regression — it is a
> pre-existing divergence becoming visible, and the green before it was the
> defect.

Expect more of them: anything that resolves a hostname or enumerates interfaces
will read the same netlink reply. Two of two Python cells hit it; the rest of the
corpus has not been surveyed.

## Provenance

Established 2026-08-25 across three independent investigations, each of which
derived part of it separately. The class-2 instance and the native confirmation
of the class-3 bytes are `agent(hermit-006)`'s measurements; the whole-log diffs,
the netlink identification and the shared fingerprint across the two Python cells
are `agent(hermit-007)`'s. The two-class framing that preceded it, and its
"identical counts means pure-clock" discriminator, are superseded by this
document.
