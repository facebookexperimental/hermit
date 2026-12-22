# Localize a race with `hermit analyze`

Knowing that some seed fails is useful. Knowing which two operations race is
better, and that's what analyze does: it finds a passing and a failing
schedule of the same program, then bisects the difference until one pair of
adjacent events, on different threads, decides the outcome. It reports those
events with stack traces.

Analyze runs your program many times. It needs a target condition that
reproduces reliably, so confirm a failing seed first with
`hermit quickstart --chaos`.

## The usual invocation

```bash
hermit analyze --search --target-exit-code=nonzero \
  --report-file=analysis.json -- ./program
```

Run `hermit analyze --help` before a real campaign, because the options after
the separator are the run options each trial uses. You can name the target by
output as well as by exit status, which matters when the program exits 0
either way:

```bash
hermit analyze --prefix-search --run1-seed=7 --target-stdout='FAILED' \
  --target-exit-code=any --report-file=analysis.json -- --chaos -- ./program
```

Prefix search helps when no single swap separates the two schedules. It
replays the first part of the failing schedule, then continues without chaos,
and binary-searches for the event where the outcome flips. `hermit bisect` is
the sibling command for two schedules you already hold.

## Bounds, and reading the verdict

Trials can spin, so they're bounded. The default `--trial-timeout=auto` uses
the runs analyze has already measured, and `--time-budget` or
`--trial-budget` bound the whole analysis and still produce a partial report.
Give an outer timeout room above the budget, or the kill will lose that report.
Pass `--keep-tmp` when you want the workspace and its reproducer commands to
survive.

Read `verdict` in the report first, and don't read every nonzero exit as a
Hermit failure:

- `critical_events` names the deciding pair. Exit 0.
- `reproduced_without_schedule` means the scheduler alone meets the target, so
  there's no event to localize. Debug that run directly.
- Exit 2 means the inputs don't give analyze what it needs, such as a target
  that didn't reproduce. The message says what to change.
- Exit 120 is a budget that ran out, with the closest pair or bracket so far.
  A partial report never names a decision.
- Exit 122 is a refusal, and a refused or timed-out trial can't certify a
  causal report.

## What the answer can look like

By default Hermit switches threads at system calls, so the critical pair can
be two startup `mmap` calls rather than lines in your code. That's a real
answer about order, and it's less useful than it sounds. A timeslice, on a
host with usable performance counters, localizes more finely and costs more
time. `demos/04-schedule-bisection/` shows both results on the same race.

Whole-operating-system localization is unproven. The user guide's analyze
section doesn't cover QEMU, each trial would cost a boot, and QEMU can exit 0
after a guest panic, so even the target condition needs care nobody has worked
through yet. Use analyze on userspace programs.
