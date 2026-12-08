#!/bin/bash
# fresh-tally.sh BIN s1|s2 OUTDIR N  -- N fresh, separate `hermit run --strict` runs of the
# acceptance script (same inputs as accept.sh: --base-env=minimal, pinned NSS altfiles,
# fresh /run and work tmpfs), in parallel; tallies the RESULT lines.
set -u
BIN=$1; WHICH=$2; OUT=$3; N=$4
# Absolute paths, so every run can start from / (the guest inherits Hermit's working directory: a declared input).
BIN=$(realpath "$BIN"); mkdir -p "$OUT"; OUT=$(realpath "$OUT"); [ -z "${S2_IMAGE:-}" ] || S2_IMAGE=$(realpath "$S2_IMAGE")
TOP=${NC_TOP:-$(cd "$(dirname "$0")/.." && pwd)}
SAFE=${SAFEHERMIT:-safehermit}
export TMPDIR=${TMPDIR:-$TOP/tmp}; mkdir -p "$TMPDIR"
S2_ENV=()
case $WHICH in s1) SCRIPT=$TOP/scripts/h1-podman-build.sh ;; s2) SCRIPT=$TOP/scripts/h2-podman-run.sh; S2_ENV=(--env NC_SECCOMP=unconfined --env "NC_STORAGE_DRIVER=${NC_STORAGE_DRIVER:-vfs}") ;; esac
mkdir -p "$OUT"; { sha256sum "$BIN"; (cd $TOP && sha256sum -c inputs/nss/SHA256SUMS); echo "start=$(TZ=America/New_York date)"; uptime; } > "$OUT/meta.txt"
for i in $(seq 1 "$N"); do
  ( ( cd / && exec "$SAFE" --sh-deadline 5400 --sh-resource-report "$OUT/run$i.resources" --sh-memory-max-bytes 68719476736 --sh-tasks-max 8192 --sh-cpu-cores 8 --sh-cpu-timeout 18000 "$BIN" run --strict --epoch=2026-11-04T21:23:39Z --base-env=minimal \
      --bind $TOP/inputs/nss/nsswitch.conf:/etc/nsswitch.conf:ro \
      --mount type=tmpfs,target=/run --mount type=tmpfs,target=/tmp/w ${EXTRA_HERMIT_ARGS:-} "${S2_ENV[@]}" \
      -- "$SCRIPT" /tmp/w/work ${S2_IMAGE:-} ) < /dev/null 2>&1 | cat > "$OUT/run$i.out"; echo "run$i rc=${PIPESTATUS[0]}" >> "$OUT/meta.txt" ) &
done
wait
echo "end=$(TZ=America/New_York date)" >> "$OUT/meta.txt"; uptime >> "$OUT/meta.txt"
echo "rc: $(grep -c 'rc=0' "$OUT/meta.txt")/$N zero"
grep -h "RESULT" "$OUT"/run*.out | sort | uniq -c
