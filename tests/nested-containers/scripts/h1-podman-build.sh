#!/bin/bash
# s1-podman-build.sh WORKDIR
#
# Offline, rootful-in-a-user-namespace `podman build` of a one-step Containerfile
# (vfs storage, --network host, seccomp=unconfined, cgroupfs, file events, oci isolation by default;
# see NC_ISOLATION below for why not chroot).
# Intended to run as uid 0 inside the Hermit-like fixture:
#   unshare --user --map-root-user --mount --pid --fork --ipc --uts --net --mount-proc -- \
#     tests/nested-containers/scripts/h1-podman-build.sh WORKDIR
# WORKDIR must not exist or be empty.  Everything podman reads or writes lives under WORKDIR,
# except read-only host inputs (/usr binaries, /usr/share/containers/seccomp.json,
# /etc/containers/policy.json, /etc/passwd-style NSS files) and inputs/base.oci.tar.
#
# Prints: base image ID, built image ID, built manifest digest, save-archive sha256.
# Exits nonzero on any failure.
set -euo pipefail

# 1. Scrub the environment: the calling session may export CONTAINERS_CONF_OVERRIDE,
#    CONTAINERS_STORAGE_CONF, XDG_RUNTIME_DIR, DBUS_SESSION_BUS_ADDRESS, ... which podman obeys.
if [ "${NC_CLEAN_ENV:-}" != 1 ]; then
  exec /usr/bin/env -i NC_CLEAN_ENV=1 NC_RUN_PROVIDED="${NC_RUN_PROVIDED:-1}" NC_EXPORT_DIR="${NC_EXPORT_DIR:-}" NC_LOCK_TYPE="${NC_LOCK_TYPE:-file}" \
    NC_ISOLATION="${NC_ISOLATION:-chroot}" NC_LOG_LEVEL="${NC_LOG_LEVEL:-warn}" \
    PATH=/usr/sbin:/usr/bin:/sbin:/bin LANG=C LC_ALL=C TZ=UTC TERM=dumb \
    /bin/bash "$0" "$@"
fi

TOP=$(cd "$(dirname "$0")/.." && pwd)
BASE_ARCHIVE=$TOP/inputs/base.oci.tar
BASE_ARCHIVE_SHA=3caa7abbef0fa30565931031a527418240719601901f39f6944b183f8cad9d38
BASE_ID=38c9eff63920c21fd37ccbae16d529f9c2f37ea8581fc6071236f03828c47c1e
BASE_REF=localhost/nested-base:pinned
BUILT_REF=localhost/nested-built:s1

die() { echo "s1: FAIL: $*" >&2; exit 1; }
step() { echo "s1: == $(date +%T.%N) $*"; }

[ $# -eq 1 ] || die "usage: $0 WORKDIR"
[ "$(id -u)" = 0 ] || die "must run as uid 0 (inside the user-namespace fixture); got uid $(id -u)"
mkdir -p "$1"
W=$(cd "$1" && pwd)
[ -z "$(ls -A "$W")" ] || die "WORKDIR $W is not empty"
mkdir -p "$W/tmp"; export TMPDIR=$W/tmp   # before any heredoc: nothing may land in the host /tmp
echo "$BASE_ARCHIVE_SHA  $BASE_ARCHIVE" | sha256sum -c --quiet - || die "base archive sha256 mismatch"

# 2. Private directories.
mkdir -p "$W"/{root,runroot,libpod-tmp,run,conf/hooks.d,netconf,events,home,xdg/config,xdg/data,xdg/cache,xdg/runtime,ctx,out}
chmod 0700 "$W/xdg/runtime"

# 3. Private /run.  Rootful podman creates /run/lock/netavark.lock and /run/lock/podman-cni.lock
#    at libpod runtime init, even with --network none/host; both paths are hard-coded for root
#    (no containers.conf knob; network_config_dir only moves the config dir).  The fixture has its
#    own mount namespace, so bind a private directory over /run.  This also hides the host's
#    /run/systemd, /run/dbus, /run/user/* and /run/nscd from podman.
if [ "$NC_RUN_PROVIDED" = 1 ]; then
  # Under Hermit, `hermit run --mount type=tmpfs,target=/run` gives the guest a private, fresh /run.
  [ -z "$(ls -A /run 2>/dev/null | grep -v "^lock$")" ] || echo "h: note: /run not empty: $(ls /run | tr "\n" " ")"
else
  mount --bind "$W/run" /run || die "cannot bind-mount private /run (need a private mount namespace)"
fi
mkdir -p /run/lock
# libpod's SHM lock (lock_type=shm) lives in /dev/shm/libpod_lock, which is host-shared;
# default here is lock_type=file.  With NC_LOCK_TYPE=shm we mount a private /dev/shm first.
if [ "$NC_LOCK_TYPE" = shm ]; then
  mount -t tmpfs -o mode=1777,nosuid,nodev tmpfs /dev/shm || die "cannot mount private /dev/shm"
fi

# 4. Loopback (the fixture's network namespace is isolated; bring lo up if it is down).
if ! ip -o link show lo | grep -q 'state UP\|LOWER_UP'; then ip link set lo up || true; fi

# 5. Private configuration files.
: > "$W/conf/mounts.conf"     # empty; passed as --default-mounts-file (containers.conf has no key for it:
                              # toml:"-") to disable the RHEL /usr/share/rhel/secrets -> /run/secrets mount
cat > "$W/conf/containers.conf" <<EOF
[containers]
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
driver = "vfs"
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
# Build isolation.  Requested form is chroot, but buildah v1.43.2 chroot isolation always calls
# setgroups([gid]) (run_common.go configureUIDGID adds the primary GID to AdditionalGids, and
# chroot/run_common.go calls setgroups whenever that list is non-empty) -> EPERM in a user
# namespace whose /proc/self/setgroups is "deny" (the fixture and Hermit's guest), and a child
# user namespace cannot re-enable it.  Default is therefore oci (crun skips setgroups when
# setgroups is denied).  NC_ISOLATION=chroot reproduces the chroot failure.
export BUILDAH_ISOLATION=$NC_ISOLATION

P=(podman --root "$W/root" --runroot "$W/runroot" --storage-driver vfs
   --cgroup-manager cgroupfs --events-backend file --tmpdir "$W/libpod-tmp"
   --network-config-dir "$W/netconf" --default-mounts-file "$W/conf/mounts.conf" --runtime crun --log-level "${NC_LOG_LEVEL:-warn}")

# 6. Import the pinned base image.
step "load base image"
"${P[@]}" load --signature-policy "$W/conf/policy.json" -i "$BASE_ARCHIVE" || die "podman load"
"${P[@]}" tag "$BASE_ID" "$BASE_REF" || die "podman tag"
got=$("${P[@]}" image inspect --format '{{.Id}}' "$BASE_REF") || die "inspect base"
[ "$got" = "$BASE_ID" ] || die "base image ID $got != pinned $BASE_ID"
echo "s1: base image id $got"

# 7. One-step build.
cat > "$W/ctx/Containerfile" <<EOF
FROM $BASE_REF
RUN echo hermit-nested-build > /built.txt
EOF
step "podman build"
"${P[@]}" build --signature-policy "$W/conf/policy.json" --pull=never \
  --isolation "$NC_ISOLATION" --network host --security-opt seccomp=unconfined \
  -t "$BUILT_REF" -f "$W/ctx/Containerfile" "$W/ctx" || die "podman build"

# 8. Report identities.
step "inspect"
img_id=$("${P[@]}" image inspect --format '{{.Id}}' "$BUILT_REF") || die "inspect built"
digest=$("${P[@]}" image inspect --format '{{.Digest}}' "$BUILT_REF") || die "inspect digest"
"${P[@]}" images --digests --no-trunc
step "save"
"${P[@]}" save --format oci-archive -o "$W/out/built.oci.tar" "$BUILT_REF" || die "podman save"
save_sha=$(sha256sum "$W/out/built.oci.tar" | cut -d' ' -f1)
echo "s1: RESULT image_id=$img_id"
echo "s1: RESULT manifest_digest=$digest"
echo "s1: RESULT save_oci_archive_sha256=$save_sha"
if [ -n "$NC_EXPORT_DIR" ]; then cp "$W/out/built.oci.tar" "$NC_EXPORT_DIR/built.oci.tar"; fi
echo "s1: PASS"
