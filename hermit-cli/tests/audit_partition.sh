#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# Checks hermit-cli/BUCK's AUDIT_CASE_GROUPS against the cases the audit test
# binary actually has, so a group target can never pass by running nothing.
#
# Usage: audit_partition.sh BINARY [@GROUP CASE...]...
#
# BINARY is the audit test binary (:integration-audit); it is only listed
# (`--list`), never run. Each @GROUP starts one group of AUDIT_CASE_GROUPS and
# the CASE names after it are that group's, as the BUCK file passes them. A
# group whose --exact filter names a case the binary does not have would run
# zero tests and pass, and the case would vanish unlisted; so this fails, by
# name, on every:
# - group that names no case;
# - case a group names that the binary does not list (renamed or removed);
# - case named by two groups.
# Every problem is reported before it exits 1. test_audit runs the cases no
# group names; their count is printed.

set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "usage: audit_partition.sh BINARY [@GROUP CASE...]..." >&2
    exit 2
fi
binary=$1
shift

listing=$("$binary" --list --format terse </dev/null) || {
    echo "audit_partition: $binary --list failed" >&2
    exit 1
}
declare -A listed=()
while IFS= read -r line; do
    [[ $line == *": test" ]] && listed["${line%: test}"]=1
done <<<"$listing"
if [[ ${#listed[@]} -eq 0 ]]; then
    echo "audit_partition: $binary lists no test case" >&2
    exit 1
fi

declare -A owner=()
declare -a groups=()
declare -A count=()
problems=0
group=
for arg in "$@"; do
    if [[ $arg == @* ]]; then
        group=${arg#@}
        groups+=("$group")
        count[$group]=0
        continue
    fi
    if [[ -z $group ]]; then
        echo "audit_partition: case $arg comes before any @GROUP" >&2
        problems=$((problems + 1))
        continue
    fi
    count[$group]=$((count[$group] + 1))
    if [[ -z ${listed[$arg]+x} ]]; then
        echo "audit_partition: group $group names $arg, which the binary does not list (renamed or removed?)" >&2
        problems=$((problems + 1))
    fi
    if [[ -n ${owner[$arg]+x} ]]; then
        echo "audit_partition: $arg is named by both ${owner[$arg]} and $group" >&2
        problems=$((problems + 1))
    else
        owner[$arg]=$group
    fi
done
for g in "${groups[@]}"; do
    if [[ ${count[$g]} -eq 0 ]]; then
        echo "audit_partition: group $g names no case" >&2
        problems=$((problems + 1))
    fi
done
if [[ $problems -gt 0 ]]; then
    echo "audit_partition: $problems problem(s); the groups do not fit the binary's ${#listed[@]} cases" >&2
    exit 1
fi
rest=$((${#listed[@]} - ${#owner[@]}))
echo "audit_partition: ok: ${#listed[@]} cases; ${#groups[@]} groups name ${#owner[@]}, each listed once; test_audit runs the other $rest"
