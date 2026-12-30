- `--log-file` now takes Hermit's read-only `/proc` warning in every launch
  that probes `/proc` -- run, verify, `--namespace-only`, record and replay
  -- so that warning no longer lands ahead of the guest's bytes on a host
  whose container cannot mount a fresh procfs. A run that passes
  `--unsafe-ignore-host-seccomp` still prints that override's own warning
  on stderr, which this change doesn't move. The warning lands in the log as a controller record, with the
  replay mismatch and `/proc` memory-policy warnings beside it. A run
  without `--log-file` prints the same warning on stderr as before.
  - Under `--namespace-only` the forked child can only probe `/proc`, since
    formatting a log record isn't safe between fork and exec, so Hermit
    warns from the parent once the spawn returns. Without a log file that
    line can follow bytes a fast guest already wrote.
