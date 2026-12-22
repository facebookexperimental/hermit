#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

set -u

if [ "$*" == "" ]; then
    hermit="hermit"
else
    hermit="$1"
fi

# Make sure that we can successfully interrupt the guest:
stderr=$(mktemp)

# This script captures Hermit's stderr to look for the signal in it, so it
# can't also pass a policy refusal on to a caller: a refusal status is
# Hermit's to choose, and no shell test script may emit one as its own,
# whatever spelling it uses. A caller that needs to classify a refusal
# (the counted x86-64-v3 host-fact skip, a skid-overshoot retry) launches
# Hermit itself and reads Hermit's own status and stderr, as the
# stacktrace_signal case in hermit-cli/tests/standalone.rs does. Here a
# refusal is simply a failure, reported below with Hermit's stderr shown.

# Equivalent if we use SIGABRT, SIGINT, etc
SIG=SIGQUIT
"$hermit" --log=info run -u --stacktrace-signal="$SIG" --stacktrace-event=10 --record-preemptions /bin/date 2> "$stderr"
code=$?

# 122 is Hermit's policy-refusal status (HERMIT_POLICY_REFUSAL_EXIT). The
# signal check below can't judge it, because a refusal's log may still
# mention the signal, and this script may not emit that status itself: it
# fails as an ordinary test failure, with Hermit's stderr shown.
if [ "$code" -eq 122 ]; then
    echo "ERROR: Hermit refused the run by policy."
    cat "$stderr" >&2
    rm "$stderr"
    exit 1
fi

if grep -s "$SIG" "$stderr"; then
    echo "Successfully interrupted the guest with $SIG as expected."
    rm "$stderr"
else
    echo "ERROR: Did not find $SIG as expected in log!"
    cat "$stderr" >&2
    rm "$stderr"
    exit 1
fi
