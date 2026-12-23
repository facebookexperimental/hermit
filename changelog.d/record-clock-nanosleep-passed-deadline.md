- An absolute `clock_nanosleep` under record on a clock with no
  host-clock deadline now returns at once when that clock has
  reached the deadline, as Linux does. Record used to refuse
  every such sleep before reading any clock, including the
  passed CPU-clock deadline guests use precisely because a
  waiting one isn't available. One recorded read of the clock
  itself decides, so replay serves the same reading, and a
  deadline that would have to wait keeps its named refusal.
  Clocks Linux gives no sleep, and ids with no clock, get
  Linux's own errno instead of ending the run.
