# Reproduce a crash or a flaky failure

The goal is one command that fails the same way every time. Hermit can rerun a
run from its manifest, replay a saved thread schedule, and record an execution
for replay under a debugger. Record and replay is experimental, and not every
program that runs deterministically will record and replay.

## Start from the report

A crash report usually gives you a binary, some inputs and a core file, but not
a command that runs. Close that gap first, outside Hermit:

1. Get the exact binary and check its digest. A rebuilt binary is a different
   program, even from the same source.
2. Collect the input files, arguments, working directory and environment the
   report names. The core tells you which libraries were loaded and at what
   versions; an image pinned by digest is the easiest way to match them.
3. Reduce the case to a command that at least starts the failing code path,
   and decide what counts as the failure: an exit status, a signal, or a line
   of output. A vague target makes every later step guesswork.

Then freeze it as `hermit quickstart --run` describes, with an explicit epoch
and a minimal environment. If the program reads a changing filesystem or talks
to a live service, fix that before you chase the crash.

## Three ways to keep a failure

A manifest reruns the inputs. A run that drew its epoch or seed from the host
saves them, and you can rerun it or change one thing:

```bash
hermit list
hermit replay last-run
hermit run --from last-run --sched-seed=7
```

A manifest doesn't hold the host environment or the files the guest read, so it
reproduces a run only while those stay put.

A schedule file keeps the thread order, which is what a race depends on:

```bash
hermit run --chaos --sched-seed=7 --epoch=2026-01-01T00:00:00Z \
  --record-preemptions-to=failing.json --timeout=300 -- ./program
hermit run --replay-preemptions-from=failing.json --timeout=300 -- ./program
```

A recording captures the execution itself, and replay can stop in GDB:

```bash
hermit record start --data-dir=./recordings -- ./program
hermit replay --autopilot --data-dir=./recordings
hermit replay --data-dir=./recordings
```

Without `--autopilot`, replay starts a GDB server and a client stopped at the
first instruction. Keep the recording directory, program and inputs unchanged,
and prefer the same Hermit build for recording and replay. To record a racy
failure, record under `--chaos` and try seeds; a seed that fails under
`hermit run --chaos` doesn't necessarily fail under `hermit record`, because
the configuration differs.

## Limits worth knowing early

Hermit can't take a core file and hand you the execution that produced it. It
helps once you have a command that runs, and a crash that needs hardware, a
kernel driver or a live peer may never become one. Heavy host load can also
turn a run into a late-preemption refusal instead of your crash, so treat exit
122 as no result and rerun it.

`demos/02-record-replay/` covers the recording loop, and
`demos/08-btrfs-convert-uaf/` does the whole job on a real use-after-free: a
seed that crashes the buggy build every time, while the fixed build doesn't.
