# Experimental process parallelism

The admission model in `detcore-model/src/parallelism/admission.rs` reports
precondition failures; its report is not an execution permit.
It currently retains unsatisfied execution obligations and authorizes no live
overlap. A conflict-free memory map does not prove non-interference.
These models have no backend scheduling integration. Any future integration
must place serial grants and wave grants under the same run authority; the
current serial scheduler does not participate in such an authority.

## Run protocol

`RunProtocol` owns one model run's wave or serial effect. It retains that state
when an external handle is dropped; only explicit completion can release it.
Dropping the active non-cloneable wave handle or serial lease causes the named
`parallel-handle-abandoned` abort, visible on the next diagnostic query or
operation. Each grant has its own marker: dropping a completed or foreign
handle cannot poison another grant. Lost compute/effect lease clones still
require an explicit adapter report; the model cannot detect their loss.
A second wave or serial grant is refused while either remains active. A missing
endpoint, unexplained incarnation change or backend failure can permanently
abort the model run with a named cause while retaining its custody diagnostics.
Passing the wrong TID for the next effect is a recoverable `WrongEffectOwner`
refusal. A changed generation or MM reported for the expected TID permanently
aborts: no earlier authorized cancellation accounts for that change. The
first observed abort cause is retained; drop never releases custody.

Wave construction consumes an opaque, non-cloneable admission permit. The
controller computes admission itself, derives domains from the report and binds
the permit to the exact ordered candidates and a run-specific census epoch.
`begin_census` binds an opaque collector before invoking observers and borrows
the controller exclusively through collection. Completion requires an
external-work observer, including operations started before the controller,
and owns the resulting maps and outstanding-operation inventory. Completed
snapshots cannot be reconstructed or relabeled with a fresh epoch. A nonempty
inventory refuses admission before mapping and mechanism checks, and remains
available for diagnostics. An empty inventory does not prove completeness.
Starting a wave or serial effect advances the checked epoch, invalidating older
censuses and permits. Public callers cannot manufacture a wave from arbitrary
domain numbers. `inspect_census` derives domains in candidate order from the
actual map report even when that report refuses admission. Missing domains and
all mapping refusals remain visible. Current admission never mints a permit;
protocol tests use private synthetic fixtures and do not establish physical
custody.

The collector enforces model association and excludes model grants while its
observers run. An observer can still return cached maps or omit a physical
operation. Actual backend freshness and stopped custody remain open under the
named `CensusFreshness` and other execution obligations. Wrapping cached facts
in a new observer does not satisfy those obligations.

The runtime still must associate exactly one controller with a physical run,
collect facts under retained stops, and route all execution paths through it.
The collector also captures each selected segment's logical clock, installed
RCB accounting mode and backend counter origin. A wave retains those histories
before granting any member, including members delayed by physical width.
Endpoints supply absolute backend counter samples, not nanoseconds. Checked
subtraction from the retained origin and the existing cumulative clock
projection derive each charge. Uniform and weighted Q32 updates preserve
fractional and inherited history; `no_rcb_time` is explicitly refused by this
RCB-derived path. Counter regression and arithmetic exhaustion refuse without
staging an endpoint or changing its lease. The full barrier returns exact
after-clocks with its one sum; it never rounds or divides charges by width.

The controller retains the scalar after-clock of every successful model
compute publication as a per-task floor. Later collection and wave activation
refuse `parallel-clock-floor-regression` if a supplied clock is below that
floor, before any compute grant. Floors follow `(DetTid, lifetime generation)`
across segment changes and same-lifetime exec (`MmId` changes). A reused TID
with a new generation is a distinct task; old floors remain retained. The
adapter must authenticate those generations and any nonleader-exec TID
transfer. This check does not establish full-history continuity or physical
freshness: equal or higher scalar clocks can still contain stale or false
history. Global serial/effect charges supply no per-task after-clocks, so they
neither advance nor reset this floor. The floor cannot detect unreported
serial/effect progress between waves.

The ptrace precursor can opt a native operation into observing each attempt's
result, no-issue proof or authenticated lifetime end before its originating
tracee resumes ordinary user code. This is not run-wide execution authority.
The default path skips the extra continuation ledger scan and native-owner
lookup when no required attempt remains. An atomic pending flag still adds a
load and branch, and the session accessor clones an Arc; feature-off host cost
must be measured separately from guest observation parity.

The exact required tail refuses a synthetic `ProvedNotRun` result with
`native-completion-tail-not-run-restart-unproven` before publishing a return
value or resuming user code. It retains the original attempt's first settlement
kind, so nested work and lifecycle completion cannot substitute a native result.
The refusal avoids relying on a synthesized `-ERESTARTSYS`: if a Tool defers the
interrupting signal and resumes without a pending signal, Linux may leave that
internal restart code visible as errno 512. Actual native restart results retain
their existing behavior. The decision is unit-tested; an actual kernel execution
reaching this synthetic branch remains unvalidated. Restart ownership for that
case is an exclusion, not implemented support.
Generic ptrace tests now cover a required nonleader exec and a sibling's group
exit during a blocked required read. They require the exact attempt's
`EffectsComplete` before the replacement-image or target-exit callback, with
the nonleader's TID transferred to the group leader on exec. These authenticated
lifetime boundaries do not recover a native result or authenticate the model's
clock generation and TID transfer. A passing ordinary signal-restart test does
not validate the synthetic no-run branch.

Safeptrace also provides an opt-in, Event-local execution interlock. It refuses
resume, syscall, step, listen and detach requests through the same authoritative
Event, including retained aliases. Dropping its primary handle leaves named
abandonment and inhibition; a separately retained original-ptracer recovery
handle must explicitly release that exact record. Fatal cleanup preserves its
queued stop on inhibition. Acquisition requires an authenticated registered
stop and must occur after transferring any FIFO reservation. A closed reaping
gate is observable, but is not a final-wait or worker-retirement acknowledgment.

This mechanism is not wired to `RunProtocol` and discharges no admission
obligation by itself. Fatal signals and cross-thread lifecycle changes can
supersede a physical stop without an execution request. Register/memory writes,
kernel effects and raw or unbound routes remain outside its contract. The
runtime must retain lifecycle custody, exclude unsupported routes and collect
current facts before a wave; an interlock handle is not a census proof.

Reverie's optional execution observer now has a ptrace path for
`ReadyAfterStart`, `ArrivedAtSyscall`, and `ReadyAfterSyscall`. Each callback
borrows a read-only receipt from an actual stopped generation; its Event-local
interlock remains held across suspension. Ready grants authorize one classified
continuation on that same generation. Arrived precedes syscall dispatch. The
terminal owner retains separate recovery authority; callback cancellation
publishes a named failure before cleanup revokes the grant and releases the
interlock. On x86-64, the skipped-syscall transport checks its kernel-return
signature and registers before a new Ready boundary. Observed queued siginfo
refuses Ready and user continuation. Empty lists do not prove empty pending-signal
bitmaps (Linux can retain pending bits without siginfo), and do not exclude later
signal arrival; signal delivery remains an unclassified stop.

The read-only callback interface supplies no register or memory write capability;
it does not sandbox Tool code. A callback can use separate raw host capabilities
to write registers or memory. The interlock guards execution requests, not those
writes, so a consumer's admission rules must account for them.

This first backend contract supports emulated intercepted syscalls on x86-64.
Native injection, deferred tails, signal/timer stops, exec/fork, unknown-syscall
handling and other unclassified continuations refuse when opted in. Other backends and
`IntoGuest` projection report unsupported installation; `NativeOperationGuest`
forwards it. The backend clock sample is in `Guest::read_clock` units, not an
exact timer endpoint or authenticated Detcore clock history. It waits for the
stopped task to switch out where the counter page requires it, before reading
the sample. Capture precedes the custody mutex and interlock: absent counters
and read errnos refuse by name; existing perf descheduling/invariant panics are
not converted to refusals, but occur before that custody is acquired. No Detcore
runtime caller installs the observer yet. Neither these local boundaries nor their
real-process tests discharge any run-wide admission obligation or establish
parallel guest execution.

The observer receipt can also capture every **retained backend task owner**.
The backend enumerates its task and retained-group inventories, rejects pending
newborn ownership and all retained vfork children, and cross-checks the
inventories to catch owners between registration or retirement steps.
A missing local observer or an owner
outside a held boundary refuses the transaction. It pins every held callback
before rereading maps through the original retained proc directory, checks the
same generations and membership again, and assigns a fresh collection identity.
While captured, callback completion fails the run before it can authorize a
continuation. Explicit release removes only the capture's additional
restriction; the original callbacks keep their stops.
Abandonment or partial-capture failure publishes a named run failure and keeps
the original terminal recovery authorities. No inventory or custody mutex spans
map reads or the capture's ptrace observations, and no caller supplies the
member list or facts.

`try_capture_retained_tasks` first derives readiness from those inventories,
held callbacks and native-work records. An incomplete inventory, an unheld
owner (including one retained during its normal exit hook), retained vfork
ownership or unsettled native work returns `NotReady`
without changing custody, pins, the collection sequence or active reservation,
or publishing a run failure. After the early already-active collection refusal,
the backend inspects every available registered custody, even when an inventory
or observer is incomplete. Fatal corruption outranks an already-held collection,
which outranks unreadiness; fatal and pending diagnostics have fixed priorities.
The backend checks all member states before installing any pin. Custody mutexes
use a private address order solely to avoid deadlock; guards are mapped back
to registration order before members and facts are emitted. Neither order is
a scheduling priority. Successful attempts use the
same map reads and original-generation checks as strict capture. Detected owner
or stop invariant failures publish a named run failure even before pinning,
outside all inventory, custody and native-work locks. Unsupported capture, an
already-held collection and checked identity exhaustion refuse without failing
the run or reserving a new collection. Strict capture preserves its original
initial currentness check: an invalid initiating receipt returns its error
without publishing failure there. The attempt path publishes that error.
Any failure after pinning fails the run.
The strict `capture_retained_tasks` operation continues to abort on not-ready
owners; it must not be used to poll readiness.

The release controls let either process initiate capture, then observe the
other process reach its next real syscall after release while the initiator
stays held. Refusal controls also cover an installed observer parked outside
its callback and an execed `CLONE_VFORK` child still retained by the backend.
The newborn-only branch remains untested independently.
Retry controls cover an actual Effect owner becoming held at its next Ready
boundary, and an already-returned native operation becoming closed. Each first
attempt returns its exact not-ready reason; the first successful capture keeps
collection sequence one, records current facts and releases for actual guest
progress. The retiring-owner controls hold a real child's normal exit hook
open: an attempt returns `OwnerNotHeld`, then captures the remaining owner with
sequence one after the hook finishes and releases it for guest progress.
Strict capture during the same exit hook publishes its named run failure
before returning. A retry control checks the retained-vfork exclusion after
real exec. Retry-specific newborn control remains open. Other real controls
kill the initiating stopped task and distinguish strict return-only currentness
failure from the attempt's exactly-once publication, and retain a first capture
through a nonfatal second attempt before releasing it for guest progress.
The two-process controls require facts in registration order.

Separate private policy tests use synthetic phase values to check every
unheld phase, fixed diagnostic precedence, fatal-versus-pending outcomes in
both orders, and a pin that cannot mask corruption. They do not claim kernel
lifecycle coverage for Installed, Authorized, Running or Skipping. A private
arithmetic control seeds the actual collection registry at exhaustion and
checks that refusal publishes nothing and changes no reservation. These
controls complement the real stopped-owner tests; fabricated private state
is not an admission proof.

Vfork exclusion lasts until the retained child's final retirement, including
after a successful exec. Since glibc `posix_spawn` uses vfork, this prevents
capturing a make job tree while such a job lives. A runtime adapter needs an
authenticated exec/vfork-done ownership transition before using this mechanism;
this increment does not lift that exclusion.

The mid-capture membership-change branch also lacks a discriminating runtime
control. Capture is synchronous on the ptracer's LocalSet; each recorded owner
must already be held, so it cannot start a normal traced clone or exec. A real
terminal event drops the callback and fails the session before owner retirement;
that failure wins before the public currentness check reaches membership.
Physical death during a map read does not itself remove a retained owner.
Forcing the membership refusal today would require changing the live registry,
suppressing abandonment failure, or permitting an unsupported lifecycle route.
None is a test of the existing public transaction. Before a consumer relies on
this defense, a supported ownership transition must supply the missing control
or the redundancy argument must be reviewed.

Before any runtime adapter uses this capture, it must coordinate actual owner
transitions with the nonfatal attempt API, rather than exposing host-dependent
attempt counts or not-ready reasons to the guest. No authenticated all-task
barrier or runtime adapter exists yet. Capture must run on the original
callback execution thread; ptrace asserts that identity in debug builds.
Failed capture, failed release and
drop can synchronously report a backend failure into the Tool. In Detcore that
callback takes the scheduler mutex, so the adapter must not hold that mutex
across any of these operations, including error unwinding. Member order,
physical IDs and backing identities depend on the host; a future adapter must
translate them and order decisions by deterministic task identities, never by
inventory order or physical TID.

This is not yet the complete physical-run census admission requires. A
`CLONE_UNTRACED` child can be absent from the backend inventory. Prelaunch,
imported and observerless native-work histories remain unproved; an empty
native ledger is not absence of such work. Known incomplete native work refuses
capture. Raw Tool capabilities, external writers and fatal kernel transitions
can still invalidate memory facts. The first `ReadyAfterStart` also does not
certify completion of launcher setup or installation of its seccomp filter.
No admission obligation is discharged by this narrower capture, and there is
still no runtime adapter from it to `RunProtocol`.

These are still supplied model observations. The adapter must capture a
settled serial cut from the actual stopped task and publish staged local
clocks, global component baselines and CPU accounting exactly once. An ordinary
RPC must not charge the same work again. Those physical provenance and
publication obligations remain named refusals. The serial deadline phase is
also not implemented by this model.

## Admission

Before a compute wave, the runtime must collect every live task's complete
memory map while holding all compute and native-effect custody. It must bind
each observation to its task and `MmId` exec generation. The checker detects
missing selected tasks and missing, partial, malformed, contradictory or
duplicate map observations. It cannot detect an omitted nonmember or prove
that any task is stopped. Census order cannot choose domains; the model sorts
by deterministic task identity, while the proposed wave keeps its
policy-selected order.

Tasks sharing an `MmId` occupy one domain. A writable shared mapping also
joins every task mapping overlapping bytes of the same device/inode backing,
including read-only and private file mappings at different virtual addresses.
The diagnostic graph is transitively closed over the supplied census,
including unselected tasks. This can over-join: a path through different
mappings of a stopped intermediary does not prove that the selected tasks
interfere. Unidentified writable shared mappings join every other censused
task. An unidentified read-only shared mapping alone creates no edge, but is
still refused. Private copy-on-write mappings alone do not join address
spaces. At most one selected task may occupy each domain; the runtime must
also retain stopped custody of every nonmember.

For this increment every shared mapping refuses overlap, including read-only
mappings: the map cannot exclude writable aliases outside the census. Ordinary
shared pipe and file descriptors need not serialize private computation for
their entire lifetime. The runtime must enforce one effect lease across the
entire run, excluding every compute lease and serial grant. The admission
report does not enforce that exclusion. Alias domains are diagnostic; a
writable shared mapping already refuses overlap before its aliases are joined.

The following obligations remain explicit and cannot be cleared by a caller's
boolean or by a benchmark avoiding the relevant operation:

| Obligation | Evidence still required before overlap |
| --- | --- |
| Census freshness | Backend observations are current and collected under physical stopped custody; an epoch-bound observer invocation alone cannot prove this |
| Clock provenance | Actual stopped clocks, installed accounting modes and precise backend counter origins match each segment and contain no unsettled earlier serial work |
| Clock publication | Atomically publish staged local clocks and global/CPU component baselines once; ordinary RPC accounting cannot charge the work again |
| Interception | Stop before every syscall effect, clock/instruction result, signal delivery and lifecycle effect; no passthrough escape |
| Native CPU identity | Mediate raw RDPID and LSL; masking CPUID advertisement does not prevent either instruction |
| Bootstrap state | Complete provenance for inherited mappings, descriptors and native registrations |
| Nonmember custody | Complete live-task membership and retained stops for every nonmember, excluding competing serial execution |
| AIO/io_uring | Exclude or order retained completions into private buffers, including inherited registrations |
| Device/DMA | Exclude or order device writes and opaque ioctl registrations |
| userfaultfd | Exclude external fault resolvers and order all page changes |
| External backing | Stable readable file backing and no writer outside the controlled run |
| Background operations | Retain custody through native completion and deterministic readmission, even after host return |
| Serial deadline phase | Any armed asynchronous timer or finite timeout forces the serial per-event phase before a compute wave |
| Terminal cleanup | Finish robust-futex and clear-child-tid writes under effect custody before another compute grant |
| rseq | Verify actual native registrations and exclude or mediate kernel writes |
| Instrumentation | Retained ownership for patching, trampolines and provider buffers visible to the guest |

Readable `[vvar]` and `[vvar_vclock]` pages are separately refused as
kernel-written mappings. Other special mappings, including the vDSO, require
classification and instrumentation ownership; a name or read-only protection
does not prove immutability. Ptrace currently patches normal vDSO entrypoints
but has no general interception for raw vvar loads, RDPID or LSL. These remain
open admission obligations, not a proved property of ordinary compiler code.

Strict mode already refuses several new AIO, io_uring, rseq and System V calls.
That does not establish initial-state provenance or cover userfaultfd, which
can reach the kernel. `MemoryMetadata`'s shared-futex records are useful
bookkeeping, but are not a complete bootstrap or kernel-writer census.

Admission must be reconsidered after clone, exec, mapping/protection changes,
descriptor imports or creation of a native reference. Uncertainty is resolved
before the next grant. A supported deterministic serial path may remain serial;
an unmodelled asynchronous effect needs a named run refusal. Neither a later
fallback nor agreement of repeated outputs repairs an earlier unsafe overlap.
