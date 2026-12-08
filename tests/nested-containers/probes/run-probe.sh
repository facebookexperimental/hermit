#!/bin/bash
# run-probe.sh BIN BACKEND OUTDIR [STEP...]
# Runs each probe-ns.sh step as its own `hermit run --strict` (so a named refusal
# that stops one run does not hide the other steps), in parallel, and writes
# OUTDIR/<step>.out plus OUTDIR/summary.txt with one line per step:
#   <step> | <STEP line, or the refusal/error line Hermit printed>
# BACKEND is ptrace or kvm.  Every run goes through safehermit with a deadline.
set -u
BIN=$1; BACKEND=$2; OUT=$3; shift 3
HERE=$(cd "$(dirname "$0")" && pwd)
SAFE=${SAFEHERMIT:-safehermit}
export TMPDIR=${TMPDIR:-$HERE/../tmp}; mkdir -p "$TMPDIR"
mkdir -p "$OUT"
if [ $# -gt 0 ]; then STEPS="$*"; else STEPS=$(cat "$HERE/steps.txt"); fi
BACKEND_ARGS=()
[ "$BACKEND" = ptrace ] || BACKEND_ARGS=(--backend "$BACKEND")
run_one() {
  local step=$1
  "$SAFE" --sh-deadline 300 "$BIN" "${BACKEND_ARGS[@]}" run --strict --epoch=2026-11-04T21:23:39Z \
    -- "$HERE/probe-ns.sh" /tmp/probe "$step" < /dev/null > "$OUT/$step.out" 2>&1
  echo "rc=$?" >> "$OUT/$step.out"
}
export -f run_one; export BIN OUT SAFE HERE; export BACKEND_ARGS_STR="${BACKEND_ARGS[*]:-}"
for step in $STEPS; do
  ( run_one "$step" ) &
  while [ "$(jobs -r | wc -l)" -ge 8 ]; do sleep 0.2; done
done
wait
: > "$OUT/summary.txt"
for step in $STEPS; do
  line=$(grep -m1 "^STEP $step " "$OUT/$step.out")
  if [ -z "$line" ]; then
    line=$(grep -m1 -E "^hermit: |HERMIT_POLICY_REFUSAL|^Error:" "$OUT/$step.out" | cut -c1-220)
    [ -n "$line" ] || line="(no STEP line; $(tail -1 "$OUT/$step.out"))"
  fi
  printf '%-20s | %s\n' "$step" "$line" >> "$OUT/summary.txt"
done
cat "$OUT/summary.txt"
