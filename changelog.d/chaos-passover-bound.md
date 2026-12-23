- `hermit run --chaos-passover-bound=N` sets how many chaos slice ends
  may pass a runnable thread over before the thread that keeps winning
  moves behind it (default 2, the bound Hermit shipped before this
  option; the longer bound a thread that has not yet run gets under
  short slices scales with it).
  Race hunting may need a larger bound: at the default some races are
  effectively unfindable, so the help and user guide give the measured
  detection rates and recommend 8 or 16 there.
  - Recordings made before this change are refused: the recording version
    moves from 0x1aa to 0x1ba, and a replay requires an exact match
    (`Version mismatch`, exit 122, before any guest runs). Record again with
    this build; an older Hermit refuses a recording this build made.
