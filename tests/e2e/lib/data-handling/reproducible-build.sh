#!/usr/bin/env bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
readonly SCRIPT_DIR REPO_ROOT

function write_crate {
    local directory=$1
    mkdir -p "$directory/src"
    cat >"$directory/Cargo.toml" <<'EOF'
[package]
name = "hermit-build-timestamp-fixture"
version = "0.1.0"
edition = "2018"

[dependencies]
build_timestamp = "=0.1.0"

[workspace]
EOF
    cat >"$directory/src/main.rs" <<'EOF'
use build_timestamp::build_time;

build_time!("%Y-%m-%dT%H:%M:%S");

fn main() {
    println!("{BUILD_TIME}");
}
EOF
}

if [[ ${1:-} == --guest ]]; then
    proc_macro=${2:?build_timestamp proc-macro path is required}
    mkdir -p "$REPO_ROOT/ignored/e2e-data-handling"
    work=$(mktemp -d "$REPO_ROOT/ignored/e2e-data-handling/build-crate.XXXXXX")
    trap 'rm -rf -- "$work"' EXIT
    write_crate "$work"

    # The cached proc-macro executes inside this rustc process. Consequently,
    # build_timestamp's clock read and the final compiler/linker run are all
    # controlled by Hermit, without involving Cargo's process supervisor.
    export RUSTC_BOOTSTRAP=1
    rustc -Zthreads=1 -Ccodegen-units=1 -Cdebuginfo=0 \
        --edition=2018 "$work/src/main.rs" \
        --extern "build_timestamp=$proc_macro" \
        -L "dependency=$(dirname -- "$proc_macro")" \
        -o "$work/hermit-build-timestamp-fixture"

    "$work/hermit-build-timestamp-fixture"
    sha256sum "$work/hermit-build-timestamp-fixture" |
        awk '{ print "binary=" $1 }'
    exit 0
fi

# shellcheck source=tests/e2e/lib/data-handling/common.bash
source "$(dirname -- "$0")/common.bash"
require_tools cargo rustc cc sha256sum awk dirname python3

# Compile the dependency graph outside Hermit as a normal warm Cargo cache.
# Guest rustc then invokes the published build_timestamp proc-macro while
# compiling the final application; that invocation is the nondeterministic
# operation this test places under strict verification.
mkdir -p "$REPO_ROOT/ignored/e2e-data-handling"
fixture_dir=$(mktemp -d "${TMPDIR:-/tmp}/hermit-build-fetch.XXXXXX")
dependency_dir=$(mktemp -d \
    "$REPO_ROOT/ignored/e2e-data-handling/build-deps.XXXXXX")
trap 'rm -rf -- "$fixture_dir" "$dependency_dir"' EXIT
write_crate "$fixture_dir"
# The proc macro's path comes from Cargo's own artifact report. Globbing
# debug/deps/ stopped working with Cargo 1.100, which has no deps/ directory
# and puts each unit in build/<package>/<hash>/out, and a glob would also
# happily return a library an earlier build left behind.
messages=$(CARGO_TARGET_DIR=$dependency_dir \
    cargo build --quiet --message-format=json-render-diagnostics \
    --manifest-path "$fixture_dir/Cargo.toml")
# shellcheck disable=SC2016  # Python source, not shell expansions.
report='
import json, sys
found = set()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except ValueError:
        continue
    target = message.get("target") or {}
    if message.get("reason") == "compiler-artifact" and target.get("name") == "build_timestamp" and "proc-macro" in (target.get("kind") or []):
        found.update(name for name in message.get("filenames") or [] if name.endswith(".so"))
print("\n".join(sorted(found)))
'
reported=$(python3 -I -c "$report" <<<"$messages") || {
    echo "cannot read Cargo's artifact report" >&2
    exit 1
}
mapfile -t proc_macros < <(printf '%s' "$reported" | sed '/^$/d')
if ((${#proc_macros[@]} != 1)); then
    echo "expected one build_timestamp proc macro, Cargo reported ${#proc_macros[@]}" >&2
    exit 1
fi

export NATIVE_ATTEMPTS=3
export NATIVE_RETRY_DELAY=1.1
assert_nondeterminism_removed crates-io-build-timestamp-0.1.0 \
    "$(readlink -f "$0")" --guest "${proc_macros[0]}"
