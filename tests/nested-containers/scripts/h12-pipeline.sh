#!/bin/bash
# h12-pipeline.sh WORKDIR: the owner's pipeline in ONE guest, at one head. S1 (podman build, vfs,
# chroot isolation) builds the image, exports its oci-archive inside the guest, and then S2
# (podman run through conmon and crun) runs that freshly built image. Prints both RESULT sets.
# S2's knobs come from the environment (accept.sh pipeline: NC_SECCOMP, NC_STORAGE_DRIVER);
# S1 scrubs its own environment, so they do not reach it.
set -u
D=$(dirname "$(readlink -f "$0")")
W=$1
mkdir -p "$W/export"
NC_EXPORT_DIR="$W/export" "$D/h1-podman-build.sh" "$W/s1" || { rc=$?; echo "pipeline: s1 failed rc=$rc"; exit 1; }
exec "$D/h2-podman-run.sh" "$W/s2" "$W/export/built.oci.tar"
