#!/bin/bash
# accept.sh BIN s1|s2|pipeline OUTDIR [BACKEND]
# NC_WORKDIR=DIR: the guest's working directory (default /). NC_ONE_RUN=1: one fresh run only (experiments).
# Acceptance runs for the nested-containers prototype, all through safehermit:
#   1. one `hermit run --strict --verify --verify-strict --verify-json` run (two
#      internal runs compared under BitwiseInfoV1)  -> OUTDIR/verify.{json,out}
#   2. two more fresh, separate `hermit run --strict` runs -> OUTDIR/fresh-{a,b}.out
# Each run gets a fresh private /run and a fresh work tmpfs under the guest's /tmp.
# Prints the RESULT lines of every run and whether all digests agree.
# PINNED=1: run against the frozen image inputs/pinned-rootfs/oci (hermit run
#   --image=oci-dir:...) instead of the host root, with the same covers and flags; the lane's
#   scripts and inputs are bound in read-only at their own paths. PINNED_IMAGE=DIR overrides it.
# NC_TOP: this harness folder (default: the folder above this script). NC_REPO: the hermit checkout
#   that resolves the binary's stamped commit (default NC_TOP, inside the checkout). SAFEHERMIT: the
#   bounded runner (default safehermit on PATH).
# KEEP_LOGS=1: the verify run keeps its compared logs (--keep-logs --verify-log-dir
#   OUTDIR/verify-logs), and the summary counts their unobserved records and follows.
set -u
S2_ENV=()
BIN=$1; WHICH=$2; OUT=$3; BACKEND=${4:-ptrace}
# Absolute paths, so every run can start from / (the guest inherits Hermit's working directory: a declared input).
SELF=$(realpath "$0"); BIN=$(realpath "$BIN"); mkdir -p "$OUT"; OUT=$(realpath "$OUT"); [ -z "${S2_IMAGE:-}" ] || S2_IMAGE=$(realpath "$S2_IMAGE")
TOP=${NC_TOP:-$(cd "$(dirname "$SELF")/.." && pwd)}
SAFE=${SAFEHERMIT:-safehermit}
export TMPDIR=${TMPDIR:-$TOP/tmp}; mkdir -p "$TMPDIR"
mkdir -p "$OUT"
case $WHICH in
  s1) SCRIPT=$TOP/scripts/h1-podman-build.sh ;;
  s2) SCRIPT=$TOP/scripts/h2-podman-run.sh
      # podman run: seccomp=unconfined (decision 4); storage driver from NC_STORAGE_DRIVER (default vfs)
      S2_ENV=(--env NC_SECCOMP=unconfined --env "NC_STORAGE_DRIVER=${NC_STORAGE_DRIVER:-vfs}") ;;
  pipeline) SCRIPT=$TOP/scripts/h12-pipeline.sh
      # S1 then S2 of the image S1 just built, in one guest (the owner's same-head pipeline)
      S2_ENV=(--env NC_SECCOMP=unconfined --env "NC_STORAGE_DRIVER=${NC_STORAGE_DRIVER:-vfs}") ;;
  *) echo "usage: $0 BIN s1|s2|pipeline OUTDIR [BACKEND]"; exit 2 ;;
esac
BACKEND_ARGS=()
[ "$BACKEND" = ptrace ] || BACKEND_ARGS=(--backend "$BACKEND")
COMMON=(run --strict --epoch=2026-11-04T21:23:39Z --base-env=minimal --workdir "${NC_WORKDIR:-/}" --bind $TOP/inputs/nss/nsswitch.conf:/etc/nsswitch.conf:ro
        --mount type=tmpfs,target=/run --mount type=tmpfs,target=/tmp/w)
# --workdir /: safehermit's systemd-run unit starts in $HOME, so the cd above does not set the
# guest's working directory; it is now an explicit input (D1, 2026-12-08; digests change from here).
# NC_HOST_COVERS=<file>: extra --mount covers over other lanes' host trees (for example
# podman-tests/systest/host-covers.txt), named as an L2 condition in every claim (lead-449, 2026-12-08).
[ -z "${NC_HOST_COVERS:-}" ] || COMMON+=( $(cat "$NC_HOST_COVERS") )
PINNED_ARGS=()
if [ "${PINNED:-0}" = 1 ]; then
  PINNED_IMAGE=$(realpath "${PINNED_IMAGE:-$TOP/inputs/pinned-rootfs/oci}")
  PINNED_ARGS=(--image=oci-dir:$PINNED_IMAGE --bind $TOP/scripts:$TOP/scripts:ro --bind $TOP/inputs:$TOP/inputs:ro)
fi
# Provenance (milestone delta review, seat A E2): the binary's commit is read from the binary
# (`hermit version --json`, stamped by HERMIT_STAMP_GIT_SHA=1 builds), never from an operator variable.
BIN_GIT_SHA=$("$BIN" version --json 2>/dev/null | python3 -I -c 'import json,sys; print(json.load(sys.stdin).get("git_sha") or "unknown")' 2>/dev/null)
BIN_GIT_SHA=${BIN_GIT_SHA:-unknown}; BIN_COMMIT=unresolved
case $BIN_GIT_SHA in
  unknown) PROVENANCE="NO CLAIM: the binary carries no source revision (build it with HERMIT_STAMP_GIT_SHA=1)" ;;
  *-dirty) PROVENANCE="NO CLAIM: the binary was built from a dirty tree ($BIN_GIT_SHA)" ;;
  *) BIN_COMMIT=$(git -C "${NC_REPO:-$TOP}" rev-parse --verify -q "${BIN_GIT_SHA}^{commit}" || echo unresolved)
     if [ "$BIN_COMMIT" = unresolved ]; then PROVENANCE="NO CLAIM: the binary's revision $BIN_GIT_SHA is not in the hermit repository"; else PROVENANCE=ok; fi ;;
esac
# The exact harness this run used, archived with its receipt.
mkdir -p "$OUT/harness"
cp "$SELF" $TOP/scripts/h1-podman-build.sh $TOP/scripts/h2-podman-run.sh $TOP/scripts/h12-pipeline.sh $TOP/scripts/l2-decide.sh $TOP/inputs/nss/nsswitch.conf "$OUT/harness/"
[ -z "${NC_HOST_COVERS:-}" ] || cp "$NC_HOST_COVERS" "$OUT/harness/host-covers.txt"
(cd "$OUT/harness" && sha256sum $(ls | grep -v SHA256SUMS) > SHA256SUMS)
VERIFY_LOG_ARGS=()
[ "${KEEP_LOGS:-0}" = 1 ] && VERIFY_LOG_ARGS=(--keep-logs --verify-log-dir "$OUT/verify-logs")
{ echo "binary=$BIN"; sha256sum "$BIN"; (cd $TOP && sha256sum -c inputs/nss/SHA256SUMS) || echo "NSS PIN MISMATCH"; echo "backend=$BACKEND"; echo "binary_git_sha=$BIN_GIT_SHA"; echo "binary_commit=$BIN_COMMIT"; echo "provenance=$PROVENANCE"; echo "harness_archive=$OUT/harness"; echo "accept_sh_sha256=$(sha256sum "$TOP/scripts/accept.sh" | cut -c1-64)"; echo "host_covers=${NC_HOST_COVERS:-none}"; echo "script=$SCRIPT"; sha256sum "$SCRIPT";
  [ "${PINNED:-0}" = 1 ] && { echo "pinned_image=$PINNED_IMAGE"; python3 -I -c 'import json,sys; print("pinned_manifest=" + json.load(open(sys.argv[1]))["manifests"][0]["digest"])' "$PINNED_IMAGE/index.json"; };
  echo "start=$(TZ=America/New_York date)"; uptime; } > "$OUT/meta.txt"

run() { # run NAME EXTRA...
  local name=$1; shift
  local t0=$(date +%s)
  ( cd / && exec "$SAFE" --sh-deadline 5400 --sh-resource-report "$OUT/$name.resources" --sh-memory-max-bytes 68719476736 --sh-tasks-max 8192 --sh-cpu-cores 8 --sh-cpu-timeout 18000 "$BIN" "${BACKEND_ARGS[@]}" "${COMMON[@]}" "${PINNED_ARGS[@]}" "${S2_ENV[@]}" "$@" \
    -- "$SCRIPT" /tmp/w/work ${S2_IMAGE:-} ) < /dev/null 2>&1 | cat > "$OUT/$name.out"
  local rc=${PIPESTATUS[0]}
  echo "$name rc=$rc wall_s=$(( $(date +%s) - t0 )) $(uptime | sed 's/.*load/load/')" >> "$OUT/meta.txt"
  return $rc
}
if [ "${NC_ONE_RUN:-0}" = 1 ]; then
  echo "NC_ONE_RUN=1: one fresh run only, an experiment; no L2 claim" >> "$OUT/meta.txt"; run fresh-a
else
run verify --verify --verify-strict --verify-json "$OUT/verify.json" "${VERIFY_LOG_ARGS[@]}" &
run fresh-a &
run fresh-b &
wait
fi
echo "end=$(TZ=America/New_York date)" >> "$OUT/meta.txt"
for n in verify fresh-a fresh-b; do
  echo "== $n: $(grep -h "^$n rc=" "$OUT/meta.txt")"
  grep -h "RESULT\|PASS\|FAIL" "$OUT/$n.out" | sed "s/^/   /"
  grep -h -E "^hermit: |HERMIT_POLICY_REFUSAL|^Error:" "$OUT/$n.out" | head -3 | cut -c1-300 | sed "s/^/   /"
  grep -h "cpu_usage_nsec" "$OUT/$n.resources" 2>/dev/null | head -1 | sed "s/^/   /"
done
if [ -s "$OUT/verify.json" ]; then
  python3 - "$OUT/verify.json" <<'EOF'
import json,sys
d=json.load(open(sys.argv[1]))
c=d.get('comparison') or {}
print("verify.json: verified=%s bitwise_parity=%s verdict=%s comparator=%s" % (d.get('verified'), d.get('bitwise_parity'), d.get('verdict'), c.get('display_name')))
for k,v in d.items():
    if 'message' in k or 'count' in k or 'info' in k.lower():
        print("   %s=%s" % (k, json.dumps(v)[:200]))
EOF
fi
for n in verify fresh-a fresh-b; do
  echo "== $n output: unobserved records $(grep -c ' unobserved ' "$OUT/$n.out"), HERMIT_HOST_MOUNT_FOLLOWED lines $(grep -c HERMIT_HOST_MOUNT_FOLLOWED "$OUT/$n.out")"
done
for f in "$OUT"/verify-logs/*; do
  [ -f "$f" ] && echo "== retained log $(basename "$f"): lines $(wc -l < "$f"), unobserved records $(grep -c ' unobserved ' "$f"), HERMIT_HOST_MOUNT_FOLLOWED $(grep -c HERMIT_HOST_MOUNT_FOLLOWED "$f")"
done
echo "== digest agreement across the three invocations (verify run prints once):"
grep -h "RESULT" "$OUT/verify.out" "$OUT/fresh-a.out" "$OUT/fresh-b.out" | sort | uniq -c
# The L2 decision: one decider for every gate (provenance, the verify run's rc/verdict/parity/runtime,
# the fresh runs' rc, blocking lines, digest agreement), so a receipt's claim is the decider's line
# (delta-2 seat cx item 5: a non-matching verify run must block by name).
"$TOP/scripts/l2-decide.sh" "$OUT"
