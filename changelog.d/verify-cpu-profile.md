- The two processes of a split `--verify-run` pair now share one
  automatic CPU profile decision through `--verify-cpu-profile`.
  Host qualification could be undecided for the first process and
  cached by the second, which gave the runs different CPUs and made
  glibc choose different routines. The first decision stands for
  the pair, although a process presenting x86-64-v3 still qualifies
  the host for itself. An undecided answer also stands within one
  Hermit process. Replay also uses the admission its recording passed,
  after rechecking the fixed host facts, so a busy host can't
  refuse it for an unfinished probe. Separate invocations can still resolve
  differently under load until host qualification is kept once
  per boot.
