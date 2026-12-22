# Race probes: targeted delays on Hermit's own host-timed edges

Hermit determinizes the guest, but Hermit itself is a multithreaded host program.
Some of its decisions depend on host timing that it cannot control, and treats as
nondeterministic input on purpose. The main example is when a backgrounded
(outside-the-schedule) blocking system call returns, and when the scheduler next
samples that it has. A defect in how Hermit handles one of those orderings can show
up once in a thousand runs under load and never on demand.

Race probes let a developer push those orderings on purpose. They are env-gated
perturbation points compiled into every build, and they are **off unless
`HERMIT_RACE_PROBE` is set**.

## Using them

```console
HERMIT_RACE_PROBE=bg_harvest_skip=0@0.5 HERMIT_RACE_PROBE_SEED=7 \
  hermit run --strict --epoch=2026-01-01T00:00:00Z -- ./guest
```

`HERMIT_RACE_PROBE` is a comma-separated list of `point=LO[-HI][@P]` items:

- `LO[-HI]` is a wait in milliseconds, drawn uniformly from `LO..=HI`. Synchronous
  points ignore it; write `0`.
- `@P` is the probability, in `[0, 1]`, that one visit to the point is perturbed. It
  defaults to 1.
- `point=hold` instead makes every visit to an async point wait, with no time
  limit, until a file named `point` exists in the directory
  `HERMIT_RACE_PROBE_HOLD_DIR` names. A held visit prints
  `race_probe: point holding until DIR/point exists` to Hermit's stderr. A test
  can then act on the task while it is known to be at the point (kill it, for
  example) and create the file to let it go on. A hold without that variable is
  reported and skipped.
- `point=hold-each` holds every visit the same way, and a visit goes on only by
  consuming the file, renaming it away: of two visits that try to consume one
  release, one rename succeeds and the other finds it gone and goes on waiting, so
  each visit waits for a release of its own and two visits never go on for one. A test
  can act at the point once per visit (once per container setup attempt, for
  example). A consumption that fails for any reason but the file being absent fails
  the visit, naming the point.
- The synchronous gate `release_barrier_epoch` does not wait: under `hold` it stays
  shut, on every visit, until its file exists, and prints its holding line once;
  under `hold-each`, until a visit consumes the file. While it is shut neither of
  the release barrier's limits runs, so it takes nothing but `hold` or `hold-each`,
  with `HERMIT_RACE_PROBE_HOLD_DIR` naming an existing directory. Under any other
  item naming it (the bare point, a wait, other text, a hold without that variable
  or with a directory that does not exist), Hermit refuses to start a guest,
  naming the gate and why (exit 125, `class=cli-error`), and Detcore leaves the gate
  open. One gap remains, tracked with the general policy for race probes in
  https://github.com/facebookexperimental/hermit/issues/550: an inherited valid
  `release_barrier_epoch=hold` or `release_barrier_epoch=hold-each` whose hold
  directory exists is still accepted, and both of the barrier's limits stay off
  for as long as nobody creates the release file. A shut gate is visited on every
  scheduler pass, so it logs no DEBUG line per visit.
- A point in Hermit's launcher or a container's init (`setup_mounts_made`) parks
  the run itself, so it is armed only where `HERMIT_RACE_PROBE_HOLD_DIR` names a
  directory holding a file named `launcher-holds-armed`, which the test makes. That is
  decided first: an unarmed point reads nothing beyond that variable and that file,
  so no `HERMIT_RACE_PROBE` value, however malformed, does anything there. Armed,
  nothing is ignored: `HERMIT_RACE_PROBE` must parse in full, name only known points,
  and give the point `hold` or `hold-each`; anything else (a wait, a malformed or
  unknown item, no item for the point) fails the setup attempt, naming the point and
  why. A hold not released within 120 seconds fails, naming the point.
- An item naming an unknown point, or one that does not parse, is reported on stderr
  and skipped, except for an item naming the gate (above).

`HERMIT_RACE_PROBE_SEED` (a `u64`) fixes the choices. Without it a seed is drawn
from the host clock. Either way Hermit prints one line to its stderr on the first
visit to any point, configured or not, so a failing run names its seed. The line
says that probes are on, not that a configured point was reached; a test that
must act at a point uses `hold` and waits for its holding line:

```text
race_probe: HERMIT_RACE_PROBE=bg_harvest_skip=0@0.5 HERMIT_RACE_PROBE_SEED=7
```

Each perturbed visit is also logged at DEBUG under the `race_probe` target, except
at the gate `release_barrier_epoch` (above).

None of the variables reaches the guest. Under the default `--base-env=host`,
Hermit removes all three from the guest's environment, as it does for its own
`HERMIT_VERIFY_TMPDIR`. So turning probes on changes no guest-visible input.

## The points

| point | kind | where | effect |
|---|---|---|---|
| `bg_pre_call` | async wait | `detcore/src/syscalls/helpers.rs`, `record_or_replay_blocking_resource_then`, after the grant and before the backgrounded call runs | the call starts late, as if its host thread were slow to run |
| `bg_post_call` | async wait | the same function, after the call returns and before it asks to rejoin (`BlockedExternalContinue`) | the result is posted late |
| `bg_harvest_skip` | synchronous | `detcore/src/scheduler.rs`, `step2c_process_io_blockers`, per finished blocker in the scheduler's snapshot | the scheduler treats a finished call as still running for this one check |
| `release_barrier_epoch` | synchronous gate (`hold` or `hold-each`, with `HERMIT_RACE_PROBE_HOLD_DIR` naming an existing directory, keeps it shut until its release file exists, printing the holding line once; any other item naming it refuses the run by name; it emits no tracing event per visit) | `detcore/src/scheduler.rs`, `step2_release_signaled_background`, on a pass that would start the release barrier's measured epoch (its first sample and the backstop's clock) | the barrier starts its epoch later, as when the scheduler is slow to make that pass; a test holds it until it has seen a continuation held at `bg_post_call`, so the measured interval starts after that acknowledgement (the release-barrier CLI tests in `hermit-cli/tests/cli.rs`) |
| `fifo_staging_mapped` | async wait | `detcore/src/syscalls/files.rs`, `open_waited_on_fifo`, after the staging page's `mmap` returns and before the path is written | a host process that kills the task in this wait leaves the page mapped and empty, as a kill during the `mmap` does |
| `fifo_staging_reclaim` | async wait | `detcore/src/syscalls/files.rs`, `unmap_orphaned_staging_pages`, before a task unmaps a staging page that a killed task left | a host process that kills this task too leaves the page to the next task of the address space |
| `procfs_spelling_resolved` | async wait | `detcore/src/syscalls/files.rs`, `handle_openat`, after Detcore names the directory a relative lookup starts from and before the kernel's open | without sequentialized threads, another guest thread can replace that directory's descriptor before the kernel uses it |
| `exit_hook_tail` | async wait, debug assertions only | `detcore/src/lib.rs`, `on_exit_thread`, after the hook's last call to the global state and before the backend releases the thread's state | the exiting thread's state is released late, as when the backend runs the hook's tail late (KVM runs it after the parent can already wait for the child): a descriptor table Detcore did not let go at the exit (one that more than one thread held, or of a process a signal killed) goes late with it |
| `receipt_decision` | async wait, debug assertions only | `detcore/src/syscalls/scm_rights.rs`, `record_received_facts`, before the receipt decides how to record a descriptor received over `SCM_RIGHTS` | exited senders' exit hooks finish first, as they can while the receive's probes wait for the host |
| `setup_mounts_made` | launcher hold, `hold` or `hold-each` only (blocks the container's init; armed only by `launcher-holds-armed`; fails after 120 s) | `hermit-cli/src/bin/hermit/run.rs`, `launch_in_container`, in the container's init after its setup made the mounts and before `IdentityGuard::record_plan` records the mount table | a host rename over a bind's target detaches the bind before the record, which then retries the setup (https://github.com/rrnewton/hermit/issues/4799) |

The waits are `tokio::time::sleep`. They delay only the task that owns the call;
the scheduler keeps running. A blocking sleep at these points would stall the
scheduler as well and hide the race.

`exit_hook_tail` and `receipt_decision` are in Detcore code every backend runs,
so they wait through `race_probe::delay_on_any_backend`: on Tokio's timer where
the calling task runs on a Tokio runtime (ptrace's tracer), and otherwise by
blocking the calling thread, which then serves that task alone (KVM drives each
guest process's and thread's tool on a thread of its own, without a Tokio
runtime). Where the tool runs inside the guest's process (DBT, SaBRe, LiteInst,
in-guest-trap), whose threads must not touch thread-local state a runtime keeps,
they always block the calling thread and never ask for a Tokio runtime; disabled,
they read only the probes' initialized `OnceLock`.

`exit_hook_tail` and `receipt_decision` exist only in builds with debug
assertions (the debug and validate profiles): release builds compile neither
call. Together they force both orders of the race behind
https://github.com/rrnewton/hermit/issues/4930, a receipt over `SCM_RIGHTS`
against the release of an exited sender's descriptor table; the CLI tests
`scm_rights_receipt_is_the_same_whichever_finishes_first` (ptrace) and
`run_kvm_scm_rights_receipt_is_the_same_whichever_finishes_first` (KVM) run
both. The exit that leaves a descriptor table to no holder (a thread's `exit`,
or an `exit_group`, which ends its whole process) lets the table go in the
exiting thread's turn (`Detcore::release_table_at_exit`), and guest calls alone
count a table's holders (`FileMetadata::holders`), so `exit_hook_tail` cannot
move that release, also where several threads held the table;
`scm_rights_exited_receivers_queue_goes_with_its_exit` (ptrace) and
`run_kvm_scm_rights_exited_receivers_queue_goes_with_its_exit` (KVM) require
the same port decisions with and without it.

## Why an outcome under a probe is a real outcome

Each point only moves host timing that Hermit already accepts as nondeterministic.
A backgrounded call can start late, finish late, or be noticed one scheduler check
late without any probe. On a loaded host its reporting thread can wait hundreds of
microseconds for a CPU. So anything a probe produces, host timing alone can produce.
A failure under a probe is a reproduction of a Hermit defect, not an artefact of
the probe. The probes do not change Hermit's guest-visible decisions on their own;
they change which of the already-possible host orders occurs.

What the rates mean:

- Under a probe, the failure rate measures the probe as much as the race. For
  example, `bg_harvest_skip` at `@0.5` and `@0.9` gave 301/600 and 544/600 on the
  case below.
- **Seed replay is exact only when the visit count before the deciding visit is
  stable.** Decisions are drawn in visit order from one process-wide counter.
  `bg_harvest_skip` seeds replayed almost exactly in measurement: one seed failed
  200/200 and another passed 200/200. `bg_pre_call` seeds replayed less well.

## Cost when off

Unset (or set to nothing valid), each point reads an initialized `OnceLock` and
returns. It draws no random number, writes nothing, and emits no tracing event.
The unit test `race_probes_are_off_unless_configured` in `detcore/src/race_probe.rs`
checks that an unset, empty or invalid configuration yields no probes and that no
point perturbs.

## A worked example

The race behind https://github.com/rrnewton/hermit/issues/4341: case
`sfdsib-nano late rt` of `every_sigchld_copy_is_accounted_for_as_on_linux` in
`hermit-cli/tests/cli.rs`. It failed about 0.15% of the time on a loaded host
(11 of 7324 runs). Under probes it failed:

| `HERMIT_RACE_PROBE` | failing runs |
|---|---|
| `bg_pre_call=300` | 600/600 |
| `bg_pre_call=0-50@0.5` | 272/600 |
| `bg_harvest_skip=0@0.5` | 301/600 |

These numbers were measured on 2026-10-14 at hermit c9bbfbd2, at about 50 runs in
flight and host load average around 300, with the prototype these points were taken
from. The fix, e3bf3e41 ("End a woken sleep for a pending SIGCHLD where the send
window is unusable"), passed the same probes with this facility: 0/600 under
`bg_pre_call=300` and 0/600 under `bg_harvest_skip=0@0.5`.

That is the shape of a fix check: the probe setting (and, for `bg_harvest_skip`, the
seed) that failed before the fix must pass after it.

## Choosing a point for a new race

1. Run the test many ways in parallel at `--log debug` until it fails naturally.
2. In the failing run's log, find the decision that went the wrong way. For
   background calls, look for `Nondeterministic status of backgrounded operations`
   just before a `Skipping global time ahead`.
3. If one of the points above sits on that edge, probe it.
4. If not, add a point there with `crate::race_probe::delay` (async),
   `crate::race_probe::perturb` (synchronous) or `crate::race_probe::gate_closed`
   (a synchronous gate a test holds shut), add its name to `POINTS` (a gate's also
   to `GATES`, which limits it to a hold its test can release), and document it in
   the table above.

A new point must keep the rule above: it may only delay or defer something whose
timing Hermit already treats as host input.
