#!/bin/bash
# Run ONE hermit e2e manifest cell through test-harness and return its evidence as
# flat Tpx test-result artifacts (Tpx collects top-level files only).
#
# usage: cell.sh TEST MODE BACKEND [extra test-harness run flags...]
# env:   HERMIT_E2E_BUNDLE         bundle dir (hermit/, bin/, src/, build/, run-state/,
#                                  SOURCE_SHA, and from the :bundle target BUNDLE_RECORD.json):
#                                  the :bundle target, or a prebuilt bundle
#        HERMIT_E2E_BUNDLE_SHA256  optional: BUNDLE.sha256 a prebuilt bundle must match
#        HERMIT_E2E_ROUTE[_REASON] where the generator routed this cell, and why
#        HERMIT_E2E_CONTAINER[_REASON]
#                                  "pinned-root": run the harness inside the bundle
#                                  source's ci/hermetic/run-in-pinned-root.sh, the
#                                  privileged podman container the cargo flow runs every
#                                  e2e node in (local cells only); empty: on this host
#        CELL_DEADLINE_S           optional cap on the harness wall time
#                                  (default: Tpx timeout - 30 s; Tpx returns no
#                                  artifacts at all from an RE action it kills)
#        CELL_BUNDLE_MODE          pinned-root bundle preparation: "shared"
#                                  (default) binds the staged bundle read-only
#                                  into the container as an overlay lower, so
#                                  per-cell writes copy up to a per-cell upper
#                                  and never reach the shared bundle; "copy" is
#                                  the previous per-cell reflink copy, kept so
#                                  the two can be compared by CELL_BUNDLE_PREP_NS
#        HERMIT_TRACING_SLOTS      how many tracing processes may run at once on this
#                                  host, whatever runner started them (default 32;
#                                  see acquire_slots)
#        HERMIT_TRACING_SLOT_DIR   where their slot files live
#                                  (default /tmp/hermit-tracing-slots-UID)
#        HERMIT_E2E_KVM_SLOTS      how many local KVM cells may run at once on this host,
#                                  inside the tracing pool (default 16)
#        HERMIT_E2E_KVM_SLOT_DIR   where their slot files live
#                                  (default /tmp/hermit-e2e-kvm-slots-UID)
#        HERMIT_E2E_DIGEST_CACHE_DIR
#                                  where cells on this host share verified file digests
#                                  (default /tmp/hermit-e2e-digests-UID; host cells only)
#        HERMIT_E2E_REQUIRE_HOST_CAPS
#                                  "1": a cell the harness withholds as HOST-INAPPLICABLE on
#                                  a local route FAILS instead of being skipped (for a CI
#                                  host that must have the capability: a skip there would
#                                  read as coverage nobody got); "0" or unset: skipped, as
#                                  before. Any other value fails the cell. A cell the
#                                  harness recorded, of either kind (next), is such a
#                                  cell too: the flag fails it, with no exemption, and
#                                  the harness itself fails a CPU-profile host fact
#                                  under it by name.
#        HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS
#                                  optional opt-in, local routes only: the PASS baseline,
#                                  an earlier run's results.jsonl or a directory holding
#                                  them. The harness then runs with
#                                  --record-host-image-interpreter-refusals BASELINE: a
#                                  cell whose every run this host's own program
#                                  interpreter refused is one HOST-INAPPLICABLE row of
#                                  kind host-image-interpreter-refusal (its attempts' rows
#                                  are the host-image-interpreter-refusals.jsonl
#                                  artifact), and one whose final row in the baseline
#                                  is not a FAIL with a run (a PASS, no row, a recorded
#                                  or withheld HOST-INAPPLICABLE, an ERROR, a FAIL
#                                  without a run) fails (PASS -> HOST-INAPPLICABLE
#                                  cannot be ruled out). Every baseline line must be a
#                                  test-harness result row. Unset or empty, the default,
#                                  and on every other route: the option is not passed and
#                                  such a cell keeps the FAIL its attempts measured. A
#                                  value that names nothing readable fails the cell.
#        HERMIT_E2E_KEEP_ARTIFACTS "1": copy this cell's artifact directory (one cell's, its
#                                  final attempt's) to HERMIT_E2E_KEEP_DIR/<run id>/ before
#                                  the scratch directory is removed, and name the copy in
#                                  the summary; local cells only. "0" or unset: nothing
#                                  is kept (the default). Any other value fails the cell.
#        HERMIT_E2E_KEEP_DIR       where kept artifacts go (default $HOME/hermit-e2e-kept)
#        HERMIT_E2E_SESSION_CENSUS the file cells on this host share the harness's process
#                                  session census through (default
#                                  /tmp/hermit-e2e-session-census-UID; host cells only)
# stdout: Tpx HPHP-JSON (`type = "json"`): the harness's test_done for the cell, turned
#         into a failure if its evidence is incomplete, then all_done. The verdict is
#         the JSON record; the exit status is 0 for every reported outcome except when
#         the artifact dirs are unset, which exits 1 (no runner reads the claim).
#         The record's details start with a short human summary (backend and mode, each
#         run's exit status, wall time and INFO-message count, the log-comparison verdict,
#         the guest's stdout tail and the report's name), so `buck2 test ... --
#         --print-passing-details` and TestX show it; their LAST line is the JSON object
#         the harness wrote.
#         A cell the harness withholds as HOST-INAPPLICABLE on a local route is reported
#         skipped, with the harness's reason (failed, naming that reason, under
#         HERMIT_E2E_REQUIRE_HOST_CAPS=1); on RE it stays failed, never skipped. No Tpx
#         retry follows (--retry 0): ci/buck-e2e/run's local rerun gives the cell its
#         next execution.
#         A cell whose every run this host's own program interpreter refused is a FAIL,
#         as its attempts measured, unless HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS
#         had the harness record it HOST-INAPPLICABLE; a recorded one is reported as a
#         withheld cell is on a local route: skipped with the harness's reason, failed
#         under HERMIT_E2E_REQUIRE_HOST_CAPS=1. Off a local route it is never a skip, and
#         on RE a refusal, recorded or a FAIL, is a failure that ingest.py numbers as no
#         attempt, so the cell runs again on another machine, like a withheld one. A cell
#         Hermit refused before every run for the same decided x86-64-v3 host fact needs no
#         opt-in and no baseline: the harness records it HOST-INAPPLICABLE of kind
#         cpu-profile-host-fact (its attempts' ERROR rows are the cpu-profile-host-facts.jsonl
#         artifact), and from there the route decides it exactly as it decides a recorded
#         interpreter refusal.
set -u
TEST=$1 MODE=$2 BACKEND=$3
shift 3
CELL="$TEST/$MODE@$BACKEND"
t0=$(date +%s%N)

emit_fatal() {
    python3 -c 'import json,sys; print(json.dumps({"op":"test_done","test":sys.argv[1],"status":"failed","details":json.dumps({"outcome":"ERROR","reason":sys.argv[2]})})); print(json.dumps({"op":"all_done"}))' "$CELL" "$1"
    exit "${2:-0}"
}

# A cell whose slots were never granted never started, so it says so with the
# marker every runner uses (result_file.NOT_RUN_MARKER; a test holds the two
# equal) and the sweep counts it not run. The marker opens the details, where
# every reader looks for it (run_gated.classify, the sweep), and the JSON object
# is their last line, as in any cell's record. It stays failed here, though: this
# script reports exactly one case and has no run failure to carry beside a
# skip, so a skip would be a green target that ran nothing.
emit_not_run() {
    python3 -c 'import json,sys; print(json.dumps({"op":"test_done","test":sys.argv[1],"status":"failed","details":sys.argv[2]+"\n"+json.dumps({"outcome":"NOT-RUN","reason":sys.argv[2]})})); print(json.dumps({"op":"all_done"}))' "$CELL" "NOT RUN (slot admission): $1; the case never started, so this is neither a product failure nor coverage"
    exit 0
}

# Exit nonzero for this one: without the artifact protocol there is no runner
# reading the JSON claim, so exit 0 would be recorded as a pass.
[[ -n ${TEST_RESULT_ARTIFACTS_DIR:-} && -n ${TEST_RESULT_ARTIFACT_ANNOTATIONS_DIR:-} ]] ||
    emit_fatal "Tpx artifact dirs are not set; the target needs the tpx-enable-artifact-reporting label" 1
mkdir -p "$TEST_RESULT_ARTIFACTS_DIR" "$TEST_RESULT_ARTIFACT_ANNOTATIONS_DIR"
# On RE these are relative to /re_cwd; absolutize before anything changes directory.
A=$(realpath "$TEST_RESULT_ARTIFACTS_DIR")
N=$(realpath "$TEST_RESULT_ARTIFACT_ANNOTATIONS_DIR")
# The pid and the clock do not make the id unique: every RE action runs in a PID
# namespace of its own, so $$ is 2 on every worker, and a validate of c977ef11 saw
# two cells on one worker draw the same nanosecond as well. ingest.py refuses a run
# whose id names two executions, so 64 random bits keep two executions apart.
run_id="buck-$(hostname -s)-$$-$(date +%s%N)-$(od -An -N8 -tx8 /dev/urandom | tr -d ' \n')"
[[ $run_id =~ -[0-9a-f]{16}$ ]] || emit_fatal "cannot read 8 random bytes for the run id"
# Named by the run id, so the testx listing shows which run an execution was
# without fetching anything (ingest.py ties local artifact copies to it).
printf '%s\n' "$run_id" >"$A/run_id.$run_id"
B=$(realpath "${HERMIT_E2E_BUNDLE:?}")
bundle_sha=$(cat "$B/BUNDLE.sha256" 2>/dev/null || true)
if [[ -n ${HERMIT_E2E_BUNDLE_SHA256:-} && $bundle_sha != "$HERMIT_E2E_BUNDLE_SHA256" ]]; then
    emit_fatal "bundle $B is ${bundle_sha:-unreadable}, but the targets were generated from $HERMIT_E2E_BUNDLE_SHA256"
fi
if [[ -f $B/SOURCE_SHA ]]; then
    SHA=$(cat "$B/SOURCE_SHA")
else
    SHA=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["source_sha"])' "$B/PROVENANCE.json") ||
        emit_fatal "bundle has neither SOURCE_SHA nor a readable PROVENANCE.json"
fi

# Scratch next to the artifacts dir: not a declared output (never uploaded), and not
# under /tmp, which hermit hides from guests with a private tmpfs.
W=$(mktemp -d "$(dirname "$A")/hermit-cell.XXXXXX") || emit_fatal "cannot create a scratch directory"
mkdir -p "$W/run-state"
cp -a "$B/run-state/." "$W/run-state/" || emit_fatal "cannot copy the compat run state"
slug=$(printf '%s' "$TEST" | tr / -)-$MODE-$BACKEND
tpx_timeout=${TPX_TIMEOUT_SEC:-600}
deadline=${CELL_DEADLINE_S:-$((tpx_timeout - 30))}
((deadline > 10)) || deadline=10

# Every cell outside the pinned root uses the harness's default workdir: a fresh,
# empty per-attempt directory bound at /tmp/test. RE workers cannot mount at /test, and
# backend parity compares a candidate's log with a ptrace reference that may have run on
# RE, so a local cell must see the same workdir or the two guests' inputs differ (a local
# /test tmpfs made every kvm comparison inputs-not-equalized). The pinned-root container
# keeps its fresh tmpfs at /test, and a guest that asserts /test
# (c-programs/environment-and-workdir) runs there for it (defs.bzl PINNED_ROOT_ONLY).
container=${HERMIT_E2E_CONTAINER:-}
workdir=
[[ $container == pinned-root ]] && workdir=HERMIT_E2E_EMPTY_WORKDIR=/test
# env's -u options must precede its assignments (cpu_scan_env may be either).
# The harness measures each budgeted invocation's live CPU from a cgroup of its own and
# refuses the invocation when it cannot create one. An RE worker runs the test inside a
# root-owned cgroup that cell.sh cannot write (cgroup.procs: EACCES), so an RE cell is a
# run without cgroups on purpose and sets HERMIT_E2E_ALLOW_PROCESS_GROUP_CPU_SCAN=1. The
# harness still tries a cgroup first and only then uses the agent-utils process-group
# scan, whose rows name that source. A local cell runs in a cgroup it can use, so it
# never inherits a caller's marker; neither does the pinned-root container.
case ${HERMIT_E2E_REQUIRE_HOST_CAPS:-} in
"" | 0 | 1) ;;
*) emit_fatal "HERMIT_E2E_REQUIRE_HOST_CAPS must be 0 or 1, not '${HERMIT_E2E_REQUIRE_HOST_CAPS}'" ;;
esac
case ${HERMIT_E2E_KEEP_ARTIFACTS:-} in
"" | 0 | 1) ;;
*) emit_fatal "HERMIT_E2E_KEEP_ARTIFACTS must be 0 or 1, not '${HERMIT_E2E_KEEP_ARTIFACTS}'" ;;
esac
# The opt-in that has the harness record a host-image interpreter refusal
# HOST-INAPPLICABLE, checked against its PASS baseline: on a local route only. Off it
# the option is not passed, so a refusal there stays a failure and the cell runs again
# on another machine (ingest.py); the harness's stderr artifact says so.
refusal_baseline='' refusal_args=()
if [[ -n ${HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS:-} && ${HERMIT_E2E_ROUTE:-} == local ]]; then
    if ! refusal_baseline=$(realpath -e -- "$HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS" 2>/dev/null) ||
        [[ ! -r $refusal_baseline ]]; then
        emit_fatal "HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS names '$HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS', which is not a readable results.jsonl or directory"
    fi
    refusal_args=(--record-host-image-interpreter-refusals "$refusal_baseline")
fi
if [[ ${HERMIT_E2E_ROUTE:-} == re ]]; then
    cpu_scan_env=(HERMIT_E2E_ALLOW_PROCESS_GROUP_CPU_SCAN=1)
else
    cpu_scan_env=(-u HERMIT_E2E_ALLOW_PROCESS_GROUP_CPU_SCAN)
fi
# The bundle rule's BUNDLE_RECORD.json carries the Hermit digest and the manifest
# planner's verdict on src/, computed once for every cell (bundle-record). The harness
# still checks the binary against it, through a digest it hashes once per process and,
# for a cell on this host, a per-host cache keyed by the file's identity (inode, size,
# mtime, ctime); ci/manifest-plan/src/bundle_record.rs. A prebuilt bundle without a
# record runs as before. Both are unset first, so a caller's values never leak in.
# The whole bucket-image override family is cleared the same way (the harness
# reads one such name per category): only the bundle_env assignment below,
# from the target's guest-image decision and the bundle's own image, may set one.
bucket_image_unsets=()
for bucket_image_name in "${!HERMIT_E2E_BUCKET_IMAGE_@}"; do
    bucket_image_unsets+=(-u "$bucket_image_name")
done
bundle_env=()
[[ -f $B/BUNDLE_RECORD.json ]] && bundle_env+=(HERMIT_E2E_BUNDLE_RECORD="$B/BUNDLE_RECORD.json")
# The bundle's v2 rootfs, when it carries one: an oci-dir the harness retries
# a loader-rejected verify or chaos cell (KVM or ptrace) under (issue 5476).
# From the bundle alone, like the record: a caller's HERMIT_E2E_V2_OCI_DIR
# never leaks in (both harness invocations below unset it first). A bundle
# that ships none says so with v2-rootfs/NO-V2-ROOTFS (ci/buck-e2e/BUCK
# :empty-v2-rootfs writes it), and the harness then names each retry it
# cannot run (V2-RETRY NOT RUN). Any other bundle whose v2-rootfs has no
# oci-layout fails the cell here, so a rootfs lost on the way never costs a
# loader-rejected cell its retry silently.
v2_rootfs=
if [[ -f $B/v2-rootfs/oci-layout && -e $B/v2-rootfs/NO-V2-ROOTFS ]]; then
    emit_fatal "the bundle's v2-rootfs/ holds both an oci-layout and NO-V2-ROOTFS, so whether it ships a v2 rootfs is ambiguous"
elif [[ -f $B/v2-rootfs/oci-layout ]]; then
    v2_rootfs=$B/v2-rootfs
elif [[ ! -f $B/v2-rootfs/NO-V2-ROOTFS ]]; then
    emit_fatal "the bundle's v2-rootfs/ holds no oci-layout (issue 5476's v2 rootfs) and no NO-V2-ROOTFS (a bundle that ships none, ci/buck-e2e/BUCK :empty-v2-rootfs), so a loader-rejected cell would lose its v2 retry without a word"
fi
[[ -n $v2_rootfs ]] && bundle_env+=(HERMIT_E2E_V2_OCI_DIR="$v2_rootfs")
# Direct v2: the target decides, the bundle supplies, exactly as the
# mini-crypto seam below. A bundle without the rootfs fails the cell by
# name rather than running its programs from the host image.
if [[ ${HERMIT_E2E_V2_DIRECT:-} == 1 ]]; then
    [[ -n $v2_rootfs ]] || emit_fatal "this cell runs in the bundle's v2 rootfs from the start but the bundle declares it ships none (NO-V2-ROOTFS)"
    bundle_env+=(HERMIT_E2E_V2_DIRECT=1)
elif [[ -n ${HERMIT_E2E_V2_DIRECT:-} ]]; then
    emit_fatal "HERMIT_E2E_V2_DIRECT must be 1 or empty, got '$HERMIT_E2E_V2_DIRECT'"
fi
# The mini-crypto seam: the TARGET decides (HERMIT_E2E_GUEST_IMAGE, set by
# defs.bzl for guest-image cells), the bundle supplies. A cell that needs
# the mini-crypto image gets the harness's per-category bucket-image
# override pointed at the bundle copy — or the cell fails by name if the
# bundle declares it ships none; it never silently runs on the bare host.
# From the bundle alone, like v2-rootfs: a caller's bucket-image override
# never leaks in (the whole family is unset first below).
mini_crypto_image=''
if [[ -f $B/mini-crypto/oci-layout && -e $B/mini-crypto/NO-MINI-CRYPTO ]]; then
    emit_fatal "the bundle's mini-crypto/ holds both an oci-layout and NO-MINI-CRYPTO, so whether it ships a mini-crypto image is ambiguous"
elif [[ -f $B/mini-crypto/oci-layout ]]; then
    mini_crypto_image=$B/mini-crypto
elif [[ ! -f $B/mini-crypto/NO-MINI-CRYPTO ]]; then
    emit_fatal "the bundle's mini-crypto/ holds no oci-layout and no NO-MINI-CRYPTO (a bundle that ships none, ci/buck-e2e/BUCK :empty-mini-crypto), so a system-utils cell would lose its image without a word"
fi
guest_image=${HERMIT_E2E_GUEST_IMAGE:-}
case $guest_image in
"") ;;
mini-crypto)
    [[ -n $mini_crypto_image ]] || emit_fatal "this cell needs the mini-crypto guest image (HERMIT_E2E_GUEST_IMAGE=mini-crypto) but the bundle declares it ships none (NO-MINI-CRYPTO)"
    [[ $TEST == system-utils/* && $BACKEND == ptrace ]] ||
        emit_fatal "the mini-crypto guest image is requested for $TEST at $BACKEND, which is not a system-utils ptrace cell"
    bundle_env+=(HERMIT_E2E_BUCKET_IMAGE_SYSTEM_UTILS="oci-dir:$mini_crypto_image")
    ;;
*) emit_fatal "unknown HERMIT_E2E_GUEST_IMAGE '$guest_image' (expected mini-crypto or empty)" ;;
esac
extra=()
# The compat bucket node runs with --diagnostic-results; so does its Buck cell.
[[ $TEST == compat/* ]] && extra+=(--diagnostic-results)

# A local KVM cell runs only while it holds one of HERMIT_E2E_KVM_SLOTS (default 16) slots
# shared by every cell on the host. reverie-kvm makes about seven ioctls per guest exit,
# and on this fleet every ioctl passes a host BPF LSM program on security_file_ioctl that
# takes one global ring-buffer spin lock (83% of the cycles in a perf profile of 48 cells),
# so a KVM cell's CPU time grows with the number of KVM cells running beside it. The
# applications/timed-progress-bar verify cell measured 2.4 s of CPU alone, 3.6 s with 8
# running at once, 5.3 s with 16 and 16.6 s with 48, against its 24 s budget; Buck starts
# every runnable local cell at once, while the cargo flow runs at most 8. Measured again
# on 2026-10-17 (on the host named for this default in docs/TESTING_ENVIRONMENTS.md,
# "Named measurement hosts"; 48 copies through test-harness as this script's host path
# runs them), the same cell's harness CPU was 1.39 s at 8, 1.72 s at 16, 3.25 s at 24 and
# 5.50 s at 48 (max 5.73 s), and 48 c-programs KVM verify cells ran 5.25 cells/s at 8 and
# 9.16 at 16 at about 1.3 s of CPU each: the lock costs about a third of what it did.
# With 557 local KVM cells in a full validation, 8 slots bounded e2e.buck_cells, so the
# default is 16.
#
# KVM's pool now sits inside one tracing pool shared by every runner. A tracing
# process opens pinned perf counters for every tracee, and this user gets 256 of
# those timers at once (measured 2026-12-23, in one process and across 32; six
# Reverie cases hit it inside seventy seconds of the 2026-12-22 sweep at -j 158); chaos cells also tripled their CPU under
# neighbours, with every one of sixteen copies over budget. Buck's permits scale
# with -j, so they can't express that absolute count. The Python runners implement
# the same protocol in fb-only/gated_tests/tracing_slots.py, which this bundle can't
# import; keep the directories, file names and defaults in step.
#
# A slot is a flock on a file in the pool's directory, held by this script alone
# (the commands it runs get 7>&- 8>&- 9>&-), so it's released when this script exits,
# however it exits. A local cell takes a tracing slot and then, for KVM, a KVM slot,
# always in that order. A cell that finds no free slot within half its deadline
# fails by name rather than running unadmitted; KVM cells used to run without one,
# which is exactly how a sweep would defeat the pool when it matters most.
# result.json records both slots and their waits.
tracing_slot='' tracing_slot_wait_ms=0 kvm_slot='' kvm_slot_wait_ms=0
# acquire_slot KIND SLOTS DIR FD: set SLOT and SLOT_WAIT_MS, or fail the cell by name.
acquire_slot() {
    local kind=$1 slots=$2 dir=$3 hold=$4 fds=() fd i t
    [[ $slots =~ ^[1-9][0-9]*$ ]] || emit_fatal "the $kind slot count must be a positive integer, not '$slots'"
    mkdir -p "$dir" || emit_fatal "cannot create the $kind slot directory $dir"
    for ((i = 0; i < slots; i++)); do
        exec {fd}>>"$dir/slot.$i" || emit_fatal "cannot open the $kind slot file $dir/slot.$i"
        fds+=("$fd")
    done
    t=$(date +%s%N)
    # flock(2) locks the open file description, which this shell shares with the poller,
    # so a slot the poller locks stays locked after it exits. It polls in-process: one
    # flock command per try would fork hundreds of processes a second across the waiters.
    # The queue is tracing_slots.py's, exactly: a numbered ticket registered under the
    # pool's queue.lock, dead tickets pruned by their own locks, and a waiter may take
    # only the slots left over once every earlier live waiter could still be satisfied.
    # This cell always weighs one, which is the point -- it must not keep taking the
    # slots a four-slot case ahead of it is assembling. The ticket and the pool lock
    # belong to the poller alone, and a poller that's killed leaves a ticket nobody
    # holds, which the next waiter prunes.
    SLOT=$(python3 - "$SLOT_BUDGET_S" "$dir" 1 "${fds[@]}" <<'PY'
import fcntl, os, random, re, sys, time
give_up = time.monotonic() + int(sys.argv[1])
directory, count = sys.argv[2], int(sys.argv[3])
fds = [int(fd) for fd in sys.argv[4:]]
TICKET = re.compile(r"ticket\.([1-9][0-9]*)\.([1-9][0-9]*)")
lock_fd = os.open(f"{directory}/queue.lock", os.O_CREAT | os.O_RDWR, 0o644)

def live_tickets(own):
    live = []
    # A failed read raises: an empty queue would jump live waiters.
    for name in os.listdir(directory):
        found = TICKET.fullmatch(name)
        if found is None:
            continue
        arrival, weight = int(found.group(1)), int(found.group(2))
        if arrival == own:
            live.append((arrival, weight))
            continue
        try:
            fd = os.open(f"{directory}/{name}", os.O_RDWR)
        except OSError:
            continue
        try:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                live.append((arrival, weight))
            else:
                try:
                    os.unlink(f"{directory}/{name}")
                except OSError:
                    pass
        finally:
            os.close(fd)
    return sorted(live)

STUCK_LOCK_SECONDS = 10.0  # tracing_slots.py's

def pool_lock(deadline, since):
    """Take the lock, or say False when it was only busy at the deadline."""
    while True:
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return True
        except BlockingIOError:
            now = time.monotonic()
            if now >= deadline:
                if now - since < STUCK_LOCK_SECONDS:
                    return False
                # A stuck lock is a broken pool, not a denial: no answer
                # at all, which the shell reports as an error.
                sys.exit(3)
            time.sleep(0.02)

began = time.monotonic()
pool_lock(max(give_up, began + STUCK_LOCK_SECONDS), began)
live = live_tickets(0)
arrival = live[-1][0] + 1 if live else 1
ticket = f"{directory}/ticket.{arrival}.{count}"
ticket_fd = os.open(ticket, os.O_CREAT | os.O_RDWR, 0o644)
fcntl.flock(ticket_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
os.utime(ticket_fd)
os.utime(lock_fd)
fcntl.flock(lock_fd, fcntl.LOCK_UN)
locked_at = time.monotonic()
try:
    while True:
        if not pool_lock(give_up, locked_at):
            print("none")
            sys.exit(0)
        locked_at = time.monotonic()
        earlier = sum(w for other, w in live_tickets(arrival) if other < arrival)
        free = []
        for i in range(len(fds)):
            try:
                fcntl.flock(fds[i], fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                continue
            free.append(i)
        held = free[:count] if len(free) >= earlier + count else []
        for i in free:
            if i not in held:
                fcntl.flock(fds[i], fcntl.LOCK_UN)
        if held:
            try:
                os.unlink(ticket)
            except OSError:
                pass
            ticket = ""
        fcntl.flock(lock_fd, fcntl.LOCK_UN)
        if held:
            os.utime(fds[held[0]])  # the host's daily tmp cleaner deletes files untouched for 4 days
            print(held[0])
            sys.exit(0)
        if time.monotonic() >= give_up:
            print("none")
            sys.exit(0)
        time.sleep(random.uniform(0.1, 0.4))
finally:
    if ticket:
        try:
            os.unlink(ticket)
        except OSError:
            pass
PY
    )
    SLOT_WAIT_MS=$((($(date +%s%N) - t) / 1000000))
    # Only the poller's own "none" is a denial. No answer, or a strange one, is a broken
    # pool or a dead poller: a harness failure, which keeps failing by name.
    if [[ $SLOT != none ]] && { [[ ! $SLOT =~ ^[0-9]+$ ]] || ((SLOT >= slots)); }; then
        emit_fatal "tracing admission: the $kind slot poller gave no answer ('$SLOT') for $dir"
    fi
    if [[ $SLOT == none ]]; then
        emit_not_run "no $kind slot came free within the shared $((deadline / 2))s admission budget ($slots slots in $dir); refusing to run unadmitted"
    fi
    eval "exec $hold>&\${fds[$SLOT]}"
    for fd in "${fds[@]}"; do exec {fd}>&-; done
}
acquire_slots() {
    [[ ${HERMIT_E2E_ROUTE:-} == local ]] || return 0
    # One budget for both pools, so a KVM cell can't spend half its
    # deadline twice.
    SLOT_BUDGET_S=$((deadline / 2))
    acquire_slot tracing "${HERMIT_TRACING_SLOTS:-32}" "${HERMIT_TRACING_SLOT_DIR:-/tmp/hermit-tracing-slots-$(id -u)}" 8
    tracing_slot=$SLOT tracing_slot_wait_ms=$SLOT_WAIT_MS
    SLOT_BUDGET_S=$((SLOT_BUDGET_S - SLOT_WAIT_MS / 1000))
    ((SLOT_BUDGET_S > 0)) || SLOT_BUDGET_S=0
    [[ $BACKEND == kvm ]] || return 0
    acquire_slot KVM "${HERMIT_E2E_KVM_SLOTS:-16}" "${HERMIT_E2E_KVM_SLOT_DIR:-/tmp/hermit-e2e-kvm-slots-$(id -u)}" 9
    kvm_slot=$SLOT kvm_slot_wait_ms=$SLOT_WAIT_MS
}

bundle_mode=${CELL_BUNDLE_MODE:-shared}
case $bundle_mode in
copy | shared) ;;
*) emit_fatal "CELL_BUNDLE_MODE must be copy or shared, not '$bundle_mode'" ;;
esac
bundle_prep_ns=0 bundle_prep_start_ns=0 bundle_prep_end_ns=0

# end_harness_session SIDFILE SECONDS: nothing the harness started may outlive it. timeout(1)
# signals its own process group at the deadline, and sends its --kill-after SIGKILL only
# while its direct child, the harness, is still alive. The harness starts every invocation
# in a process group of its own (manifest-plan runner.rs, process_group(0)), which those
# group signals never reach, and a member of its group may ignore SIGTERM. So a cell run
# on this host starts the harness in a session of its own (setsid). The session's first
# process records the session id as /proc itself prints it (field 6 of /proc/self/stat),
# so the recorded id and the scan below come from the same /proc. Once timeout(1) has
# returned, this SIGKILLs every live process still in that session, until none is left:
# - each process is reached through ONE /proc/<pid> directory fd: its stat is read through
#   that fd and the SIGKILL goes to that same fd, which the kernel takes as a pidfd for the
#   process the directory names (fs/proc/base.c tgid_pidfd_to_pid). No pid is looked up by
#   number again, so a process that has gone gets ESRCH, never a later holder of its pid.
#   The fd is opened before stat is read again, so the signal reaches only a process that
#   read still placed in the session;
# - /proc/<tgid>/stat shows the thread-group leader, which stays a zombie while other
#   threads of its process still run; so a zombie (Z) or dead (X) entry counts as gone
#   only when it has a single thread, and a zombie leader with live threads is killed;
# - only a missing entry (ENOENT) or a process that has gone (ESRCH) counts as gone. Any
#   other error opening or reading an entry, or a stat that does not parse, is named. When
#   a scan finds no member left to kill but still holds such an entry, the sweep scans once
#   more and says so with its count ("re-scan 1 of 1"), so one transient error (ENOMEM)
#   does not fail the cell; an entry still unreadable then fails the sweep by name, since
#   it cannot tell whether that process is in the session;
# - it scans /proc, SIGKILLs every member not yet sent one, and scans again. It stops only
#   when TWO consecutive scans find no new member and the pid counter of this pid namespace
#   (the last pid number handed out: the last field of /proc/loadavg, fs/proc/loadavg.c, the
#   value ns_last_pid also reads where the kernel has one), read before the first of them
#   and after the second, did not wrap (the second read is not below the first); otherwise
#   it keeps scanning. A scan lists /proc in pid order, so it misses a
#   member born at a number it has passed whose parent then exits before the scan reaches
#   the parent; that needs the counter below the parent's number, as after any wrap since
#   the parent's birth. Without a wrap between the two reads, every process born in that
#   time gets a number from the counter up: the first scan lists each member alive since
#   before it began when it reaches that member, and the second starts below the counter
#   and crosses it, so it lists every member born since that is still alive. The backstop
#   bounds the scanning: a member that keeps forking escapes each pass, so a pass that still
#   finds new members at the backstop names them ("still appearing"), a pair of scans across
#   which the counter still wraps at the backstop is named too, and the sweep fails. A
#   process with SIGKILL pending cannot fork (kernel/fork.c, copy_process), so from then on
#   the session cannot grow: it waits for the killed members through the directory fds it
#   holds, polling every 0.1 s and backing off to 1 s, and never scans all of /proc again
#   while it waits;
# - a member counts as already sent SIGKILL, or as already failed, only while the directory
#   fd kept for it still reaches it: signal 0 through that fd fails ESRCH only once no task
#   has that pid as its own (PIDTYPE_PID; kernel/signal.c, kill_pid_info_type), and the
#   kernel frees that pid's number for reuse no earlier (kernel/pid.c, __change_pid and
#   free_pid). Until then an entry a scan has opened at that pid is that same process; after,
#   it is a new member, killed through its own fd. So a pid reused during the sweep never
#   hides a member;
# - every run first sends signal 0 to itself through /proc/self's directory fd and says so,
#   so a cell whose harness left nothing still proves the kill primitive works here;
# - every run then checks that the /proc it scans is its own pid namespace's (the NSpid line
#   of its /proc/self/status there names exactly its own pid; fs/proc/array.c), since the
#   pid counter is the reader's own namespace's, and reads the counter, and says so. Every
#   read of the counter first checks that /proc/loadavg is procfs's own file (its device is
#   /proc/self's), since a file bind-mounted over it (as LXCFS does) prints its own numbers,
#   and takes its last field only if it is a non-negative integer (ASCII digits); anything
#   else is an unreadable counter, never a value;
# - if a read of the counter fails after the sweep has started killing, it stops scanning,
#   still waits for the members it killed and reports them, then fails, naming the read;
# - it exits non-zero, naming why, if it cannot run (no session id, no working primitive,
#   no backstop, a /proc of another pid namespace, no readable pid counter of procfs's own),
#   if a kill fails for any reason but ESRCH, if an entry cannot be read, if a process is
#   still alive or still appearing at the backstop, each named "pid (comm) state", if the
#   counter still wraps across its pair of scans at the backstop, or if a later read of the
#   counter fails; the call site then records the missing evidence "session-sweep", so the
#   cell cannot pass.
# The backstop (SECONDS) bounds the sweep on wall time: the call site passes what Tpx's
# timeout leaves the cell when the sweep starts, less 15 s for the rest of the cell, and at
# least 5 s. A harness that ended before its deadline (tpx_timeout-30 above, less any wait
# for a KVM slot) leaves the sweep more than 30 s, so a cell that can pass gets a backstop
# above 15 s, and usually minutes. A killed process still has its exit to do (releasing its
# memory and files is work at the host's CPU share), and a FUSE request its daemon has
# already read is waited out even with SIGKILL pending (fs/fuse/dev.c), so a correct cell
# reaches the backstop only through a rare conjunction of those, and is then named
# "pid (comm) state".
# One read of each /proc/<pid>/stat per scan, parsed in place. Named limits: a process that
# left the session with setsid(2) is out of its reach; the counter check cannot see a full
# cycle of pid numbers within one pair of scans, nor a holder of CAP_CHECKPOINT_RESTORE or
# CAP_SYS_ADMIN over the user namespace that owns the sweep's pid namespace (for the initial
# pid namespace, the initial user namespace) choosing pid numbers:
# clone3's set_tid creates a process at a chosen pid without moving the counter (kernel/pid.c,
# alloc_pid), and a write to ns_last_pid, where the kernel has one, moves the counter
# (kernel/pid_namespace.c); both check checkpoint_restore_ns_capable
# (include/linux/capability.h). And where /proc is mounted with hidepid=invisible or
# hidepid=ptraceable, another uid's entries are absent (ENOENT counts as gone), so a member
# running as another uid (a setuid helper) is neither killed nor named. Under
# hidepid=noaccess such an entry cannot be read, and the sweep fails by name. The device
# check compares /proc/loadavg's device with /proc/self's, so it cannot see a /proc that is
# emulated whole (as under gVisor), where both are the emulation's. And when a read of the
# counter fails after the kill passes began, the sweep stops scanning: a member its last scan
# did not list (born after that scan, or during it at a number it had passed) is neither
# killed nor named, though the sweep fails, naming the read.
end_harness_session() {
    python3 - "$1" "$2" >>"$W/harness.stderr" 2>&1 <<'PY'
import errno
import os
import re
import signal
import sys
import time


def fail(code, why):
    print(f"cell.sh: session-sweep failed: {why}")
    sys.exit(code)


sidfile = sys.argv[1]
try:
    sid = open(sidfile).read().strip()
except OSError as e:
    fail(3, f"no harness session id in {sidfile} ({e.strerror}), so processes the harness left were not swept")
if not re.fullmatch(r"[1-9][0-9]*", sid):
    fail(3, f"no harness session id in {sidfile} (read {sid!r}), so processes the harness left were not swept")
sid = sid.encode()
if len(sys.argv) != 3 or not re.fullmatch(r"[1-9][0-9]*", sys.argv[2]):
    fail(3, f"no backstop in whole seconds as its second argument (got {sys.argv[2:]!r})")
backstop_s = int(sys.argv[2])
print(f"cell.sh: session-sweep backstop {backstop_s} s")
try:
    probe = os.open("/proc/self", os.O_RDONLY | os.O_DIRECTORY)
    try:
        signal.pidfd_send_signal(probe, 0)
    finally:
        os.close(probe)
except (OSError, AttributeError) as e:
    fail(3, f"its kill primitive does not work here: pidfd_send_signal(0) through /proc/self's directory fd: {e}")
print("cell.sh: session-sweep kill primitive OK: pidfd_send_signal(0) through /proc/self's directory fd")


def read_text(path):
    """The whole of a small /proc file, read through os.open."""
    fd = os.open(path, os.O_RDONLY)
    try:
        chunks = []
        while chunk := os.read(fd, 4096):
            chunks.append(chunk)
    finally:
        os.close(fd)
    return b"".join(chunks).decode(errors="replace")


class CounterUnreadable(Exception):
    """The pid counter could not be read, or /proc/loadavg is not procfs's own file; the message names which."""


def last_pid():
    """The pid counter of this process's own pid namespace: the last pid number it handed out, as the last field of
    /proc/loadavg reports it on any kernel (fs/proc/loadavg.c; ns_last_pid reads the same value, but only a kernel with
    CONFIG_CHECKPOINT_RESTORE has it). The file must be procfs's own (its device is /proc/self's): a file bind-mounted
    over it, as LXCFS does, prints its own numbers. Raises CounterUnreadable naming why it cannot be used."""
    try:
        fd = os.open("/proc/loadavg", os.O_RDONLY)
    except OSError as e:
        raise CounterUnreadable(f"cannot read the pid counter in /proc/loadavg ({e!r})") from None
    try:
        dev = os.fstat(fd).st_dev
        if dev != PROC_DEV:
            raise CounterUnreadable(f"/proc/loadavg is not procfs's own file (its device is {dev}, /proc/self's is "
                                    f"{PROC_DEV}), as under a bind mount such as LXCFS, so its pid counter is not this "
                                    f"namespace's")
        chunks = []
        while chunk := os.read(fd, 4096):
            chunks.append(chunk)
    except OSError as e:
        raise CounterUnreadable(f"cannot read the pid counter in /proc/loadavg ({e!r})") from None
    finally:
        os.close(fd)
    data = b"".join(chunks).decode(errors="replace")
    fields = data.split()
    # Only ASCII digits are a pid count: int() would also take a sign, spaces, underscores or other scripts' digits,
    # and a negative value would be reported as if it were the counter.
    if not fields or not re.fullmatch(r"[0-9]+", fields[-1]):
        raise CounterUnreadable(f"cannot read the pid counter in /proc/loadavg: its last field is not a non-negative "
                                f"integer (it read {data[:80]!r})")
    return int(fields[-1])


# The pid counter counts the reader's own pid namespace, so the /proc it scans must be that namespace's: the NSpid line
# lists this process's pid in each namespace from the /proc mount's down to its own, so it names exactly one pid, this
# process's own. A kernel without pid namespaces has no NSpid line, and only one namespace.
try:
    nspid = [line.split()[1:] for line in read_text("/proc/self/status").splitlines() if line.startswith("NSpid:")]
except OSError as e:
    fail(3, f"the /proc it scans has no readable /proc/self/status for this process "
            f"({errno.errorcode.get(e.errno, e.errno)}), so it may be another pid namespace's, whose numbers its "
            f"pid counter does not count")
if nspid and nspid != [[str(os.getpid())]]:
    fail(3, f"the /proc it scans belongs to another pid namespace (NSpid {' '.join(nspid[0])} for this process, which "
            f"is pid {os.getpid()} in its own), whose numbers its pid counter does not count")
try:
    PROC_DEV = os.stat("/proc/self").st_dev
except OSError as e:
    fail(3, f"cannot stat /proc/self ({errno.errorcode.get(e.errno, e.errno)}), so it cannot tell whether /proc/loadavg "
            f"is procfs's own file")
try:
    first = last_pid()
except CounterUnreadable as e:
    fail(3, f"{e}, so it cannot confirm that its scans missed no member")
print(f"cell.sh: session-sweep pid counter OK: /proc is this process's own pid namespace, last pid {first}")


# Only these two mean a /proc entry has gone; any other error is named (Unreadable).
GONE = (FileNotFoundError, ProcessLookupError)


class Unreadable(Exception):
    """A /proc entry that could not be read for a reason other than its process having gone."""


def released(dfd):
    """Whether the process behind a directory fd the sweep kept has been released. Signal 0 through that fd fails
    ESRCH only once no task has that pid as its own (PIDTYPE_PID), and the kernel frees that pid's number for reuse no
    earlier, so until then an entry a scan has opened at that pid is that same process. EPERM means it is still there. Any other error
    counts as released, so that entry is killed again through its own fd rather than skipped."""
    try:
        signal.pidfd_send_signal(dfd, 0)
    except PermissionError:
        return False
    except OSError:
        return True
    return False


def oserror(e):
    return errno.errorcode.get(e.errno, str(e.errno))


def stat_at(dfd, pid):
    """(comm, state, session, threads) from one read of stat through a /proc/<pid> directory fd, or None only
    when the process has gone (ENOENT or ESRCH). Any other error, or a stat that does not parse, raises
    Unreadable naming it."""
    try:
        fd = os.open("stat", os.O_RDONLY, dir_fd=dfd)
    except GONE:
        return None
    except OSError as e:
        raise Unreadable(f"{pid}: opening /proc/{pid}/stat: {oserror(e)}") from None
    try:
        chunks = []
        while chunk := os.read(fd, 4096):
            chunks.append(chunk)
    except GONE:
        return None
    except OSError as e:
        raise Unreadable(f"{pid}: reading /proc/{pid}/stat: {oserror(e)}") from None
    finally:
        os.close(fd)
    data = b"".join(chunks)
    left, right = data.find(b"("), data.rfind(b") ")
    fields = data[right + 2:].split() if 0 <= left < right else []
    try:
        return data[left + 1:right].decode(errors="replace"), fields[0].decode(), fields[3], int(fields[17])
    except (IndexError, ValueError):
        raise Unreadable(f"{pid}: /proc/{pid}/stat does not parse ({len(data)} bytes)") from None


def members(unreadable):
    """The live processes of the session: (pid, comm, state, directory fd); the caller closes each fd. An entry
    that cannot be read for a reason other than its process having gone goes into `unreadable`, by name."""
    found = []
    for entry in os.scandir("/proc"):
        if not entry.name.isdigit():
            continue
        try:
            dfd = os.open(f"/proc/{entry.name}", os.O_RDONLY | os.O_DIRECTORY)
        except GONE:
            continue
        except OSError as e:
            unreadable[int(entry.name)] = f"{entry.name}: opening /proc/{entry.name}: {oserror(e)}"
            continue
        try:
            st = stat_at(dfd, entry.name)
        except Unreadable as e:
            unreadable[int(entry.name)] = str(e)
            os.close(dfd)
            continue
        if st is None or st[2] != sid or (st[1] in ("Z", "X") and st[3] <= 1):
            os.close(dfd)
            continue
        found.append((int(entry.name), st[0], st[1], dfd))
    return found


def named(rows):
    return ", ".join(f"{pid} ({comm}) {state}" for pid, comm, state, _ in rows)


backstop = time.monotonic() + backstop_s
killed, failed, outlived, appearing = [], [], [], []
held = {}  # the members sent SIGKILL: pid -> (comm, state, directory fd), each fd kept open to wait on
refused = {}  # the members whose kill failed: pid -> directory fd, kept open to tell that process apart (released)
retried = False
# The kill passes: scan, SIGKILL every member not yet sent one, and scan again until two consecutive scans find none
# with no wrap of the pid counter between the read before the first and the read after the second, or until the
# backstop, which names what is still appearing, or the pair the counter still wrapped across.
passes = 0
quiet = None  # the pid counter read just before the first of the current pair of scans that found no new member
unconfirmed = None  # that pair's two reads, when the counter still wrapped across it at the backstop
counter_error = None  # why a read of the counter failed after the kill passes began: they stop, the wait and report run
unreadable = {}  # the last scan's entries that could not be read
while True:
    try:
        start = last_pid() if quiet is None else None
    except CounterUnreadable as e:
        counter_error = str(e)  # the last scan's unreadable entries stay, to be named in the report
        break
    unreadable = {}  # this scan's only: an entry that reads again, or has gone, is no longer unknown
    new = []
    for row in members(unreadable):
        kept = held[row[0]][2] if row[0] in held else refused.get(row[0])
        if kept is not None and not released(kept):
            os.close(row[3])  # that same process, already sent SIGKILL or already failed by name
            continue
        if kept is not None:  # that process has gone, and its pid now names another member: kill this one
            held.pop(row[0], None)
            refused.pop(row[0], None)
            os.close(kept)
        new.append(row)
    if unreadable and not new and not retried:
        retried = True
        print(f"cell.sh: session-sweep re-scan 1 of 1: {len(unreadable)} /proc entr{'y' if len(unreadable) == 1 else 'ies'} could not be read: {'; '.join(unreadable.values())}")
        continue
    if not new:
        if quiet is None:
            quiet = start  # the first scan of a pair that found no new member: one more must confirm it
            continue
        try:
            end = last_pid()
        except CounterUnreadable as e:
            counter_error = str(e)
            break
        if end >= quiet:
            print(f"cell.sh: session-sweep confirmed: two consecutive scans found no new member, and the pid counter "
                  f"did not wrap between them ({quiet} -> {end})")
            break
        print(f"cell.sh: session-sweep pid counter wrapped across its two confirming scans ({quiet} -> {end}), so it "
              f"scans again")
        if time.monotonic() >= backstop:
            unconfirmed = (quiet, end)
            print(f"cell.sh: the pid counter still wrapped across a pair of confirming scans when the {backstop_s} s "
                  f"backstop expired ({quiet} -> {end}), so the sweep cannot tell whether a scan missed a member of the "
                  f"harness session {sid.decode()}")
            break
        quiet = None
        continue
    quiet = None
    if time.monotonic() >= backstop:
        appearing = new
        print(f"cell.sh: {len(new)} process(es) of the harness session {sid.decode()} still appearing after {passes} kill pass(es) when the {backstop_s} s backstop expired: {named(new)}")
        for row in new:
            os.close(row[3])
        break
    passes += 1
    for pid, comm, state, dfd in new:
        try:
            st = stat_at(dfd, pid)
            if st is None or st[2] != sid:
                os.close(dfd)
                continue
            signal.pidfd_send_signal(dfd, signal.SIGKILL)
            killed.append(f"{pid} ({comm})")
            held[pid] = (comm, state, dfd)
        except Unreadable as e:
            failed.append(f"{pid} ({comm}) {state}: {e}")
            refused[pid] = dfd
        except OSError as e:
            if e.errno == errno.ESRCH:
                os.close(dfd)
            else:
                failed.append(f"{pid} ({comm}) {state}: {errno.errorcode.get(e.errno, e.errno)}")
                refused[pid] = dfd
# The wait: every member has SIGKILL pending and none can fork, so only the held fds are polled.
delay = 0.1
while held:
    for pid, (comm, state, dfd) in list(held.items()):
        try:
            st = stat_at(dfd, pid)
        except Unreadable as e:
            failed.append(f"{pid} ({comm}) {state}: {e}")
            st = None
        if st is None or st[2] != sid or (st[1] in ("Z", "X") and st[3] <= 1):
            os.close(dfd)
            del held[pid]
        else:
            held[pid] = (comm, st[1], dfd)
    if not held:
        break
    if time.monotonic() >= backstop:
        outlived = [(pid, comm, state, dfd) for pid, (comm, state, dfd) in held.items()]
        print(f"cell.sh: {len(outlived)} process(es) of the harness session {sid.decode()} outlived SIGKILL for {backstop_s} s: {named(outlived)}")
        for row in outlived:
            os.close(row[3])
        break
    time.sleep(delay)
    delay = min(1.0, delay * 2)
if killed:
    print(f"cell.sh: SIGKILLed {len(killed)} process(es) the harness left in its session {sid.decode()}: {', '.join(killed)}")
if failed:
    print(f"cell.sh: could not SIGKILL {len(failed)} process(es) of the harness session {sid.decode()}: {'; '.join(failed)}")
if unreadable:
    print(f"cell.sh: could not read {len(unreadable)} /proc entr{'y' if len(unreadable) == 1 else 'ies'}, so the sweep cannot tell whether they are in the harness session {sid.decode()}: {'; '.join(unreadable.values())}")
if counter_error:
    print(f"cell.sh: the sweep stopped scanning when a read of its pid counter failed: {counter_error}, so it cannot confirm that its scans missed no member of the harness session {sid.decode()}")
if failed or outlived or unreadable or appearing or unconfirmed or counter_error:
    fail(4, "a process the harness left in its session is still alive, still appearing, could not be killed, or could not be read, or the scans could not be confirmed (named above)")
PY
}

out=$W/out
sweep_rc=0
case $container in
"")
    acquire_slots
    # What is left of the deadline after the setup above and any wait for a KVM slot.
    deadline=$((deadline - ($(date +%s%N) - t0) / 1000000000))
    ((deadline > 10)) || deadline=10
    # A host cell also starts the harness's process-group census from the one the last
    # host cell left (runner.rs process_group_members): its first scan then reads only
    # the PIDs created since, not every PID on the host.
    if [[ ${HERMIT_E2E_ROUTE:-} == local ]]; then
        bundle_env+=(HERMIT_E2E_DIGEST_CACHE_DIR="${HERMIT_E2E_DIGEST_CACHE_DIR:-/tmp/hermit-e2e-digests-$UID}"
            HERMIT_E2E_SESSION_CENSUS="${HERMIT_E2E_SESSION_CENSUS:-/tmp/hermit-e2e-session-census-$UID}")
    fi
    # The harness asks git whether an enclosing checkout tracks the bundle's src/ (a local
    # bundle sits in the checkout's buck-out; runner.rs validate_source_snapshot). Where
    # git is the telemetry wrapper of a Meta host, which runs four more git commands and a
    # logger per call, it asks the git behind the wrapper.
    [[ -x /usr/local/bin/git.meta.real ]] && bundle_env+=(HERMIT_E2E_SNAPSHOT_GIT=/usr/local/bin/git.meta.real)
    # --parity-plan-of-test: this harness runs ONE cell, but its ptrace verify run names
    # the parity golden's CPU profile (x86-64-v2) exactly when a run of the whole test,
    # as each Cargo category node runs it, plans a candidate beside it. Without it the
    # cell's own one-cell plan holds no comparison and it ran auto (x86-64-v3).
    # The setsid bash -c script is in single quotes on purpose (SC2016): its $s, $1 and $@ are that shell's.
    env -u HERMIT_E2E_EMPTY_WORKDIR -u HERMIT_E2E_BUNDLE_RECORD -u HERMIT_E2E_DIGEST_CACHE_DIR \
        -u HERMIT_E2E_SESSION_CENSUS -u HERMIT_E2E_SNAPSHOT_GIT -u HERMIT_E2E_V2_OCI_DIR -u HERMIT_E2E_V2_DIRECT "${bucket_image_unsets[@]}" \
        "${cpu_scan_env[@]}" ${workdir:+"$workdir"} VALIDATE_RUN_STATE="$W/run-state" \
        E2E_RESULT_ROOT="$W/results" E2E_BUILD_ROOT="$B/build" E2E_RUN_ID="$run_id" \
        E2E_KEEP_VERIFY_LOGS=1 E2E_PARITY_POST_PASS=0 \
        HERMIT_BIN="$B/hermit/hermit" HERMIT_INSTALL_DIR="$B/hermit/install" "${bundle_env[@]}" \
        setsid --wait bash -c 'IFS= read -r s </proc/self/stat || exit 125; s=(${s##*) }); [[ ${s[3]} =~ ^[1-9][0-9]*$ ]] && printf "%s\n" "${s[3]}" >"$1" || exit 125; shift; exec "$@"' harness-session "$W/harness.sid" \
        timeout --kill-after=10 "$deadline" \
        "$B/bin/test-harness" run --repo-root "$B/src" --source-sha "$SHA" \
        --test "$TEST" --mode "$MODE" --backend "$BACKEND" --prebuilt --parity-plan-of-test \
        --results "$out/results.jsonl" --junit "$out/junit.xml" --tpx-json "$out/tpx.jsonl" \
        "${refusal_args[@]}" "${extra[@]}" "$@" >"$W/harness.stdout" 2>"$W/harness.stderr" 7>&- 8>&- 9>&-
    harness_rc=$?
    # The sweep's hang-only backstop (see end_harness_session): what Tpx's timeout leaves
    # the cell now, less 15 s for the rest of the cell, and at least 5 s.
    sweep_backstop=$((tpx_timeout - ($(date +%s%N) - t0) / 1000000000 - 15))
    ((sweep_backstop >= 5)) || sweep_backstop=5
    end_harness_session "$W/harness.sid" "$sweep_backstop" || sweep_rc=$?
    ;;
pinned-root)
    # Cells that need CAP_SYS_ADMIN (DBT's mount namespace), the privileged lane or
    # the container's identity (hostname, /results). The wrapper and the image digest it
    # pins come from the bundle's own source snapshot, as in the cargo flow.
    [[ ${HERMIT_E2E_ROUTE:-} == local ]] ||
        emit_fatal "HERMIT_E2E_CONTAINER=pinned-root needs a local route, not '${HERMIT_E2E_ROUTE:-}'"
    wrapper=$B/src/ci/hermetic/run-in-pinned-root.sh
    [[ -x $wrapper ]] || emit_fatal "the bundle source has no executable ci/hermetic/run-in-pinned-root.sh"
    probe_rc=0
    "$wrapper" --check-image >"$W/check-image.log" 2>&1 || probe_rc=$?
    if ((probe_rc != 0)); then
        # The image probe is infrastructure, not the cell's test: synthesize
        # harness-shaped outputs so the shared tail publishes an explicit
        # ERROR row (plus result.json with a producer completion) for this
        # cell, instead of the missing cell an early exit leaves behind —
        # ingest counts a cell with no result.json as absent, not failed.
        out=$W/out
        mkdir -p "$out"
        : >"$W/harness.stdout"
        {
            printf 'pinned-root image unavailable (infra probe rc=%s):\n' "$probe_rc"
            cat "$W/check-image.log"
        } >"$W/harness.stderr"
        python3 - "$out" "$TEST" "$MODE" "$BACKEND" "$run_id" "$probe_rc" <<'PY'
import json, sys
out, test, mode, backend, run_id, rc = sys.argv[1:7]
reason = (f"pinned-root image unavailable: the --check-image infra probe "
          f"failed with rc={rc} before the harness ran (see harness.stderr)")
with open(f"{out}/results.jsonl", "w") as f:
    f.write(json.dumps({"test": test, "mode": mode, "backend": backend,
                        "outcome": "ERROR", "attempt": 1, "run_id": run_id}) + "\n")
with open(f"{out}/tpx.jsonl", "w") as f:
    f.write(json.dumps({"op": "test_done", "test": f"{test}/{mode}@{backend}",
                        "status": "failed",
                        "details": json.dumps({"outcome": "ERROR", "reason": reason})}) + "\n")
with open(f"{out}/junit.xml", "w") as f:
    f.write("<testsuite/>\n")
PY
        harness_rc=$probe_rc
    else
    # /src is mounted read-write, as in the cargo flow (--src-rw): hermit writes its
    # private verify and engagement summaries into its working directory, the bundle's
    # src/, when no enclosing git checkout ignores `ignored/`. Nothing in buck-out may
    # be written. The mountpoints the wrapper adds under /src are created first.
    #
    # A host-side bind or overlay at $R/bundle is impossible in this cell's mount
    # context: cell.sh runs unprivileged on the host (no CAP_SYS_ADMIN, and Buck/Tpx
    # may sandbox it further), and the wrapper bind-mounts $R at /src with private
    # propagation, so a mount cell.sh could create would not reliably appear in the
    # container. The privileged container is the mount context that can hold an
    # overlay, so in shared mode the wrapper binds the staged bundle read-only at
    # /bundle-lower (--bundle-lower) and the container prologue below mounts a
    # writable overlay over /src/bundle with that as its lower layer and its upper
    # and work directories on the per-cell scratch under /src
    # (.bundle-upper/.bundle-work, i.e. $R on the host). Every write then copies up
    # into the upper and never reaches the shared bundle. If the overlay mount fails
    # in the container, the prologue reflink-copies /bundle-lower into /src/bundle
    # before the harness runs. In copy mode the host reflink copy (about 1 s on
    # btrfs) is the bundle, exactly as before.
    #
    # The lower layer must not be a hard-linked copy of the bundle (cp -al, as it
    # was from 3febe765 to 2026-11-02): overlayfs reports a lower file's own link
    # count (fs/overlayfs/inode.c ovl_getattr), Detcore passes a regular file's link
    # count through as the guest-visible fact it is, and every live cell's copy was
    # one more link to the same inodes. A guest's stat of a bundle file then said
    # nlink=164 in run 1 and nlink=167 in run 2 of one cell, as other cells started;
    # that was the first divergence of 810 of the 813 non-passing Buck observations
    # in the full validate of cd856249.
    R=$W/root
    mkdir -p "$R/target" "$R/agent-utils/rs/target" "$R/agent-utils/rs/.agent-utils-locks" \
        "$R/agent-utils/rs/.agent-utils-snapshots" "$W/results/buck-cell-out" "$W/pinned" ||
        emit_fatal "cannot create the pinned-root scratch tree"
    bundle_prep_start_ns=$(date +%s%N)
    if [[ $bundle_mode == copy ]]; then
        cp -a --reflink=auto "$B" "$R/bundle" ||
            emit_fatal "cannot place the bundle in the pinned-root scratch tree"
    else
        mkdir -p "$R/bundle" "$R/.bundle-upper" "$R/.bundle-work" ||
            emit_fatal "cannot create the pinned-root bundle overlay scratch"
    fi
    bundle_prep_end_ns=$(date +%s%N)
    bundle_prep_ns=$((bundle_prep_end_ns - bundle_prep_start_ns))
    # DynamoRIO's private loader loads the DBT client's own libc, libm and libgcc_s. It
    # searches the client's RPATH and directory, LD_LIBRARY_PATH and /lib, /lib64,
    # /usr/lib64..., not the paths the image's nix loader knows, so in the container it
    # finds only ld.so and the guest dies before the client connects ("DBT evidence
    # received no image START"). The cargo flow builds the client in the container and
    # does not hit this. So, in the private copy only, the client's directory gets a link
    # to every library the image's own loader resolves for the client outside it,
    # interpreter included: libc and ld.so come from one glibc, and a library the bundle
    # ships is never replaced. The staged bundle and RE cells are unchanged. Only a DBT
    # cell loads the client, so only a DBT cell gets the links.
    link_dbt_runtime='set -eu
r=$1
shift
link() { [ -e "$r/$2" ] || [ -L "$r/$2" ] || ln -s "$1" "$r/$2"; }
deps=$(ldd "$r/libreverie_dbt_client.so" "$r/libdetcore_dbt.so")
printf "%s\n" "$deps" | while read -r name arrow path rest; do
    case "$arrow $path" in
    "=> not"*) echo "cell.sh: the pinned-root image has no $name, which the DBT client needs" >&2; exit 125 ;;
    "=> $r/"*) ;;
    "=> /"*) link "$path" "${name##*/}" ;;
    "("*) case $name in /*) link "$name" "${name##*/}" ;; esac ;;
    esac
done
exec "$@"'
    # Shared-mode container prologue: mount the writable overlay, lower the read-only
    # bundle bind, over the empty /src/bundle (upper/work are the per-cell scratch
    # directories beside it under /src), then, for a DBT cell, the same library links
    # link_dbt_runtime makes in the private copy, now in the overlay's upper. If the
    # overlay mount fails (a container without overlay support), reflink-copy the
    # lower into /src/bundle instead, so the cell still has a private writable bundle.
    # Ends by exec'ing the rest of the command, like link_dbt_runtime.
    bundle_setup='set -eu
lower=${1%/} bundle=${2%/} backend=$3
shift 3
root=$(dirname "$bundle")
upper=$root/.bundle-upper work=$root/.bundle-work
mkdir -p "$bundle" "$upper" "$work"
if ! mount -t overlay overlay -o "lowerdir=$lower,upperdir=$upper,workdir=$work" "$bundle" 2>/dev/null; then
    cp -a --reflink=auto "$lower/." "$bundle/"
fi
if [ "$backend" = dbt ]; then
    r=$bundle/hermit/install/rsrcs
    link() { [ -e "$r/$2" ] || [ -L "$r/$2" ] || ln -s "$1" "$r/$2"; }
    deps=$(ldd "$r/libreverie_dbt_client.so" "$r/libdetcore_dbt.so")
    printf "%s\n" "$deps" | while read -r name arrow path rest; do
        case "$arrow $path" in
        "=> not"*) echo "cell.sh: the pinned-root image has no $name, which the DBT client needs" >&2; exit 125 ;;
        "=> $r/"*) ;;
        "=> /"*) link "$path" "${name##*/}" ;;
        "("*) case $name in /*) link "$name" "${name##*/}" ;; esac ;;
        esac
    done
fi
exec "$@"'
    prologue=() bundle_lower=()
    if [[ $bundle_mode == shared ]]; then
        bundle_lower=(--bundle-lower "$B")
        prologue=(sh -c "$bundle_setup" bundle-setup /bundle-lower /src/bundle/ "$BACKEND")
    elif [[ $BACKEND == dbt ]]; then
        prologue=(sh -c "$link_dbt_runtime" link-dbt-runtime /src/bundle/hermit/install/rsrcs)
    fi
    # Outputs go through the wrapper's /results mount (E2E_RESULT_ROOT).
    out=$W/results/buck-cell-out
    o=/results/buck-cell-out
    # Tpx kills the cell at deadline + 30 s. The wrapper gets what is left of the deadline
    # after the bundle preparation above, and the harness that less 15 s for starting and
    # removing the container, so a hung container is stopped here, with its artifacts, before Tpx.
    # A KVM cell's wait for a slot comes out of the same deadline.
    acquire_slots
    outer=$((deadline - ($(date +%s%N) - t0) / 1000000000))
    ((outer > 25)) || outer=25
    deadline=$((outer - 15))
    # Inside the container the record is the private copy's (paths under /src/bundle).
    inner_bundle_env=()
    [[ -f $B/BUNDLE_RECORD.json ]] && inner_bundle_env+=(HERMIT_E2E_BUNDLE_RECORD=/src/bundle/BUNDLE_RECORD.json)
    [[ -n $v2_rootfs ]] && inner_bundle_env+=(HERMIT_E2E_V2_OCI_DIR=/src/bundle/v2-rootfs)
    [[ $guest_image == mini-crypto ]] && inner_bundle_env+=(HERMIT_E2E_BUCKET_IMAGE_SYSTEM_UTILS=oci-dir:/src/bundle/mini-crypto)
    # The PASS baseline goes into the scratch tree, the container's /src.
    inner_refusal_args=()
    if [[ -n $refusal_baseline ]]; then
        cp -a --reflink=auto -- "$refusal_baseline" "$R/refusal-baseline" ||
            emit_fatal "cannot place the PASS baseline $refusal_baseline in the pinned-root scratch tree"
        inner_refusal_args=(--record-host-image-interpreter-refusals /src/refusal-baseline)
    fi
    env -u HERMIT_E2E_EMPTY_WORKDIR -u HERMIT_E2E_BUNDLE_RECORD -u HERMIT_E2E_DIGEST_CACHE_DIR \
        -u HERMIT_E2E_SESSION_CENSUS -u HERMIT_E2E_SNAPSHOT_GIT -u HERMIT_E2E_V2_OCI_DIR -u HERMIT_E2E_V2_DIRECT "${bucket_image_unsets[@]}" \
        "${cpu_scan_env[@]}" ${workdir:+"$workdir"} VALIDATE_RUN_STATE="$W/run-state" \
        E2E_RESULT_ROOT="$W/results" E2E_RUN_ID="$run_id" \
        E2E_KEEP_VERIFY_LOGS=1 E2E_PARITY_POST_PASS=0 \
        timeout --kill-after=10 "$outer" \
        "$wrapper" --src "$R" --out "$W/pinned" --src-rw --cargo-home none "${bundle_lower[@]}" \
        --env HERMIT_E2E_EMPTY_WORKDIR --env VALIDATE_RUN_STATE --env E2E_RESULT_ROOT \
        --env E2E_RUN_ID --env E2E_KEEP_VERIFY_LOGS --env E2E_PARITY_POST_PASS \
        --env HERMIT_EPOCH -- \
        "${prologue[@]}" env E2E_BUILD_ROOT=/src/bundle/build \
        HERMIT_BIN=/src/bundle/hermit/hermit HERMIT_INSTALL_DIR=/src/bundle/hermit/install "${inner_bundle_env[@]}" \
        timeout --kill-after=10 "$deadline" \
        /src/bundle/bin/test-harness run --repo-root /src/bundle/src --source-sha "$SHA" \
        --test "$TEST" --mode "$MODE" --backend "$BACKEND" --prebuilt --parity-plan-of-test \
        --results "$o/results.jsonl" --junit "$o/junit.xml" --tpx-json "$o/tpx.jsonl" \
        "${inner_refusal_args[@]}" "${extra[@]}" "$@" >"$W/harness.stdout" 2>"$W/harness.stderr" 7>&- 8>&- 9>&-
    harness_rc=$?
    fi
    ;;
*) emit_fatal "unknown HERMIT_E2E_CONTAINER '$container' (expected pinned-root or empty)" ;;
esac
t1=$(date +%s%N)
if ((bundle_prep_ns > 0)); then
    printf 'cell.sh: CELL_BUNDLE_MODE=%s CELL_BUNDLE_PREP_NS=%s bundle_prep_start_ns=%s bundle_prep_end_ns=%s\n' \
        "$bundle_mode" "$bundle_prep_ns" "$bundle_prep_start_ns" "$bundle_prep_end_ns" >>"$W/harness.stderr"
fi
if [[ -n ${HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS:-} && -z $refusal_baseline ]]; then
    printf 'cell.sh: HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS applies to local routes, so the harness ran without --record-host-image-interpreter-refusals on route %s: a refusal here stays a failure, and the cell runs again on another machine\n' \
        "'${HERMIT_E2E_ROUTE:-}'" >>"$W/harness.stderr"
fi

copy_errors=0
put() { # put SRC NAME: logs over 256 KiB are zstd'd
    local src=$1 name=$2
    if [[ $(stat -c %s "$src") -gt 262144 ]]; then
        zstd -q -3 "$src" -o "$A/$name.zst" || copy_errors=$((copy_errors + 1))
    else
        cp "$src" "$A/$name" || copy_errors=$((copy_errors + 1))
    fi
}
for f in harness.stdout harness.stderr; do put "$W/$f" "$f"; done
# The two sidecars: the attempt rows of a cell the harness recorded, of either kind,
# which results.jsonl does not hold.
for f in results.jsonl junit.xml tpx.jsonl summary.json host-image-interpreter-refusals.jsonl cpu-profile-host-facts.jsonl; do
    [[ -f $out/$f ]] && put "$out/$f" "$f"
done
# The harness owns retries, and each attempt gets its own artifact directory:
# attempt 1 under the plain slug, a retry under "<slug>-attempt-N"
# (runner.rs cell_artifact_path). Inside each directory the verify evidence is
# numbered from 1 again (build_spec's attempt is "1" for a verify cell), so a
# retried execution's evidence is its FINAL attempt's directory, judged exactly
# as a one-attempt execution's. Copying only attempt 1's directory reads a
# skid-overshoot-then-matched cell (attempt 1 kept no verdict, attempt 2 kept
# only the golden log) as evidence-incomplete.
final_attempt=$(python3 -c 'import json,os,sys
p=sys.argv[1]
rows=[json.loads(l) for l in open(p) if l.strip()] if os.path.exists(p) else []
attempts=[r.get("attempt") for r in rows if isinstance(r.get("attempt"), int)]
print(max(attempts) if attempts else 1)' "$out/results.jsonl" 2>/dev/null) || final_attempt=1
[[ $final_attempt =~ ^[0-9]+$ ]] || final_attempt=1
celldir="$W/results/runs/$run_id/$slug"
((final_attempt > 1)) && celldir="$W/results/runs/$run_id/$slug-attempt-$final_attempt"
if [[ -d $celldir ]]; then
    while IFS= read -r -d '' f; do
        rel=${f#"$celldir/"}
        case $rel in fixtures/* | home/* | xdg-config/* | tmp/* | workdir/* | recording/*) continue ;; esac
        put "$f" "cell__${rel//\//__}"
    done < <(find "$celldir" -type f -print0)
fi

# Evidence policy: a passing verify cell must return its verdict JSON and the DETLOGs
# hermit keeps: after a matched verify only run 1's log (the golden copy; hermit deletes
# run 2's), otherwise both.
outcome=$(python3 -c 'import json,sys
rows=[json.loads(l) for l in open(sys.argv[1]) if l.strip()]
outs=[r.get("outcome") for r in rows]
print(next((o for o in ("PASS", "FAIL", "ERROR", "HOST-INAPPLICABLE") if o in outs), ""))' "$out/results.jsonl" 2>/dev/null)
# The same rows as the verdict normalizer will judge them: how many, the outcome they
# report (the first of PASS, FAIL, ERROR, HOST-INAPPLICABLE any has) and the last one's
# error kind.
rows_seen=$(python3 -c 'import json,os,sys
p=sys.argv[1]
rows=[json.loads(l) for l in open(p) if l.strip()] if os.path.exists(p) else []
assert all(isinstance(r, dict) for r in rows)
print(json.dumps({"count": len(rows), "outcome": next((o for o in ("PASS", "FAIL", "ERROR", "HOST-INAPPLICABLE") if o in [r.get("outcome") for r in rows]), None),
                  "error_kind": rows[-1].get("error_kind") if rows else None}))' "$out/results.jsonl" 2>/dev/null) ||
    rows_seen=unreadable
n_run1=$(find "$A" -maxdepth 1 -name "cell__verify-logs__verify-1__run1_log_*" | wc -l)
n_run2=$(find "$A" -maxdepth 1 -name "cell__verify-logs__verify-1__run2_log_*" | wc -l)
n_detlogs=$((n_run1 + n_run2))
verdict=$(python3 -c 'import json,sys
print(json.load(open(sys.argv[1])).get("verdict") or "")' "$A/cell__verify-1.json" 2>/dev/null) || verdict=
evidence_complete=true
missing=()
[[ -s $out/tpx.jsonl ]] || { evidence_complete=false; missing+=(tpx.jsonl); }
if [[ $outcome == PASS && $MODE == verify ]]; then
    # hermit always writes a verdict; a file without one is not a verify report.
    [[ -s $A/cell__verify-1.json && -n $verdict ]] || { evidence_complete=false; missing+=(verify-1.json); }
    if [[ $verdict == matched ]]; then
        ((n_run1 == 1 && n_run2 == 0)) || { evidence_complete=false; missing+=(detlogs); }
    else
        ((n_run1 >= 1 && n_run2 >= 1)) || { evidence_complete=false; missing+=(detlogs); }
    fi
fi
((copy_errors == 0)) || { evidence_complete=false; missing+=("copy_errors=$copy_errors"); }
# A session sweep that could not run, or that left a process alive, is missing evidence.
((sweep_rc == 0)) || { evidence_complete=false; missing+=(session-sweep); }

python3 - "$A" "$B" <<PY
import hashlib, json, os, sys
art, bundle = sys.argv[1:3]
json.dump({
    "schema": 1, "cell": "$CELL", "test": "$TEST", "mode": "$MODE", "backend": "$BACKEND",
    "route": "${HERMIT_E2E_ROUTE:-}", "route_reason": "${HERMIT_E2E_ROUTE_REASON:-}",
    "container": os.environ.get("HERMIT_E2E_CONTAINER", ""),
    "container_reason": os.environ.get("HERMIT_E2E_CONTAINER_REASON", ""),
    "empty_workdir": "$workdir",
    "tracing_slot": "$tracing_slot", "tracing_slot_wait_ms": $tracing_slot_wait_ms,
    "kvm_slot": "$kvm_slot", "kvm_slot_wait_ms": $kvm_slot_wait_ms,
    "bundle_mode": "$bundle_mode", "bundle_prep_ns": $bundle_prep_ns,
    "harness_rc": $harness_rc, "outcome": "$outcome", "deadline_s": $deadline,
    "tpx_timeout_s": $tpx_timeout, "wall_ms": $(((t1 - t0) / 1000000)),
    "evidence_complete": "$evidence_complete" == "true", "missing": "${missing[*]}".split(),
    "detlogs": $n_detlogs, "host": "$(hostname)", "re_platform": "${RE_PLATFORM:-local}",
    "nproc": $(nproc), "run_id": "$run_id", "bundle_sha256": "$bundle_sha",
    "source_sha": "$SHA",
    "provenance": json.load(open(os.path.join(bundle, "PROVENANCE.json"))) if os.path.exists(os.path.join(bundle, "PROVENANCE.json")) else None,
    # sha256 of every other artifact as written here, so a fetch can be checked byte-exact.
    "artifact_sha256": {n: hashlib.sha256(open(os.path.join(art, n), "rb").read()).hexdigest()
                        for n in sorted(os.listdir(art)) if n != "result.json"},
}, open(os.path.join(art, "result.json"), "w"), indent=1, sort_keys=True)
PY
for f in result.json tpx.jsonl summary.json results.jsonl host-image-interpreter-refusals.jsonl cpu-profile-host-facts.jsonl harness.stderr; do
    [[ -f $A/$f ]] && printf '{"type": {"generic_text_log": {}}, "description": "%s"}\n' "$f" >"$N/$f.annotation"
done
# HERMIT_E2E_KEEP_ARTIFACTS=1: this one cell's artifact directory outlives the scratch
# directory, for a person reading a local run. RE workers keep nothing past the action.
kept='' kept_note=''
if [[ ${HERMIT_E2E_KEEP_ARTIFACTS:-} == 1 ]]; then
    if [[ ${HERMIT_E2E_ROUTE:-} != local ]]; then
        kept_note="not kept: HERMIT_E2E_KEEP_ARTIFACTS applies to local cells, this one ran on '${HERMIT_E2E_ROUTE:-}'"
    elif [[ ! -d $celldir ]]; then
        kept_note="not kept: the harness wrote no artifact directory for this cell"
    else
        kept=${HERMIT_E2E_KEEP_DIR:-$HOME/hermit-e2e-kept}/$run_id/$(basename "$celldir")
        if ! { mkdir -p "$(dirname "$kept")" && cp -a "$celldir" "$kept"; } 2>"$W/keep.err"; then
            kept_note="not kept: copying to $kept failed: $(head -c 300 "$W/keep.err")"
            kept=
        fi
    fi
fi
rm -rf "${W:?}"

# Exactly one record, named for this cell, whatever the harness wrote, and the verdict on
# the harness's output recorded for ingest.py as result.json's producer_completion. An
# unreadable, malformed, contradictory or ambiguous payload is a failed cell and an
# "invalid" completion: never a cell with no record (Tpx would count only the target's
# passing "unmanaged" twin) and never a pass. The normalizer only prints: its record,
# all_done and the completion it proposes. Only once it has exited 0 with exactly those
# three lines does cell.sh publish the completion, by renaming a finished copy of
# result.json over the original, so a normalizer or publication that fails at any point
# leaves result.json without producer_completion, which ingest.py refuses.
verdict_out=$(python3 - "$A/tpx.jsonl" "$CELL" "$evidence_complete" "$harness_rc" "${missing[*]}" "${HERMIT_E2E_ROUTE:-}" "$rows_seen" "${HERMIT_E2E_REQUIRE_HOST_CAPS:-}" <<'PY'
import json, os, re, sys
path, cell, complete, rc, missing, route, rows_seen, require_host_caps = sys.argv[1:9]

class Invalid(Exception):
    """The harness output breaks its contract with this cell; the reason says how."""

def failed(reason):
    details = {"outcome": "ERROR", "reason": reason}
    return {"op": "test_done", "test": cell, "status": "failed", "details": json.dumps(details)}

def details_of(record):
    """The record's details as a dict, or None unless they are a JSON object in a string."""
    raw = record.get("details")
    if not isinstance(raw, str):
        return None
    try:
        value = json.loads(raw)
    except ValueError:
        return None
    return value if isinstance(value, dict) else None

def read_records():
    """Every nonblank line of the payload, each a JSON object."""
    if not os.path.exists(path):
        return []
    try:
        with open(path) as f:
            records = [json.loads(l) for l in f if l.strip()]
    except (OSError, UnicodeDecodeError, ValueError) as error:
        raise Invalid(f"unreadable tpx.jsonl: {error}")
    if not all(isinstance(r, dict) for r in records):
        raise Invalid("unreadable tpx.jsonl: a record is not a JSON object")
    return records

def read_rows():
    """(how many rows the harness wrote, the outcome they report or None, the last row's
    error kind or None)."""
    try:
        seen = json.loads(rows_seen)
    except ValueError:
        raise Invalid(f"harness rc={rc} wrote an unreadable results.jsonl")
    # The harness owns retries: one execution writes one row per attempt.
    return seen["count"], seen["outcome"], seen["error_kind"]

INTERPRETER_REFUSAL = "host-image-interpreter-refusal"
CPU_PROFILE_HOST_FACT = "cpu-profile-host-fact"
RECORDED_KINDS = (INTERPRETER_REFUSAL, CPU_PROFILE_HOST_FACT)

def host_inapplicable_run(done):
    """(the cell's own record, its details, the run's other failures) when the harness
    reported this one cell skipped as HOST-INAPPLICABLE and failed the run because its
    one selected cell was host-inapplicable, so it measured no cell, whatever else failed
    it; else None."""
    if len(done) != 2:
        return None
    own = [r for r in done if r.get("test") == cell]
    run = [r for r in done if r.get("test") == "test-harness/run-verdict"]
    if (len(own) != 1 or len(run) != 1 or own[0].get("status") != "skipped"
            or run[0].get("status") != "failed"):
        return None
    details, run_details = details_of(own[0]), details_of(run[0])
    if details is None or run_details is None:
        return None
    failures = run_details.get("run_failures")
    vacuous = r"every one of the 1 selected cell\(s\) was host-inapplicable; .*"
    if (details.get("outcome") != "HOST-INAPPLICABLE" or not isinstance(failures, list)
            or not all(isinstance(f, str) for f in failures)
            or [bool(re.fullmatch(vacuous, f)) for f in failures].count(True) != 1):
        return None
    return own[0], details, [f for f in failures if not re.fullmatch(vacuous, f)]

def withheld_pair(done, rows):
    """The cell's own record and details when the harness withheld this one cell as
    HOST-INAPPLICABLE and failed the run only because it executed nothing; else None. A
    withheld cell runs nothing, so it writes no row. This is valid output on any route;
    withheld_here decides what the route makes of it. A recorded row of either kind is
    never one: it has its row (recorded_refusal_pair)."""
    if rows != 0:
        return None
    found = host_inapplicable_run(done)
    if found is None or found[2] or found[1].get("error_kind") in RECORDED_KINDS:
        return None
    return found[:2]

def recorded_refusal_pair(done, rows, row_outcome, row_kind):
    """The cell's own record and details when the harness recorded this one cell
    HOST-INAPPLICABLE, of either kind; else None.

    results.jsonl then holds that one row, of that kind (the attempts' rows went to the
    kind's sidecar), the cell's record is a skip of the same kind with a reason, and the
    run failed, with a nonzero exit, because it measured no cell. What that becomes
    depends on the route, exactly as for a withheld cell (withheld_here, required_here);
    off a local route it is a failure. A run that failed for anything else besides, such
    as the PASS baseline refusing the record (PASS -> HOST-INAPPLICABLE), is output no
    route skips: Invalid, naming it. The one other failure that is this record's own is
    the harness refusing a CPU-profile host fact on a host that must qualify
    (HERMIT_E2E_REQUIRE_HOST_CAPS=1), which required_here then fails by name here too."""
    if rows != 1 or row_outcome != "HOST-INAPPLICABLE" or row_kind not in RECORDED_KINDS or rc == "0":
        return None
    found = host_inapplicable_run(done)
    if found is None:
        return None
    record, details, others = found
    reason = details.get("reason")
    if details.get("error_kind") != row_kind or not isinstance(reason, str) or not reason:
        return None
    if row_kind == CPU_PROFILE_HOST_FACT and require_host_caps == "1":
        others = [f for f in others if not (
            f.startswith(f"HOST-INAPPLICABLE ({CPU_PROFILE_HOST_FACT}) ")
            and "(HERMIT_E2E_REQUIRE_HOST_CAPS=1)" in f)]
    if others:
        raise Invalid(f"harness rc={rc} recorded this cell HOST-INAPPLICABLE ({row_kind}) and "
                      f"failed its run for more than measuring no cell: {'; '.join(others)}")
    return record, details

def withheld_here(pair):
    """The withheld or recorded cell's record, as a skip, on a local route; else None.

    A local host that lacks a capability lacks it on a retry too, so the cell is
    reported skipped with the harness's reason, never as a pass. Only a local route
    qualifies: on RE the cell fails, and ci/buck-e2e/run's local rerun gives it its next
    execution (Tpx retries are off).
    Under HERMIT_E2E_REQUIRE_HOST_CAPS=1 nothing qualifies: required_here fails it."""
    if route != "local" or pair is None or require_host_caps == "1":
        return None
    record, details = pair
    reason = details.get("reason")
    details["reason"] = "SKIP: " + (reason if isinstance(reason, str) and reason else "host-inapplicable")
    return dict(record, details=json.dumps(details))

#: The Reverie validation-failure kinds (named in parentheses in `hermit host-capabilities`'s
#: exact_branch_counter evidence, which the harness's reason carries) of an AMD Zen worker
#: whose SpecLockMap optimization miscounts locked instructions: a fleet setting, not the cell.
AMD_SPECLOCKMAP_KINDS = ("AmdSpecLockMapShouldBeDisabled", "AmdSpecLockMapBranchOvercount")
WORKER_LACKS_VALIDATED_PMU = "worker lacks a validated PMU (AMD SpecLockMap)"

def amd_speclockmap_label(pair):
    """WORKER_LACKS_VALIDATED_PMU and ": " when the withheld cell's reason says this machine's
    exact branch counter failed Reverie's validation on an AMD SpecLockMap kind; else "".

    A label only: off a local route the cell still FAILS, so ingest.py numbers the
    execution as no attempt and the cell is rerun and judged on another host
    (ci/buck-e2e/run's local rerun). A skip would end the cell with no run anywhere."""
    reason = pair[1].get("reason") if pair else None
    if not isinstance(reason, str) or "exact-branch-counter (" not in reason:
        return ""
    if any(f"({kind})" in reason for kind in AMD_SPECLOCKMAP_KINDS):
        return WORKER_LACKS_VALIDATED_PMU + ": "
    return ""

def required_here(pair):
    """A failure for the withheld or recorded cell on a local route whose host must have
    the capability (HERMIT_E2E_REQUIRE_HOST_CAPS=1); else None. A recorded row of
    either kind has no exemption: this host cannot run the cell either."""
    if route != "local" or pair is None or require_host_caps != "1":
        return None
    reason = pair[1].get("reason")
    return failed("HOST-INAPPLICABLE on a local route with HERMIT_E2E_REQUIRE_HOST_CAPS=1, "
                  "which requires the capability here: "
                  + (reason if isinstance(reason, str) and reason else "host-inapplicable"))

def no_result_pair(done, rows):
    """The cell's own record when the harness ran this one cell and got no result back:
    it reports the cell failed with a null outcome and fails the run for exactly that
    reason, with a nonzero exit and no row; else None."""
    if rows != 0 or rc == "0" or len(done) != 2:
        return None
    own = [r for r in done if r.get("test") == cell]
    run = [r for r in done if r.get("test") == "test-harness/run-verdict"]
    if (len(own) != 1 or len(run) != 1 or own[0].get("status") != "failed"
            or run[0].get("status") != "failed"):
        return None
    details, run_details = details_of(own[0]), details_of(run[0])
    if details is None or run_details is None or "outcome" not in details or details["outcome"] is not None:
        return None
    if run_details.get("run_failures") != ["only 0 of 1 selected cells returned a result"]:
        return None
    return own[0]

def verdict():
    """The one record for Tpx; raises Invalid when the harness output is invalid."""
    rows, row_outcome, row_kind = read_rows()
    done = [r for r in read_records() if r.get("op") == "test_done"]
    refused = recorded_refusal_pair(done, rows, row_outcome, row_kind)
    pair = refused or withheld_pair(done, rows)
    skip = withheld_here(pair)
    if skip:
        return skip
    required = required_here(pair)
    if required:
        return required
    if refused:
        # Off a local route a recorded refusal is a failure, never a skip; on RE, ingest.py
        # numbers no such execution as an attempt, so the cell runs again on another machine.
        return failed(f"HOST-INAPPLICABLE ({refused[1]['error_kind']}) recorded off a local route (route {route!r}), "
                      f"where a refusal is a failure and never a skip; on RE the cell runs again on another "
                      f"machine: {refused[1]['reason']}")
    if pair:
        # A withheld cell fails there; ci/buck-e2e/run reruns it locally (Tpx retries are off).
        # An AMD SpecLockMap worker's withholding is labelled, and still fails.
        return failed(amd_speclockmap_label(pair) + f"harness rc={rc} produced {len(done)} test_done records")
    lost = no_result_pair(done, rows)
    if lost:
        # A failure like any other, which ingest.py keeps as the attempt it was, so a Tpx
        # retry imports with that history.
        return lost
    if not done and rc != "0" and (rows == 0 or row_outcome not in ("PASS", None)):
        # The harness died before its record (a deadline kill, a crash): a failure like any
        # other, which ingest.py keeps as the attempt it was. Its exit status or a passing
        # row would contradict that, so those stay invalid.
        return failed(f"harness rc={rc} produced 0 test_done records")
    if len(done) != 1:
        raise Invalid(f"harness rc={rc} produced {len(done)} test_done records")
    record = done[0]
    if record.get("test") != cell:
        raise Invalid(f"harness rc={rc} reported test {record.get('test')!r}, not {cell}")
    status, details = record.get("status"), details_of(record)
    if status not in ("passed", "failed", "skipped"):
        raise Invalid(f"harness rc={rc} reported status {status!r}")
    if details is None:
        raise Invalid(f"harness rc={rc} reported {status} without JSON-object details")
    outcome = details.get("outcome")
    # The harness writes `passed` exactly for a PASS outcome; for one selected cell, a
    # lone `skipped` only for a FAIL it excuses as a diagnostic (a withheld or recorded
    # cell is a pair, above); and `failed` otherwise. A null outcome comes only with the run
    # failure no_result_pair recognizes, never alone. The row carries the record's outcome.
    if status == "passed" and outcome != "PASS":
        raise Invalid(f"harness rc={rc} reported a passing record with outcome {outcome!r}")
    if status == "skipped" and outcome != "FAIL":
        raise Invalid(f"harness rc={rc} reported a skipped record with outcome {outcome!r}")
    if status == "failed" and not (isinstance(outcome, str) and outcome
                                   and outcome not in ("PASS", "HOST-INAPPLICABLE")):
        raise Invalid(f"harness rc={rc} reported a failed record with outcome {outcome!r}")
    if outcome != (row_outcome if rows else None):
        raise Invalid(f"harness rc={rc} reported outcome {outcome!r} but its rows say "
                      f"{row_outcome if rows else 'nothing'!r}")
    if status == "passed" and rc != "0":
        raise Invalid(f"harness rc={rc} after a passing record")
    if status == "passed" and complete != "true":
        details.update(outcome="ERROR", reason=f"evidence incomplete: {missing}")
        return dict(record, status="failed", details=json.dumps(details))
    return record

try:
    record, problem = verdict(), None
except Invalid as error:
    record, problem = failed(str(error)), str(error)
except Exception as error:  # a normalizer fault is the cell's failure, not a missing record
    problem = f"harness rc={rc}: verdict normalizer error: {type(error).__name__}: {error}"
    record = failed(problem)
print(json.dumps(record))
print(json.dumps({"op": "all_done"}))
print(json.dumps({"version": 1, "status": "invalid" if problem else "valid", "reason": problem}))
PY
)
normalizer_rc=$?
mapfile -t verdict_lines <<<"$verdict_out"
if [[ $normalizer_rc -ne 0 || ${#verdict_lines[@]} -ne 3 || ${verdict_lines[1]} != '{"op": "all_done"}' ]]; then
    emit_fatal "verdict normalizer exited $normalizer_rc without exactly one record (harness rc=$harness_rc)"
fi
candidate=$(mktemp "$(dirname "$A")/hermit-cell-result.XXXXXX") ||
    emit_fatal "cannot create a scratch result.json (harness rc=$harness_rc)"
if ! python3 - "$A/result.json" "$candidate" "$CELL" "${verdict_lines[0]}" "${verdict_lines[2]}" <<'PY' ||
import json, os, sys
result_path, candidate, cell, record, completion = sys.argv[1:6]
record, completion = json.loads(record), json.loads(completion)
assert record["op"] == "test_done" and record["test"] == cell, record
assert record["status"] in ("passed", "failed", "skipped"), record
assert set(completion) == {"version", "status", "reason"} and type(completion["version"]) is int, completion
assert completion["version"] == 1, completion
assert ((completion["status"] == "valid" and completion["reason"] is None)
        or (completion["status"] == "invalid" and isinstance(completion["reason"], str))), completion
assert completion["status"] == "valid" or record["status"] == "failed", (record, completion)
with open(result_path) as f:
    result = json.load(f)
assert "producer_completion" not in result, result_path
result["producer_completion"] = completion
with open(candidate, "w") as f:
    json.dump(result, f, indent=1, sort_keys=True)
    f.flush()
    os.fsync(f.fileno())
os.chmod(candidate, os.stat(result_path).st_mode & 0o777)
PY
    ! mv -f -- "$candidate" "$A/result.json"; then
    rm -f -- "$candidate"
    emit_fatal "cannot publish the producer completion in result.json (harness rc=$harness_rc)"
fi
# The human summary leads the record's details; the harness's JSON stays the last line.
# A summary that cannot be built says so and never changes the record's status.
record_line=$(python3 - "$A" "$CELL" "$MODE" "$BACKEND" "${verdict_lines[0]}" "$kept" "$kept_note" <<'PY'
import glob, json, os, sys
art, cell, mode, backend, record, kept, kept_note = sys.argv[1:8]
record = json.loads(record)

def load(name):
    try:
        with open(os.path.join(art, name)) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None

def summary():
    details = record.get("details") or ""
    try:
        outcome = json.loads(details.splitlines()[-1]).get("outcome") if details else None
    except (ValueError, AttributeError, IndexError):
        outcome = None
    lines = [f"{cell}: {outcome or record.get('status', '?').upper()} ({mode} on the {backend} backend)"]
    verify = load("cell__verify-1.json") or {}
    outputs = verify.get("compared_outputs") or {}
    infos = verify.get("compared_log_messages") or {}
    for n, side in ((1, "left"), (2, "right")):
        run = load(f"cell__verify-runs__1__run{n}__summary.json") or {}
        out = outputs.get(side) or {}
        if not run and not out:
            continue
        status = ("exit %s" % out["exit_code"] if out.get("exit_code") is not None
                  else "signal %s" % out["signal"] if out.get("signal") is not None else "exit unknown")
        real = run.get("realtime_elapsed") or {}
        wall = ("%.3f s wall" % (real.get("secs", 0) + real.get("nanos", 0) / 1e9)) if real else "wall unknown"
        info = "%s INFO messages" % infos[side] if side in infos else "INFO count unknown"
        lines.append(f"  run {n}: {status}, {wall}, {info}")
    if verify.get("verdict"):
        parity = verify.get("bitwise_parity")
        lines.append("  log comparison: " + verify["verdict"]
                     + ("" if parity is None else " (bitwise parity)" if parity else " (no bitwise parity)"))
    else:
        lines.append(f"  log comparison: none recorded for this {mode} cell")
    stdouts = sorted(glob.glob(os.path.join(art, "cell__verify-runs__1__run1__stdout"))
                     or glob.glob(os.path.join(art, "cell__*__stdout")))
    if stdouts:
        with open(stdouts[0], errors="replace") as f:
            tail = f.read().splitlines()[-20:]
        lines.append(f"  guest stdout ({os.path.basename(stdouts[0])}, last {len(tail)} lines):")
        lines += ["    " + l[:200] for l in tail]
    report = "cell__verify-1.json" if verify else "result.json"
    lines.append(f"  report: {report} among this test's Tpx artifacts")
    if "artifact_dir" in (harness or {}):
        lines.append("  artifact_dir (below) was this cell's scratch directory, deleted when the test ended"
                     + ("; kept_dir names the kept copy" if kept else ""))
    if kept:
        lines.append(f"  kept artifacts: {kept}")
    elif kept_note:
        lines.append(f"  {kept_note}")
    return "\n".join(lines)

details = (record.get("details") or "").split("\n")
try:
    harness = json.loads(details[-1])
except ValueError:
    harness = None
harness = harness if isinstance(harness, dict) else None

try:
    text = summary()
except Exception as error:  # the summary is a reader's aid, never the verdict
    text = f"{cell}: summary unavailable: {type(error).__name__}: {error}"
if kept and harness is not None:
    # The harness's artifact_dir is gone with the scratch directory; name the copy.
    harness["kept_dir"] = kept
    details[-1] = json.dumps(harness)
record["details"] = text + "\n" + "\n".join(details)
print(json.dumps(record))
PY
) || record_line=${verdict_lines[0]}
printf '%s\n' "$record_line" "${verdict_lines[1]}"
exit 0
