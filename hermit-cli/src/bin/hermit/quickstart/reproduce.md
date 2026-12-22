# Rerun an audited run with `hermit reproduce` (partial)

`hermit reproduce` reruns a step that `hermit run --audit=DIR` recorded on
purpose, and checks that the rerun produces the output the record holds. It
can't rebuild an arbitrary previous run, and that's the first thing to know
rather than a footnote.

An audited run today is all of these at once:

- an image run, so `--image` is required and the image has to contain
  everything the program needs;
- the ptrace backend, with `--strict` implied and a fixed default epoch of
  2026-01-01T00:00:00Z when you don't give one;
- empty stdin, with a stdin that holds anything refused by name;
- no recorded input files, because that part hasn't landed;
- no `--verify` in the same run, and no bind mounts, host network or host
  environment values the record couldn't pin.

A plain run, a build on the host filesystem, a chaos finding and a QEMU boot
aren't reproducible this way. A data pipeline mostly isn't either, since a
pipeline is largely input files and stdin.

## The loop that does work

Fetch the image first and pin it by digest, then record and rerun:

```bash
hermit run --image=docker.io/library/busybox@sha256:... \
  --cpu-profile=x86-64-v2 --audit=./record -- /bin/sh -c 'echo hello > /outbox/result.txt'
hermit reproduce ./record
```

The guest gets an empty writable `/outbox`, and the record keeps what's in it.
`./record` receives `step.json` with the inputs, the Hermit binary's digest and
the result, `listing.json` with every path the guest could write,
`execution.json`, and content-addressed objects for stdout, stderr and the
kept files. Stdout and stderr print after the guest exits.

Before rerunning anything, reproduce checks every digest, refuses a different
Hermit binary, and refuses a host that's missing a capability the recorded
host had. Then it reruns the step into a new directory and prints `REPRODUCED`
or the first difference, keeping both listings either way. Exit 0 means
reproduced, 1 means different, 122 is a refusal and 124 is the rerun's
timeout.

## Sharing one

You still have to get the record, the image and the very same Hermit binary to
the other person yourself. Nothing in Hermit fetches content by digest yet:
the fetcher's verify-and-store core exists, while its command line exits 2 and
its HTTPS side is a skeleton. There's also no published bundle or one-line
form.

That makes the honest use narrow but real. On one machine, or across machines
where you control the image and binary, an audited step proves a result came
from recorded inputs rather than from whatever the host happened to have.
Record the runs you'll want later, because no flag can recover a run that
wasn't recorded.
