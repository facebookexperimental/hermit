#!/bin/bash
# probe-ns.sh -- one guest program exercising the namespace and mount operations
# container tools use, printing one deterministic line per step:
#   STEP <name> rc=<exit code> <short output>
# A second argument runs only the named step (one Hermit run per step, so a
# named refusal that stops the run does not hide the later steps).
# Run it natively in a rootless fixture (uid 0 in a one-id user namespace) as the
# reference, and under Hermit on each backend; compare the STEP lines.
#   native: unshare --user --map-root-user --mount --pid --fork --ipc --uts --mount-proc -- sh -c 'mount -t tmpfs none /tmp && probe-ns.sh /tmp/probe'
#   hermit: safehermit <bin> [--backend kvm] run --strict --epoch=2026-11-04T21:23:39Z -- probe-ns.sh /tmp/probe
# The argument is a scratch directory (created; must be writable; under Hermit
# use a path below the guest's private /tmp).
set -u
D=${1:-/tmp/probe}
ONLY=${2:-}
mkdir -p "$D" || { echo "STEP setup rc=1 cannot create $D"; exit 1; }
cd "$D" || exit 1

step() { # step NAME CMD...
  local name=$1; shift
  if [ -n "$ONLY" ] && [ "$ONLY" != "$name" ]; then return; fi
  local out rc
  out=$("$@" 2>&1); rc=$?
  out=$(printf '%s' "$out" | tr '\n' '|' | cut -c1-160)
  echo "STEP $name rc=$rc $out"
}

# --- UTS, IPC, PID, cgroup namespaces
step uts-unshare unshare --uts sh -c 'hostname nested && hostname'
step uts-outer hostname
step pid-unshare unshare --pid --fork sh -c 'echo pid=$$'
step ipc-unshare unshare --ipc true
step cgroup-unshare unshare --cgroup sh -c 'cat /proc/self/cgroup'
# --- mount namespace and propagation
step mnt-unshare unshare --mount true
step mnt-rprivate unshare --mount sh -c 'mount --make-rprivate / && echo ok'
step mnt-rslave unshare --mount sh -c 'mount --make-rslave / && echo ok'
# --- bind and rbind, remount read-only
mkdir -p a b c a/sub
echo hello > a/file
step bind unshare --mount sh -c "mount --make-rprivate / && mount --bind $D/a $D/b && cat $D/b/file"
step rbind-self unshare --mount sh -c "mount --make-rslave / && mount --rbind $D/a $D/a && echo ok"
step bind-ro unshare --mount sh -c "mount --make-rprivate / && mount --bind $D/a $D/b && mount -o remount,bind,ro $D/b && (echo x > $D/b/new 2>/dev/null && echo writable || echo readonly)"
# --- filesystem-creating mounts
step tmpfs unshare --mount sh -c "mount --make-rprivate / && mount -t tmpfs -o size=1m,mode=755 none $D/c && echo t > $D/c/t && cat $D/c/t && grep -c ' $D/c ' /proc/self/mountinfo"
step proc-new unshare --mount --pid --fork sh -c "mount --make-rprivate / && mount -t proc proc $D/c && ls $D/c/self/ns >/dev/null && echo procok"
step umount-busy unshare --mount sh -c "mount --make-rprivate / && mount -t tmpfs none $D/c && cd $D/c && umount $D/c"
step umount-detach unshare --mount sh -c "mount --make-rprivate / && mount -t tmpfs none $D/c && umount -l $D/c && echo detached"
# --- root changes
step chroot chroot / /bin/true
step pivot-root unshare --mount sh -c "mount --make-rprivate / && mount --rbind $D/a $D/a && mkdir -p $D/a/old && cd $D/a && pivot_root . old && cd / && read l < /file && echo \$l"
# --- views
step mountinfo-hostpaths unshare --mount sh -c "mount --make-rprivate / && mount -t tmpfs none $D/c && grep -c . /proc/self/mountinfo"
step ns-links sh -c 'readlink /proc/self/ns/mnt /proc/self/ns/uts /proc/self/ns/pid | sed "s/[0-9]\+/N/" | tr "\n" " "'
echo "PROBE-DONE"
