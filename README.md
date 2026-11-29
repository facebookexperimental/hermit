# Hermit

Hermit is a deterministic execution environment for x86-64 Linux programs. It
runs an unmodified guest under the
[Reverie](https://github.com/facebookexperimental/reverie) ptrace backend and controls
sources of nondeterminism including thread scheduling, time, random data,
CPUID results, and selected file metadata. That is the repository this
repository builds against — both the Cargo git dependency and the workspace submodule pin
`https://github.com/facebookexperimental/reverie.git`, where Reverie is
exported and published.

See also: [website](https://hermetic-infra.org/) ·
[introductory blog post](https://developers.facebook.com/blog/post/2022/11/22/hermit-deterministic-linux-testing/) ·
[compatibility tracker](https://hermetic-infra.org/compatibility/latest/) ·
[test selection scorecard](SCORECARD.md).

Hermit is useful for repeatable execution, controlled concurrency testing,
record/replay experiments, and diagnosing schedule-sensitive failures.

For an introduction to the ideas behind Hermit, read
[Hermit: Deterministic Linux for Controlled Testing and Software Bug-finding](https://developers.facebook.com/blog/post/2022/11/22/hermit-deterministic-linux-testing/).
It explains how controlling thread schedules and other implicit inputs helps
reproduce flaky tests and diagnose concurrency bugs. For current support and
usage, see the documentation below.

## Requirements

Hermit currently supports x86-64 Linux. Building and running it requires:

- Rust through [rustup](https://rustup.rs/); `rust-toolchain.toml`
  selects the repository toolchain automatically. The workspace also
  builds on stable Rust 1.97.1; the pinned default switches to it in a
  separate change so validation moves in one step.
- Linux user, PID, and mount namespaces.
- Parent-child ptrace and seccomp filter support.
- libunwind and LZMA development packages.
- Podman, for local validation: it builds and tests inside a pinned
  container image and refuses by name without it (there is no host
  fallback).
- User-space performance counters for precise scheduler preemption. Hermit can
  run without them, but CPU-bound workloads receive fewer preemption points.

For container requirements, preflight checks, and measured commands, see
[Running Hermit in Podman or Docker](docs/running-in-containers.md).

On Debian or Ubuntu:

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libunwind-dev liblzma-dev podman
```

On Fedora or CentOS:

```bash
sudo dnf install -y libunwind-devel xz-devel podman
```

Install Rust with rustup, then load Cargo into the current shell:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/env"
rustc --version
```

### Running the validation suite

Building and running Hermit needs the packages above. The validation suite
(see [CONTRIBUTING.md](CONTRIBUTING.md)) runs its build and test steps inside
pinned container images, so it also needs:

- `catatonit` as the containers' init process, with the Podman from the
  install commands above run as your own user.
- [Nix](https://nixos.org/download/), to build those images from the committed
  lock. A single-user install is enough. The build fetches from the network and
  runs in Nix's sandbox, which needs user namespaces.
- The images themselves, built once into your own Podman image store after
  cloning, as [Building the validation image](#building-the-validation-image)
  shows.

Start with the quick level, `./scripts/validate.rs quick`: it needs only the
validation image. The full suite, which `make validate` runs and which a bare
`./scripts/validate.rs` falls back to on a fresh clone, also needs the composed
test images that `ci/hermetic/build-composed-images.sh` builds. Their digests
are pinned in the code, so a build that does not reproduce them exactly cannot
be used.

Validation never fetches or builds an image itself. Without Podman or an image,
it stops before running anything and says which one is missing.

On Debian or Ubuntu:

```bash
sudo apt-get install -y podman catatonit uidmap xz-utils
```

On Fedora or CentOS:

```bash
sudo dnf install -y podman catatonit xz
```

Install Nix for your user, then load it into the current shell:

```bash
sh <(curl --proto '=https' --tlsv1.2 -sSfL https://nixos.org/nix/install) --no-daemon
. "$HOME/.nix-profile/etc/profile.d/nix.sh"
nix --version
```

## Install From Source

Clone the repository and install the CLI into Cargo's binary directory,
normally `~/.cargo/bin`:

```bash
git clone --recurse-submodules https://github.com/facebookexperimental/hermit
cd hermit
cargo install --locked --path hermit-cli
hermit --version
```

If you already cloned the repository, initialize its submodules before building:

```bash
git submodule update --init --recursive
```

To build without installing:

```bash
cargo build --workspace
./target/debug/hermit --version
```

An optimized workspace build stages the backend resources. Finalize the ordinary
Detcore preload after Cargo finishes, before using or copying the installation:

```bash
cargo build --release --workspace
./target/release/stage-detcore-liteinst --source-copy target
./target/install_pkg/hermit --version
```

A regular build does not embed the Git revision, so `hermit --version` reports
`hermit 0.4.0 (2026-10-02, source revision not embedded)` and `hermit version --json` reports
`"git_sha": "unknown"`. This keeps a commit that does not change Hermit's
source from rebuilding it. To stamp the revision, as a release build does, set
`HERMIT_STAMP_GIT_SHA=1` when building; the version then reads
`hermit 0.4.0 (2026-10-02, g0123456789ab)`, with a `-dirty` suffix when tracked
files differed from that commit. `make release-core` sets it for you.

Bare Cargo leaves the packaged Detcore preload absent: its build script cannot
recursively build and qualify another profile in the same target. The finalizer
uses the existing `liteinst-runtime` profile and constructor/source proof; a
failed or missing finalization refuses complete-package publication.

Staging resources does not enable optional backends in the CLI. See
[Execution Backends](#execution-backends) for the feature-enabled build.

`target/install_pkg/rsrcs/` contains the SaBRe and e9patch rewriters, Detcore
backend shared libraries, the DynamoRIO launcher/runtime, and its relocatable
client. Hermit finds that directory from its invocation path or executable
path. Set `HERMIT_INSTALL_DIR` only when the resources live under a different
prefix. The staging `hermit` entry is a symlink to `target/release/hermit`; use
a dereferencing copy such as `cp -aL target/install_pkg/ DESTINATION` when
making a standalone installation or archive. `make build` removes a
`target/release/hermit` it cannot match to the current commit, including any
unstamped build, which leaves that symlink dangling until you rebuild; build
with `make release-core` or `HERMIT_STAMP_GIT_SHA=1` if you use `make build`
alongside it.

### Building the validation image

The quick level of the validation suite needs Podman, Nix and this image; see
[Running the validation suite](#running-the-validation-suite). From the
repository root, build the image from the committed lock, load it into Podman,
and check that validation finds it:

```bash
ci/hermetic/build-image.sh
ci/hermetic/run-in-pinned-root.sh --check-image
```

The two recorded builds of the current image each used about 1,775 CPU-seconds,
reached their 8 GiB memory limit, and produced a 1.7 GB archive that loads as a
5.8 GB image ([ci/hermetic/image.provenance.json](ci/hermetic/image.provenance.json)).

`build-image.sh` writes the digest of the image it built to
`ci/hermetic/image.digest`. The committed image has been rebuilt to the same
digest on one host only ([ci/hermetic/README.md](ci/hermetic/README.md)), so a
build on your machine can give a different digest. That file then shows as
changed, and validation refuses a checkout with unstaged changes, through
`make validate` and `./scripts/validate.rs` alike. To validate with the image
you built, stage the file without committing it (this does nothing when the
digest did not change):

```bash
git add ci/hermetic/image.digest
```

The dirty-tree check reads only unstaged and untracked files, so it then lets
the run start, with your image instead of the committed one. That run reports
itself as not commit-anchored, and its record is marked dirty: it checks your
tree, and it is no record for the commit. Do not commit the file: the closing
line of `build-image.sh` about committing it is for a deliberate change of the
pinned image. When the run ends, unstage it with
`git restore --staged ci/hermetic/image.digest`, so that a later `git commit`
cannot carry it. Keep the change in the file itself: it names the image you
built, and the next run needs it, staged again the same way.

## Quick Start

Run a command deterministically by placing `hermit run --` before it:

```bash
hermit run -- /bin/echo hello
```

The `--` separator is recommended so arguments beginning with `-` are passed to
the guest. The command above prints `hello` and exits with the guest's status.

Hermit's current defaults are strict and deterministic. `--strict` asks for
those defaults and also requires every input of the run on the command line: it
refuses a run that would take its virtual-time epoch from the host clock, so
pass `--epoch` (or set `HERMIT_EPOCH`):

```bash
hermit run --strict --epoch=2026-01-01T00:00:00Z -- /bin/echo hello
```

Without `--strict`, a run without `--epoch` captures the current host time as
its epoch and records it, so it can be rerun. See the
[date example](examples/README.md#examples).

### Execution Backends

A *backend* is the low-level mechanism Hermit uses to observe and control a
running guest — how it intercepts the program's system calls and CPU events.
Different backends make different trade-offs in speed, host requirements, and
which programs they support, which is why there is more than one. The default
`ptrace` backend needs no special setup and is the most thoroughly tested; the
rest are experimental or specialized. If you are just getting started, use the
default and skip the rest of this section. See [Architecture](#architecture)
for how a backend fits into the whole system.

The core Hermit executable accepts `--backend=ptrace|liteinst|in-guest-trap|kvm`
as a global option before the subcommand. Backend scope is command-specific:
KVM also supports `analyze` and `bisect`, which launch `run` trials;
unsupported combinations fail closed. Omitting the option selects `ptrace`,
preserving the existing behavior:

```bash
hermit --backend=ptrace run -- /bin/echo hello
```

Backend selection fails closed. Hermit never substitutes ptrace after an
explicit backend request. LiteInst is experimental and runs Detcore inside the
guest for dynamically linked Linux x86-64 programs. It needs the optional
`liteinst` CLI feature; a build without it refuses `--backend=liteinst`. Build
the in-guest runtime beside the Hermit executable, or name it with
`HERMIT_LITEINST_TOOL_RUNTIME`:

```bash
cargo build --locked -p hermit-run --features liteinst --bin hermit
cargo build --locked -p detcore-liteinst
./target/debug/hermit --backend=liteinst run --max-timeslice=disabled -- /bin/echo hello
```

Hermit preloads `libdetcore_liteinst.so` into the guest. Its constructor
installs Detcore's `Tool` in the guest process before the program's `main`;
Detcore's global state stays in Hermit and is reached over a socket. No ptrace
tracer sits on the system-call path. Hermit refuses a runtime library that does
not register its constructor, rather than run the guest unmonitored. The dynamic
loader, the C library's initialization and the constructors of the program's
own shared libraries run before the constructor and are not monitored.

The in-guest runtime cannot deliver Detcore's preemption timer yet, so Hermit
refuses the run unless `--max-timeslice=disabled` is given. It also refuses
`--verify`, `--timeout`, `--skid-margin` and `--gdbserver`, and guest programs
it cannot monitor: statically linked, set-user-ID or non-x86-64 programs, programs with a `DT_PREINIT_ARRAY`, and
anything other than a regular file. A guest may `fork`, and `vfork` runs as a copying fork; creating
a thread and `exec` are not supported yet. The default Hermit namespace path is
supported; `--no-namespace` remains an explicit option for trusted guests.

`--backend=in-guest-trap` is the same in-guest runtime with syscall site
patching off: no syscall site is rewritten, and every trapped syscall reaches
Detcore through the seccomp `SIGSYS` fallback. Hermit sets
`REVERIE_LITEINST_SITE_PATCHING=0` in the guest's environment itself and refuses
(exit 122) a run whose environment sets that variable to anything else; select
`--backend=liteinst` to patch syscall sites. Because a constructor of one of the
program's own shared libraries runs before the runtime's and could change that
variable, every guest process image also compares the settings its runtime
actually captured (site patching off, statistics collected) with Hermit's
request, which reaches it over the coordinator connection, and refuses to run
the program when they differ; and Hermit refuses (exit 122) any in-guest-trap
run whose LiteInst statistics report a patched or candidate site, or that no
guest process reported. It has the same feature, prerequisites and refusals as `liteinst`, and its
run summary's dispatch record is named `in-guest-trap` and reports no patched
site.

DynamoRIO has its own static frontend and runtime packaging in
[hermit-dynamorio](https://github.com/rrnewton/hermit-dynamorio). SaBRe and
e9patch are owned by
[hermit-3rdparty-patching](https://github.com/rrnewton/hermit-3rdparty-patching).
Use those repositories' maintained build and validation instructions. These
backends are unavailable in the core CLI and installer; the core never
substitutes a different runtime for an explicit backend request. KVM requires
read-write `/dev/kvm` access plus its guest-kernel Linux ABI, and an unlimited
address-space limit (`ulimit -v`): it reserves 3 GiB of host address space for
every guest process, plus 3 GiB for each exec in flight, and Hermit refuses to
start it (exit 122) under a finite `RLIMIT_AS`. Bound its memory with a cgroup
(`memory.max`) instead.

SaBRe and e9patch preprocessing are **archived** since 2026-10-25. Their
compatibility corpus and packaging belong to the patching repository.

SaBRe's measured post-0.2 `Stripped` envelope, build instructions, and explicit
unsupported cases are documented in
[SaBRe backend compatibility](docs/SABRE_COMPATIBILITY.md).

The experimental `e9patch` selection is intentionally a hybrid backend. At
startup it loads or generates the main ELF's cached instruction map, then runs
`e9tool -O0` with exact file-offset matches to install semantics-preserving
trampolines at every candidate offset that e9tool recovers as an instruction.
The conservative optimizer setting avoids known multi-class rewrite failures.
The linear scan can include embedded data, so Hermit reports candidate and
recovered counts separately. Partial e9tool coverage fails closed. Hermit does
not enable e9patch's B0 fallback because it reserves SIGILL and changes guest
signal semantics. The rewritten ELF still runs through Detcore's ptrace backend,
which executes the original instructions and covers trapped events in shared
libraries, the vDSO, and dynamic code. Raw `RDRAND`, `RDSEED`, and TSX in code
remain unsupported even when present in the offline map because this initial
integration installs empty trampolines. Privilege-bearing executables fail
closed rather than losing set-ID or file-capability semantics. This
establishes the cached-rewrite pipeline but does not yet reduce ptrace events.
The workspace installation package includes `rsrcs/e9tool`; no separate install
is needed when using that package. For a custom installation, put `e9tool` in
`PATH` or set `HERMIT_E9TOOL` to its executable.
Non-ELF entrypoints, including shebang scripts, skip preprocessing and run
through the ptrace correctness path.

A quick determinism check is to run the same virtual random-data read twice:

```bash
hermit run -- /bin/sh -c 'od -An -N8 -tx1 /dev/urandom'
hermit run -- /bin/sh -c 'od -An -N8 -tx1 /dev/urandom'
```

Both invocations should print the same bytes when the command, inputs, and
Hermit configuration are unchanged.

## Compatibility

The [compatibility tracker](https://hermetic-infra.org/compatibility/latest/)
records results for specific workloads, execution backends, and modes. A
passing version probe does not establish support for an application's other
workflows. Check the recorded command and configuration, then test the workload
you depend on. Run and record/replay have different compatibility limits.

The [test selection scorecard](SCORECARD.md) lists applicable combinations and
which ones the full regression suite selects; it is not a pass/fail report.
For a larger example, the
[QEMU boot guide](docs/QEMU_BOOT.md) describes deterministic and relaxed Linux
boot configurations and their limits.

## Key Workflows

| Goal | Command | Status |
| --- | --- | --- |
| Deterministic execution | `hermit run -- PROGRAM ARGS...` | Default and recommended mode |
| Verify two executions | `hermit run --verify -- PROGRAM` | Runs the `Stripped` diagnostic over output, status, and selected logs; not strict determinism |
| Explore schedules | `hermit run --chaos --sched-seed=N -- PROGRAM` | Seeded, reproducible schedule variation |
| Record an execution | `hermit record start -- PROGRAM ARGS...` | Experimental |
| Replay the latest recording | `hermit replay --autopilot` | Experimental |
| Diagnose a concurrency failure | `hermit analyze --search -- PROGRAM` | Advanced, may run the guest many times |

A minimal record/replay session is:

```bash
hermit record start -- /bin/echo recorded
hermit replay --autopilot
```

Recordings are stored in `$XDG_CACHE_HOME/hermit`, normally `~/.cache/hermit`.
Use `--data-dir=DIR` or `HERMIT_DATA_DIR` to select another directory.

### Debug Adapter Protocol

Hermit can be debugged with GDB and, through the `hermit-dap` adapter, from
Debug Adapter Protocol clients such as editors and
[Dapper](https://github.com/facebookexperimental/dapper). On a recording, the
adapter supports reverse execution (`stepBack` and `reverseContinue`):

```bash
cargo build -p hermit-run --bin hermit --bin hermit-dap
target/debug/hermit record start -- ./program
target/debug/hermit replay --dap-listen=4711  # a DAP client attaches to 127.0.0.1:4711
```

[DEBUGGING.md](DEBUGGING.md) covers GDB, `hermit-dap`, reverse execution,
driving a session with Dapper, the state of VS Code support, and the
adapter's tests.

### Chaos Mode Demonstration

The `order_violation` guest reads shared state without ensuring that another
thread has published it. Build Hermit and the guest, then run the default
deterministic schedule twice. The first command rebuilds `target/release/hermit`,
which `target/install_pkg/hermit` links to, with default first-party features:

```bash
cargo build --release -p hermit-run --bin hermit
mkdir -p target/chaos-demo
cc -std=c11 -O2 -pthread tests/chaos/order_violation.c \
  -o target/chaos-demo/order-violation

for run in 1 2; do
  target/release/hermit run --max-timeslice=disabled -- \
    ./target/chaos-demo/order-violation
done
```

Both runs print `Hello world!`. Chaos mode explores other deterministic
schedules; this bounded search reports the guest status for each seed:

```bash
for seed in {0..15}; do
  target/release/hermit run --chaos --sched-heuristic=random \
    --max-timeslice=disabled --seed="$seed" -- \
    ./target/chaos-demo/order-violation
  printf 'seed=%s status=%s\n' "$seed" "$?"
done
```

With this Hermit revision and guest, seed 9 prints
`ERROR! global_str is null at use.` and exits 1. Repeating the exact command
reproduces the same failure:

```bash
target/release/hermit run --chaos --sched-heuristic=random \
  --max-timeslice=disabled --seed=9 -- \
  ./target/chaos-demo/order-violation
```

The seed identifies a schedule for a particular Hermit build, guest binary,
and configuration. Keep all three fixed when reproducing a failure. This demo
disables PMU preemption and relies on thread and syscall scheduling points, so
it also works on hosts without accessible performance counters.

Record/replay is less broadly compatible than deterministic `run` mode. Keep
the recording directory, executable, inputs, environment, and Hermit revision
unchanged between phases.

Hermit presents deterministic mount identities in `/proc/*/mountinfo` and the
matching `mnt_id` fields in `/proc/*/fdinfo/*`. Mount topology, stacking order,
and non-identity Linux fields remain visible; Hermit-owned temporary roots are
rewritten only when their source object has been proved. The `scm_fds` fdinfo
field passes through because it is the socket's queued-descriptor count, not a
host-assigned identity. With `run --no-namespace`, Hermit snapshots the live
mount-ID order on first use and refuses if that order changes during the run,
rather than applying an identity map to a different host mount-ID layout. A
chroot may expose an order-preserving subset of a captured mount table; those
rows retain their positions in the captured identity order, including gaps.
If a new mount namespace exposes a mount ID absent from the captured order, a
mountinfo read refuses instead of assigning a plausible but unproved identity.

## Performance

Hermit's deterministic ptrace backend should generally be budgeted at roughly
3-6x native wall-clock time. This is a planning range, not a benchmark promise:
overhead varies with syscall frequency, thread count, PMU availability, and the
amount of scheduling and logging enabled.

`--strict` uses the normal deterministic defaults and has the same performance
profile as a default run. Chaos, verify, record/replay, and analyze modes may
perform multiple executions or retain additional events, so their total cost
can be higher. Benchmark your actual workload on the deployment CPU and kernel.

## Architecture

Hermit has three main layers:

1. The `hermit` CLI validates configuration and creates the guest namespaces,
   mounts, environment, and process tree.
2. Reverie uses ptrace and seccomp-assisted interception to stop and resume the
   guest around subscribed syscalls and CPU events.
3. Detcore applies deterministic policy: it virtualizes selected results,
   serializes threads, models resources and logical time, and records or
   replays external inputs.

Linux still performs most operations. Hermit is a determinization layer, not a
replacement kernel or sandbox. See the [architecture guide](docs/ARCHITECTURE.md)
for the event lifecycle, state ownership, scheduler, resource model, virtual
time, and record/replay design.

## Troubleshooting

Hosts and container runtimes commonly block namespaces, ptrace, seccomp, or
`perf_event_open`. Start with:

```bash
hermit run --namespace-only -- /bin/true
hermit --log=info run --strace-only -- /bin/true
```

If a sandbox denies a writable proc mount, Hermit retries it read-only and
prints a warning after setup. Reads still work, but guest writes to procfs
may fail with `EROFS`. Recordings retain the observed proc mode; replay warns
if its mode differs. Older recordings without this information remain readable.

These are diagnostic modes and do not provide normal determinism. The
[User Guide](docs/USER_GUIDE.md#troubleshooting) covers host setup, PMU access,
program visibility, hangs, verification differences, and record/replay. The
[Error Catalog](docs/ERROR_CATALOG.md) maps stable error text to causes and
fixes.

## Contributing

Focused contributions are welcome. Before opening a pull request:

1. Fork the repository and create a branch from `main`.
2. Add a focused regression test for behavior changes.
3. Keep generated manifests and documentation consistent with the source.
4. Run formatting and the broadest tests your Linux host supports:

   ```bash
   ./scripts/cargo-fmt-pinned.rs --all -- --check
   cargo test -p AFFECTED_PACKAGE
   cargo test --workspace
   ```

5. Document host-dependent skips or failures instead of weakening the test.

Not every x86-64 Linux machine can run every Hermit test: PMU counters, CPUID
faulting, `perf_event_open` permissions, and user/mount namespaces each gate
different test groups, so results differ across bare metal, VMs, containers, and
WSL. Before reporting an environment-related failure, see
[Testing Environments](docs/TESTING_ENVIRONMENTS.md) for the support matrix, the
list of hardware-sensitive tests, expected failure signatures, and a copy-paste
diagnostic and bug-report procedure.

See [CONTRIBUTING.md](CONTRIBUTING.md) for the pull-request, CLA, issue, style,
and licensing guidelines.

## More Documentation

- [Compatibility results](https://hermetic-infra.org/compatibility/latest/):
  measured outcomes by workload, backend, and mode.
- [Test selection scorecard](SCORECARD.md): applicable combinations and selection
  for the full regression suite.
- [User Guide](docs/USER_GUIDE.md): modes, flags, examples, and troubleshooting.
- [Debugging](DEBUGGING.md): GDB, the `hermit-dap` Debug Adapter Protocol
  adapter, reverse execution on recordings, and editor support.
- [Architecture](docs/ARCHITECTURE.md): Reverie, Detcore, scheduling, time, and
  record/replay internals.
- [e9patch Compatibility](docs/E9PATCH_COMPATIBILITY.md): measured application
  envelope, preprocessing classifications, and known limits.
- [Error Catalog](docs/ERROR_CATALOG.md): errors, triggers, and remediations.
- [Per-test Hermit Code Coverage](docs/HERMIT_CODE_COVERAGE.md): measure and
  diff the Hermit/Detcore implementation paths exercised by a test.
- [Examples](examples/README.md): small programs demonstrating controlled
  nondeterminism.
- [License](LICENSE): BSD 3-Clause.
