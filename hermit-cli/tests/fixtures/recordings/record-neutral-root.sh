#!/usr/bin/env bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# Record a guest from a NEUTRAL CONTAINER ROOT, the recipe of the checked-in recordings made since RECORD_VERSION 0x1ba
# (see README.md in this directory).
#
# Recording on a host keeps the host's mount table in the recording, so a recording made there names the host's devices,
# subvolumes, scratch directory and temporary backing directories. This script runs `hermit record start` in a throwaway
# user, mount and pid namespace whose root is a fresh ramfs holding only the hermit binary, the libraries it links,
# `umount` and the guest, so the table the recording keeps is that root's: a ramfs, procfs and sysfs, and hermit's own
# temporary files under the neutral directory /tmp/v2record. Each binary's interpreter and libraries go in at the
# paths the binary itself names, so a Buck binary, which names its toolchain's loader rather than the system one,
# runs here as a cargo binary with the system loader does. (ramfs, not tmpfs: a tmpfs mounted in a user namespace prints
# the numeric uid and gid of its owner in its options, which the recording would keep.)
#
#   HERMIT=/path/to/hermit PROBE=/path/to/cpuid-v2-probe OUT=/path/to/an/empty/directory \
#     ./record-neutral-root.sh record start --cpu-profile=x86-64-v2 --base-env=minimal \
#       --workdir=/tmp/v2record/work --data-dir /tmp/v2record/store -- /tmp/v2record/work/cpuid-v2-probe
#
# The guest's stdout is the script's stdout: send it through a pipe (`| cat > FILE`), because the kind of stream the
# guest writes to is part of the recording; a pipeline's status is the last program's, so run it with `set -o pipefail`.
# When hermit has exited, its recording store is copied to $OUT/store (through the namespace's init process,
# /proc/PID/root); the status of that copy is written to $OUT/copy-status and hermit's exit status to $OUT/status. The
# script exits with hermit's status when the copy is whole, with 70 when the copy failed or holds no recording, and with
# 71 when the namespace ended before it had a recording to copy, so that a failed copy cannot be taken for the guest's
# own exit. 72 means a binary didn't resolve inside the root the libraries it resolved on the host, and it only
# means that when nothing was recorded; once a recording exists the status is hermit's again. NEWROOT, an existing directory that is empty or may be covered (default /mnt), is where the ramfs is mounted,
# in the namespace only. Any command other than `record` runs hermit itself, so that the script can stand in for the
# binary under a wrapper that probes it first.
set -u
HERMIT=${HERMIT:?HERMIT must name the hermit binary}
PROBE=${PROBE:?PROBE must name the static guest program}
OUT=${OUT:?OUT must name an empty directory}
NEWROOT=${NEWROOT:-/mnt}
devdir=dev

if [ -z "${NEUTRAL_ROOT_INSIDE:-}" ]; then
  case "${1:-}" in
    record) ;;
    *) exec "$HERMIT" "$@" ;;
  esac
  [ -d "$OUT" ] || { echo "record-neutral-root: OUT is not a directory: $OUT" >&2; exit 2; }
  mkfifo "$OUT/release.fifo" || exit 2
  NEUTRAL_ROOT_INSIDE=1 unshare --user --map-root-user --mount --pid --fork --kill-child -- bash "$0" "$@" &
  unshare_pid=$!
  while [ ! -e "$OUT/done" ]; do
    kill -0 "$unshare_pid" 2> "$OUT/kill.err" || break
    sleep 0.5
  done
  copy_status=71
  if [ -e "$OUT/done" ]; then
    inner=$(pgrep -P "$unshare_pid" | head -n 1)
    mkdir -p "$OUT/store"
    cp -a "/proc/$inner/root/tmp/v2record/store/." "$OUT/store/"
    copy_status=$?
    echo "record-neutral-root: copied the store out of the root of pid $inner, rc=$copy_status" >&2
    # The namespace waits for this, whatever the copy came to.
    printf 'go\n' > "$OUT/release.fifo"
  fi
  wait "$unshare_pid"
  producer_status=$?
  echo "$copy_status" > "$OUT/copy-status"
  # 72 is the resolution refusal only when nothing was recorded; once a recording exists the status is hermit's,
  # and a guest may exit 72 itself.
  if [ "$copy_status" = 71 ] && [ "$producer_status" = 72 ]; then
    exit 72
  fi
  if [ "$copy_status" = 71 ]; then
    echo "record-neutral-root: the namespace ended before it had a recording to copy" >&2
    exit 71
  fi
  if [ "$copy_status" != 0 ] || [ -z "$(find "$OUT/store" -name metadata.json -print -quit)" ]; then
    echo "record-neutral-root: the copy of the store failed or holds no recording" >&2
    exit 70
  fi
  exit "$producer_status"
fi

set -e
set -o pipefail
# The operator's loader variables aren't part of the recipe: they'd redirect the resolution below and carry host
# paths into the root hermit and the guest see.
unset LD_LIBRARY_PATH LD_PRELOAD LD_AUDIT LD_DEBUG LD_BIND_NOW LD_DYNAMIC_WEAK LD_ORIGIN_PATH LD_POINTER_GUARD LD_PROFILE LD_SHOW_AUXV LD_USE_LOAD_BIAS
echo "record-neutral-root: building the root on a ramfs at $NEWROOT" >&2
NEWROOT=$(cd "$NEWROOT" && pwd -P)
mount -t ramfs -o mode=0755 ramfs "$NEWROOT"
cd "$NEWROOT"
mkdir oldroot proc sys "$devdir" tmp run etc
# The binaries, each with its interpreter and the libraries that interpreter resolves, at the paths the binary
# names. Flattening them into lib64 assumed the system loader: a Buck binary asks for its toolchain's own ld.so,
# in a platform-compat directory under /usr/local, which the root didn't hold, and its OpenSSL libraries resolve
# only through that loader's own directory, so ldd on the host didn't find them either. A static binary names no
# interpreter and goes in alone.
# One loader list as "name path" lines, sorted: what a binary resolved, without the addresses.
resolution() {
  "$1" --list "$2" | awk '/=>/ { print $1, $3; next } /^[[:space:]]*\// { print $1, $1 }' | sort
}
copy_with_libraries() {
  cp "$1" "$2"
  interpreter=$(LC_ALL=C readelf -l "$1" | sed -n 's/.*Requesting program interpreter: \(.*\)]/\1/p')
  [ -n "$interpreter" ] || return 0
  resolution "$interpreter" "$1" > "$2.resolution"
  awk '{ print $2 }' "$2.resolution" | while read -r library; do
    mkdir -p ".$(dirname "$library")"
    cp -L "$library" ".$library"
  done
  mkdir -p ".$(dirname "$interpreter")"
  cp -L "$interpreter" ".$interpreter"
  printf '%s\n' "$interpreter" > "$2.interpreter"
}
# The invariant isn't that the libraries sit in the root at their host paths. It's that each binary resolves the
# same libraries inside the root that it resolved on the host, and the move breaks that in ways copying can't see:
# the binary moves, so a $ORIGIN RUNPATH points elsewhere; the root's cache is empty; a relative entry changes
# meaning with the working directory hermit runs from. A substituted libc records successfully and says nothing.
# So resolve each binary again from inside the root, from that working directory, and refuse by name on any
# difference. That covers the next mechanism too, which a list of known RUNPATH shapes wouldn't.
check_resolution() {
  [ -e "$1.interpreter" ] || return 0
  interpreter=$(cat "$1.interpreter")
  # unshare rather than chroot, which resets the directory to /: hermit records from the work directory and
  # umount-binary runs from /, and a relative RUNPATH entry only differs between the two.
  if ! unshare --root="$NEWROOT" --wd="$2" "$interpreter" --list "/$1" \
      | awk '/=>/ { print $1, $3; next } /^[[:space:]]*\// { print $1, $1 }' | sort > "$1.in-root"; then
    echo "record-neutral-root: /$1 doesn't resolve inside the root" >&2
    exit 72
  fi
  if ! cmp -s "$1.resolution" "$1.in-root"; then
    echo "record-neutral-root: /$1 resolves differently inside the root than on the host:" >&2
    diff "$1.resolution" "$1.in-root" >&2 || true
    exit 72
  fi
  rm "$1.resolution" "$1.in-root" "$1.interpreter"
}
copy_with_libraries "$HERMIT" hermit
copy_with_libraries "$(command -v umount)" umount-binary
mkdir -p tmp/v2record/work tmp/v2record/tmp tmp/v2record/store run/nscd
cp "$PROBE" tmp/v2record/work/cpuid-v2-probe
chmod 755 tmp/v2record/work/cpuid-v2-probe
# The files hermit's container binds its own over. The empty cache goes in before the check below, since it's part
# of what the root's loader sees.
: > etc/group
: > etc/ld.so.cache
check_resolution hermit /tmp/v2record/work
check_resolution umount-binary /
mount -t proc proc proc
mount --rbind /sys sys
mount -t ramfs -o mode=0755 ramfs "$devdir"
mkdir "$devdir/shm"
mount -t ramfs -o mode=1777 ramfs "$devdir/shm"
# The output directory stays reachable through this descriptor once the host's mounts are gone.
exec 9< "$OUT"
pivot_root . oldroot
cd /
/umount-binary -l /oldroot
echo "record-neutral-root: the root is the ramfs; the host's mounts are detached" >&2
status=0
( exec 9<&-; cd /tmp/v2record/work; export TMPDIR=/tmp/v2record/tmp HOME=/tmp/v2record; exec /hermit "$@" ) || status=$?
echo "record-neutral-root: hermit exited $status" >&2
echo "$status" > /proc/self/fd/9/status
: > /proc/self/fd/9/done
read -r _ < /proc/self/fd/9/release.fifo || true
exit "$status"
