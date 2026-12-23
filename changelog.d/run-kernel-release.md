- `hermit run --kernel-release=RELEASE` presents a kernel with that
  release instead of Hermit's fixed 5.2.0. `uname`, `/proc/version`,
  `/proc/sys/kernel/osrelease` and `/proc/cmdline` all name it, while the
  version string's date stays at the epoch. A release longer than the 64
  bytes `uname` holds is refused rather than truncated. The option runs
  on the ptrace backend only; `--namespace-only`, the other backends and
  `hermit record` do not take it, and replaying a preemption record under
  another release is not refused yet.
