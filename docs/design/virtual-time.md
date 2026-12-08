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

This section specifies the desired extension; it is not implemented by the
current prototype. Each independently executing domain gets a local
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

### Prototype and measurement

The experimental
[`parallel_runtime`](../../detcore/src/scheduler/parallel_runtime.rs) controller
uses closed compute cohorts: members stop before effects are admitted in
logical identity order. Raw Ready/Arrived notifications precede ordinary clock
publication. A first PMU stop is not an exact endpoint; alignment and existing
local RCB accounting occur under the exclusive effect owner. This is an
unvalidated execution prototype, not an implementation of the interaction-only
clock topology described above. Cohort barriers are not a reason to freeze or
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
