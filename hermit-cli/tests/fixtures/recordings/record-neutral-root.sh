#!/usr/bin/env bash
# Record a guest from a NEUTRAL CONTAINER ROOT, the recipe of the checked-in recordings made since RECORD_VERSION 0x1ba
# (see README.md in this directory).
#
# Recording on a host keeps the host's mount table in the recording, so a recording made there names the host's devices,
# subvolumes, scratch directory and temporary backing directories. This script runs `hermit record start` in a throwaway
# user, mount and pid namespace whose root is a fresh ramfs holding only the hermit binary, the libraries it links,
# `umount` and the guest, so the table the recording keeps is that root's: a ramfs, procfs and sysfs, and hermit's own
# temporary files under the neutral directory /tmp/v2record. (ramfs, not tmpfs: a tmpfs mounted in a user namespace prints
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
# own exit. NEWROOT, an existing directory that is empty or may be covered (default /mnt), is where the ramfs is mounted,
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
echo "record-neutral-root: building the root on a ramfs at $NEWROOT" >&2
mount -t ramfs -o mode=0755 ramfs "$NEWROOT"
cd "$NEWROOT"
mkdir oldroot proc sys "$devdir" tmp run etc lib64
# The binaries, each with the libraries it links (the loader included).
copy_with_libraries() {
  cp "$1" "$2"
  ldd "$1" | awk '/=> \// { print $3 } /^[[:space:]]*\/lib64\/ld-linux/ { print $1 }' | while read -r library; do
    cp -L "$library" "lib64/$(basename "$library")"
  done
}
copy_with_libraries "$HERMIT" hermit
copy_with_libraries "$(command -v umount)" umount-binary
mkdir -p tmp/v2record/work tmp/v2record/tmp tmp/v2record/store run/nscd
cp "$PROBE" tmp/v2record/work/cpuid-v2-probe
chmod 755 tmp/v2record/work/cpuid-v2-probe
# The files hermit's container binds its own over.
: > etc/group
: > etc/ld.so.cache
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
