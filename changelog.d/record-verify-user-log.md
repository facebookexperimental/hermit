- `hermit record start --verify` and `--verify-run` now compare the
  recording's and replay's real log records when you also give
  `--log-file` or `--log-ring`. Both forms used to send the legs' tracing
  to your log instead of to the logs the comparison reads, so Hermit
  reported "replay matched recording" over zero records on each side.
  Your `--log-file` now takes only Hermit's notices during a verification,
  as it already did under `hermit run --verify`.
  - A verification whose comparison counts no records on a side now
    refuses by name, with `verdict: no_result` in `--verify-json`, rather
    than matching or diverging over nothing. A real stdout, stderr or
    exit-status difference still reports as a divergence.
