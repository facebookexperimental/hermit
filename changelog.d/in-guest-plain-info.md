- The in-guest backends forward Detcore's plain INFO records whenever
  verification gives them the counted socket, not only on InitialImage runs.
  The rdtsc record was the visible loss: guests read virtual counters, but
  nothing collected the record, so trap and LiteInst diverged from ptrace at
  record 10 of every c-programs cell. RDTSCP also returns the promised zero
  TSC_AUX on trap instead of preserving the guest's RCX.
