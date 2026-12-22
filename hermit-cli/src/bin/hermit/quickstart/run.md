# Run a program deterministically

Hermit runs a Linux program with its clock, randomness, CPU answers and thread
order controlled, so the same program with the same inputs produces the same
execution. It doesn't freeze the outside world for you: a run sees most of the
host filesystem by default, so files that change between runs are inputs you
haven't pinned yet.

## The short version

Check the host first, then give every input on the command line:

```bash
hermit host-capabilities
hermit run --strict --epoch=2026-01-01T00:00:00Z \
  --base-env=minimal -e LANG=C --timeout=300 -- ./program args
```

`--strict` refuses a run that would draw an input from the host, which is why
the epoch has to be explicit. Without `--epoch`, an ordinary run starts its
virtual clock at the host's current time and saves that choice in a manifest;
`hermit quickstart --crash` explains how to rerun it. `--base-env=minimal`
keeps your shell environment out, and `--timeout` bounds wall-clock time
without changing anything the guest can see. It exits 124 when it fires.

Freeze the rest before you vary anything. Use exact input files, keep the
program's writes in a fresh directory, and pin the filesystem with
`--image=<reference>@sha256:...` when the program depends on installed
libraries or system files. Hermit never pulls an image during a run, so fetch
it first.

## Check that two runs match

```bash
hermit run --strict --epoch=2026-01-01T00:00:00Z --base-env=minimal \
  --timeout=300 --verify --verify-strict --verify-json=report.json \
  -- ./program args
```

Read `report.json` rather than the console alone. `bitwise_parity: true` is
the strong result, and Hermit only reports it when the comparison covered a
nonzero number of log messages. Bare `--verify` is a faster, lossy comparison
that can erase numbers, addresses and paths, so it can't support that claim.

The guest has to be safe to run twice. If the first run changes a database,
cache or input file, the second run may differ for an ordinary reason, and
Hermit will report the difference faithfully.

## When it refuses

A refusal exits 122 and names its class on stderr. That's Hermit declining to
produce evidence it can't stand behind, not a guest failure. Common causes are
an unsupported syscall, a host without usable performance counters or CPUID
faulting, and a preemption that arrived late. `docs/ERROR_CATALOG.md` turns
each named refusal into a next step, and `docs/USER_GUIDE.md` has the full
option reference. `demos/01-deterministic-run/` shows the clock, randomness
and address layout holding still.

Hermit supports x86_64 Linux. User namespaces, parent-child `ptrace` and
seccomp filters have to be available, which many nested containers block.
