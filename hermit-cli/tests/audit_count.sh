#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# Runs one audit test target's libtest binary and checks, from libtest's own
# output, that it ran the cases it exists to run: a filter that matches
# nothing (a misspelled or renamed case, a quoting slip in the arguments)
# makes libtest run zero tests and exit 0, which this refuses.
#
# Usage: audit_count.sh TARGET exactly N BINARY [ARG...]
#        audit_count.sh TARGET rest GROUPED BINARY [ARG...]
#
# BINARY [ARG...] is run unchanged; its exit status still decides failures.
# When it exits 0, its output must hold exactly one "running K test(s)" line
# and exactly one "test result: ok. P passed; F failed; ..." line, which must
# agree (K == P, F == 0), and:
# - `exactly N`: P == N, the length of the target's group in AUDIT_CASE_GROUPS;
# - `rest GROUPED`: P >= (the binary's whole case count, from --list) - GROUPED,
#   the number of cases the groups name; this is the catch-all test_audit. A
#   failed or empty --list refuses: the minimum is then unknown, never 0.
# It counts libtest cases, not Hermit runs. Otherwise it fails, naming TARGET,
# what it expected and what libtest ran.

set -euo pipefail

if [[ $# -lt 4 || ($2 != exactly && $2 != rest) ]]; then
    echo "usage: audit_count.sh TARGET exactly N BINARY [ARG...] | audit_count.sh TARGET rest GROUPED BINARY [ARG...]" >&2
    exit 2
fi
target=$1
mode=$2
number=$3
binary=$4
shift 4
[[ $number =~ ^[0-9]+$ ]] || {
    echo "audit_count: $target: $mode wants a count, not '$number'" >&2
    exit 2
}

out=$(mktemp)
trap 'rm -f -- "$out"' EXIT
rc=0
"$binary" "$@" </dev/null >"$out" 2>&1 || rc=$?
cat -- "$out"
if [[ $rc -ne 0 ]]; then
    exit "$rc"
fi

# Exactly one of each line, and each count a plain number: a second summary
# line (or any non-numeric value) must refuse, never reach an arithmetic test
# that would read it as false.
running_lines=$(grep -c -E '^running [0-9]+ tests?$' "$out" || true)
result_lines=$(grep -c -E '^test result: ' "$out" || true)
if [[ $running_lines != 1 || $result_lines != 1 ]]; then
    echo "audit_count: $target: libtest's output must hold exactly one 'running N tests' line and exactly one 'test result:' line; it holds $running_lines and $result_lines" >&2
    exit 1
fi
ran=$(sed -n -E 's/^running ([0-9]+) tests?$/\1/p' "$out")
result=$(grep -E '^test result: ' "$out")
passed=$(sed -n -E 's/^test result: ok\. ([0-9]+) passed; ([0-9]+) failed; .*/\1/p' <<<"$result")
failed=$(sed -n -E 's/^test result: ok\. ([0-9]+) passed; ([0-9]+) failed; .*/\2/p' <<<"$result")
if [[ ! $ran =~ ^[0-9]+$ || ! $passed =~ ^[0-9]+$ || ! $failed =~ ^[0-9]+$ ]]; then
    echo "audit_count: $target: libtest's summary is not 'test result: ok. P passed; F failed; ...': $result" >&2
    exit 1
fi
if [[ $ran -ne $passed || $failed -ne 0 ]]; then
    echo "audit_count: $target: libtest ran $ran but passed $passed and failed $failed" >&2
    exit 1
fi
if [[ $mode == exactly ]]; then
    if [[ $passed -ne $number ]]; then
        echo "audit_count: $target: its group names $number case(s) but libtest ran $passed (a case filter matched nothing?)" >&2
        exit 1
    fi
    echo "audit_count: $target: ran its $number case(s), as its group names"
else
    # The minimum comes from the binary's own list; a failed or empty list
    # leaves it unknown, which refuses (it must never read as 0).
    list_rc=0
    listing=$("$binary" --list --format terse </dev/null 2>&1) || list_rc=$?
    if [[ $list_rc -ne 0 ]]; then
        echo "audit_count: $target: '$binary --list' failed (exit $list_rc), so the cases no group names cannot be counted" >&2
        exit 1
    fi
    total=$(grep -c ': test$' <<<"$listing" || true)
    if [[ ! $total =~ ^[0-9]+$ || $total -eq 0 ]]; then
        echo "audit_count: $target: '$binary --list' lists no test case, so the cases no group names cannot be counted" >&2
        exit 1
    fi
    minimum=$((total - number))
    if [[ $minimum -lt 0 ]]; then
        echo "audit_count: $target: the groups name $number case(s) but the binary lists only $total" >&2
        exit 1
    fi
    if [[ $passed -lt $minimum ]]; then
        echo "audit_count: $target: expected at least $minimum case(s) ($total in the binary, $number named by groups) but libtest ran $passed" >&2
        exit 1
    fi
    echo "audit_count: $target: ran $passed case(s), at least the $minimum no group names ($total in the binary, $number grouped)"
fi
