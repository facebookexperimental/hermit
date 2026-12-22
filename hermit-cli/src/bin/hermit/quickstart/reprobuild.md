# Build reproducibly under Hermit (partial)

Hermit removes the inputs that usually make two builds differ: the clock a
compiler embeds, randomness, addresses, and the order parallel work happens
in. Builds under it do come out byte-identical. What Hermit doesn't do yet is
fetch and pin a build's inputs for you, so there's no procedure here that
starts from a source name and ends with an offline build checked against a
reference. Anyone who tells you otherwise is describing a plan.

## The part you can do today

Pin the inputs yourself, then build twice and compare the artifacts:

1. Fix the source revision, the toolchain and every dependency version with a
   lockfile. Vendor the dependencies or put them in an image pinned by digest,
   because a build that reaches the network has an input you don't control.
2. Build in a fresh directory each time, with an explicit epoch and a minimal
   environment:

   ```bash
   hermit run --strict --epoch=2026-01-01T00:00:00Z --base-env=minimal \
     -e LANG=C -e HOME=/tmp --timeout=1800 -- ./build.sh
   ```

3. Compare the artifacts directly with `sha256sum` or `cmp`. That comparison
   is the claim. Bare `--verify` compares logs with a lossy policy, so it
   doesn't substitute for comparing the files you care about.

When the image holds the source and toolchain, an audited run also records the
step and keeps `/outbox` by digest, and `hermit reproduce` will rerun it and
name the first difference. See `hermit quickstart --reproduce` for its limits,
which include empty stdin, no input files and the same Hermit binary.

## Where builds still differ

Hermit controls what the guest observes, not what you feed it. Absolute paths
in debug information, a build directory name that changes, an archive that
records file order from a directory listing, and a tool that reads the host
through a bind mount can all survive into the output. Use the same paths both
times before you conclude anything, and diff the artifacts to see which bytes
moved rather than guessing.

Cost is real too. Serializing threads is the point, so a build that expects
thirty cores will run on one logical CPU, and a build system with its own
daemon should keep that daemon outside the deterministic run.

## Evidence, and its edges

`tests/reproducible-builds/` is a runnable fixture: a crate that embeds a
compile-time timestamp produces identical object files under Hermit and
different ones natively. Larger results exist for older distribution packages
and for standalone toolchains. Two things haven't been measured, so don't
imply them: a source package from a current distribution release, and the same
build compared across two different machines.

The missing piece is fetching. A record can name content by digest, and
nothing in Hermit can go and get that content yet.
