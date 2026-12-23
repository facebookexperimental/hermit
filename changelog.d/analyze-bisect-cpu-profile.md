- `hermit analyze` and `hermit bisect` admit `--cpu-profile` as
  `hermit run` does, once for the invocation, and every trial presents
  that CPU. Auto used to reach each trial's launch unresolved, where
  only the program's declarations decided it, so on a host that
  qualifies analyze replayed an x86-64-v3 recording as x86-64-v2 and
  the strict checkpoint refused a guest that had taken different libc
  branches. A named x86-64-v3 now runs in trials where the host
  qualifies, and is refused by the host checks where it does not.
  Host CPUID still cannot reach a trial, because no preemption record
  binds the host's CPUID state.
