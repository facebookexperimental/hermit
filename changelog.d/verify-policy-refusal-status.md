- `hermit-verify` exits 122 when Hermit refuses one of its runs, and passes
  Hermit's own lines on to its stderr unchanged, so a caller can tell a
  refusal from a failed comparison as it can for `hermit run`. It used to
  exit 1. `run`, `trace-replay` and `chaos-replay` write the stderr of every
  run so far; `chaos-stress` writes the refused run's from Hermit's first
  `HERMIT_` line on, and tags the lines before it with the run as usual.
  - `--allow-nonzero-exit` no longer accepts a refusal: two refused runs
    used to compare equal and pass. It accepts every other nonzero status
    as before, and a guest that exits 122 itself is still a guest failure.
  - Two outcomes are as before. A run refused for PMU skid whose guest
    stdout differs between attempts exits 1 and names that difference. A
    `chaos-stress --jobs` search that has already found a passing and a
    failing run succeeds even if a run still in flight is refused.
  - `chaos-stress` prints a run's stderr from its first `HERMIT_` line on
    when that run ends, and on stdout as it arrives.
