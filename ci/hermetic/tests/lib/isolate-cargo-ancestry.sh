#!/usr/bin/env bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# isolate-cargo-ancestry.sh ROOT -- COMMAND [ARG]...
#
# Run COMMAND so that no Cargo config file ABOVE the fixture directory ROOT can
# decide anything for it. Cargo reads `.cargo/config(.toml)` in its directory
# and in every parent, so a fixture rooted under, say, a home directory whose
# ~/.cargo/config.toml sets http.proxy inherits that setting. Tests of the
# fetch phase's Cargo proxy default (ci/hermetic/tests/test-cargo-proxy.sh and
# the production_host_fetch tests in scripts/check-nested-lockfiles.rs) would
# then report a host's configuration as a product failure.
#
# Which files: every existing `.cargo/config` and `.cargo/config.toml` in each
# proper ancestor of ROOT, whichever of the two Cargo would read there. ROOT
# itself, everything below it and CARGO_HOME belong to the caller's fixture and
# are left alone. COMMAND must start in ROOT or below it, since a Cargo started
# elsewhere has ancestors this does not cover.
#
# How, always the same way: COMMAND runs in a private user and mount namespace
# in which each of those files is bind-mounted over by an empty regular file,
# so it reads as a config that sets nothing (with no such file there is
# nothing to mount, and the namespaces are entered all the same). COMMAND then
# runs under a second, nested user namespace that maps the caller's own uid and
# gid back, so permission checks on the fixture's files (an unreadable config,
# for example) behave as they do outside.
#
# Fails closed by name: if the namespaces cannot be entered or a file cannot be
# hidden (no unprivileged user namespaces, a missing tool, a failed mount, a
# config path that is not a regular file), it names the files and exits 125
# without running COMMAND. 125 is not a status COMMAND's own outcomes use here:
# the code under test exits 0, 1 or 2. The same steps that run COMMAND are
# first run with `true`, so a failure in any of them is reported this way.
#
# CARGO_ANCESTRY_TOOLS_PATH, when set, is the PATH this script uses to find its
# own tools (bash, unshare, mount, mktemp, ...); COMMAND keeps the PATH it was
# given, and the variable is removed from COMMAND's environment. A caller whose
# COMMAND runs on a restricted PATH sets it to its own PATH.
set -euo pipefail

readonly REFUSED=125

usage() {
    echo "usage: isolate-cargo-ancestry.sh ROOT -- COMMAND [ARG]..." >&2
    exit 2
}
refuse() {
    echo "isolate-cargo-ancestry: cannot hide the Cargo config files above $root" \
        "(${listed:-none found}): $1. Cargo started below $root would read them, so the" \
        "cases there would depend on this host's configuration; run where unprivileged" \
        "user and mount namespaces are available." >&2
    exit "$REFUSED"
}

if (($# < 3)) || [[ $2 != -- ]]; then
    usage
fi
payload_path=$PATH
if [[ -n ${CARGO_ANCESTRY_TOOLS_PATH-} ]]; then
    PATH=$CARGO_ANCESTRY_TOOLS_PATH
fi
unset CARGO_ANCESTRY_TOOLS_PATH
root=$(CDPATH='' cd -- "$1" && pwd -P) || usage
shift 2

files=()
dir=$root
while [[ $dir != / ]]; do
    dir=$(dirname -- "$dir")
    for name in config config.toml; do
        file=$dir/.cargo/$name
        if [[ -e $file || -L $file ]]; then
            files+=("$file")
        fi
    done
done
listed=$(printf '%s, ' ${files[@]+"${files[@]}"})
listed=${listed%, }

cwd=$(pwd -P)
if [[ $cwd != "$root" && $cwd != "$root"/* ]]; then
    refuse "COMMAND would start in $cwd, outside $root, whose own ancestors are not covered"
fi
for tool in bash unshare mount mktemp id; do
    command -v "$tool" >/dev/null || refuse "$tool is not on PATH"
done
bash_bin=$(command -v bash)
unshare_bin=$(command -v unshare)
mount_bin=$(command -v mount)
uid=$(id -u)
gid=$(id -g)
# The traps are in place before the scratch directory exists. A HUP, INT,
# QUIT, PIPE or TERM exits 128+N; the EXIT trap then removes the directory with
# errexit off and exits with the status the script was leaving with (125,
# COMMAND's own, or 128+N), which a failed cleanup cannot change.
scratch=
rc=
for sig in 1 2 3 13 15; do
    # shellcheck disable=SC2064 # $sig is expanded now, once per signal
    trap "exit $((sig + 128))" "$sig"
done
trap 'rc=$?; set +e; [[ -z $scratch ]] || rm -rf -- "$scratch"; exit "$rc"' EXIT
scratch=$(mktemp -d "${TMPDIR:-/tmp}/cargo-ancestry.XXXXXX") || refuse "mktemp failed"
: >"$scratch/empty"

# enter MARKER COMMAND...: the namespaces, the masks and the map-back, then
# COMMAND, which starts only after MARKER exists (the last step before it).
enter() {
    local marker=$1
    shift
    # shellcheck disable=SC2016 # expanded by the namespaced shells
    PATH=$payload_path "$unshare_bin" --user --map-root-user --mount -- "$bash_bin" -c '
        set -e
        mount=$1 empty=$2 unshare=$3 bash=$4 uid=$5 gid=$6 count=$7
        shift 7
        while ((count > 0)); do
            "$mount" --bind -- "$empty" "$1"
            shift
            count=$((count - 1))
        done
        exec "$unshare" --user --map-user="$uid" --map-group="$gid" -- \
            "$bash" -c '\'': >"$1"; shift; exec "$@"'\'' enter "$@"
    ' isolate "$mount_bin" "$scratch/empty" "$unshare_bin" "$bash_bin" "$uid" "$gid" \
        "${#files[@]}" ${files[@]+"${files[@]}"} "$marker" "$@"
}

probe_err=$(enter "$scratch/probed" "$bash_bin" -c : 2>&1) || true
probe_err=${probe_err%.}
[[ -e $scratch/probed ]] || refuse "${probe_err:-the namespaces or a mount failed}"

status=0
enter "$scratch/entered" "$@" || status=$?
[[ -e $scratch/entered ]] || refuse "entering the namespaces failed after the probe passed (status $status)"
exit "$status"
