# Process-compute runtime prototype

The experimental ptrace mode separates permission to execute ordinary guest
instructions from permission to perform effects. It is disabled by default.
`--experimental-parallel-processes=N --panic-on-rcb-overshoot` selects physical width
one through eight. Width one exercises the same cohort policy without physical
compute concurrency; zero retains the existing scheduler path. This is a rapid
prototype, not a general non-interference guarantee.

`--experimental-parallel-spawn-burst` selects a second scheduling policy
within this runtime. A creator that successfully forks can continue alone while
its new children remain stopped. Another successful fork renews that preference;
a continuation without a new fork, a block, an exit, or 64 successful forks
ends the burst and releases the ready cohort. The fixed budget is independent
of physical width. Shared-MM/thread/vfork creation does not earn this preference.
This allows a fork-join creator to start its children before their long compute
regions begin. It changes scheduling, not mapping independence or effect ordering.
Both policies retain finite precise timeslices and fine-grained branch accounting.

## Execution policy

Reverie's `Tool::handle_compute_region_ready` callback holds a real backend stop
after the previous operation. Detcore gathers complete Linux mapping facts and
queues the task in its existing scheduler. The controller freezes a cohort in
deterministic task order, releases up to the selected number of members, and
waits for every released member to reach a Tool-visible endpoint. The endpoint
calls `handle_compute_region_arrived` before ordinary Tool event handling. Only after
the complete cohort has stopped does the controller admit effects, one task
at a time in deterministic task order.

A raw PMU notification is transport, not a logical boundary. Staging, halving,
spurious wakeups and precision steps retain the original compute permission.
Only the precisely delivered timer callback, or another observable event
interrupting alignment, closes the region. An overshoot refuses the run; it
cannot silently choose a later endpoint. Ordinary requests from every queued
non-held task must be published before charging the next scheduler turn.
Charging and blocked-task maintenance run at most once in that turn, even if
admitting an effect requires another callback round trip. Current clocks still
follow the serial accounting model; the interaction-based extension is specified
separately in [virtual-time.md](virtual-time.md).

Opted-in tasks request earlier physical timer notifications, leaving more
instructions for exact alignment. On the current x86 profiles the final lead
is 20,000 branches. A long staged request first leaves the greater of eight
final leads or 1/32 of its requested branches, capped at half the request.
For a 20-million-branch request that first lead is 625,000. The requested
branch target, instruction offset and overshoot refusal are unchanged.
The timer's cancellation point is fixed by the original request, independent
of staging/halving settings and of which notification arrived. Explicit
skid-margin fault injection retains control of notification placement.
These finite leads do not bound arbitrary interrupt delay, and the larger
alignment tail costs more stepping. Default timers retain their original
notification formula; added policy bookkeeping still needs host-cost
measurement.

The selected transport uses Linux's task-attached synchronous `TRAP_PERF`
sampling notification, with no fasync fallback. An event cookie identifies its
own reports before ordinary SIGTRAP handling. Only the sampling event is
replaced after exec; the continuous counting event survives unchanged. The
effective and saved masks must leave SIGTRAP unblocked at ordinary compute
resumption. Unsupported event attributes, blocked masks and owned asynchronous
or retired-event reports fail by name. These checks do not yet qualify signal
handlers that change their masks, nonleader exec, or timer notifications during
injected syscalls. Cookies correlate reports, not authenticate hostile siginfo.
The native comparison confirmed kernel support but reproduced no late stop in
either transport; it does not establish a delivery advantage or fix the failed
Hermit matrix. The fresh matrix remains required.

The conservative mapping check permits physical width greater than one only
for distinct, single-threaded processes with distinct address spaces, complete
valid mapping descriptions, and no shared writable mapping. Unknown mappings,
shared writable mappings, shared address spaces, or known background work
select physical width one. Existing resource handling remains inside exclusive
effect turns. Mapping facts are collected while tasks are stopped; no member
may execute a mapping-changing syscall while another member computes.

## Assumptions changed

1. An ordinary scheduler grant no longer covers both compute and all following
   effects. The optional Ready/Arrived callbacks separate those permissions.
2. Feature-on scheduling uses closed cohorts and can differ from the legacy
   serial schedule. Width changes physical dispatch, not cohort effect order.
   Conservative serialization retains this feature-on policy; it is not a
   promise of the legacy schedule.
3. Memory independence initially comes from retained Linux mapping information.
   `ResourceID::MemAddrSpace` alone is insufficient: its alias graph is unfinished.
   The mapping check does not exclude every kernel or external writer.
4. Each process keeps a fixed allowed host CPU, assigned before its first
   guest continuation. Threads inherit their process's CPU; new processes cycle
   through the launcher's original allowed set. CPU identities never choose
   effects or enter virtual clocks. This mode does not use the serial CPU
   reservation policy. Precise PMU time remains enabled. No timer disabling,
   clock rounding, reset, or discarded progress is used to obtain agreement.
5. Native application tails settle before a new compute grant. The optional
   path retains their exact attempts and refuses an unproved synthetic not-run
   result instead of returning a fabricated Linux restart result. Bootstrap
   and internal transport remain serial.
6. A signal sent to a held compute stop stays pending for its authorized
   continuation. No legacy resource request is invented to wake it. The real
   signal stop re-enters ordered effect handling. Caught-signal behavior needs
   broader validation than the initial discarded-SIGCHLD exit control.
7. Initial workloads use ordinary code: no raw vvar reads, LSL/RDPID, hardware
   randomness/counter observations, deliberate entry into or modification of
   backend-private syscall stubs, or uncontrolled outside signals/writers.
   These are explicit workload restrictions, not fully enforced admission.
8. The mode requires ptrace, ordered scheduling, virtual time and CPUID,
   precise RCB time with overshoot refusal, full syscall interception, and no
   chaos. Recording or replaying preemptions/schedules and schedule-indexed
   stacktraces are refused. GDB and the rewritten-trap sigreturn route are
   refused. The Tool withdraws Reverie's serialized-execution contract; this
   also disables Reverie's SIGTRAP action/mask repair, which assumes no peer
   runs during the repair. General SIGTRAP handling remains unqualified.
9. The existing model's unresolved obligations remain unresolved. No synthetic
   model permit or caller assertion is used as execution evidence.
10. Feature-on timer transport trades earlier physical stops and more exact
    stepping for additional interrupt-delivery headroom. It does not accept a
    late count or alter virtual-time precision. An unbounded host delay can
    still cause a named refusal.
11. Feature-on sampling requires Linux `sigtrap` and `remove_on_exec` support
    and an unblocked SIGTRAP. The default transport remains unchanged. General
    caught-signal and exec-transfer support needs further validation; the
    synchronous mechanism does not relax the exact branch endpoint.

The existing work/span report remains this feature's measurement component.
It estimates work and paths through recognized dependencies; omitted
dependencies prevent using it as an admission oracle or guaranteed speedup
bound. Artificial cohort waiting is policy overhead, not an inherent guest
dependency. Physical overlap and host performance require separate measurement.

## First validation target

The first target is fork-join arithmetic: two, four, and eight processes each
perform fixed private computation without syscalls, then exit and are reaped.
Compare native execution, feature off, and feature on using equal CPU budgets;
report wall and CPU time, actual overlap observations, and three strict repeat
comparisons of outputs, logged event order, and final virtual times. Then run
independent compiler invocations writing disjoint files. Successful arithmetic
does not establish general shared-memory, asynchronous-I/O, or signal support.

The first successful arithmetic profile uses fork-prefill scheduling and
`--max-timeslice=64000000000`: a finite, precisely counted quantum large enough
for each child's arithmetic region to finish before preemption. The same
quantum applies to its feature-off performance control. This changes preemption
frequency, not the charge per retired branch or the continuity of virtual time.
An earlier trial at the default quantum failed strict repeat verification with
PMU skid overshoot and different event order. Deterministic preempted parallel
compute therefore remains unvalidated; the arithmetic profile does not close
that gap or establish arbitrary-program determinism.

The next validation target uses the default 200 ms quantum, repeated guest
clock reads, both timer-stage policies, zero/default skid-latency budgets and
physical widths one and N. It requires identical canonical INFO events,
outputs and final clocks across settings. Until that matrix succeeds the CLI
prints `parallel-preempted-regions-unvalidated`; the source fixes are not
validation evidence. The earlier 64-second profile remains a restricted result.

At the first head that retained internal timer transport, nine strict pairs
agreed across all eight timer/width combinations and one further repetition.
The tenth pair refused a timer already 7,618 branches past its target before
precision stepping; fourteen cells were not run. That matrix remains failed
and incomplete. The earlier-notification policy needs a new complete matrix;
the accepted prefix is not a substitute for it.

That policy's next matrix accepted two pairs and refused a notification 2,246
branches past the unchanged target; twenty-one cells remained unrun. It is
also failed and incomplete. The synchronous transport's focused backend tests
do not establish a passing Hermit matrix.
