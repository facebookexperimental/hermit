#!/bin/sh
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# release-path-remap.sh: keep build-host paths out of Hermit release binaries.
#
# rustc embeds the absolute path of every source file it compiles into panic
# locations. Cargo compiles registry crates from $CARGO_HOME/registry/src (git
# dependencies from $CARGO_HOME/git/checkouts) and, when the toolchain has the
# rust-src component, the standard library from
# <sysroot>/lib/rustlib/src/rust. Without remapping, two release builds of one
# commit differ only because CARGO_HOME or the toolchain sit at different
# paths. Buck builds already remap every source to its package path (the buck2
# prelude's rust/build.bzl), so only the cargo entry points need this. Cargo's
# own fix, profile.trim-paths, is still refused as unstable by cargo 1.97.
#
# Usage:
#   release-path-remap.sh flags          print the two --remap-path-prefix flags
#   release-path-remap.sh run CMD [ARG]  run CMD with the flags appended to
#                                        any RUSTFLAGS already set
#   release-path-remap.sh check BINARY   fail if BINARY embeds a source path
#                                        under this build's CARGO_HOME or
#                                        toolchain, or any rust-src path
#
# The flags map $CARGO_HOME to /cargo and <sysroot>/lib/rustlib/src/rust to
# /rustc/<rustc commit-hash>, the form a toolchain without rust-src already
# embeds. Paths in Hermit's own crates are relative and are not touched.
# CARGO_HOME defaults to $HOME/.cargo and rustc to $RUSTC, as for cargo. A
# rustc that prints no commit-hash (a source build prints "unknown") is
# refused, because the rust-src mapping would have no target.
#
# Cargo takes its rustflags from the first source it finds: once RUSTFLAGS is
# set, it ignores build.rustflags and target.<triple>.rustflags in config files
# and CARGO_BUILD_RUSTFLAGS or CARGO_TARGET_<triple>_RUSTFLAGS. A set
# CARGO_ENCODED_RUSTFLAGS, even an empty one, overrides RUSTFLAGS itself, so
# `run` refuses it.
#
# What this reaches: the outputs of the cargo build it wraps, such as the
# hermit binary. It does not reach the LiteInst runtime that
# stage-detcore-liteinst builds: that factory refuses caller path remapping by
# name (reverie-liteinst-artifact), so the staged runtime keeps its build paths.
set -eu

die() {
    printf 'release-path-remap: %s\n' "$*" >&2
    exit 2
}

usage="usage: release-path-remap.sh flags | run CMD [ARG...] | check BINARY"
[ $# -ge 1 ] || die "$usage"

rustc=${RUSTC:-rustc}
cargo_home=${CARGO_HOME:-}
if [ -z "$cargo_home" ]; then
    [ -n "${HOME:-}" ] || die "neither CARGO_HOME nor HOME is set"
    cargo_home=$HOME/.cargo
fi
case $cargo_home in
    /*) ;;
    *) cargo_home=$PWD/$cargo_home ;;
esac
cargo_home=${cargo_home%/}
sysroot=$("$rustc" --print sysroot) || die "$rustc --print sysroot failed"
version=$("$rustc" -vV) || die "$rustc -vV failed"
commit=$(printf '%s\n' "$version" | sed -n 's/^commit-hash: //p')
case $commit in
    '' | unknown | *[!0-9a-f]*) die "$rustc -vV printed no commit-hash: ${commit:-none}" ;;
esac
rust_src=$sysroot/lib/rustlib/src/rust
flags="--remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$rust_src=/rustc/$commit"

# RUSTFLAGS is split on whitespace, so a flag cannot carry a path that has any.
refuse_whitespace_paths() {
    for path in "$cargo_home" "$rust_src"; do
        case $path in
            *[[:space:]]*) die "RUSTFLAGS cannot carry a path with whitespace: $path" ;;
        esac
    done
}

case $1 in
    flags)
        [ $# -eq 1 ] || die "$usage"
        refuse_whitespace_paths
        printf '%s\n' "$flags"
        ;;
    run)
        shift
        [ $# -ge 1 ] || die "$usage"
        refuse_whitespace_paths
        # Cargo ignores RUSTFLAGS whenever CARGO_ENCODED_RUSTFLAGS is set, even
        # to the empty string, so appending would silently do nothing.
        [ -z "${CARGO_ENCODED_RUSTFLAGS+set}" ] \
            || die "CARGO_ENCODED_RUSTFLAGS is set, so cargo would ignore the appended RUSTFLAGS"
        RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }$flags"
        export RUSTFLAGS
        exec "$@"
        ;;
    check)
        [ $# -eq 2 ] || die "$usage"
        [ -f "$2" ] || die "no such file: $2"
        [ -r "$2" ] || die "cannot read: $2"
        [ -s "$2" ] || die "empty file: $2"
        found=0
        for needle in "$cargo_home/registry/src/" "$cargo_home/git/checkouts/" \
            "$rust_src/" "/lib/rustlib/src/rust/library/"; do
            # grep's own status decides: 0 is a leak, 1 is clean, and anything
            # else (an unreadable file, a missing grep) is not an answer.
            if matches=$(grep -a -o -F -e "$needle" "$2"); then
                count=$(printf '%s\n' "$matches" | wc -l)
                printf 'release-path-remap: %s embeds %s source path(s) under %s\n' \
                    "$2" "$count" "$needle" >&2
                found=1
            else
                status=$?
                [ "$status" -eq 1 ] || die "grep exited $status reading $2"
            fi
        done
        [ "$found" -eq 0 ] || exit 1
        printf 'release-path-remap: %s embeds no source path under %s or %s\n' \
            "$2" "$cargo_home" "$rust_src"
        ;;
    *) die "$usage" ;;
esac
