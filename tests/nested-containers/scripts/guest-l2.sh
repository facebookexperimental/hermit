#!/bin/bash
# guest-l2.sh BIN OUTDIR GUEST [ARGS...]
# One guest under Hermit through safehermit, twice in parallel: a
# `run --strict --verify --verify-strict --verify-json` run (OUTDIR/verify.{json,out})
# and a `--log info` run (OUTDIR/info.out), each with a fresh work tmpfs at the
# guest's /tmp/w. Prints the guest's output and the verify verdict, then the L2 decision
# (l2-decide.sh --guest), whose exit status this script exits with.
set -u
BIN=$1; OUT=$2; shift 2
# Absolute paths, so every run can start from / (the guest inherits Hermit's working directory: a declared input).
BIN=$(realpath "$BIN"); mkdir -p "$OUT"; OUT=$(realpath "$OUT"); set -- "$(realpath "$1")" "${@:2}"
TOP=${NC_TOP:-$(cd "$(dirname "$0")/.." && pwd)}
SAFE=${SAFEHERMIT:-safehermit}
export TMPDIR=${TMPDIR:-$TOP/tmp}; mkdir -p "$TMPDIR"
mkdir -p "$OUT"
COMMON=(run --strict --epoch=2026-11-04T21:23:39Z --base-env=minimal --mount type=tmpfs,target=/tmp/w)
SH=(--sh-deadline 900 --sh-memory-max-bytes 17179869184 --sh-tasks-max 2048 --sh-cpu-cores 4 --sh-cpu-timeout 1800)
( ( cd / && exec "$SAFE" "${SH[@]}" --sh-resource-report "$OUT/verify.resources" "$BIN" "${COMMON[@]}" \
    --verify --verify-strict --verify-json "$OUT/verify.json" -- "$@" ) < /dev/null 2>&1 | cat > "$OUT/verify.out"
  echo "verify rc=${PIPESTATUS[0]}" > "$OUT/rc-verify.txt" ) &
( ( cd / && exec "$SAFE" "${SH[@]}" --sh-resource-report "$OUT/info.resources" "$BIN" --log info "${COMMON[@]}" \
    -- "$@" ) < /dev/null 2>&1 | cat > "$OUT/info.out"
  echo "info rc=${PIPESTATUS[0]}" > "$OUT/rc-info.txt" ) &
wait
cat "$OUT/rc-verify.txt" "$OUT/rc-info.txt"
echo "== guest output (info run):"
grep -v "^safehermit: \|^20[0-9][0-9]-.*\(INFO\|WARN\|ERROR\|DEBUG\|TRACE\) " "$OUT/info.out"
[ -s "$OUT/verify.json" ] && python3 - "$OUT/verify.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
c = d.get('comparison') or {}
print("verify.json: verified=%s bitwise_parity=%s verdict=%s comparator=%s compared=%s" % (
    d.get('verified'), d.get('bitwise_parity'), d.get('verdict'), c.get('display_name'),
    d.get('compared_log_messages')))
PY
"$(dirname "$0")/l2-decide.sh" --guest "$OUT"
