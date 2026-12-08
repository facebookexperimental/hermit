#!/bin/bash
# s0-make-base.sh: build the pinned, offline base image inputs from host binaries.
#
# Produces (in inputs/):
#   base-rootfs.tar   deterministic rootfs tar (bash + a few coreutils + their libs, all 0:0,
#                     fixed mtime, sorted).  Usable with `podman import`.  It is also the single
#                     uncompressed layer blob of base.oci.tar.
#   base.oci.tar      deterministic OCI image-layout archive (oci-archive) holding that layer.
#                     `podman load -i base.oci.tar` gives image ID == sha256 of its config blob,
#                     independent of time.
#   base.sha256       sha256 of both files plus the expected image ID (config digest).
#
# Run once on the host (no namespaces, no podman needed).  Re-running on the same host
# with the same RPM versions reproduces bit-identical files.
set -euo pipefail
export LC_ALL=C TZ=UTC

TOP=$(cd "$(dirname "$0")/.." && pwd)
OUT=$TOP/inputs
export TMPDIR=$TOP/tmp
mkdir -p "$OUT" "$TMPDIR"
MTIME=946684800   # 2000-01-01T00:00:00Z, fixed
CREATED=2000-01-01T00:00:00Z

STAGE=$(mktemp -d "$TMPDIR/s0-stage.XXXXXX")
trap 'rm -rf "$STAGE"' EXIT
R=$STAGE/rootfs
mkdir -p "$R"/{usr/bin,usr/sbin,usr/lib,usr/lib64,etc,dev,proc,sys,run,tmp,root,var/tmp}
ln -s usr/bin "$R/bin"; ln -s usr/sbin "$R/sbin"; ln -s usr/lib "$R/lib"; ln -s usr/lib64 "$R/lib64"

BINS="bash cat ls echo mkdir id uname env true touch rm sleep"
LIBS="ld-linux-x86-64.so.2 libc.so.6 libtinfo.so.6 libselinux.so.1 libcap.so.2 libpcre2-8.so.0"
for b in $BINS; do install -m 0755 "/usr/bin/$b" "$R/usr/bin/$b"; done
ln -s bash "$R/usr/bin/sh"
for l in $LIBS; do install -m 0755 "$(readlink -f "/usr/lib64/$l")" "$R/usr/lib64/$l"; done
# Every library the binaries need must be in $LIBS (fail loudly otherwise).
for b in $BINS; do
  for need in $(ldd "/usr/bin/$b" | awk '/=>/ {print $1} /ld-linux/ {print $1}' | xargs -n1 basename | grep -v '^linux-vdso'); do
    [ -e "$R/usr/lib64/$need" ] || { echo "s0: missing lib $need for $b" >&2; exit 1; }
  done
done
printf 'root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:Kernel Overflow User:/:/bin/sh\n' > "$R/etc/passwd"
printf 'root:x:0:\nnobody:x:65534:\n' > "$R/etc/group"
chmod 0644 "$R/etc/passwd" "$R/etc/group"
chmod 0755 "$R" "$R"/{usr,usr/bin,usr/sbin,usr/lib,usr/lib64,etc,dev,proc,sys,run,var}
chmod 1777 "$R/tmp" "$R/var/tmp"
chmod 0700 "$R/root"

TARFLAGS=(--sort=name --format=gnu --numeric-owner --owner=0 --group=0 --mtime=@$MTIME --no-acls --no-selinux --no-xattrs)
tar "${TARFLAGS[@]}" -C "$R" -cf "$STAGE/base-rootfs.tar" .

# --- OCI image layout ---
L=$STAGE/oci
mkdir -p "$L/blobs/sha256"
LAYER_SHA=$(sha256sum "$STAGE/base-rootfs.tar" | cut -d' ' -f1)
LAYER_SIZE=$(stat -c %s "$STAGE/base-rootfs.tar")
cp "$STAGE/base-rootfs.tar" "$L/blobs/sha256/$LAYER_SHA"
printf '%s' "{\"architecture\":\"amd64\",\"os\":\"linux\",\"created\":\"$CREATED\",\"config\":{\"Env\":[\"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"],\"Cmd\":[\"/bin/sh\"],\"WorkingDir\":\"/\"},\"rootfs\":{\"type\":\"layers\",\"diff_ids\":[\"sha256:$LAYER_SHA\"]},\"history\":[{\"created\":\"$CREATED\",\"created_by\":\"nested-containers s0-make-base.sh: host bash+coreutils rootfs\"}]}" > "$STAGE/config.json"
CONFIG_SHA=$(sha256sum "$STAGE/config.json" | cut -d' ' -f1)
CONFIG_SIZE=$(stat -c %s "$STAGE/config.json")
mv "$STAGE/config.json" "$L/blobs/sha256/$CONFIG_SHA"
printf '%s' "{\"schemaVersion\":2,\"mediaType\":\"application/vnd.oci.image.manifest.v1+json\",\"config\":{\"mediaType\":\"application/vnd.oci.image.config.v1+json\",\"digest\":\"sha256:$CONFIG_SHA\",\"size\":$CONFIG_SIZE},\"layers\":[{\"mediaType\":\"application/vnd.oci.image.layer.v1.tar\",\"digest\":\"sha256:$LAYER_SHA\",\"size\":$LAYER_SIZE}]}" > "$STAGE/manifest.json"
MANIFEST_SHA=$(sha256sum "$STAGE/manifest.json" | cut -d' ' -f1)
MANIFEST_SIZE=$(stat -c %s "$STAGE/manifest.json")
mv "$STAGE/manifest.json" "$L/blobs/sha256/$MANIFEST_SHA"
printf '%s' '{"imageLayoutVersion":"1.0.0"}' > "$L/oci-layout"
printf '%s' "{\"schemaVersion\":2,\"mediaType\":\"application/vnd.oci.image.index.v1+json\",\"manifests\":[{\"mediaType\":\"application/vnd.oci.image.manifest.v1+json\",\"digest\":\"sha256:$MANIFEST_SHA\",\"size\":$MANIFEST_SIZE,\"annotations\":{\"org.opencontainers.image.ref.name\":\"nested-base\"}}]}" > "$L/index.json"
chmod 0644 "$L/oci-layout" "$L/index.json" "$L"/blobs/sha256/*
chmod 0755 "$L" "$L/blobs" "$L/blobs/sha256"
tar "${TARFLAGS[@]}" -C "$L" -cf "$STAGE/base.oci.tar" .

mv "$STAGE/base-rootfs.tar" "$OUT/base-rootfs.tar"
mv "$STAGE/base.oci.tar" "$OUT/base.oci.tar"
{
  (cd "$OUT" && sha256sum base-rootfs.tar base.oci.tar)
  echo "image-id  $CONFIG_SHA"
  echo "manifest  sha256:$MANIFEST_SHA"
  echo "layer     sha256:$LAYER_SHA"
  echo "sources   $(rpm -q bash coreutils glibc ncurses-libs libselinux libcap pcre2 | tr '\n' ' ')"
} > "$OUT/base.sha256"
cat "$OUT/base.sha256"
