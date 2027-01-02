#!/usr/bin/env bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# Prove the xstate probe verdict is shared between pinned-root containers.
#
# This node stays on the host so it can start containers: two in sequence,
# where the second must report decided-cached, two at once, where one waits
# on the lock. An undecided first probe stores no verdict, so that case
# exits 75 as a no-result rather than failing when nothing is wrong.
set -u
cd "$(dirname "$0")/.." || exit 2
out=${E2E_RESULT_ROOT:-$PWD/ignored/probe-sharing}
mkdir -p "$out"
out=$(cd "$out" && pwd)
hermit=$(find ignored/hermetic/split/target -maxdepth 6 -type f -name hermit -perm -u+x | head -1)
if [[ -z "$hermit" ]]; then
    echo "probe-sharing: no built hermit under ignored/hermetic/split/target" >&2
    exit 75
fi
run_container() {
    local runtime=$1 log=$2
    mkdir -p "$runtime/libpod/tmp"
    XDG_RUNTIME_DIR=$runtime ./ci/hermetic/run-in-pinned-root.sh \
        --src . --out ignored/hermetic/split --src-rw \
        --cargo-home ignored/hermetic/split/cargo -- \
        "/src/$hermit" --log=debug run --strict --epoch=2026-01-01T00:00:00Z --base-env=minimal -- /bin/true >"$log" 2>&1
    local rc=$?
    echo "$log rc=$rc"
    return "$rc"
}
require() {
    "$@" || { echo "probe-sharing: $* failed" >&2; exit 1; }
}
runtimes=()
rc=
cleanup() {
    local runtime pid
    for runtime in "${runtimes[@]}"; do
        pid=$(cat "$runtime/libpod/tmp/pause.pid" 2>/dev/null || true)
        [[ "$pid" =~ ^[0-9]+$ ]] || continue
        # A reused number could be anyone's process. Catatonit's command
        # line is only `catatonit -P`, so its runtime directory proves
        # ownership, checked immediately before the signal.
        [[ $(cat "/proc/$pid/comm" 2>/dev/null) == catatonit ]] || continue
        tr '\0' '\n' <"/proc/$pid/environ" 2>/dev/null |
            grep -Fqx "XDG_RUNTIME_DIR=$runtime" || continue
        kill "$pid" 2>/dev/null || true
    done
    sleep 1
    systemctl --user list-units 'podman-pause-*' --all --no-legend >"$out/pause-after.txt" 2>/dev/null || true
}
for sig in 1 2 3 13 15; do eval "trap 'exit $((sig + 128))' $sig"; done
trap 'rc=$?; set +e; cleanup; exit $rc' EXIT
systemctl --user list-units 'podman-pause-*' --all --no-legend >"$out/pause-before.txt" 2>/dev/null || true
uptime | tee "$out/load.txt"
runtime=$(mktemp -d "$out/runtime-seq.XXXXXX"); chmod 700 "$runtime"; runtimes+=("$runtime")
require run_container "$runtime" "$out/seq1.log"
if grep -q "under a hypervisor, auto does not qualify" "$out/seq1.log"; then
    echo "probe-sharing: a hypervisor never runs the probe" >&2
    exit 75
fi
if ! ls "$runtime"/hermit-xstate-probe/*decided* >/dev/null 2>&1; then
    # A mounted directory holds the lock and calibration even when the
    # probe couldn't decide. An empty one wasn't mounted at all.
    if [[ -z $(ls -A "$runtime/hermit-xstate-probe" 2>/dev/null) ]]; then
        echo "probe-sharing: the shared probe directory stayed empty" >&2
        exit 1
    fi
    echo "probe-sharing: the first probe was undecided, so sharing wasn't evaluated" >&2
    exit 75
fi
require run_container "$runtime" "$out/seq2.log"
grep -E "qualification:|probe verdict" "$out"/seq*.log || true
grep -q "decided-cached" "$out/seq2.log" || { echo "second container didn't reuse the verdict" >&2; exit 1; }
runtime=$(mktemp -d "$out/runtime-conc.XXXXXX"); chmod 700 "$runtime"; runtimes+=("$runtime")
run_container "$runtime" "$out/conc1.log" & first=$!
run_container "$runtime" "$out/conc2.log" & second=$!
# Wait for both before judging: leaving early would stop the pause process
# while the other container still runs.
first_rc=0 second_rc=0
wait "$first" || first_rc=$?
wait "$second" || second_rc=$?
if [[ $first_rc -ne 0 || $second_rc -ne 0 ]]; then
    echo "a concurrent container failed: first rc=$first_rc, second rc=$second_rc" >&2
    exit 1
fi
# The waiter loads the verdict the measurer stored, so at least one of
# the pair must report decided-cached. Both measuring means the lock
# didn't serialize them.
if grep -q "undecided for this run" "$out/conc1.log" "$out/conc2.log"; then
    echo "probe-sharing: a concurrent probe was undecided, so waiting wasn't evaluated" >&2
    exit 75
fi
cached=$(grep -l "decided-cached" "$out/conc1.log" "$out/conc2.log" | wc -l)
# Fail only where both decided: a stored verdict with no cached reader
# means both measured. No stored verdict means at least one was undecided.
if [[ $cached -eq 0 ]] && ! ls "$runtime"/hermit-xstate-probe/*decided* >/dev/null 2>&1; then
    echo "probe-sharing: a concurrent probe was undecided, so waiting wasn't evaluated" >&2
    exit 75
fi
[[ $cached -eq 1 ]] || { echo "expected exactly one concurrent container to measure, cached=$cached" >&2; exit 1; }
grep -E "qualification:|probe verdict" "$out"/conc*.log || true
