- Validate's durable records keep every retry they used to drop. A
  nextest test that passed only on a later attempt used to read as a
  plain pass in the typed service result, while the history row's e2e
  rollup didn't carry it at all and a red run's landing-signal line
  said `flaky: none` under a log that listed the recovered tests.
  Validate now builds one attempt record for every retried test, e2e
  cell and nextest test alike, and the history row
  (`test_attempt_records_v1`, with `flaky_tests` uncapped), the typed
  cases (`attempt_outcomes`) and the landing-signal line all read it,
  so the three can't disagree about a name or a count. The landing
  count also stops counting each retried e2e cell twice. When any
  individual result couldn't be read — a missing nextest result file,
  a nextest node that never completed, or an e2e cell whose recorded
  attempts don't run from 1 — the records say `complete: false`, the
  row's `flaky_tests` is null rather than an empty or partial list,
  and the landing line says the retries are unknown, keeping the
  count and names that were read marked partial instead of printing
  `0 retries; flaky: none`. A run with no records at all gets the
  same null; a missing census alone keeps the list, since every
  individual result was read. A granted retry that leaves no result
  for its test reads `no_result` in that test's attempts, with the
  records partial, instead of shortening the list until the typed
  writer refuses the whole run. Records written before this change
  stay readable, and their silence about attempts still doesn't
  prove a test ran once.
