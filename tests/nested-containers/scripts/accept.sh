#!/bin/bash
# accept.sh BIN s1|s2 OUTDIR [BACKEND]
# Acceptance runs for the nested-containers prototype, all through safehermit:
#   1. one `hermit run --strict --verify --verify-strict --verify-json` run (two
#      internal runs compared under BitwiseInfoV1)  -> OUTDIR/verify.{json,out}
#   2. two more fresh, separate `hermit run --strict` runs -> OUTDIR/fresh-{a,b}.out
# Each run gets a fresh private /run and a fresh work tmpfs under the guest's /tmp.
# Prints the RESULT lines of every run and whether all digests agree.
set -u
S2_ENV=()
BIN=$1; WHICH=$2; OUT=$3; BACKEND=${4:-ptrace}
# Absolute paths, so every run can start from / (the guest inherits Hermit's working directory: a declared input).
BIN=$(realpath "$BIN"); mkdir -p "$OUT"; OUT=$(realpath "$OUT"); [ -z "${S2_IMAGE:-}" ] || S2_IMAGE=$(realpath "$S2_IMAGE")
TOP=${NC_TOP:-$(cd "$(dirname "$0")/.." && pwd)}
SAFE=${SAFEHERMIT:-safehermit}
export TMPDIR=${TMPDIR:-$TOP/tmp}; mkdir -p "$TMPDIR"
mkdir -p "$OUT"
case $WHICH in
  s1) SCRIPT=$TOP/scripts/h1-podman-build.sh ;;
  s2) SCRIPT=$TOP/scripts/h2-podman-run.sh
      # podman run: seccomp=unconfined (decision 4); storage driver from NC_STORAGE_DRIVER (default vfs)
      S2_ENV=(--env NC_SECCOMP=unconfined --env "NC_STORAGE_DRIVER=${NC_STORAGE_DRIVER:-vfs}") ;;
  *) echo "usage: $0 BIN s1|s2 OUTDIR [BACKEND]"; exit 2 ;;
esac
BACKEND_ARGS=()
[ "$BACKEND" = ptrace ] || BACKEND_ARGS=(--backend "$BACKEND")
COMMON=(run --strict --epoch=2026-11-04T21:23:39Z --base-env=minimal --bind $TOP/inputs/nss/nsswitch.conf:/etc/nsswitch.conf:ro
        --mount type=tmpfs,target=/run --mount type=tmpfs,target=/tmp/w)
{ echo "binary=$BIN"; sha256sum "$BIN"; (cd $TOP && sha256sum -c inputs/nss/SHA256SUMS) || echo "NSS PIN MISMATCH"; echo "backend=$BACKEND"; echo "script=$SCRIPT"; sha256sum "$SCRIPT";
  echo "start=$(TZ=America/New_York date)"; uptime; } > "$OUT/meta.txt"

run() { # run NAME EXTRA...
  local name=$1; shift
  local t0=$(date +%s)
  ( cd / && exec "$SAFE" --sh-deadline 5400 --sh-resource-report "$OUT/$name.resources" --sh-memory-max-bytes 68719476736 --sh-tasks-max 8192 --sh-cpu-cores 8 --sh-cpu-timeout 18000 "$BIN" "${BACKEND_ARGS[@]}" "${COMMON[@]}" "${S2_ENV[@]}" "$@" \
    -- "$SCRIPT" /tmp/w/work ${S2_IMAGE:-} ) < /dev/null 2>&1 | cat > "$OUT/$name.out"
  local rc=${PIPESTATUS[0]}
  echo "$name rc=$rc wall_s=$(( $(date +%s) - t0 )) $(uptime | sed 's/.*load/load/')" >> "$OUT/meta.txt"
  return $rc
}
run verify --verify --verify-strict --verify-json "$OUT/verify.json" &
run fresh-a &
run fresh-b &
wait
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
  "$(dirname "$0")/l2-claim.sh" "$OUT/verify.json"
fi
echo "== digest agreement across the three invocations (verify run prints once):"
grep -h "RESULT" "$OUT/verify.out" "$OUT/fresh-a.out" "$OUT/fresh-b.out" | sort | uniq -c
