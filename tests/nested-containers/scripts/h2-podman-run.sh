#!/bin/bash
# s2-podman-run.sh WORKDIR [IMAGE_OCI_ARCHIVE]
#
# Offline, rootful-in-a-user-namespace `podman run --rm` through conmon + crun (OCI runtime,
# not chroot), writing a file into a bind-mounted output directory.  Runs the pinned base image,
# or the oci-archive given as the second argument (for example s1's out/built.oci.tar).
# Intended to run as uid 0 inside the Hermit-like fixture:
#   unshare --user --map-root-user --mount --pid --fork --ipc --uts --net --mount-proc -- \
#     tests/nested-containers/scripts/h2-podman-run.sh WORKDIR
# WORKDIR must not exist or be empty.  Podman's container defaults are kept (masked and
# read-only paths, devpts, mqueue, sysfs, cgroup mount, pivot_root, default seccomp profile).
#
# Knobs (environment): NC_STORAGE_DRIVER=overlay|vfs (default overlay = native kernel overlayfs,
# no fuse-overlayfs), NC_SECCOMP=default|unconfined (default = podman's default profile),
# NC_LOCK_TYPE=file|shm (default file), NC_LOG_LEVEL (default warn), NC_DEVPTS=override|default.
# Prints the sha256 of the output file.  Exits nonzero on any failure.
set -euo pipefail

if [ "${NC_CLEAN_ENV:-}" != 1 ]; then
  exec /usr/bin/env -i NC_CLEAN_ENV=1 NC_RUN_PROVIDED="${NC_RUN_PROVIDED:-1}" NC_EXPORT_DIR="${NC_EXPORT_DIR:-}" NC_LOCK_TYPE="${NC_LOCK_TYPE:-file}" \
    NC_STORAGE_DRIVER="${NC_STORAGE_DRIVER:-overlay}" NC_SECCOMP="${NC_SECCOMP:-default}" \
    NC_LOG_LEVEL="${NC_LOG_LEVEL:-warn}" NC_DEVPTS="${NC_DEVPTS:-override}" NC_DEVPTS_OPTS="${NC_DEVPTS_OPTS:-mode=0620,ptmxmode=0666}" \
    PATH=/usr/sbin:/usr/bin:/sbin:/bin LANG=C LC_ALL=C TZ=UTC TERM=dumb \
    /bin/bash "$0" "$@"
fi

# The whole run in one new cgroup namespace (see the cgroup2 mount below): every process then reads
# the same root for that mount in mountinfo, which Linux renders relative to the reader's cgroup
# namespace, and crun's own cgroup namespaces start at the same cgroup.
if [ "$(stat -f -c %T /sys/fs/cgroup 2>/dev/null)" != cgroup2fs ] && [ "${NC_CGROUPNS:-}" != 1 ]; then
  NC_CGROUPNS=1 exec unshare --cgroup /bin/bash "$0" "$@"
fi

TOP=$(cd "$(dirname "$0")/.." && pwd)
BASE_ARCHIVE=$TOP/inputs/base.oci.tar
BASE_ARCHIVE_SHA=3caa7abbef0fa30565931031a527418240719601901f39f6944b183f8cad9d38
BASE_ID=38c9eff63920c21fd37ccbae16d529f9c2f37ea8581fc6071236f03828c47c1e
RUN_REF=localhost/nested-run:s2

die() { echo "s2: FAIL: $*" >&2; exit 1; }
step() { echo "s2: == $(date +%T.%N) $*"; }

[ $# -ge 1 ] && [ $# -le 2 ] || die "usage: $0 WORKDIR [IMAGE_OCI_ARCHIVE]"
[ "$(id -u)" = 0 ] || die "must run as uid 0 (inside the user-namespace fixture); got uid $(id -u)"
IMG_ARCHIVE=${2:-}
[ -z "$IMG_ARCHIVE" ] || IMG_ARCHIVE=$(cd "$(dirname "$IMG_ARCHIVE")" && pwd)/$(basename "$IMG_ARCHIVE")
mkdir -p "$1"
W=$(cd "$1" && pwd)
[ -z "$(ls -A "$W")" ] || die "WORKDIR $W is not empty"
mkdir -p "$W/tmp"; export TMPDIR=$W/tmp   # before any heredoc: nothing may land in the host /tmp
echo "$BASE_ARCHIVE_SHA  $BASE_ARCHIVE" | sha256sum -c --quiet - || die "base archive sha256 mismatch"

mkdir -p "$W"/{root,runroot,libpod-tmp,run,conf/hooks.d,netconf,events,home,xdg/config,xdg/data,xdg/cache,xdg/runtime,out}
chmod 0700 "$W/xdg/runtime"

# Private /run: rootful podman creates /run/lock/netavark.lock and /run/lock/podman-cni.lock at
# runtime init (hard-coded, no containers.conf knob); hide the host /run entirely.
if [ "$NC_RUN_PROVIDED" = 1 ]; then
  # Under Hermit, `hermit run --mount type=tmpfs,target=/run` gives the guest a private, fresh /run.
  [ -z "$(ls -A /run 2>/dev/null | grep -v "^lock$")" ] || echo "h: note: /run not empty: $(ls /run | tr "\n" " ")"
else
  mount --bind "$W/run" /run || die "cannot bind-mount private /run (need a private mount namespace)"
fi
mkdir -p /run/lock
# crun picks its cgroup mode from statfs("/sys/fs/cgroup") and fails on anything but cgroup2 or a
# cgroup-v1 tmpfs, even with --cgroups=disabled ("invalid file system type on /sys/fs/cgroup").
# Hermit's container mounts a fresh sysfs with nothing at /sys/fs/cgroup (the native fixture kept the
# host's /sys); mount a cgroup2 there from a new cgroup namespace, which our user namespace owns, so
# the kernel allows the mount (d2, 2026-12-08).
if [ "$(stat -f -c %T /sys/fs/cgroup 2>/dev/null)" != cgroup2fs ]; then
  mount -t cgroup2 cgroup2 /sys/fs/cgroup || die "cannot mount cgroup2 on /sys/fs/cgroup"
fi
if [ "$NC_LOCK_TYPE" = shm ]; then
  mount -t tmpfs -o mode=1777,nosuid,nodev tmpfs /dev/shm || die "cannot mount private /dev/shm"
fi
if ! ip -o link show lo | grep -q 'LOWER_UP'; then ip link set lo up || true; fi

: > "$W/conf/mounts.conf"     # empty; passed as --default-mounts-file (containers.conf has no key for it:
                              # toml:"-") to disable the RHEL /usr/share/rhel/secrets -> /run/secrets mount
cat > "$W/conf/containers.conf" <<EOF
[containers]
cgroups = "disabled"
[engine]
runtime = "crun"
conmon_path = ["/usr/bin/conmon"]
helper_binaries_dir = ["/usr/libexec/podman"]
hooks_dir = ["$W/conf/hooks.d"]
cgroup_manager = "cgroupfs"
events_logger = "file"
events_logfile_path = "$W/events/events.log"
tmp_dir = "$W/libpod-tmp"
static_dir = "$W/root/libpod"
volume_path = "$W/root/volumes"
image_copy_tmp_dir = "$W/tmp"
lock_type = "$NC_LOCK_TYPE"
[network]
network_config_dir = "$W/netconf"
EOF
cat > "$W/conf/storage.conf" <<EOF
[storage]
driver = "$NC_STORAGE_DRIVER"
runroot = "$W/runroot"
graphroot = "$W/root"
[storage.options]
additionalimagestores = []
EOF
cat > "$W/conf/registries.conf" <<EOF
unqualified-search-registries = []
short-name-mode = "enforcing"
EOF
cat > "$W/conf/policy.json" <<EOF
{"default":[{"type":"insecureAcceptAnything"}]}
EOF

export HOME=$W/home
export XDG_CONFIG_HOME=$W/xdg/config XDG_DATA_HOME=$W/xdg/data XDG_CACHE_HOME=$W/xdg/cache XDG_RUNTIME_DIR=$W/xdg/runtime
export CONTAINERS_CONF=$W/conf/containers.conf
export CONTAINERS_STORAGE_CONF=$W/conf/storage.conf
export CONTAINERS_REGISTRIES_CONF=$W/conf/registries.conf
export PODMAN_IGNORE_CGROUPSV1_WARNING=1

P=(podman --root "$W/root" --runroot "$W/runroot" --storage-driver "$NC_STORAGE_DRIVER"
   --cgroup-manager cgroupfs --events-backend file --tmpdir "$W/libpod-tmp"
   --network-config-dir "$W/netconf" --default-mounts-file "$W/conf/mounts.conf" --runtime crun --log-level "$NC_LOG_LEVEL")

step "load image"
"${P[@]}" load --signature-policy "$W/conf/policy.json" -i "$BASE_ARCHIVE" || die "podman load base"
if [ -n "$IMG_ARCHIVE" ]; then
  loaded=$("${P[@]}" load --signature-policy "$W/conf/policy.json" -q -i "$IMG_ARCHIVE") || die "podman load $IMG_ARCHIVE"
  ref=${loaded#Loaded image: }
  "${P[@]}" tag "$ref" "$RUN_REF" || die "podman tag $ref"
else
  "${P[@]}" tag "$BASE_ID" "$RUN_REF" || die "podman tag base"
fi
# (No `podman info` here: it runs `rpm -q -f` on every helper binary, i.e. reads the host RPM DB.)
[ -d "$W/root/$NC_STORAGE_DRIVER-layers" ] || die "storage driver $NC_STORAGE_DRIVER not in use"
echo "s2: storage driver: $NC_STORAGE_DRIVER"

SECCOMP_OPT=()
[ "$NC_SECCOMP" = default ] || SECCOMP_OPT=(--security-opt "seccomp=$NC_SECCOMP")

# Rootful podman's default /dev/pts mount carries gid=5 (it drops that only when rootless or when
# the container has GID mappings lacking 5).  The fixture's user namespace maps only gid 0, so
# mount(devpts, "...,gid=5") fails with EINVAL in crun.  Replace the default devpts mount with an
# otherwise equivalent one without gid=5 (NC_DEVPTS=default keeps podman's own and fails).
DEVPTS_OPT=()
[ "${NC_DEVPTS:-override}" = default ] || DEVPTS_OPT=(--mount "type=devpts,destination=/dev/pts,${NC_DEVPTS_OPTS:-mode=0620,ptmxmode=0666}")

step "podman run --rm (crun, seccomp=$NC_SECCOMP)"
"${P[@]}" run --rm --pull=never --network host --cgroups=disabled "${SECCOMP_OPT[@]}" \
  "${DEVPTS_OPT[@]}" -v "$W/out:/out" "$RUN_REF" \
  /bin/sh -c 'set -e; { echo hermit-nested-run; id; cat /built.txt 2>/dev/null || echo no-built-txt; ls /; } > /out/result.txt' \
  || die "podman run"

# conmon runs `podman container cleanup` as its exit command; let it finish before we exit
# (exiting PID 1 of the fixture would kill it mid-cleanup).
for _ in $(seq 1 100); do
  pgrep -x conmon >/dev/null || pgrep -f 'container cleanup' >/dev/null || break
  sleep 0.1
done
left=$("${P[@]}" ps -a --format '{{.ID}}' | wc -l)
[ "$left" = 0 ] || die "$left container(s) left after --rm"

step "done waiting for cleanup"
[ -s "$W/out/result.txt" ] || die "no output file"
echo "s2: --- out/result.txt"; cat "$W/out/result.txt"; echo "s2: ---"
echo "s2: RESULT output_sha256=$(sha256sum "$W/out/result.txt" | cut -d' ' -f1)"
echo "s2: PASS"
