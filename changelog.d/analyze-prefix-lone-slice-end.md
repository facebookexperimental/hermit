- `hermit analyze --prefix-search` no longer refuses a prefix that ends
  inside a run of timeslice ends a thread took alone, without a stop. The
  prefix record used to clear the last event's mark, which was the only
  thing guiding its branch count, so the continuation's timeslice decided
  that count instead and the trial departed at an event the prefix claimed
  to have replayed. The record now keeps the end, which decides nothing
  about who runs next because no other thread could run. Analyze still
  refuses a genuine departure anywhere in a prefix, its last event
  included. A schedule replay that also records now takes every lone
  timeslice end with a precise stop, because its record sits below the
  format that can hold an end taken without one, so replaying a format-5
  schedule while recording costs one PMU stop per such end. Trials that
  record nothing still skip them.
