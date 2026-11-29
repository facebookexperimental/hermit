#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

set -Eeou pipefail

echo "Invoking script test: $0 $*"

MUSL_TARBALL="$1"
shift
RUNNER="$*"
# Optional: a make fragment naming a bounded subset of the build
# (musl_subset.make). Unset, the whole of libc builds, as the nightly tier runs it.
MUSL_SUBSET_MAKEFILE="${MUSL_SUBSET_MAKEFILE:-}"

MUSL_VER=1.2.1
MUSL_SOURCE_WORK_DIR=$(mktemp -d)

TIME='/bin/time -o /dev/stdout'

trap cleanup EXIT

function cleanup {
    echo "Cleanup .." && rm -fr "${MUSL_SOURCE_WORK_DIR}"
}

echo "Building Musl $MUSL_VER as $(whoami) on $(hostname)"

cd "$MUSL_SOURCE_WORK_DIR"
echo; echo "Unpacking sources..."
$TIME /bin/tar -xf "$MUSL_TARBALL"
echo "Done unpacking into $MUSL_SOURCE_WORK_DIR"
mkdir build
cd build

echo; echo "Configure step:"
$TIME ../musl-${MUSL_VER}/configure --prefix=""

# Here we explicitly want $RUNNER to split into multiple words.
if [ -n "$MUSL_SUBSET_MAKEFILE" ]; then
    echo; echo "Parallel subset build step, $MUSL_SUBSET_MAKEFILE (stdout to file):"
    echo "Build prefixed with: $RUNNER"
    # shellcheck disable=SC2086
    /bin/time --verbose ${RUNNER} -- make -j -f Makefile -f "$MUSL_SUBSET_MAKEFILE" subset > ./build_output.txt
else
    echo; echo "Parallel build step (stdout to file):"
    echo "Build prefixed with: $RUNNER"
    # shellcheck disable=SC2086
    /bin/time --verbose ${RUNNER} -- make -j > ./build_output.txt
fi

echo
echo "Successfully finished build. Lines of stdout: $(wc -l ./build_output.txt | awk '{ print $1 }' )"
