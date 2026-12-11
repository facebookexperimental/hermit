# Virtual time

Hermit's clock represents deterministic guest progress. Parallel execution may
change **which clocks synchronize, and when**, but must preserve their
fine-grained evolution. Rounding timestamps, freezing a clock between barriers,
discarding branch progress, or restarting time at fork or exec changes the
product's semantics. Agreement on a first timestamp is insufficient: the whole
clock trajectory matters.

## Current model: one logical CPU

The ordinary scheduler serializes guest execution. It maintains two related
representations in [`detcore-model/src/time.rs`](../../detcore-model/src/time.rs):

- `DetTime` is a thread's local history: epoch, accumulated retired conditional
  branches (RCBs), syscall costs, intercepted instruction costs, and explicit
  advances. `DetTime::as_nanos` projects that history into nanoseconds.
- `GlobalTime` stores the latest published component of each thread and a
  central extra-time component. Its total represents aggregate work on one
  logical CPU, including scheduler costs and virtual idle advances.

With epoch `E`, published local duration `D_i`, inherited duration `I_i`, and
central extra time `S`, the implementation maintains:

```text
global time = E + sum(D_i - I_i) + S
```

`GlobalTime::update_global_time` adds only a component's new contribution.
`DetTime::clone_for_child` preserves the parent's absolute history and records
that history as the child's inheritance, so a child's first publication does
not count its ancestors' work again. `GlobalTime::retire_thread` preserves
completed work in the total; `reassign_thread` preserves continuity when Linux
changes the surviving thread's identity during exec.

### Local progress and publication

With RCB time enabled, the default unscaled charges are:

| Progress | Virtual cost |
| --- | --- |
| One retired conditional branch | 10 ns |
| One intercepted CPUID or RDTSC instruction | 25 ns |
| One syscall | Syscall-specific cost; fallback 10,000 ns |
| One chargeable scheduler turn | 500,000 ns |

The constants and cumulative projections are in `DetTime`;
[`syscall_time::cost_ns`](../../detcore/src/syscall_time.rs#L26) defines the
syscall-specific charges, which enter through
[`Detcore::handle_syscall_event`](../../detcore/src/lib.rs#L7501).
Configuration can scale these costs. Weighted RCB progress retains a Q32
accumulator, so splitting the same progress across updates does not discard
fractions. The final projection uses nanoseconds and existing floating-point
scaling; “continuous” here means preserving fine-grained accumulated progress,
not a mathematical real-valued clock or counting every machine instruction.

[`Detcore::update_logical_time_rcbs`](../../detcore/src/lib.rs#L2596), called by
the event prehook, incorporates the difference between the backend counter and
the last accounted counter before charging the inbound operation. The local
Rust fields are updated at observation boundaries; the guest's intervening
progress is retained by the execution counter. Precise timer alignment remains
necessary to identify a deterministic preemption endpoint.

An ordinary [`send_and_update_time`](../../detcore/src/tool_global.rs#L11670)
RPC publishes the thread's `DetTime`. The global handler updates its component
before servicing the request. The reply may advance the caller's local clock
with `DetTime::advance_to`, which adds an offset without erasing its counters.
Crucially, that reply uses
[`GlobalTime::threads_time(dtid)`](../../detcore/src/tool_global.rs#L6815): the
coordinator's stored clock for **that thread**, not the aggregate global total.
This also supports restoring a local clock after exec recovery. A normal RPC
does not raise every local clock to the global sum.

Guest wall-clock observations take a different path.
[`thread_observe_time`](../../detcore/src/tool_global.rs#L13233) requests the
aggregate global time; [`guest_clock_time`](../../detcore/src/syscalls/time.rs#L185)
then applies `GuestClock::observe`'s monotonic floor, shared across the process
tree. Clock syscalls and emulated RDTSC use this source. CPU clocks instead use
user/system work accounting: waiting and explicit deadline advances are not
CPU work.

### What a scheduler tick adds

A scheduler tick here means a scheduling turn, not a host timer tick.
[`step1_check_quiescence`](../../detcore/src/scheduler.rs#L21211) calls
[`bump_global_time`](../../detcore/src/scheduler.rs#L21835) after outstanding
guest turns have quiesced. The bump accounts for the preceding turn before
selection of the next one. It adds the configured scheduler charge to
`GlobalTime`'s extra time and updates the scheduler's committed-time snapshot;
it does not add that charge separately to every local `DetTime`.

The bump is conditional. It skips an unsuccessful `SkipTurn`, internal
bookkeeping without guest progress, withheld backend-bootstrap work, and a
state waiting only for external events. Normal execution also exempts a signal
delivery continuing the previous thread's turn. The configured expired-wait
policy can charge a consecutive run of already-expired waits once while other
work is queued. Record/replay and chaos modes retain their documented policy
differences. `--scheduler-turn-cost` sets the cost; `--cap-preemption-charge`
can cap a timeslice-expiration charge to that turn's local duration. The exact
charge is `min(full_charge, max(cap, 1))` in `add_capped_scheduler_time`.

When no runnable work remains, the scheduler can
[advance directly to the next finite virtual deadline](../../detcore/src/scheduler.rs#L19502).
This represents idle time and preserves the deadline; it does not round active
execution to ticks. A current limitation is that internal I/O-poll retries
also receive time charges, and their count can depend on host timing. The
comment in `bump_global_time` records this limitation; suppressing those retries
from a comparison does not establish equal guest-visible clock trajectories.

## Parallel extension: synchronize at causal interactions

This section specifies the full interaction-only clock design. The restricted
logical-progress prototype below implements independent local progress and an
ordered-effect max floor; it does not yet implement all of these resource-local
joins or concurrent effect commits. Each independently executing domain gets a local
clock in the same epoch and progress units. Every domain advances continuously
with its own RCBs, instructions, and modeled syscall work. Another domain's
unrelated work, or a host scheduling delay, does not advance that clock.
Current cumulative precision and fork/exec continuity remain requirements.

Synchronization follows actual guest interactions: shared-resource effects,
communication, futex wake/wait relationships, signal generation and delivery,
spawn, and exit/reap. A syscall touching only private state need not synchronize
all processes. Conversely, ordinary loads and stores to shared writable memory
can communicate without a syscall; those tasks need a common serialized domain
or a mechanism that accounts for those interactions before overlap is allowed.

For an interaction `e`, retain the timestamps of its actual predecessors.
Before exposing its result, advance the receiving domain to at least the
maximum of its current time and those predecessor timestamps, then apply the
event's deterministic cost exactly once. Preserve the progress accumulators:
the causal advance is an offset, not newly invented CPU work. Conflicting
effects have a deterministic order, with a stable identity tie-breaker; host
arrival order cannot choose it. An effect can commit only when the scheduler
knows that no still-running participant can produce an earlier conflicting
effect. This requires trustworthy progress frontiers and complete resource
identities, not just sorting the stops that happened to arrive first.

For example, ignore event costs and start two children at the same baseline.
After independent work of 100 ns and 200 ns, the current serial aggregate has
advanced by 300 ns, plus scheduler charges. In the desired parallel model their
local clocks have advanced by 100 ns and 200 ns; total CPU work remains 300 ns.
If the faster clock's process sends a message at 200 ns, the receiver's
observation of that message must be at least 200 ns, plus the applicable event
cost. Its next measured work then advances from that causal floor.

This changes the synchronization topology, including the current process-tree
clock floor and aggregate source of wall-clock reads. A shared floor updated
by whichever process reports first would introduce host arrival order.
Clock queries must use the domain's causal clock consistently across APIs.
Timed waits and signals must use that same time domain and a deterministic
frontier before delivery. Scheduler costs must belong to deterministic logical
events; physical worker count and host wakeups must not create extra charges.
Aggregate CPU work remains useful accounting, but summing parallel work is no
longer the definition of elapsed virtual time.

### Earlier precise-cohort prototype and measurement

The initial experimental
[`parallel_runtime`](../../detcore/src/scheduler/parallel_runtime.rs) controller
uses closed compute cohorts: members stop before effects are admitted in
logical identity order. Raw Ready/Arrived notifications precede ordinary clock
publication. A first PMU stop is not an exact endpoint; alignment and existing
local RCB accounting occur under the exclusive effect owner. This is an
earlier execution prototype, superseded for the measured private-process runs
by the logical-progress policy below. It did not implement the full
interaction-only clock topology described above. Cohort barriers are not a reason to freeze or
round local progress between them.

[`work_span`](../../detcore/src/scheduler/work_span.rs) measures committed guest
work and incremental longest paths through recognized program, spawn, reap,
and resource dependencies. It excludes deadline advances from CPU work and
adds conservative waiting/signal dependencies to one estimate. Its documented
omissions include communication without a wait and shared-memory effects;
neither estimate is a complete causal model or an admission oracle. Its typed
events and measurements can be reused to identify unnecessary synchronization
and compare scheduling policies as causal coverage improves.

Validation must compare repeated fine-grained clock trajectories, including
fork, exec, communication, timed waits, and signal delivery. Varying host load
or physical width must not change the trajectory for a fixed logical policy.
Exact endpoint accounting and observed physical overlap are separate claims;
neither alone establishes deterministic parallel execution.

### Proposed comparison of partially ordered observations

This proposal is **unimplemented**. It does not replace or weaken the current
`BitwiseInfoV1` gate. A linear INFO comparison remains appropriate for the
restricted wave policy: ordinary Tool callbacks and effects execute in a total
order, and independent compute execution emits no semantic INFO event stream
of its own. Host-dependent ordering in that policy is a defect to fix, including
raw timer notifications incorrectly creating new logical waves. A future
partial-order comparator must not be used to excuse a failed current trace.

If independent threads later publish semantic events without an all-member
barrier, their physical log interleaving need not be a semantic total order.
The proposed record for every such event is:

```text
(logical thread identity, incarnation, per-thread sequence,
 event kind, exact local clock, complete payload)
```

Identity must be stable across equivalent runs and distinguish reused thread
IDs and exec incarnations; host PIDs, CPU placement and heap addresses cannot
choose it. Sequence numbers are contiguous within the identified stream.
Fork and exec explicitly connect the old and new histories, preserving their
clock inheritance and continuity. Exact local clock means the existing
fine-grained accumulated history and its exact projection, not a rounded,
renormalized or rescaled timestamp. A coordinator event with no thread owner
needs an explicit stable stream and semantic identity; it cannot be dropped
because it does not fit a thread record.

Comparison would require complete equality of each identified stream: event
count, sequence, kind, clock and payload. It would also require equality of the
explicit, labeled cross-thread dependencies between those events. Initial
dependency classes include:

- creator spawn to child start, exec identity transfer, and child completion
  to the particular wait that consumes it;
- signal enqueue to the delivery or consuming wait for that signal instance;
- futex wake or requeue to the exact waiters it releases;
- committed accesses to shared state, including channel data, EOF/close,
  filesystem effects and any other resource interaction in scope.

Each edge identifies both endpoint events, its cause and the relevant stable
resource or operation identity. Missing, extra, duplicate or conflicting
records and edges fail the comparison. There is no filter that discards
inconvenient INFO records, and no numerical clock normalization. Physical
thread scheduling, mutex acquisition order and timer transport notifications
are not semantic edges; adding edges for them would encode the host schedule
instead of checking reproducibility. They remain separate diagnostics. Until
resource identities and independence coverage justify relaxing an ordering,
retain the existing total committed effect order as edges too.

Current global-sum clock observations need special care. A `clock_gettime` or
RDTSC observation that uses `thread_observe_time` is **not** a local event merely
because one thread asks for it. Its value depends on the exact committed
component versions included by `GlobalTime`, the central scheduler/idle-time
version, inheritance/retirement accounting, and the shared `GuestClock` floor.
The proposed record must identify that exact dependency cut and compare it,
as well as the returned value. The implementation would have to derive these
versions at the actual observation boundary; equal totals alone cannot prove
equal dependencies. Letting whichever check-ins arrived first contribute to
the observed sum would remain nondeterministic even under a partial-order
comparison. Moving to causal local clock reads requires an explicit clock-API
semantics change, not relabeling today's global reads.

Build this dependency representation on the **one existing work/span
component**, using its typed scheduler observations rather than adding a
second parallelism model inferred from log text. Today `WorkSpanState` stores
incremental longest-path summaries, not a complete graph. Its conservative
waiting/signal edges, resource-floor compaction and `Unmodelled` list lose
information needed for this comparison. `WorkSpanReport` therefore remains a
measurement, not an equality or admission oracle. Extending it requires
complete event identities and committed edges, explicit coverage failures, and
tests showing that a missing interaction is detected; the current lower and
upper span estimates cannot certify those properties.

### Earlier proposal: precise reentrant slice check-ins

This unimplemented proposal retains precise timer endpoints. The logical-progress
policy below is the next experiment; it does not qualify a failing precise-mode
matrix. The precise proposal would allow a timer-only endpoint to check
in and renew its independent computation without waiting for every other wave
member to stop. The long-term purpose is to remove a global barrier from
private progress, not to reduce the clock's resolution.

The proposed path is:

1. At an authenticated precise endpoint, retain the stopped task's incarnation
   and exact counter history. Raw early, cancelled, staged or halved PMU
   notifications continue toward that endpoint inside the same region. A
   late endpoint remains a named refusal; it cannot be reconstructed by
   clipping the measured progress.
2. Take the global scheduler mutex briefly to validate the endpoint against
   that task's prior endpoint and current compute authority. Account its own
   exact RCB/instruction progress once, update its local progress frontier,
   and, when independence still holds, issue its next compute permission.
   Duplicate or stale check-ins must refuse. Release the mutex before any
   ptrace operation, callback, wait, procfs read or guest continuation.
3. Keep actual effects on the ordered commit path. A deterministic selection
   policy and trustworthy progress frontier must prove that an outstanding
   participant cannot produce an earlier conflicting effect. Neither the
   first host arrival nor the first mutex acquisition selects the next
   effect, runnable membership, signal recipient or deadline expiration.
   Initially all effects keep their total order; individual resource orders
   are a later extension requiring complete independence evidence.

The current [`ComputeRegionReady`/`ComputeRegionArrived` RPC
handling](../../detcore/src/tool_global.rs) deliberately bypasses ordinary
time publication, while
[`ParallelRuntime::admit_effect`](../../detcore/src/scheduler/parallel_runtime.rs)
requires a stopped cohort. Neither already implements this check-in path.
It needs a distinct typed transition and endpoint provenance, not an ordinary
scheduler turn disguised as a timer retry. In particular,
`bump_global_time` and deadline/signal maintenance cannot run once per
host-timed notification or mutex wakeup. Any retained scheduler cost must be
charged once at a specified deterministic logical event.

Updating a private progress component under the mutex does not, by itself,
authorize publishing that component into a guest-visible global clock read.
The current sum-clock API needs a deterministic visibility cut as described
above, possibly waiting for the required frontiers. A local-clock extension
instead needs consistent semantics across clock syscalls, RDTSC, timeouts,
signals and fork/exec. In either case, accounting retains progress between
check-ins and across effects; no clock is frozen while its publication waits.

Open constraints include authentic continuous custody and native completion,
mapping or membership changes, asynchronous writers and raw observation
routes, interrupted alignment, signal delivery, blocking I/O, shared-memory
threads, exec/exit, and liveness when an earlier participant cannot advance.
A short mutex protects bookkeeping; it proves none of those facts. Validation
must retain every observation, exercise those boundaries, compare exact clock
trajectories and committed dependencies, and vary physical width and host
load. The existing restricted-mode canonical gate remains mandatory while
this proposed representation and runtime transition are developed.

### Logical progress with imprecise physical polls

The restricted `logical-frontier` and `logical-owned-files` policies implement
this separation of physical polls from logical slice boundaries within the
existing parallel feature. The later implementation sections state their
admission limits and evidence; this section also retains the obligations for
extending them. The precise policy keeps its own timer target, overshoot
refusal and verification contract, and requires separate evidence.

A private process may execute beyond a logical checkpoint before a physical
notification arrives. That is harmless only if no interaction could observe or
change the intervening instructions. Retain every measured RCB and fractional
clock remainder. A poll reports progress; it does not itself end a logical
slice, charge a scheduler turn, publish a guest clock, or choose an effect.

There is a narrower existing precedent:
[`arm_lone_backstop` and `catch_up_lone_slice_ends`](../../detcore/src/lib.rs)
use imprecise physical stops while processing a lone thread's logical ends at
their exact branch counts. Their singleton proof does not extend automatically
to several processes. In particular, the general timer callback performs
signal, replay, post-crash and scheduler work; it cannot be replayed concurrently
as if it were just clock arithmetic. Factor its count-only calculation. A
logical checkpoint has no sampled instruction pointer or stack to invent.

#### Retained progress and deterministic publication

Initially keep the global scheduler mutex and stop every participant before
executing an effect. A physical rendezvous may end at an imprecise poll or a
real intercepted observation. It does not require every participant to reach
its next syscall.

Retain each owner's authenticated incarnation, mapping inventory, complete
local-clock origin, accounted backend counter, actual observed counter, next
logical-checkpoint identity and next effect sequence. A real observation is
held before its effect, with its exact counter-derived local time. A poll
supplies only a monotonic lower bound on the next possible observation.
Future instructions need not retire another conditional branch, so equality
at a lower bound requires the stable identity/sequence tie rule too.

Freeze the next per-owner logical prefix before dispatch. Each owner must
prove that prefix or reveal its earlier real observation. Expose only that
prefix in this logical round. Preserve all actual progress beyond it: a late
poll may satisfy later rounds without another resume, but cannot enlarge this
round's semantic cut. Emit checkpoint records in `(round, logical task ID,
checkpoint sequence)` order, with immutable owner-history timestamps.

For effects use keys `(prospective clock, logical task ID, effect sequence)`.
Join **both** pending proposals and future-effect lower bounds with the same
committed effect-clock floor before comparison. An effect is eligible only
after its preceding checkpoints are settled and every other owner has either
a later held proposal or a sufficiently later bound. Otherwise give physical
slots to the owners that need more progress, in fair deterministic order.
Execution width changes slot availability, not logical selection.

Commit one effect exclusively, refresh the facts it changes, and permit its
owner to compute again. Do not make that owner wait for every other member to
finish a syscall: an infinite computing peer would then starve it after its
first effect. Membership changes occur at ordered lifecycle events; a newborn
joins the inventory before any subsequent frontier commits.

The backend needs a distinct retained-progress callback. It keeps the compute
region open and holds the actual stopped task while awaiting permission to
resume. Accepted imprecise notifications use it; precise callbacks, syscalls,
signals and intercepted instructions retain their distinct classifications.
No lock survives a ptrace operation, procfs read, callback or await. Progress
RPCs bypass ordinary time publication, work/span arrival, `bump_global_time`
and `step2_process_blocked`.

#### Continuous clocks and one charge per logical event

In this policy, `DetTime` continues to carry each owner's complete progress.
The logical policy's `GlobalTime` mode is an ordered-effect Lamport floor,
instead of the ordinary sequential mode's sum of all components. At a committed interaction it joins the
owner's full local clock with that floor. Its reply advances that caller only;
unrelated computing owners do not synchronize on physical check-ins. Initially
the entire ordered effect chain is a conservative causal predecessor. Finer
resource-specific joins can follow within the same work/span feature.

This keeps clock syscalls, RDTSC and file timestamps on the existing committed
observation path, with an explicit change in its semantics. The existing
monotonic guest-clock guard is safe only while its observations remain ordered
effects; polls must never update it. Fork inherits history, exec preserves it,
and reap joins the committed child's exit clock. CPU accounting still measures
own work and excludes causal offsets. Aggregate CPU work is not parallel
elapsed time.

The first policy defines a compute-only logical quantum. Syscall and intercepted
instruction costs still advance the full clock, but do not consume this compute
quantum. That is an explicit scheduling change. Preserve its RCB phase across
syscalls and exec; inherited progress must not be charged again after fork.
For the default rate, 200,000,000 ns corresponds to 20,000,000 RCBs.

For other fixed rates, derive cumulative boundaries from the existing complete
`DetTime` projection. With frozen origin and rate, let `W(r)` be the projection
after adding exactly `r` RCBs while holding non-RCB terms constant. Boundary
`n` is the least count reaching `W(0) + n * quantum`; use checked arithmetic
and verify the count and its predecessor. The clock there is **`W(r_n)`**, not
the target substituted for it. Reject unrepresentable configurations before
compute. Never add rounded per-slice durations or discard the excess count.

Each logical checkpoint has a stable identity and exactly one scheduler charge.
Charge it into its owner's local scheduling-cost component, excluding CPU work.
Ordinary effect grants retain their defined actual charge, cap and exemptions;
a syscall can contain several such grants. Global max publication and causal
joins must not add either charge again. A physical poll, callback wake, waiting
iteration or change in width creates no charge. Keep one authoritative charge
ledger and test both the complete history and its projection.

#### Obligation: other deadlines, signals and memory observers

Derive run-wide eligibility before release. Start with the exclusions in
[`runs_alone_until_it_enters_detcore`](../../detcore/src/scheduler.rs), lifting
only the singleton condition: `timed_waiters.holds_nothing()`, poll deadlines,
external I/O, pending signal/lifecycle work and physical-exit publication.
An empty due-deadline queue is insufficient; an inactive periodic timer can
still hold an obligation. The current parallel `no_background` check alone
does not establish this condition. Replay, changing clock rates, debugger,
watchpoints, stacktrace and scheduled stop/signal modes need their own support.

Initially refuse an operation that creates a timed obligation or sends a signal
into an open computation, **before** that effect. The refusal depends on the
logical lease, not this run's overshoot or physical stopped state. Unexpected
external delivery must refuse instead of executing a handler at a host-timed
poll. Exact delivery into already advanced private execution needs rollback,
a future precise boundary, or separately specified semantics; this design
provides none of them. SIGKILL is not exempt: its victim's final history would
otherwise depend on physical delivery. Infrastructure cancellation remains an
incomplete or failed run.

Fork/join initially permits child exit with its parent logically parked in the
ordered child-wait path. Other SIGCHLD cases require derived dispositions,
masks and publication custody. SIG_DFL, explicit SIG_IGN and SA_NOCLDWAIT have
different reaping behavior; finding no user handler is not enough.

No shared writable mapping is necessary but insufficient. A write or truncate
can change another owner's read-only or MAP_PRIVATE file mapping. Hold an
immutability lease over every open region's backing objects. Before a mutation,
authenticate its target and refuse a conflict or unknown identity. Path names
are insufficient, and procfs mapping devices cannot blindly be equated with
`fstat` devices on btrfs. O_TRUNC needs its check before truncation, not from the
returned descriptor. Until that bridge exists, the first profile can refuse
all file mutations with another region open; an authenticated pipe is a
different resource. Disjoint-file builds require the actual identity check.

Shared VM, asynchronous writers, process-memory writes and raw observation
routes remain explicit coverage obligations. Existing vvar, CPU-identity and
untraced-stub gaps are not closed by this clock design. Stable outside inputs
remain an environmental premise, as in ordinary Hermit.

#### Obligation: a finite peer beside infinite computation

An infinite loop retiring the counted conditional branches eventually supplies
a lower bound beyond a finite peer's pending effect. Fair slot rotation and
rearmed backstops therefore let that effect commit without waiting for the
infinite task's next syscall. Width one follows the same logical protocol as
width two. Validate this with a real finite child's output while its sibling
continues computing; test cleanup is separate from guest signal semantics.

An infinite zero-RCB instruction loop is a separate existing clock-progress
limitation. This proposal does not establish liveness for it. A host timeout
cannot invent logical progress; supporting it requires another authenticated
progress measure or additional scheduling semantics.

Validation must vary physical poll partitions, latency and width while keeping
the whole canonical logical trace, clock histories, exact residuals and effect
order equal. Include multiple crossed checkpoints, repeated clock reads,
fork/exec continuity, child reap, pre-effect file/signal/timer refusals and the
infinite-counted-loop control. Preserve feature-off comparisons. Model tests
or a retained-poll backend test alone do not establish this runtime capability.


#### Initial implementation profile and changed assumptions

The additional experimental policy `logical-owned-files` uses the same compute
controller but admits bounded native writes under retained, exclusive file
leases. It is restricted to single-threaded, childless creators that themselves
created a regular file with `O_CREAT|O_EXCL` and one of `O_RDONLY`, `O_WRONLY`,
or `O_RDWR`. Freshness does not depend on access mode: even a read-only open
can create a new, empty file. The actual successful open,
fresh fstat, descriptor incarnation, file table, open-file description and
device/inode identity establish each lease. The dispatch table is intended to
refuse other observers and alias-producing operations before their effects
while leases remain outstanding. **READ-IN-CODE:** the milestone review found
that this table lacked direct row/negative-guest coverage; its observer/alias
fence claim is not yet supported by those tests.
Creation, close, exit and successful parent join remain ordered. This is a
prototype for independent files, not general filesystem concurrency.

The access-mode extension does not grant creator reads. While its lease is
outstanding, creator `read`, `pread64`, and file-backed `mmap` each refuse before
their effect with `logical-owned-file-observer-alias-or-ungranted-effect` (inside
the `logical-frontier-effect-unsupported` error naming the syscall). They do not
fall through to the ordinary input path, even for an empty read-only file.
Read-own-writes support is deferred in
[dh-mtp0ke](https://github.com/rrnewton/dev-hermit-beads/blob/main/issues/dh-mtp0ke.md).
This includes authenticating the creator and object across awaits and settling
prior writes through Ready before an observation; no such support is claimed here.
Access mode 3, `O_TMPFILE`, and creation without `O_EXCL` remain refused. In
particular, `O_TMPFILE|O_EXCL` has unnamed-file/linking semantics, not the named
exclusive-create proof used here. Other flag exclusions remain unchanged.
If the named path already exists, the actual ordered open returns Linux's
`EEXIST`; a failed open produces no creation proof or lease and changes no bytes.

The access-query extension is **unqualified work in progress**. It adds one
query decision for `access`, raw `faccessat`, and `faccessat2`: an authenticated
logical answer, the already-permitted native path, or a named refusal. It does
not widen the set of external paths. Unsupported paths include the decoded
pathname in the pre-effect diagnostic. Invalid modes or flags produce Linux's
`EINVAL` before pathname lookup; raw `faccessat` ignores the fourth register.

A successful exclusive create captures 32 kernel permission results while
holding exclusive effect custody: modes 0 through 7, real/effective credentials,
and pathname/empty-descriptor lookup. It retains actual kernel uid/gid values,
the requested creation mode, and the resulting `fstat` mode and owner, including
the kernel's umask/default-ACL decision. It does not substitute a task ID for a
uid, infer an umask from the result, or approximate ACLs/capabilities/noexec with
mode bits. `openat2` with no symlink traversal authenticates the original lookup
against the created inode, on the existing ordinary-filesystem allowlist.
Only stable success, `EACCES`, or `EROFS` permission outcomes are retained;
unsupported or transient probes refuse rather than becoming cached answers.

Queries require that exact spelling and lookup base, or the exact still-open
fd binding for `AT_EMPTY_PATH`. `AT_EACCESS` selects the independently captured
effective-credential result. `AT_SYMLINK_NOFOLLOW` is equivalent only for the
proved unchanged no-symlink lookup; unknown aliases, symlinks, closed/reused fds,
and unmodelled paths refuse. A known regular-file prefix can prove `ENOTDIR`
only with a successful ancestor-search witness. Unknown missing-path and loop
cases receive named refusals, not invented `ENOENT` or `ELOOP` results. Descriptor
access mode remains independent of permission checks; content reads stay refused.

External namespace and permission stability remain the ordinary Hermit
assumption. The closed profile rejects credential, cwd/root, namespace, mount,
mode, ACL, umask and alias changes; exec remains refused with an outstanding
lease. The query RPC authenticates owner incarnation and exclusive effect
custody and publishes no new clock. This changes no time algorithm. The extra
native probes' cost is unmeasured. Authentic differing-real/effective-credential
runtime coverage remains **UNVALIDATED**; distinct unit-table rows are not that
proof. The native fixture in `tests/c/parallel_owned_access.c` is an oracle;
focused unit and native controls cover the query decisions. A full OFF/ON
repeat-parity cohort and compiler completion are not established for this extension.

A separate directory-query capability covers only roots of fresh private tmpfs
mounts installed by the launcher. A move-only installation receipt retains the
mount namespace, mount identity, root inode and lookup context; fresh observations
check those identities and credentials under ordered effect custody before the
original Linux query runs. A bind, descendant, changed root or changed metadata
cannot reuse that proof. The actual Linux return is the answer; this grants no
directory listing, file contents, metadata-observation or alias authority.

A failed candidate proof propagates its named failure without fallback. A path
that is not a candidate keeps the prior registry decision: with no outstanding
lease, only the pre-existing legacy x86 `access` path can pass through. This does
not add outside-path `faccessat` or `faccessat2`. The same allowlist is checked
before the effect and in the accounted answer path. Binary record/replay refuses
the new query policy by name in both modes; feature-OFF record/replay remains on
its original path. `tests/c/parallel_private_tmpfs_access.c` covers native root
queries, and the `untracked` case of `parallel_owned_access.c` checks that an
ordinary no-lease query retains its native result.

The metadata extension handles `stat`, `lstat`, `fstat`, `newfstatat` and `statx`
while leases remain, under the existing ordered, exclusive effect turn. A private
one-use grant retains a kernel object and the original call/lookup binding. The
scheduler authenticates the task incarnation and requires actual native
completion followed by Ready. The object must be either the creator's exact
original descriptor/path, or an ordinary regular object whose physical identity
is disjoint from every retained lease, including closed-but-unjoined leases.
Another spelling or descriptor cannot borrow creator authority. Directory and
symlink objects, unknown backing, unresolved lookups, replacement, stale owners
and unsupported syscall shapes refuse by name. The original Linux syscall and
existing metadata canonicalization still supply the result; the grant adds no
content, alias, namespace or permission-query authority and no clock change.

The focused `tests/c/parallel_owned_metadata.c` fixture exercises all five syscall
families against a settled creator file and a separate regular input. Its three
strict captures have pairwise complete-INFO parity. This establishes only that
narrow path: metadata syscalls are still serialized, not concurrent kernel
operations. GCC reaches a successful stat of its `cc1` executable, then refuses
an execute-permission query on that outside file while a lease remains. General
outside-file permission observations were unsupported at that metadata milestone;
compiler completion remains unproved.

### Ordered permission observations on disjoint regular files

The prototype adds a distinct one-use permission grant for `access`, raw
`faccessat` and `faccessat2` while a file lease remains. The accounted handler
retains a no-symlink kernel lookup and an ordinary regular object, then asks the
scheduler to reject any physical alias of every retained lease, including a
closed or unjoined exited owner's object. A classification requiring that proof
cannot use the old native fallback. Failed private-directory proofs still fail;
ordinary no-outstanding-work queries keep their old allowlist.

The original task executes the original Linux query under uninterrupted
exclusive effect custody. This preserves its actual credentials, including the
kernel's real/effective-ID selection, without substituting task IDs or inferring
a result from file mode bits. The closed handler sequence contains only
credential-neutral scratch, pin and stat operations plus that original query;
no guest signal handler, exec or credential-changing instruction may intervene.
Before publication it repeats the owner, descriptor-generation, retained-object,
lookup and permission-state checks. Linux success or errno is returned unchanged.
This grants no file contents, execution, aliases or concurrent kernel operations.

The shared payload has distinct metadata and permission RPC variants; revision
74 binds the new permission variant. There is no clock synchronization change.
Record/replay keeps the existing named refusal policy for this new observation.
External filesystem and security-policy stability remain admission assumptions;
before/after checks do not make hostile intermediate host mutations deterministic.

The new runtime control is `tests/c/parallel_external_permissions.c`: it retains
a fresh write lease while querying a frozen disjoint regular file, covering all
mode combinations, the valid flag combinations and an inherited tracked
descriptor. Three captures match native stdout and all three complete
BitwiseInfoV1 pairs match (1,080 INFO records per side; elapsed virtual time
6,426,720 ns). This is the narrow ptrace permission fixture, not a completed
compiler build or a speedup. Both GCC drivers now pass the cc1 X_OK query;
the next named refusal is vfork outside the private-process profile.

The fixture leaves the inherited input fd for exit to close. Explicitly closing
an unrelated ordinary fd while any lease is unjoined is still refused; its
negative test is retained. GCC has not reached cc1 execution, so that potential
later input-close frontier remains unmeasured.

Separate mutation builds and Clippy are **deferred to integration, UNRUN**; one
combined mutation campaign and one full workspace Clippy must cover the
prototype increments at integration. These deferrals are not passing results.

The binary recorder/replayer policy remains the same named refusal; the OFF
path keeps its original handlers. Integration still owes the full lint checks.

Before a fresh create can change the namespace, the scheduler checks the live
task incarnation, exclusive effect custody, private MM, single-threaded process,
absence of children and live parent. The frontend checks the actual descriptor
table's sole holder and native identity before and after that RPC, retaining
the same local Arc and owner while custody remains exclusive. The live table
does not cross the transport: ptrace's debug RPC serialization deliberately
cannot carry an Arc. The successful-open Mint repeats both sets of checks;
the earlier answer is not a reusable grant. An initial/root process therefore
refuses before `O_EXCL`, not after creating an unleased file. These checks derive
retained state, not caller-supplied independence assertions. Direct table
controls and real refusal guests are separate evidence requirements.

The write count is an explicit profile admission rule: `0..=65536` bytes,
including the unchanged one-byte case. The stopped original syscall's exact
count is retained in its single-use ticket together with its descriptor and
operation identity; all six original register operands are checked before one
native injection. Counts outside this range refuse before that injection.
Zero still executes Linux's write and succeeds only on an actual zero result;
it charges the ordinary local operation but does not advance the file's virtual
mtime. Every admitted write must return its exact requested count. A short,
failed or overreported result quarantines the owner's leases with their pending
tickets retained, without retry or fabricated success; native partial bytes
are not rolled back. This expands the original one-byte admission, not its
ownership or completion guarantees. The original one-byte qualification stays
separate, and variable-length runtime qualification remains required.

The ordered-input bridge authenticates a normal `O_RDONLY` open with an
`O_PATH` probe, actual `fstat`/`fstatfs`, its original kernel result and its
final task/MM/table/descriptor/OFD/object binding. It admits only ordinary
local regular-file backing; devices, FIFOs, virtual filesystems and unknown
backing refuse before the normal open hook. The filesystem probe uses a
temporary private scratch mapping, removed before the real open, and the
probe descriptor is closed first so it does not change the visible fd
allocation. Reads, preads and private file mappings stay ordered and repeat
the descriptor and actual `fstat`/`F_GETFL` checks. Synthetic inherited Regular
entries confer no authority; fork starts with no input proofs and exec clears
them. External namespace and content stability remain required, including
between probe and real open; an `O_PATH` lookup itself can perform filesystem
activity. The fresh-`O_EXCL` mutation policy and outstanding-lease observer
fence remain intact. Permanent run-wide input seals are required **before**
admitting writable reopen/truncate or relaxing that fence: `MAP_PRIVATE` is
not a backing-file snapshot. This bridge does not establish full compiler
support. Feature-off retains an empty per-task map and configuration/Option
checks, but performs none of these probes; its host code is not byte-identical.

The startup terminal queries `TCGETS` and `TIOCGPGRP` are admitted only
under an ordered effect grant after actual injected `fstat` and `F_GETFL`.
They retain the original ioctl and argument pointer: Linux supplies `EBADF`
for an invalid or `O_PATH` descriptor, or `ENOTTY` for a proved FIFO or an
ordinary local regular file (also checked by actual `fstatfs`). Synthetic
stdio metadata is never evidence. Real terminals, character devices including
`/dev/null`, sockets and unknown backings refuse; other commands name the
exact descriptor, raw request and kernel-sized request before any ioctl. These
negative queries neither inspect output bytes nor publish file contents, so
they do not discharge the outstanding-output observer fence. Native end-to-end
query coverage is separate from the pure classifier controls.

Compiler startup may also install dispositions for `HUP`, `INT`, `TERM`,
`PIPE`, `SEGV`, `ILL`, `BUS`, `ABRT` and `FPE`. Installation is an ordered
private-state operation, not permission to execute a handler: delivery of
these nine signals refuses in both the ordinary callback and the backend
hook for held/syscall-skip signals, before resume. The existing action parser
checks size and readable input first; a new `CHLD` action must remain default
and omit `SA_NOCLDWAIT`. Mask changes, other action targets and signal/timer
producers remain excluded. Native held-signal/fault controls are still needed;
the classifier tests alone do not establish every transport path. External
signals remain outside the successful-run profile. Self `RLIMIT_STACK` updates
reuse the existing virtual limit handler; they change compatibility state,
not a host-enforced resource limit or a physical CPU timer. No other new limit
mutation is admitted. OFF adds conditional checks at the disposition and
unreported-signal hooks, so its host cost must be measured at the new head.

The successful scheduler startup grant issues a checked, nonreused task
incarnation. Every lease request is checked against that live registration;
consuming deregistration carries the same identity so delayed cleanup cannot
retire a later task with the same numeric TID. This is separate from signal
capabilities, which ptrace does not supply. Same-thread exec retains the task
identity while replacing its MM; nonleader exec refuses before its effect in
this profile. The first real file probe refused at its first open when the
earlier implementation required the unavailable signal identity; it completed
no write and established no parity.

An admitted write settles only its owner's continuous progress and operation
cost. It does not join the peer's clock or publish a global floor. Native custody
lasts through the actual stopped Ready callback; issuing or returning from an
RPC alone does not release it. Reverie authenticates the stopped syscall entry
and operands again after the Arrived callback, before dispatch. Unsupported
injection, signals or a short/failed write refuse; there is no retry policy.
An ordinary global RPC from a task with retained native-write custody refuses
before envelope accounting or generic dispatch and wakes backend cancellation.
Only consuming terminal cleanup after a sticky backend failure may cross that
fence. OFF adds an early policy check, without a ledger lookup or new lock.
If reserving a write ticket succeeds but the following logical transition
fails, both ticket and native custody remain quarantined and the controller
fails. This is terminal containment, not atomic rollback or recoverable retry.

INFO from each local handler is retained as complete formatted records and
published in deterministic operation-group order at subsequent ordered effect
cuts. This preserves payloads and spans, but is **not** the proposed per-line
streaming normalizer: lines within groups cannot interleave. Memory is bounded;
missing completion, capacity exhaustion, formatter/writer errors and unpublished
records at terminal retirement refuse the run. The owned-policy checkpoint INFO
schema deliberately omits physical `round=`: timer skid can change which
transport round settles an already valid owner prefix. Logical checkpoint
identity, continuous time and every remaining payload are still compared.
The compute-only schema retains that field. Non-INFO DEBUG/WARN/ERROR records
bypass retention and remain in host arrival order; retained INFO keeps its
formatting-time timestamp, so published timestamps can go backward and a
warning may precede its handler's INFO. Verification uses the unchanged
INFO-scope BitwiseInfoV1 canonical comparator, including its existing wall-
prefix removal and address ordinals; it is not a raw whole-log byte diff. Final clock/summary publication
also checks the selected sink. The policy does not weaken strict verification.
`tests/c/parallel_owned_file_writes.c` exercises two fresh files, one-byte writes,
parent joins, full-byte reads and repeated clocks. The companion
`tests/c/parallel_owned_bounded_writes.c` checks a real zero-count write and
two 4096-byte writes per child, then all 16384 bytes and EOF after joins.
It does not inspect mtime while a lease is held; that integration check remains
open. Runtime qualification is separate from compiling this experimental
policy.
`tests/c/parallel_owned_fresh_create.c` adds all three exclusive-create access
modes, writes through both writable modes, existing-path `EEXIST` controls,
and separate unsupported creator-read/pread/mmap and nonexclusive-create cases.
Its parent checks metadata, all bytes, and EOF only after each child joins.

The opt-in `--experimental-parallel-policy=logical-frontiers` implementation
uses the existing process-parallelism controller and leaves `precise` as the
default policy. It is still under validation. The first strict raw-static
fork/join probe completed the children's arithmetic and clock reads but refused
on the old deferred-SIGCHLD path; that failed probe is not a determinism result.

The local compute quantum now counts only cumulative own RCB work. Syscall and
instruction costs still advance the complete continuous clock, but do not
consume that compute quantum. An accounted backend tail after an ordered
effect preserves its phase: that effect's non-RCB costs precede the tail's
checkpoint timestamps, and every crossed checkpoint is charged once. Physical
polls never publish the global floor. An asynchronous startup or terminal RPC
may report inherited/already committed time but must not raise that floor;
only an exclusive effect owner may do that. A clock-neutral reply does not
join its caller to a host-timed snapshot of later effects.

A newborn can enter its startup callback before the parent's fork registration.
Its full inherited clock stays in that pending RPC until its authenticated
start grant. Publication then requires exclusive custody and a clock no later
than the committed floor; it inserts the child's component without advancing
that floor. Registration alone does not release the pending clock. At a real
effect boundary, the backend forces the stopped thread off CPU before the
callback reads the endpoint counter, including when the perf mapping cannot
read the active hardware counter directly.

The first pre-effect profile has a total syscall-number/argument/owned-state
classifier. Unsupported operations refuse even if no peer happens to be running
at that physical instant. File writes are restricted to the existing typed
pipe model. Inherited stdout/stderr may also be written after the scheduler,
controller and existing live-task ledger prove the caller is alone: no other
owner, clone in flight, unreaped child, unknown membership or pending terminal
writes. This check uses the inherited device resource, not fd numbers or the
synthetic stdio stat. It does not permit such output while a peer's retained
computation exists. Shared VM, timers, signal sends, new signal handlers,
futexes, arbitrary prctl/ioctl and unknown syscalls refuse. Supported bootstrap
operations manipulate only the task's own private memory and narrow TLS state.
This deliberately excludes ordinary compiler startup and file output until the
mapping/backing-object protocol supports them; the earlier compiler result
belongs to the precise policy.

Default-ignored SIGCHLD needs separate treatment from a guest signal handler.
The implementation retains an exit witness while the child holds ordered
effect custody, waits for actual kernel exit publication before any resume,
and authenticates the resulting notification through the existing dequeue and
duplicate ledger. At a delivery stop inside retained computation, this happens
**before Arrived**: a clock-neutral request binds the sender's current memory
incarnation and region, checks the committed witness and original kernel
siginfo, and consumes the dequeue ledger under one scheduler lock. Reverie then
resumes the same region and preserves its timer request. There is no endpoint,
counter settlement, floor update, new logical round or ordinary signal callback.
The parent may already have passed a logical quantum physically; that does not
make the ignored notification an observable clock synchronization.

Previously the ordinary signal callback discarded SIGCHLD only after Arrived
had settled the parent's physical poll count. That let host-dependent skid
change later clock reads and ordering. Requiring a particular kind of physical
hold instead would make admission depend on where a poll happened to stop.
The transport path therefore proves that the notification has no guest effect,
rather than treating its physical position as a deterministic boundary.

A missing witness, caught/blocked signal, unknown mask or unresolved publication
must refuse. Coalesced notifications need not all arrive: unused witnesses
create neither a synthetic signal nor a missing-delivery obligation. This is
specific to the current profile, which prohibits installing handlers, changing
the mask or explicitly waiting for signals. Wait/reap decisions use the ordered
child-exit record, not the notification count. An unused private witness may
therefore differ between physical deliveries without changing an admitted
observation. Ordinary signal callbacks still require exclusive effect custody;
only the authenticated transport may consume a witness inside computation, and
it requires exactly `Claimed(false)` from the existing dequeue ledger. The
mask reads use procfs under the scheduler lock; that pre-existing lock cost
remains an open performance concern. The retained timer
policy requires overflow records so a disregarded signal stop cannot cancel
its polling backstop. That capability is checked before retained continuations,
independently of whether a physical child notification happens to arrive.

The regression control is `tests/c/parallel_ignored_child_clock.c`: the child
exits immediately, while its parent performs fixed arithmetic across many
quanta, reads monotonic and realtime clocks, waits, and writes the results
after joining. Compile it with GCC using
`-O2 -g0 -static -nostdlib -no-pie -fno-pie -ffreestanding -fno-builtin
-fno-stack-protector -mno-red-zone -fno-asynchronous-unwind-tables
-fno-unwind-tables -Wl,--build-id=none -Wl,-e,_start`. Run it with argument
`run`, a fixed strict epoch, `--experimental-parallel-policy=logical-frontiers`,
`--experimental-parallel-processes=1` and `2`, and `--max-timeslice=1000000`.
The CLI currently also requires `--panic-on-rcb-overshoot`. That flag governs
precise timers; it does not impose an exact physical boundary on retained
lower-bound polls. Their correctness instead depends on fixed logical cuts
and full endpoint counts. Compare the entire
canonical INFO stream, output clock values and final per-owner clocks across
repeats and widths; a successful exit alone is insufficient. Physical poll
counters should be retained separately to demonstrate that the control varied
the physical stop. `tests/parallel-ignored-child-clock.rs` automates native
validation, three literal strict pairs per width, full cross-width comparisons
and mandatory perturbed-log/output controls. It must run inside a bounded
harness and refuses existing output paths or zero pairs; its help lists the
required repository, compiler, CLI, guest and new output paths.

The separate `tests/c/parallel_coalesced_child_clocks.c` control has two children
with different fixed arithmetic lengths and exit statuses. Its parent samples
both clocks repeatedly and reaps both children. Small-quantum runs must retain
the physical poll and ignored-notification DEBUG records as coverage evidence,
while comparing the unchanged full INFO stream and complete output. Different
quanta have different logical histories and are separate comparison groups.
Absence of the intended coalescing or late-poll shape is missing coverage, not
a passing demonstration of that shape.

Retained physical polls use a real PMU overflow even when the requested
distance is only one through five branches. An artificial notification can
otherwise stop the task before any instruction executes and rearm itself
forever. The hardware sampling period is at least six branches; the event's
requested minimum stays exact, and the reported counter includes all actual
progress and skid. This is a lower-bound notification contract, not a larger
logical quantum. Ordinary imprecise timers and precise stepping keep their
existing transports.

An observable retained endpoint carries the counter that Reverie sampled
after forcing the stopped task off the CPU. Detcore consumes that value
directly; a missing endpoint refuses before the arrival request, and it does
not fall back to a second clock read. This makes the counter's origin explicit
without changing the precise policy's existing read path.

For physical-timing tests, `REVERIE_RETAINED_POLL_SEED=<decimal u64>` splits
each newly requested retained poll into a shorter physical request. Zero is
an enabled seed; an absent variable leaves the distances unchanged. The
per-task sequence uses no PID, wall time or shared random state. Its draw
ordinal survives exec in the same task; internal spurious rearms keep their
selected request. Invalid values refuse before retained computation begins.
The controller retains its original target and receives the full actual
counter. DEBUG records expose both the requested and selected distances;
coverage requires different actual stop-counter vectors, not merely different
programmed minima. Full INFO, output and clock comparisons remain unchanged.


## Queued process creation under the private-process profile

The current prototype permits one process-creation window at a time. During
vfork's shared-memory interval, physical dispatch has width one. The child
and unrelated private processes take turns; the suspended parent is not a
second independent compute owner. The window remains installed through
native birth, the child's exec or exit, and the parent's complete ordered
rejoin. The existing admission check still refuses an overlapping window.

A different private process can reach fork, vfork or clone while that window
is active. Its original syscall-entry callback now stays held before an effect
grant. The number comes from the backend's retained entry with an authenticated
x86-64 ABI; an unknown ABI is never decoded as x86-64. Queuing grants no syscall
permission: unsupported clone forms still reach the normal named refusal when
selected. Creation by the active child is not queued behind itself; it reaches
the existing nested-window refusal.

Only a completely exposed creation stop waits outside effect selection. Until
all of its actual computation is exposed, that process still contributes its
ordinary prefix bounds and checkpoints. Afterwards it cannot run or emit a new
effect while waiting, so it contributes neither a proposal nor a new compute
round target. Other ordinary effects remain eligible. Closing the complete
window makes the waiting creation eligible again; its grant joins the current
published floor. Waiting neither adds branches nor changes the continuous clock
formula. The release-to-parent-continuation gate still prevents peer selection
or a new round in that intermediate interval.

`tests/c/parallel_queued_vfork.c` is a freestanding x86-64 regression fixture:
two private fork children each vfork, spend a fixed instruction sequence in the
shared-memory child, exec the same image, and wait. The original parent joins
both creators. Build it with `cc -O2 -g -nostdlib -ffreestanding
-fno-stack-protector -fno-pie -no-pie -Wl,--build-id=sha1 -Wl,-e,_start
 tests/c/parallel_queued_vfork.c -o FIXTURE`. It accepts `run` as an argument.
The bounded test protocol uses strict ptrace runs with the canonical epoch,
`--experimental-parallel-policy=logical-owned-files`, widths 1 and 2, the
ordinary 200 ms slice, INFO logs, and the BitwiseInfoV1 comparator. This fixture
does not establish arbitrary nested creation, signal handling, or parent-death
reachability. The standalone provider tests and scheduler controls remain
separate evidence, and the interpreter object-identity residual remains open.


### Pending vfork obligations and cancellation

The logical controller waits for lifecycle events; elapsed host time never
chooses a turn or completes a receipt. On backend failure it now snapshots the
open vfork window before revoking progress. The diagnostic is named
`parallel-process-vfork-stall` and contains the parent lifetime, MM and native
incarnation; the child MM and native incarnation when born; the creation
operation; and the missing native birth, registration, release-clock,
parent-return and whole-set-rejoin receipts. A pending report describes an
incomplete operation, not proof that the backend was permanently stuck. The
backend's primary cause and exit status are preserved.

Dropping a suspended controller future also logs its last complete snapshot,
marked `source=controller-cancellation snapshot=at-wait`. It takes no scheduler
lock and changes no clock or permission in Drop. A normal notification
disarms that report and causes the controller to recheck all custody under
the scheduler lock. Birth, registration, release by exec or exit, native
return, request publication, retirement and failure are covered by
scheduler-level notify-before/after-wait controls. These controls use
constructed native receipt inputs and are not kernel lifecycle coverage.

The freestanding `tests/c/parallel_vfork_cancel.c` control suspends its parent
in a real vfork while the child computes indefinitely. Through the bounded
runner, use the logical-owned-files profile at width 2 with strict mode, the
canonical epoch, INFO logging and `--timeout=3`. Expected outcome is the
named active-window report, bounded reap of both tasks, and exit 124. This
is a cancellation test, not a successful guest execution or parity claim.
A SIGKILL of the Hermit process itself cannot run a final callback; the
external runner's signal/cancellation receipt remains necessary in that case.

### Executable lookup and clone3 receipt corrections

Executable and interpreter lookup first retains an `O_PATH` object, then
checks that it is an ordinary, unprivileged regular file before opening data
through that retained descriptor. A FIFO with no writer is refused as
`parallel-process-exec-input-nonregular-or-privileged`, without waiting for
a writer. Replacing its old pathname does not redirect the retained object.

The ptrace process-lifecycle provider no longer rereads a guest `clone_args`
buffer after Linux has consumed it. A clone3 birth receipt requires the exact
native attempt's verified immutable reserved-input image, bound to the actual
syscall and registers. Without that image the observation is unavailable by
name (`native-process-clone3-immutable-input-unavailable`); it is not a claim
that ordinary Linux clone3 failed. Hermit's existing chosen-ID staging supplies
that image. The standalone positive changes the original argument buffer after
capture and verifies that Linux and the receipt use the retained copy. Its Tool
actually parks the child until the parent reaches wait4, then parks the parent
until child exit, satisfying the input facility's serialization contract. A separate
native negative control has a real process continually rewrite exit_signal in
shared clone_args; the old provider fails its refusal assertion, and the fixed
provider refuses the observation by name.

These corrections do not establish parallel creation/write coexistence or
strengthen the declared interpreter-identity residual. The queued-creation
fixture now treats every return from its expected successful exec as failure;
a missing executable is not a successful lifecycle in that fixture. Scheduler
refusal controls use constructed native facts and injected stale/lost entries,
so they do not establish native kill, signal, or cancellation reachability.


### Owned writes beside a registered creation window

An unrelated private process may use its existing fresh-file write lease while
another process has a registered vfork child. The scheduler checks the writer's
current task lifetime and MM, its private descriptor table and exact lease.
The writer's thread, process and MM must be disjoint from both creation
participants, and its files identity must differ from the creator's. Missing
child registration, writes by either participant, and the release-to-rejoin
interval still refuse as `parallel-process-local-write-during-creation`.
A new creation still waits for every outstanding native write to finish and
reach Ready. No pathname, caller boolean or new RPC grants this exception.

The write retains its physical slot and ticket until its actual Linux return
and the stopped post-handler Ready. The whole-set rejoin gate and the one-slot
vfork dispatch rule are unchanged. This permits creation and private-file work
to make progress in one run; it does not itself prove simultaneous kernel
writes or physical overlap during the shared-memory window.

The canonical journal must also respect each computing owner's continuous
clock. Its future record bound is that owner's exposed local prefix, without
clamping it to the global effect floor. An ordinary ordered effect waits for
those bounds before publishing; exposed effects still join the floor. This
prevents a low-local-time checkpoint or private write from arriving behind a
previously published journal cut without rounding or jumping the local clock.

`tests/c/parallel_creation_owned_write.c` combines a vfork/exec child with two
private siblings that create separate files, compute, and write two bytes each.
The original parent joins all children before checking both files and stdout.
It has `compute` and `writes` modes; only the latter exercises coexistence.
The small model controls use constructed lifecycle facts and are not kernel
reachability evidence. The native fixture and strict captures supply that
separate evidence.


### Failure-only permission queries for absent paths

With retained output leases, an outside `access`, `faccessat` or `faccessat2`
lookup may now carry an actual `ENOENT` or `ENOTDIR` into a private one-use
grant. This is distinct from the regular-file grant: it permits only the
original failing query, not success, content access or a replacement object.
The ordinary feature-OFF and no-outstanding-work routes are unchanged.

The provider copies the pathname and retains the lookup base, then probes with
`openat2` using `O_PATH` and no symlink or magic-link traversal. Only those two
kernel errors admit the failure path. It pins the nearest existing textual
prefix, first trying the spelling with trailing separators removed before
ascending one component. This rule applies at every ascent: `file//child`
must try `file/` and then `file`, never skip directly to its parent. Dot and
dot-dot remain textual and are resolved by the kernel with the original
symlink protections; `missing/..` is never collapsed lexically. The full
original query is not normalized or rewritten. The provider checks that the
selected prefix is a regular file or directory on an admitted ordinary
filesystem, and fences its inode
against every unjoined output lease. Unknown backing, symlinks and owned-file
aliases refuse by name. A literal descendant of the creator's original path
can still receive the pre-existing logical `ENOTDIR` answer; that is separate
authority and does not use this new grant.

The scheduler authenticates the owner and exclusive ordered custody, including
completed-native plus Ready evidence. Before and after the original Linux
query, the provider checks the retained prefix's identity, mode, ownership and
ctime, the current lookup base and copied pathname, and the exact failed
lookup. The native result must equal the captured error. Unexpected success,
a different errno or a changed proof refuses before guest continuation. Only
the original syscall's validated errno is a guest answer; a failed probe is
a Tool refusal. External filesystem stability remains Hermit's premise.
No local or global clock formula changes. RPC revision 77 binds the separate
`PermissionFailure` variant; prototype revisions require renumbering at integration.

`tests/c/parallel_missing_permissions.c` checks both errors across all eight
permission modes and valid flags while retaining a fresh-file lease. It takes
an empty output root and a frozen ordinary input file; derived missing and
non-directory paths are the queries. `parallel_missing_permission_fences.c`
takes the same two arguments plus a query that Linux answers with ENOTDIR;
it is used for procfs, intermediate-symlink and alternate-spelling owned-prefix
refusals. Native file-appearance testing currently covers the result classifier,
not an external writer racing the live provider. Neither this scope nor its
controls admit a successful read-only open while other output leases remain.

### Ordered read-only inputs with retained output leases

The input extension permits a read-only open of an authenticated ordinary
regular object while unrelated fresh-file output leases remain unjoined.
It does not make input effects concurrent. The scheduler still holds the
exclusive ordered effect turn and requires every native write to have completed
and reached Ready. An O_PATH probe classifies the actual inode and filesystem
before the real open; the input registry check refuses that inode if any
retained output lease names it, including the caller's own output, hard links,
closed descriptors and exited but unjoined owners.

Only O_RDONLY with the existing optional O_CLOEXEC/O_NOFOLLOW/O_LARGEFILE flags
enters this proof path. The normal Linux open supplies the actual return, and
the existing original-open and installed-description checks bind its real
object, open-file description, fd slot, files table, MM and task incarnation.
The disjointness check repeats at original completion and proof publication.
A later ordered read, pread, private file mapping or close can use that proof
only after rechecking its actual descriptor identity and current registry
separation. An inherited catch-all Regular descriptor has no such authority;
neither shared mappings nor reads of unjoined outputs are admitted. Unknown
backing, devices and FIFOs refuse without executing their open hooks. External
filesystem stability remains a premise, as with the earlier input profile.

The general observer fallback stays closed; the new branch selects a mandatory
proof, not Allow. Existing fresh-output read/pread/mmap and untracked-close
negatives remain. Missing read-only-open targets while outputs remain are
still refused by name; the failure-only access grant is not an open grant.
Feature OFF does not call these paths. RPC revision 78 adds the input object
check and must be renumbered at integration with the other prototype.

`tests/c/parallel_retained_inputs.c` retains a created output, then opens a
frozen independent regular input twice and checks read, pread, private mmap
and close against fixed bytes. `parallel_retained_input_fences.c` supplies
the open-only counterpart for owned aliases, procfs and FIFO targets. These
checks establish ordered input authority, not parallel readers or build speedup.

### Procfs bind boundaries and complete input opens

A file or directory bind over procfs must not turn a refused backing into
permission authority. For a failed-path grant, retain the selected prefix's
actual `STATX_MNT_ID` and its directory ancestry through the first parent on a
different mount. Every retained directory, including that boundary parent,
must have ordinary backing. Recheck the held identities, mount IDs and current
lookups before and after the original query. The existing owned-inode refusal
runs first. Unrelated ancestors beyond the selected mount boundary do not
supply this proof. Relative lookups end at their retained lookup base.

A rendered procfs answer is a separate route. In the default rendered profile,
`access("/proc/version/")` returns modeled ENOTDIR before the failure-only
permission grant. The DEBUG event `parallel-rendered-procfs-answer` identifies
that route. The trailing-only control must match native and the unchanged
binary; it must not be misreported as a native grant refusal. By contrast,
`/proc/version//child` reaches the grant and a file bound over procfs is refused
by the backing fence. Record/replay and post-chroot nonrendered routes are not
newly admitted by this extension.

Input opens have a common success boundary. The exact Opening stays with
`handle_openat` while its private implementation borrows it. Only the normal
original-open, installed-description and final proof path consumes it. Any
successful early return that leaves it pending, including rendered-placeholder
success, refuses as `logical-owned-input-open-completion-missing` before guest
continuation. Normal handler errors remain errors; no synthetic successful
fd can replace a denied native open. The normal proof and resource-release
order is unchanged.

The input O_PATH probe now uses `openat2` with RESOLVE_NO_MAGICLINKS. Ordinary
symlinks remain permitted; magic links and unavailable lookup mechanisms refuse
by name. Every probe error, including internal scratch errors and the older
no-retained-output route, is a refusal rather than an answer substituted for
the original open. Missing read-only opens are therefore refused even without
an outstanding output; supporting their original Linux error needs separate
failure-only open authority. The ordinary feature-OFF handler is unchanged.

`tests/c/parallel_retained_input_denied.c` checks that a bound source which the
real guest credentials cannot read never becomes a successful placeholder fd.
Its native oracle must establish EACCES; mode 000 alone is insufficient with
DAC override. The recorded control uses an unmapped source group and records
the guest credential maps. The existing input/permission controls and precise
negative expectations remain.

The extra ancestor fstat proof reads currently use the existing INFO logging
helper. Consequently the permission fixture's old/new full INFO comparison
fails (1,183 versus 4,783 records), although guest outputs, syscall counts and
virtual time match and the new width/repeat population is bitwise identical.
No records are stripped. Moving only internal proof-read diagnostics to DEBUG
is a proposal for review, not part of this change; these reads do not themselves
publish guest effects, but their diagnostic value and the INFO contract need
review before changing the level.

### Virtual sysinfo in the private-process profile

The profile admits the existing fully emulated `sysinfo` handler as an ordered
observation. Uptime comes from the committed virtual clock minus the exact
epoch, plus the configured boot offset, projected to Linux integer seconds.
This projection does not round or change the underlying continuous clock. RAM
comes from the configured guest memory; load fields and the process count keep
the existing modeled constants, and the other memory categories remain zero.
No host `sysinfo` request or host load, uptime, or memory observation is made.
The output uses the existing initialized 112-byte ABI serializer, and null or
unwritable output pointers retain EFAULT. The fixture
`tests/c/parallel_sysinfo.c` checks those fields and errors with two private
children holding separate fresh-file leases. Native mode checks ABI/errors
only; host machine values are not expected to equal the virtual model.


### Verified objects and rendered procfs in the private-file prototype

An authenticated ordinary input descriptor must remain ordinary at completion
and at every read, pread and private mmap. A pathname-derived procfs snapshot is
incompatible with that proof and refuses as
`logical-owned-input-ordinary-object-has-procfs-semantics`. This first repair
refuses the ambiguous open; it does not claim native access through all procfs
bind spellings. An unfinished placeholder still refuses at the common open
completion seam. Its pending-success refusal remains defense in depth: the
unchanged completed_result unit test exercises it, but no authentic runtime
trigger is currently known past the shared gate. Ordinary native opens still
reach completed_result after finish_open consumes the opening, and the retained
input captures exercise that normal completion path. A runner-applied mutant
that disables the shared gate supplies a separate runtime witness for the
pending-success backstop; this does not claim natural production reachability.

Every `Ok(Some)` and modeled errno returned by `rendered_procfs_at` crosses
its identity gate, covering its five callers: open, stat, readlink, permission
and the still-unadmitted statfs. Adjacent path-model answers do not all call
this function: placeholder-directory stat, placeholder/own-task links and
exec-record readlinks remain outside the gate and rely on authentic container
procfs. No startup-wide root authentication is claimed.
In the logical parallel profiles, pathname import is shared before classification
or component collapse (`syscalls::pathname`). Detcore reads at most PATH_MAX
bytes including NUL, preserving the original bytes and relative spelling. A
proved native fault in a needed page becomes EFAULT; no NUL within the bound
means ENAMETOOLONG without observing the following page. Observer errors and
unproved access instead refuse as `logical-pathname-user-access-unproven`.
This covers placeholder stat without adding entry-identity authority to it.
Generic CString imports for argv/environment retain their legacy observer
reader, whose permissions do not establish native Linux copy semantics. OFF
also retains that reader and its known defects (dh-2m5v4i).

Reverie's generic `MemoryAccess::read_native_user_page` defaults to a named
unsupported result. Its x86 ptrace implementation reads fresh smaps and the
stopped task's PKRU for every import, before any forced copy through proc mem.
Native x86 reads can use a write-only VMA; PROT_NONE and protection-key access
disable still fault. Foreign GUP success is not protection-key proof. This
includes implicit execute-only keys and untrapped WRPKRU on key zero. Only the
kernel's standard XSAVE layout is cached; tracer affinity never changes.
The scanner skips memory counters and parses headers through the selected VMA,
then its ProtectionKey and VmFlags. It keeps the next VMA for a hole so a
possible grow-down expansion remains unproved. There is no mapping cache,
text memo, syscall-observed fast gate or invalidation assumption. Accounting
counter changes therefore cannot make access facts stale. The caller retains
the stopped task and stable MM; the private-process profile and held vfork
parent provide that custody. Other providers keep the full unsupported refusal.

Pointers with bit 63 set fault, including `usize::MAX`, before range arithmetic:
x86 Linux's user-copy address mask cannot admit that half even with LAM.
Special mappings, unproved copy failures, possible stack growth, and other high
or tagged address modes outside the supported range refuse by name. This is not
a claim of total Linux fault equivalence. No new pkey syscall admission is
added. The native allocated-key inverse case is tested directly in safeptrace;
the CLI profile still refuses pkey_alloc. The key-zero stat control distinguishes
a modeled success from native EFAULT; the earlier key-zero access control alone
did not distinguish the importer. Execute-only controls also run through the
CLI. The standalone test skips allocated-key modes by name without host OSPKE
and derives execute-only permission from the native return. The no-OSPKE
branch has not been exercised on a second host. Openat's pre-existing pathname-import versus flag
validation order is retained and is not a claim of Linux parity for every
invalid-argument combination. An overlong stat pathname under an owned lease
can still become a named metadata refusal instead of ENAMETOOLONG. The five
original length reds, precise negatives and continuous clocks are unchanged.
Component limits remain the existing lookup policy's decision. In the measured
`/proc/<name>/../version` control, a 255-byte absent component receives native-
equal ENOENT through the procfs-level policy. That policy declines a component
over 255 bytes; the 256-byte case reaches the missing-path permission proof
and refuses procfs backing, while native returns ENOENT. This is a retained
reach limit, not a successful native-parity result.
The gate retains the actual `/proc` root, requires statmount to identify the
whole procfs root (not a bound subtree), and walks each component while checking
the same unique mount ID. Procfs magic alone is not identity: binding pty over
random must not publish random's modeled boot_id or uuid answer. A mount
substitution, unresolved symlink/parent alias, missing modeled entry or type
mismatch refuses by name. A lookup failure can authenticate a modeled errno
only when it agrees; the probe never supplies a replacement guest answer.

Ordinary backing keeps `logical-rendered-procfs-backing-unproven`; procfs entry
substitution refuses as `logical-rendered-procfs-entry-identity-unproven`.
This conservative profile does not render through unproved aliases or procfs
submounts, including an otherwise harmless same-entry bind. Every modeled
answer routed through this gate via `/proc/self`, `/proc/thread-self` or another
procfs symlink refuses, with or without a lease; adjacent own-task answers
outside this gate are a separate limit above. A modeled success also requires
the native regular entry: a host lacking an entry supplied by the model now
refuses where 6354e6bc answered. This is another host-dependent reach reduction.
`/proc/version/`
without a bind keeps its modeled, native-equal ENOTDIR. With an ordinary bind it
refuses: an intentional reach reduction, even when the old answer equaled
native. A later extension could derive ENOTDIR from a verified regular object.
These proofs still assume stable external filesystem/namespace configuration;
they are not snapshots against concurrent external mount mutations.

Failure-only and ordinary-directory permission grants retain every physical parent
through the namespace root, including every nested mount boundary. A relative lookup ascends from its
retained descriptor, not a lexical stopping point. Root is recognized only when
`..` has both the same inode and the same unique mount ID. The chain is validated
before and after the original Linux query. Autofs is allowed only as a retained
ancestor, never as a selected input: `/home` may be an automounter above an
ordinary mount, but that does not justify stopping before an outer procfs or
device boundary. No guest autofs operation is granted by that exception.

Mount type comes directly from unprivileged `statmount` for the retained unique
mount ID, and is cross-checked against the pinned object's filesystem magic.
A total allowlist of (magic, filesystem-type) pairs distinguishes devtmpfs from
tmpfs despite their identical magic; an unknown type refuses. Ext2/3/4, XFS,
btrfs, tmpfs, squashfs and erofs are ordinary. Authenticated autofs is allowed
only as an ancestor, with explicit unit controls for both roles. The selected-
autofs refusal has no runtime control; ordinary successful missing-path runs
exercise the autofs-ancestor direction. This type-name allowlist governs missing-path and ordinary-directory permission
proofs. Input probes and existing regular-object grants still use their older
magic-only check; no broader allowlist claim is made.
An overlayfs
container root is not admitted and therefore refuses every missing-path or
ordinary-directory grant: this is a host-topology reach loss, not a claim of
overlay-root compatibility.
The proof never trusts an operator-replaceable mountinfo pathname. Unsupported interfaces,
missing result masks or mismatched identities refuse by name. This experimental
permission proof therefore requires Linux's `STATX_MNT_ID_UNIQUE` and `statmount`
interfaces (Linux 6.8 or newer). Feature OFF does not use these checks.

The raw x86-64 controls are `tests/c/parallel_input_object_bytes.c` (ROOT, INPUT;
reads, preads and privately maps before checking all bytes) and
`tests/c/parallel_permission_object.c` (ROOT, INPUT, QUERY, expected-result code).
Their failure cases use real CLI binds, including same-type directory binds;
a directory cannot be bound over the regular `/proc/version` file. New tests
and source do not claim simultaneous kernel writes, concurrent readers,
compiler completion or a speedup.

## Ordinary-directory observations

The logical-owned-files prototype admits `access`, `faccessat` and `faccessat2`,
the stat family, and read-only `open`/`openat` on authenticated ordinary
directories. Each operation has its own grant. The common
`parallel_permission::RetainedDirectory` proof holds the selected kernel object,
lookup base, complete physical ancestry and unique mount identities under
uninterrupted ordered effect custody, with live owner/incarnation and
unjoined-lease disjointness checks.

Before and after the real operation, it checks each retained directory and
its lookup again: inode, mount, mode, uid, gid, IMMUTABLE and APPEND
attributes, POSIX access/default ACLs and all listed security xattrs. Refusals identify the changed field or xattr name,
without publishing its value. Ctime is deliberately excluded: unrelated entry
churn changes it without changing permission. Listing/reading errors refuse;
an unavailable observer is not an empty attribute set. Linux `listxattrat` and
`getxattrat` read the held directory through `.`, because their empty-path fd
helper does not accept `O_PATH`. `statx(AT_EMPTY_PATH)` reads the inode flags
from the held pin. A `statmount` receipt for its UNIQUE mount ID also retains
the superblock's `SB_RDONLY` and the separate mount `MOUNT_ATTR_RDONLY`.
Both states are compared on every held-object and lookup recheck. Unsupported
interfaces, missing masks or mismatched mount identity refuse by name.

When both inode-attribute mask bits are reported, the proof retains and
compares them even on a read-only superblock. This preserves detection of an
external read-only -> writable -> attribute change -> read-only cycle between
observations. Only an incomplete mask can use the proved-read-only-superblock
waiver. On a writable superblock an incomplete mask refuses as
`logical-directory-permission-immutable-append-unreported`. Linux v7.1
`fs/namei.c:599-608,628-637` returns EROFS for MAY_WRITE before IMMUTABLE on a
read-only superblock, and neither bit affects read/search. This preserves the
proof rule for erofs and squashfs, which use
read-only superblocks but omit one or both bits. A read-only bind on a writable
superblock cannot borrow that exception. Real private-tmpfs remount tests
exercise the production reader with controlled missing masks; actual erofs
and squashfs image execution remains UNPROVEN. There is no autofs exemption:
this host's writable `/home` autofs does not report the bits, so a proof
crossing it refuses.

Linux supplies the actual permission answer with the original credentials.
The proof does not replace Linux v7.1 `generic_permission` (fs/namei.c:516,
including ACL and directory capability checks) or `inode_permission`
(fs/namei.c:623, including filesystem/security policy) with mode-bit arithmetic.
The extra parent lookup can itself require search permission (`may_lookup`,
fs/namei.c:1951), so the measured no-search native-parity failure remains a
named reach limit. Missing-path proofs retain their previous identity-only
ancestor contract; ordinary regular-file inputs retain their separate proof.

The external-filesystem stability premise remains. Before/after observations
are not an atomic snapshot against an external actor changing and restoring
state between observations. Guest mapping, namespace and mutation operations
outside this profile remain refused.

Regular-file permission queries (`Kind::Object`) still compare only `stable()`
(raw inode, mode, uid, gid and ctime) plus the mount ID. They do not use the
directory permission snapshot. Read-only or noexec remounts can therefore
change W_OK or X_OK without being detected by those comparisons. The stable
external-filesystem and namespace premise above remains required for them.

### Metadata and read-only directory descriptors

A metadata grant binds the actual raw Linux stat before the existing
canonicalizer writes the answer. Directory opens accept exactly
`O_RDONLY|O_DIRECTORY` plus optional `O_CLOEXEC`, `O_NOFOLLOW` and
`O_LARGEFILE`. Bare read-only directory opens, `O_PATH`, creation/truncation/
write flags and non-directory objects do not borrow this authority.

An open grant binds the original Linux return, the installed file-table slot
and open-file identity, then checks the actual fd's inode, mount and flags.
Every success route must complete that proof. An internal probe errno or an
alternate modeled success cannot replace the original open. Error results also
consume and revalidate the proof.

Proof descriptors must not change the guest's lowest-free-fd allocation.
Before the original open, the selected pin is duplicated and its old, lowest
slot released; the real open must return that slot. The object stays pinned
throughout. The relocation checks the original dirfd operand only for
relative or empty paths; Linux ignores it for absolute paths. A single-holder
native fd-table guard excludes threads and
CLONE_FILES sharers before directory proof allocation and on rechecks.
Duplicate failure, including EMFILE, is a named proof refusal rather than a
fabricated guest errno. The final open-handler return checks that every proof
fd is closed before publishing either success or an original Linux errno.
The one-free-slot capacity control uses a real native syscall seam in a unit
subprocess; the profile does not admit a runtime RLIMIT_NOFILE mutation.

`parallel_directories::DirectoryProof` lives in a separate private runtime
descriptor map, never in `parallel_input_descriptors` (which grants input
bytes and private mmap). It is neither serialized nor inherited and is cleared
by exec/close. Each use rechecks owner/MM/file-table incarnation, fd/open-file
identity, actual mount/object, complete ancestry and every unjoined output.
Only metadata, permission queries, checked relative lookup and close use it.
Read, pread, mmap, getdents, dup and fchdir remain named refusals. Descriptor
ancestry follows actual `..` pathname lookups even for an original `fstat(fd)`.

New observation routes share the plain-run stream guard before host proof
reads. Recorder and Replayer both refuse with
`logical-private-directory-binary-stream-unsupported`; flags cannot disguise
their actual Tool role. Existing OFF record/replay and legacy no-outstanding
metadata are unchanged. The saved CLI Recorder/Replayer policy pair and
Detcore stream-guard tests cover that rule. This is not a binary
record/replay execution claim for the new routes.

### Existing metadata policy reached by more objects

No timestamp or clock policy is introduced. `determinize_stat` in
`syscalls/files.rs` already maps inode/device identities, reports ordinary
directory size/blksize/blocks as 4096/4096/8, and maps a positive link count
to 1 (retaining zero). It already sets atime, ctime and btime to the epoch.
`tool_global::ObservedMtime` already preserves initial canonical mtime 0 or 1
with zero nanoseconds, maps other first observations to the epoch, and the
existing inode ledger records later guest mutation time. Continuous local
clocks and ordered dependency merges are untouched.

The native-oracle fixture compares directory type, mode, uid/gid and identity
relationships. Its field dump compares virtualized fields with the existing
serialized Hermit policy, not raw host bytes. Inode numbers may differ across
scheduling policies; stat and statx must agree within a run. Strict ptrace
captures compare complete INFO with BitwiseInfoV1 across widths 1 and 2.
Directory observations remain serialized effects; this is no claim of
simultaneous directory syscalls, simultaneous kernel writes or faster builds.

### Evidence and limits

The predecessor's ancestor-ctime refusal was a reach defect: a real
parent-entry churn control fails there and succeeds with the new permission
comparison. Real chmod and ACL-change tests still refuse. These mutations are
unit-level observations, not a runtime mutation-race proof. A mutant replacing
the production ancestor validator with identity-only comparison fails at its
named assertion.

`tests/c/parallel_external_permissions.c` retains all three permission calls,
all eight modes and valid flag sets, pathname spellings and searchable
non-writable native EACCES controls. `tests/c/parallel_directory_observations.c`
adds stat-family, fd/empty-path and relative permission observations, open and
close, native/model fields, and content/enumeration/alias refusal controls.
The saved C binary and its source snapshot are bound separately in each receipt.

- The no-search-directory native-parity failure remains FAILED.
- For directory proofs, read-only superblock and mount changes produce a
  named changed-field refusal even when the mount ID is unchanged. Complete
  inode-attribute masks remain compared on read-only superblocks, retaining
  detection when an external remount-and-restore cycle leaves changed flags.
  Other external change-and-restore can still evade the net-state comparison;
  removing ctime loses its extra detection margin. A btrfs read-only subvolume
  is a separate, unobserved state: its owner
  can flip the root flag without changing the compared inode or mount fields
  (fs/btrfs/ioctl.c:1282-1324, fs/btrfs/inode.c:9381-9394, Linux v7.1).
  Stable external subvolume state, idmaps, credentials, encryption/key and
  non-xattr LSM policy remain premises.
- Stale directory-proof entries after close_range or dup2/dup3 may cause
  false refusals; per-use identity does not turn them into new authority.
- Four immutable production-call-site mutants are killed. A combined mutant
  suppressing the older mode/uid/gid/xattr comparisons at those call sites
  survives the full suite; production-path coverage is integration debt
  (dh-b475sl). Predicate-only tests are not claimed to close it.
- Newly opened directory fds have runtime coverage; inherited unproved fds
  remain refused. No launcher inheritance route was added.
- Overlay/unknown backing, symlink, magic-link, rendered-entry,
  selected-autofs and unsupported-interface refusals remain.
  Selected-autofs refusal has unit coverage only.
- The earlier directory-permission plan's unrun procfs-on-procfs,
  overlay/unknown-ancestry, fresh-root-failure and directory-level
  custody-mutation runtime rows remain **SKIPPED**. Predicate evidence is
  not substituted for them.
- The official inventory audit remains FAILED pending real manifest coverage
  (decided: Option A, dh-xiwwra). Manual prototype captures do not satisfy it.

The predecessor GCC run passed directory access and refused directory metadata
at `/usr/lib/gcc/x86_64-redhat-linux/11/include`. The report records the fresh
GCC result after this extension; compiler completion is not implied here.
