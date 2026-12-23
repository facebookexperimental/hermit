- Staging the LiteInst runtime no longer refuses valid work just because
  the host is busy. Its source resolution and constructor qualification each
  had an absolute 60-second wall deadline, so neighbours could spend the
  whole deadline before a command such as `objdump` was even spawned. Both
  phases now share one budget for the CPU the producer itself uses, checked
  at every command and again after qualification and verification, since in
  the gitless layout nothing spawns after the proof and most of its CPU sits
  in that tail. A generous wall backstop stays to stop a child that hangs,
  sized for an eightfold slowdown; it can't interrupt qualification code
  that never returns, and a slower host can still refuse a late command in
  the Git layout. Where the build environment can't account CPU, the build
  says so and runs under the backstop alone.
