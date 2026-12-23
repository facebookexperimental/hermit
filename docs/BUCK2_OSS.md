# Reproducing the OSS Buck2 build

The OSS Buck2 project is generated from Hermit's authoritative root
`Cargo.toml` and tracked `Cargo.lock`. Reverie remains a separately pinned
source cell, but both cells resolve third-party Rust crates through Hermit's
single generated graph. Generated Rust `BUCK` files and vendored crate sources
remain ignored because they can be regenerated.

## Prerequisites

- Git, and enough network access to reach `github.com`, `index.crates.io`,
  `static.rust-lang.org`, and the Buck2 GitHub release assets.
- `rustup`. The build compiler is pinned by `rust-toolchain.toml`
  (`1.100.0`, rustc 1.100.0 `0ef1bc386`); rustup installs it
  on first use. `components = ["clippy", "rustfmt"]` is part of that pin
  because rustup does not add them to a freshly installed pinned toolchain
  otherwise.
- `flock` (util-linux). The first Reindeer invocation on a cache builds
  under a lock.
- `rust-script` 0.36.0. Dependency regeneration runs one checked-in
  rust-script postprocessor that materializes Reverie DBT's native source tree;
  install the pinned version with
  `cargo install rust-script --version 0.36.0 --locked`.
- The open-source [DotSlash](https://dotslash-cli.com) launcher. **On a Meta
  host, see "On a Meta host" below — the `dotslash` already on `PATH` is a
  different program and will not work.**

## Steps

```sh
git clone --recursive https://github.com/rrnewton/hermit.git
cd hermit
./bootstrap/regenerate-rust-deps
./bootstrap/buck2 build \
    reverie//:reverie-ptrace \
    reverie//:reverie-rpc-transport \
    reverie//:reverie-liteinst \
    reverie//:reverie-kvm
./bootstrap/buck2 build --keep-going shim//third-party/rust/...
./bootstrap/buck2 build //hermit-cli:hermit
```

If you already have a checkout, `git submodule update --init --recursive`
replaces the `--recursive` in the clone.

`//hermit-cli:hermit` is the green gate. The complete generated third-party
target pattern is a diagnostic rather than a gate: it includes optional and
non-host platform targets that the default Hermit binary does not use.

## Shared BUCK files and the shim cell

The `BUCK`, `PACKAGE` and `.bzl` files outside `shim/` are byte-identical to
the ones Meta builds internally. The `shim` cell supplies open-source
definitions for every cell those files load from: `.buckconfig` aliases
`fbcode`, `fbcode_macros` and `fbsource` to it, so a load such as
`@fbcode//hermetic_infra/hermit/fb-only:release.bzl` reads
`shim/hermetic_infra/hermit/fb-only/release.bzl`. The shim's own build files
are named `BUCK.v2`: Buck reads `BUCK.v2` before `BUCK`, and the internal
build, which reads only `BUCK` and `TARGETS`, ignores them. Internally the root
`.buckconfig` is kept as `.buckconfig.oss` and exported under its public name.

The shim gives every `rust_library` and `rust_binary` without
`unittests = False` the implicit `<name>-unittest` test target that Meta's
build generates (27 targets), built from the same sources plus `test_srcs`.
Those targets evaluate under `buck2 targets //...`; their open-source build and
pass status are not yet established.

### What the open-source Buck build does not run

Where an internal macro wraps an internal-only test harness, the shim's
stand-in defines no target, so these do not run under the open-source Buck
build:

| Stand-in | Call sites | Not run here |
|---|---|---|
| `gated_test` | 5 | The host-capability gate wrappers around `detcore:detcore-unittest`, `detcore:tests_misc`, `detcore:tests_parallelism`, `detcore:tests_time` and `hermit-cli:libhermit-unittest`; the wrapped tests themselves are defined here. |
| `hermit_integration_tests` | 1 | hermit-cli's validation-node integration family; its 149 test crates (`hermit-cli/tests/*.rs`) run under Cargo. |
| `lit_unittest` | 86 | Every lit test: 85 targets in `detcore/tests/lit` (the shell `.test` and scheduler-strategy scripts, the C, Rust and Go guests, and the per-directory `.lit` suites) and `hermit-cli:test_record_with_gdb_smoke`. The shim carries no lit runner. |
| `record_c_workloads` | 2 | The 50 record-and-replay C workload targets. |
| `wrap_test_suite` | 1 | The upstream rr test-suite wrapper (296 targets). |
| `excluded_paths_test` | 1 | The internal import-exclusion check, which has no meaning in this tree. |
| `go_binary` | 1 | `detcore/tests/lit:hello_world_go_main`, the Go lit guest. The open-source build configures no Go toolchain. |

The table covers Hermit's packages.
Reverie's stand-ins `gated_test`, `excluded_paths_test` and
`downstream_source_exports` (`shim/hermetic_infra/reverie/fb-only/defs.bzl`)
also define no target. With Reverie at c3f8de29 or later, Reverie's BUCK files
evaluate in this tree.

The root package's `backend-abstraction-repository`,
`cargo-lock-repository` and `oss-release-values-stand-in` are marked
`broken-in-oss`; they feed internal contract checks. This tree runs the backend-abstraction check as
`scripts/check-detcore-backend-abstraction.sh` and checks the stand-in
`release.bzl` values with `scripts/check-reverie-pin.rs`.

## Shadow release parity

The feature-complete release target is shadow-only: Cargo remains the
authoritative binary and install/resource producer. First build the Cargo
release with first-party LiteInst and the revision stamped; the wrapper
requires the Cargo binary to name the 12-character `HEAD` revision, and only a
stamped build embeds one. `scripts/release-path-remap.sh` maps `CARGO_HOME`
and the toolchain's rust-src out of the source paths rustc embeds in the
outputs of the cargo build it wraps, so the hermit binary does not depend on
where either lives, and `check` refuses a binary that still carries one. It
does not reach the LiteInst runtime that `stage-detcore-liteinst` builds next:
that factory refuses caller path remapping by name, so the staged runtime
keeps its build paths:

```sh
HERMIT_STAMP_GIT_SHA=1 scripts/release-path-remap.sh run \
  cargo build --release --workspace --features hermit-run/liteinst
scripts/release-path-remap.sh check target/release/hermit
target/release/stage-detcore-liteinst --source-copy target
```

Then invoke the guarded wrapper with explicit absolute paths:

```sh
./scripts/build-buck-release.rs \
  --dotslash /absolute/path/to/public/dotslash \
  --cargo-binary "$PWD/target/release/hermit" \
  --install-bundle "$PWD/target/install_pkg" \
  --safehermit /absolute/path/to/safehermit
```

The wrapper always regenerates dependencies, refuses missing release metadata
inside Rust compilation, resolves Buck through the supplied public DotSlash
launcher, and records hashes for DotSlash, the Buck descriptor, resolved Buck
executable, generated graph, binaries, resources, the `liblzma.so.5` link
input, and the exact libunwind closure. On minimal CI hosts the driver resolves
and validates the runtime SONAME without requiring the unversioned development-package
symlink. It copies the canonical ELF bytes into a content-addressed package
under `ignored/buck2-link-inputs/`, supplies that package as an explicit Buck
dependency, and retains the source path, hash, and target label. Before
building it also snapshots the canonical `libunwind-ptrace.a`,
`libunwind-x86_64.so.8`, and transitive `libunwind.so.8` as one
content-addressed declared Buck package. Their archive/ELF type, SONAME,
DT_NEEDED closure, hashes, copied bytes, package text, and exact no-extra-file
population are reverified. Exactly two DT_NEEDED profiles are accepted, and
both libraries must match the same one: the narrow profile (libc and the
loader beside the libunwind pair, as on CentOS) and the lzma profile, which
adds `liblzma.so.5` to each library for Ubuntu's MiniDebugInfo support. Like
libc, `liblzma.so.5` is a host base library rather than part of the copied
closure; the declared link input above binds that SONAME's build-time bytes,
not the copy the loader resolves at run time. The package text records which
profile matched. The release executable carries only the reviewed
two-component relative DT_RPATH for direct `target/{ci,release}` use and the
published E2E layout; DT_RUNPATH, absolute, empty, and ambient components
refuse. Both shared libraries are immutable regular files under
`rsrcs/hermit-runtime`, are covered by the resource manifest, and are bound in
the typed receipt. Before DotSlash's first probe it snapshots the launcher
into the exclusive evidence tree with stable before/copy/after hashes, uses
only that snapshot, and re-verifies it before the final receipt. Deleting or
changing the caller path cannot change the run. The wrapper likewise snapshots
the DotSlash descriptor and resolved Buck executable, then invokes only the
snapshotted Buck binary for version, build, and log decoding. Before any Cargo
probe it snapshots the caller's binary and complete install bundle into the
exclusive evidence directory. Every subsequent probe, comparison, and receipt
fact uses that tested snapshot, never the mutable caller paths. The
Buck candidate's bundle is published separately from the caller's pre-overlay
install tree, and the two complete resource manifests must be byte-identical,
so any change to that tree between the two publications is refused. Before the first probe the
wrapper also snapshots the
reviewed `ROOT/bin/safehermit` plus its required
`ROOT/scripts/bounded-run-space` companion into the evidence tree, executes
only that copy, and re-verifies both tool hashes before the final receipt. The
named Cargo and Buck version, help, and host-capability outputs are retained;
receipt recomputation typed-decodes both version/host reports, compares the
help bytes exactly, and typed-decodes and compares both candidates' ptrace run
and record reports again. It also replays retained Buck event/stdout/shell-exit
semantics, re-runs the snapshotted Buck log summary, and requires exactly the
ten named candidate invocations with applied wall/cgroup safehermit reports.
The shadow runs no DBT guest. It used to run the official DBT parity matrix
under both binaries and require equal result rows with the timing column
removed; slice S13 of https://github.com/rrnewton/hermit/issues/3301 removed
that leg. Nothing automated ran it: the nightly workflow runs only the
driver's tests and its flag modes, and the validation DAG runs only
`--validate-dag-build` and `--validate-dag-install`. Of the matrix's 28 cases,
26 are CI-enabled DBT verify cells of the c-programs and system-utils
manifests. `io_uring_fallback` is a CI-enabled DBT custom cell (three
`--strict` runs that must repeat identically) while
https://github.com/rrnewton/reverie/issues/764 keeps its DBT verify cell out
of CI. `pthread_lifecycle` stays DBT-disabled; the matrix recorded it as a gap
and never passed it either. The `./scripts/validate.rs --buck-release` opt-in
(see [Validate DAG opt-in](#validate-dag-opt-in)) runs every E2E cell, those
DBT cells included, against the Buck release binary. The final receipt schema
is `hermit-buck-shadow-parity/v3`; a v2 receipt, which carried the matrix
facts, is refused.
The generated Buck graph has stable hashes immediately before/after the build
and at receipt time. The canonical host liblzma input remains guarded the same
way, while the link action consumes the separately verified content-addressed
copy as a declared source input. The final receipt has a closed
typed schema: unknown, duplicate, missing, mutated, or non-recomputable semantic
facts refuse. It publishes separate Cargo and Buck bundles only under
`ignored/buck2-phase1/`; it never writes the authoritative
`target/ci/hermit-strict` or E2E artifact pointer. A pass requires equal build
records and backend inventories, compatible ELF contracts, and canonical
ptrace strict-verify and record/replay evidence through `safehermit`. Buck
event evidence is retained as `.json-lines.gz` and must decode through
`buck2 log summary` before the wrapper can pass.

### Virtual-time scope

The fixed-epoch clock trajectory gate establishes Cargo-versus-Buck parity for
the ptrace backend only. It runs `tests/c/clock_exec_continuity.c` under
`--backend ptrace` with a pinned `--epoch` and timeslice, and requires
byte-identical trajectories and exactly equal strict reports, virtual time
included. It is not evidence of virtual-time parity between backends, and it
says nothing about DBT or KVM virtual time:

- The shadow runs no DBT guest. In validation, the DBT verify cell
  `system-utils/clock-determinism` runs the simpler
  `tests/c/clock_determinism.c` fixture as a repeatability contract within the
  DBT backend.
- The shadow runs no KVM guest. In validation, the KVM verify cell
  `system-utils/proc-uptime` reads `/proc/uptime` and checks repeatability. It
  does not exercise `sysinfo(2)`, exec or thread continuity, or an exact
  trajectory.
- The `system-utils/clock-exec-continuity` manifest cell enables verify mode
  on ptrace only. DBT and KVM stay disabled until their post-exec clock paths
  are qualified against the ptrace baseline.

A cross-backend virtual-time claim needs that coverage first: the same pinned
trajectory run on each backend, with a comparator that defines what must be
equal between backends.

## Public nightly evidence and the full-parity boundary

`.github/workflows/buck2-oss-nightly.yml` is schedule/manual only and has
read-only repository permission. The original 120-minute `oss-buck2` job still
owns dependency regeneration, the four Reverie targets, the third-party
diagnostic, and `//hermit-cli:hermit`. A separate independent supplemental job
installs `rust-script` into an isolated `CARGO_HOME`, binds `PATH` to that exact
executable, runs the release driver's unit/refusal tests, and builds
`//hermit-cli:hermit-release` with explicit version, date, 12-character Hermit
SHA, and 40-character Reverie pin metadata.
The step retains a recognized `.json-lines.gz` Buck event log, decodes its
summary, and reconciles it with the retained `--show-output` stdout. The
reviewed success contract is: shell exit zero; exactly one completed CommandEnd;
exactly one Result with zero errors and the canonical release target; and
exactly one executable output path named by stdout whose canonical realpath is
under the checkout's `buck-out/`, ends in the measured configured-target layout
`hermit-cli/___hermit-release__/hermit`, and is an executable x86_64 ELF.
Every Buck build these tools run passes `--no-remote-cache`, and the checkout
configures no remote execution. The reconciler also counts each executed
action's `execution_kind` from the event log. It accepts only the local kinds
(`local`, `simple`, `deferred`, `local_dep_file`, `local_worker`,
`local_action_cache`) and refuses any remote, remote-cache, or unknown kind.
The per-kind counts are recorded in the receipt, so a daemon that reused
every result (no actions) is distinguishable from a local rebuild.
The census is corroboration, not the guarantee. A result the daemon reuses from
memory emits no action event at all. A `local_dep_file` or `local_action_cache`
hit can serve an output whose cached entry records it as produced remotely
(`was_produced_locally = false`). "Built locally" therefore rests on
`--no-remote-cache` and on the absence of any remote-execution configuration.
The event census confirms that nothing it can see contradicts this.
Measured at Hermit commit 10906a288 with the pinned Buck2, every build passing
`--no-remote-cache`:

| Build | Actions executed | Wall time |
| --- | --- | --- |
| Slot checkout, first build at a new stamp value | 2,213 (535 `local`, 373 `local_action_cache`, 1,305 `simple`) | 202 s |
| Same checkout, repeated twice | 0 each | about 0.1 s each |
| Same checkout, two concurrent builds after a stamp change | 12 and 0 | 68 s each |
| Fresh second checkout of the same tree | 2,220 (909 `local`, 1,311 `simple`) | 229 s |

No remote kind appeared in any build. Local reuse works within one checkout,
including between concurrent builds. Nothing is reused across checkouts,
because each checkout has its own `buck-out/` and daemon.
Before upload, a separate 10-second process-group-bounded CLI-only probe decodes
that candidate's typed `version --json` and requires the exact metadata and
`dbt`/`e9patch`/`sabre` feature facts. This rejects an executable decoy without
making a guest-execution or behavioral-parity claim.
Measured pinned-Buck logs serialize `CommandEnd.is_success=false` even for
successful builds: 21 retained builds that completed with zero errors and 1
that failed with one error all carried `false`. The field is retained and
explicitly labeled `advisory-known-inconsistent`; it is neither hidden nor used
to override the canonical Result/shell/output evidence. That reading is bound
to the measured Buck2 descriptor (`bootstrap/buck2` SHA-256
`40e4842f407f589acf80a40267764bea914dc4067b2faf330cc1c377080db35e`): under any
other descriptor a `false` flag is refused until the flag is re-measured. One portable Rust operation examines
every prospective regular artifact file through one stable read that returns
the raw bytes, filesystem identity, and digest. Event logs are decompressed
from those same captured raw bytes; the receipt and `SHA256SUMS` are derived
from that same map, and a deterministic pinned `tar`/`flate2` writer creates
the archive directly from the captured bytes. The operation decodes that
in-memory archive, requires exact member bytes and checksum semantics,
re-enumerates the source population, stable-reverifies every original
identity/hash, and only then atomically publishes the read-only archive and
sidecar receipt. There is no scanner-to-packager process boundary and no source
payload reread during packaging. Symlinks, special files, unsafe/non-UTF-8
names, credential markers, coherent manifest rewrites, and late files all
refuse. Non-green build/event evidence is still scanned and
packaged before the supplemental step propagates failure; scanner refusal
suppresses upload. `safe-to-upload` means secret-scan and artifact safety only,
never parity or pass; the typed evidence verdict controls step success. Shell
steps explicitly blank known token carriers, while
upload actions retain their Actions runtime authentication. The legacy
third-party artifact name and downloaded top-level `buck2-third-party.log`
payload are preserved. A second combined mode stable-reads and scans the log,
then materializes the exact historical two-file staging population (captured
`buck2-third-party.log` plus `SHA256SUMS`) directly from those bytes, verifies
the staged digest internally, and re-verifies the original identity before
success. No shell or second process reads a mutable scanner receipt/digest.
Only after that check may the legacy step print its final 200 diagnostic lines,
preserving the historical log-output contract without printing unscanned content. The
immediate upload is a trusted Actions-step handoff: it assumes no malicious
same-user process rewrites read-only runner files between the final verification
and `upload-artifact`; the helper does not claim immutable consumption across
that process boundary.
The workflow checker exact-binds reviewed critical blocks. Its FNV hashes are
drift tripwires only; semantic validation and exhaustive mutation tests remain
the enforcement logic.
This supplemental job is release-build evidence only, not Cargo/Buck
behavioral-parity evidence and not a speedup claim.

A separate public full-parity job may call `build-buck-release.rs` only when
all of the following are available without repository secrets:

- the authoritative same-SHA Cargo release binary and complete
  `target/install_pkg` bundle;
- the public pinned DotSlash launcher and a source-controlled or
  content-addressed, independently reviewable public `safehermit` plus
  `bounded-run-space` execution bundle;
- delegated cgroup v2 controls needed by `safehermit` and `dagrun`, a real
  btrfs filesystem for the isolation contract, and accessible PMU retired-
  branch counters required by strict Hermit execution; and
- read-only repository permissions, public-network-only dependencies, a
  credential-marker scan before artifact publication, and no authoritative
  pointer or `target/ci/hermit-strict` writes.

That job is not currently enabled. There is no reviewed public
`safehermit`/`bounded-run-space` bundle; both currently live only in the private
parent workspace. GitHub-hosted Ubuntu runners also do not promise the required
btrfs mount, delegated cgroup controls, or PMU access. Copying private launcher
code into this repository, adding a PAT, silently substituting `timeout`, or
skipping hardware/isolation checks would weaken the validation contract.

Once an owner-reviewed public execution bundle is published with immutable
hashes, the supplemental job is mechanically runnable on a public self-hosted
runner labeled for x86_64 Linux, PMU access, btrfs quotas, and delegated cgroup
v2. It should use only `workflow_dispatch`/the reviewed schedule, retain
`permissions: contents: read`, set `persist-credentials: false`, verify the
bundle hashes before use, build the authoritative same-SHA Cargo artifacts,
and invoke the wrapper with absolute paths. Its first step must fail closed
with a retained prerequisite report unless PMU, btrfs quota/readback, cgroup
delegation, and passwordless bounded-run-space cleanup all work. Its last step
must run the same single-process captured-byte scan-and-package operation before
upload. Absence of a
runner or public bundle is `blocked`, never parity-green.

## Validate DAG opt-in

Ordinary validation keeps Cargo as its default release builder. Phase two adds
one explicit opt-in for the complete `full`, `portable-only`, and
`hosted-portable` plans:

```sh
./scripts/validate.rs portable-only \
  --buck-release /absolute/path/to/public/dotslash
```

The normal dev-hermit admission boundary still applies; this example documents
driver arguments rather than bypassing `ci-hub`. Buck mode is never inferred
from ambient environment.

A Buck-mode run tests a different binary. In Cargo mode every E2E cell runs
the debug `target/debug/hermit`, which has debug assertions and overflow
checks. In Buck mode the cells run the release `target/ci/hermit-strict`,
built with `-Cdebug-assertions=no -Coverflow-checks=no -Copt-level=3`. The
ledger row records this as `release_builder` (`cargo` or `buck`) and
`e2e_payload`, which gives the path, profile, and both check settings.

Every consumer reads `release_builder` and `e2e_payload` together. A row that
carries both keys names a builder only when the builder is `cargo` or `buck`
and `e2e_payload` equals exactly that builder's identity. A row that carries
neither key is a Cargo run only when it predates the pair: its
`schema_version` is an integer in 1 through 7 or 10, and it is either a
Reverie row (`repo` is `reverie` or `rrnewton/reverie`), which needs no date,
or a Hermit row (`repo` is `hermit`, `rrnewton/hermit`, absent or null) whose
`finished_at` is a valid `YYYY-MM-DDTHH:MM:SSZ` instant before
`2026-09-25T20:42:29Z`. Every other row, including one that carries only one
of the two keys or a null in either, names no builder, so it counts as neither
Cargo nor Buck evidence. `e2e_payload` is
still a label, not a measurement of the binary: it is a constant per builder,
and unit tests tie it to the checked-in sources that select the payload (the
release flag list in `shim/BUCK`, no check-class setting in `hermit-cli/BUCK`
or anywhere in the root `Cargo.toml`, no repository `.cargo/config`, and no
`RUSTFLAGS` or `CARGO_PROFILE_` in the validate DAG). It cannot see `RUSTFLAGS`,
`CARGO_ENCODED_RUSTFLAGS` or `CARGO_PROFILE_DEV_*` set in the environment, or
a Cargo config in an ancestor directory or `CARGO_HOME`. The DAG's three
release nodes do set `RUSTFLAGS`, inside `scripts/release-path-remap.sh`, so
that scan proves nothing about them; they do not build `target/validate/hermit`,
the e2e payload.

A Buck row is supplemental evidence only:

- It is never a cache hit for a Cargo request.
- A Buck request is never answered from the cache.
- Hermit's own receipt publication refuses it.
- Hermit neither appends its cells to the parent's compatibility series nor
  writes them back to the scorecard locally. When `ci-hub` launched the run,
  the parent's cell-ledger mirror refuses the finalized publication before
  any scorecard work, so the cells are not projected into the published
  scorecard either. They remain in the run's ledger row and retained
  artifacts.
- The parent reads the shared ledger through builder-aware consumers: the
  qualifying-receipt predicate requires the row to read as `cargo` under that
  same rule;
  failure obligations let a Buck red latch but never let Buck clean runs
  discharge one; the compatibility website excludes Buck rows under a named
  reason; timing baselines skip them. A parent without these would count a
  Buck `full` row as a full green, so the parent change lands before this
  one.

A red Buck row on the same tree still blocks Cargo cache reuse, because a
failure is a failure whichever builder produced the binary.
A missing launcher, malformed provenance, failed regeneration or build,
unreadable event log, unexpected target/output, non-x86_64 executable, or hash
mismatch refuses the run. None falls back to Cargo.

The network-capable host producer builds `//hermit-cli:hermit-release`, retains
its event/stdout/stderr and typed reconciliation under
`ignored/buck2-phase2/`, and publishes one content-addressed binary there. Both
the host and network-disabled pinned-root release nodes install that exact
verified binary at `target/ci/hermit-strict` and `target/release/hermit`, plus
the verified libunwind runtime closure at
`target/install_pkg/rsrcs/hermit-runtime`. Direct and published-bundle loader
probes explicitly remove `LD_LIBRARY_PATH`; the executable must resolve the
same content-bound libraries through its relative DT_RPATH. Direct release
consumers use the strict path; E2E consumers receive the same bytes and runtime
closure through the existing verified binary-plus-resource publisher. Cargo
still supplies the remaining complete backend resource bundle in both modes.
A runtime-only bundle's `install/` holds just that closure, so
`ci/run-with-hermit-e2e-artifact.sh --require-install` admits only a verified
`complete` kind rather than any bundle with an `install/` directory. The
publisher and verifier inventory every entry of a runtime closure, including
directories and special files, and refuse any special file in a complete
bundle, which its regular-file manifest could not bind.

### Buck as the E2E runner

A second, independent opt-in changes who runs the E2E cells, not which binary
they test:

```sh
./scripts/validate.rs full --e2e-runner buck-hybrid \
  --buck2 ~/.config/hermit/buck2.dotslash
```

`--e2e-runner` takes `cargo` (the default), `buck-local` (every cell runs on
this host) or `buck-hybrid` (cells routed to remote execution run there, the
rest locally). A Buck runner is accepted only for the complete `full` level,
never with `--only`, `--selected` or `--buck-release`, and only with `--buck2`
naming an absolute, executable, non-symlink file. That file is the host's own
Buck2 launcher. Remote execution needs an internal Buck2 build, whose DotSlash
descriptor is **never committed** to this repository: keep it outside the
checkout (for example `~/.config/hermit/buck2.dotslash`) and pass its path.
Nothing is inferred from ambient environment, and nothing falls back to Cargo.

The plan is the committed `full` plan with the `full-buck-e2e` label swapped
in (`buck_e2e_selection` in `ci/manifest-plan/src/validation_dag.rs`): the 16
Cargo E2E bucket nodes, the compatibility scorecard and the five nodes that
only fed them leave the plan, and `e2e.buck_stage`, `e2e.buck_cells`, one
`<bucket>_buck` import twin per bucket and `full-scorecard.compatibility_buck`
take their place. `e2e.buck_stage` (`ci/buck-e2e/validate-node --stage-only`)
builds the inputs Buck does not build yet with Cargo
(`ci/buck-e2e/stage --from-cargo`). It depends only on `pre.reverie_pin`, so it
runs beside `build.rust_scripts` and `setup.manifest_plan` instead of after
them; each uses its own Cargo profile directory. `e2e.buck_cells`
(`ci/buck-e2e/validate-node --cells-only`) waits for it, refuses before any
step unless `ci/buck-e2e/staged/SOURCE_SHA` names the checkout's `HEAD`,
regenerates the third-party rules, stages the remote-execution inputs for
`buck-hybrid`, and runs every cell with `-c hermit_e2e.hermit=staged`. Run
without an argument, `ci/buck-e2e/validate-node` does both in one process, as
before. Each twin then judges its bucket's rows with the same
`test-harness run` verdict as the Cargo bucket, reading them through
`E2E_IMPORT_RESULTS`.

One ordering difference follows. In the Cargo plan, eight nodes run before the
E2E buckets, directly or through `compatprep.fixtures`: `check.dbt_runtime_abi`,
`doc.doctests`, `doc.rustdoc`, `lint.clippy`, `test.detcore_unit`,
`test.hermit_unit`, `test.regular_crates` and `test.rr_suite_contract`. In the
Buck plan nothing waits for them. They still run, and a failure still fails the
validation, but the Buck cells no longer wait on them, so a failure among them
no longer stops the cells early.

The cells therefore test the Cargo-built validate-profile
`target/validate/hermit`: `ci/buck-e2e/stage --from-cargo` builds it on the
host in the checkout's `target/stage-hermit/`, beside its other Cargo builds,
and copies the binary to `target/validate/hermit`. It has the same features,
debug assertions and overflow checks as a Cargo-runner build; it differs only
in the DynamoRIO build paths `reverie-dbt` records as a fallback, since Hermit
finds that runtime through `install_pkg`. After its final Cargo invocation the
stager runs `target/validate/stage-detcore-liteinst --source-copy target` against
the explicit copied-source authority; supplied `--bundle` resources must already
carry the same ordinary-runtime qualification receipt. A bare Cargo installation
is incomplete until `target/release/stage-detcore-liteinst --source-copy target` succeeds.
The shadow command verifies that finalized caller installation before its initial
resource snapshot; it does not rebuild or substitute a runtime. The ledger row records `release_builder: cargo`,
the Cargo `e2e_payload` identity unchanged, and `e2e_runner` (`cargo`,
`buck-local` or `buck-hybrid`). A Buck-runner request is never answered from the
tree cache, and a Buck-runner row never answers a cargo request: the cache reads
`e2e_runner` as well as the payload. The host prerequisites below apply, and
`HERMIT_GIT_DEP_MIRRORS` must be set in the validation's environment when the
proxy refuses GitHub to Reindeer.

#### The stock public runner

The cell targets above speak the artifact protocol of Meta's internal test
runner: each expects per-test artifact directories and reports its outcome as
one JSON `test_done` record, exiting 0 for every harness outcome when those
directories are set. The stock `buck2 test` runner in a public Buck2 release
sets neither directory, so a raw cell target there never runs its cell: it
reports `test_done status="failed"` ("Tpx artifact dirs are not set") and
exits 1, and Buck records a failure. That failure is still never evidence
about the cell itself; use the twins below. Passing `-c hermit_e2e.stock_runner=true`
generates a shell-test twin of every cell, `:<slug>-stock` (and a
`:stock-local` suite), which runs `ci/buck-e2e/cell-stock.py` around the
unchanged `cell.sh`: the wrapper supplies a unique `artifacts_directory`,
maps the cell's JSON claim onto its exit code (0 pass, 1 fail, 3
host-inapplicable, 2 protocol error; the stock runner has no skip status, so a
host-inapplicable cell fails closed rather than passing), and refuses a pass
whose published `result.json` evidence is incomplete. Test-execution caching
is disabled for the twins; they execute on the local host of whatever
execution platform the public configuration selects (the public build has no
remote executor configured by default). Give each run a fresh artifact root,
so an ingest lists only that run's executions. Stage a bundle first
(`ci/buck-e2e/stage --from-cargo`), then:

```sh
RUN=$(mktemp -d)
buck2 test //ci/buck-e2e:c-programs-getcpu-verify-kvm-stock \
    -c hermit_e2e.stock_runner=true -c hermit_e2e.hermit=staged \
    -c "hermit_e2e.stock_artifact_root=$RUN/execution" --no-remote-cache
python3 - "$RUN/plan.json" <<'PY'
import json, sys
plan = json.load(open("ci/expected-e2e-plan.json"))
plan["cells"] = [
    c for c in plan["cells"]
    if (c["test"], c["mode"], c["backend"]) == ("c-programs/getcpu", "verify", "kvm")
]
json.dump(plan, open(sys.argv[1], "w"))
PY
python3 ci/buck-e2e/ingest.py --plan "$RUN/plan.json" --out "$RUN/import" \
    --local-artifacts "$RUN/execution" --local-listing
```

The plan passed to ingest must list exactly the cells that were run: ingest
refuses a plan cell with no execution and an execution outside the plan, so
the committed full plan only fits a run of every cell. The snippet above
narrows it to the one cell this example runs; widen the filter to match
whatever set of twins a larger run executes.

`--local-listing` lists executions from those artifact directories (run marker
plus `result.json`) instead of asking the internal result service, which a
public run does not have; the import directory then feeds
`test-harness run --import` exactly as an internal ingest does. On a host
without KVM, CPUID faulting or an exact branch counter, the cells needing
those capabilities fail closed with exit 3: select the twins for your host
(by backend or label) and read the exit-3 lines as capability gaps, not
product failures. The default target graph is unchanged without the `-c`
flag.

`scripts/validate.rs --buck-s0` drives this runner over the subset in
`ci/buck-e2e/subsets/s0.json`, in one DAG node (`ci/buck-e2e/validate-node`).
`--buck-s1` does the same for `ci/buck-e2e/subsets/s1.json`, which is s0 plus
the applications category. Its guests run the host's `git`, `ar`, `cc` and
`python3`, so the host needs them.
In place of `gate.manifest`, `gate.manifest_<name>` runs the staged Buck-built
harness's `test-harness validate --without-footprint-check` over the staged
source: every manifest audit `gate.manifest` runs, each printing what it
checked, except the generated test-footprint check, whose generator runs
`cargo metadata`. validate prints that check as NOT RUN.
The last node of each Buck-only run, `gate.no_cargo_<name>`, waits for every
import twin's recorded exit status instead of depending on the twins, so a
failed twin no longer skips it. Its verdict is whether any node, the twins
included, ran cargo. A twin killed at its wall or cancelled leaves no verdict:
it records the signal's exit status (143, 130 or 129) or, if killed by SIGKILL,
nothing. Under the default eager exit, a failed twin still cancels
it; run with `-k` when that verdict is needed whatever the twins say. `-k`
also sets `HERMIT_E2E_FAIL_FAST=0`, so every cell is judged.
The buck2 daemon, and every cell it runs, lives in the daemon's own systemd
scope, outside the node's cgroup, and buck2 clears each test's environment, so
dagrun's reap of the node does not reach the cells. The node therefore bounds
that scope itself (`ci/buck-e2e/daemon-bound.sh`): it stops any daemon already
running for the checkout (exit 1 if that `buck2 kill` fails or times out),
starts its own, sets the scope's `MemoryMax`, and watches its CPU. A breach of
either bound kills the scope and sends the node SIGTERM. The node stops at its
next command boundary (bash runs the trap when the foreground command returns;
the killed daemon fails a running buck2 client), so no later buck2 command in
the node starts an unbounded daemon. At every end (exit,
signal, or a breach) the node kills the scope with `cgroup.kill` after
`buck2 kill`. A host whose buck2 daemon has no
systemd scope cannot run `--buck-s0` or `--buck-s1`: the node exits 2 before any
cell runs.

The Buck-only run's buck2 reads only three kinds of configuration: this
commit's tracked buckconfig files, the buckconfig bundled into buck2 (the
prelude), and `ci/buck-e2e/stock-runner.buckconfig`.

Why: on a Meta host the internal `buck` wrapper rewrites
`~/.buckconfig.d/experiments_from_buck_start` from rollout state. buck2 would
otherwise load that file, `/etc/buckconfig.d/*`, `/etc/buckconfig` and
`~/.buckconfig.local`.

How the node enforces it (code in `ci/buck-e2e/buckconfig-sources.sh`, tested by
`ci/buck-e2e/test-buckconfig-sources.sh`, which `make lint-checks` runs):

- **Two knobs, in every form of the node, `--stage-only` included**, for every
  buck2 it runs, its daemon included:
  - `BUCK2_TEST_SKIP_DEFAULT_EXTERNAL_CONFIG=1` skips those four sources;
  - `BUCK2_TEST_EXTRA_EXTERNAL_CONFIG` adds `stock-runner.buckconfig`, which no
    other mode reads.

  buck2 labels both testing knobs; buck2's own open-source CI uses the first for
  the same reason. Any other `BUCK2_TEST_*` variable makes the node exit 2.
- **In every form, right after the knobs and before any buck2 runs**, it exits 2
  on:
  - a buck2 settings file (`.bucksettings.toml` or `.bucksettings.local.toml`)
    in HOME or at the checkout's root;
  - an untracked or linked `.buckconfig.local` or `.buckconfig.d` at the
    checkout's root. The shared action cache's link below is one: remove it
    from a checkout used for a Buck-only run.

  An untracked config at another cell's root (`shim/.buckconfig.local`, say) is
  caught only by the per-value check below.
- **In the forms that run cells** (no argument, `--cells-only`):
  - before the daemon starts, it writes each machine-local file's SHA-256 to
    `buck-invocations/buckconfig-external.tsv`;
  - after the bounded daemon starts, it writes the daemon's buckconfig for
    every cell, with where each value is defined, to
    `buck-invocations/buckconfig-effective.txt`;
  - it exits 2 before the stage or the cells unless that dump has values, every
    location line in it parses, every value comes from a file of HEAD (inside
    a submodule, the submodule's HEAD) with HEAD's bytes and no symlink on its
    path, from the bundled prelude, or from `stock-runner.buckconfig`, and both
    of that file's keys are defined there. HEAD's bytes are compared raw,
    ignoring any clean filter or `refs/replace` entry. A file in a nested
    repository is a file of HEAD only when HEAD records that repository as a
    submodule and the submodule is checked out at exactly the recorded commit.

  `--stage-only` starts no bounded daemon, so its buckconfig gets the knobs and
  the refusal above, but no dump and no per-value check.

`stock-runner.buckconfig` sets two keys:

- `[buck2_resource_control] status = if_available`: the daemon's systemd scope.
  Without a status key, buck2 follows a version gate that only a machine-local
  buckconfig sets, and with no gate it turns resource control off.
- `[buck2] sqlite_dep_file_state = false`: a restarted daemon must not serve
  actions from outputs an earlier run left behind.

The other Buck modes do not read that file.

What the run does not cover:

- the rest of the node's inherited environment, including other `BUCK2_*`
  variables;
- any later buck2 settings layer, which `buck2 audit config` does not show.
  Check for one at each buck2 pin bump.

Buck-only results from a commit without this configuration control are not
directly comparable with results from a commit that has it, whatever the date
of the run. Those runs took action suspension (`kill_and_retry`), clean-stale,
the restarter and persistent workers from the host's rollout file. Runs with
the control leave each at buck2's default.

## Host prerequisites for Buck validation

The Buck E2E flow (`shim/modes/stage-re-inputs`, `ci/buck-e2e/stage`, then
`ci/buck-e2e/run`) copies some host libraries and tools into its inputs rather
than building them. On CentOS Stream 9 or Fedora:

```sh
sudo dnf install -y libunwind-devel xz-devel cmake patchelf binutils podman
```

| Package | Needed by | For |
|---|---|---|
| `libunwind-devel` | `stage-re-inputs`, `stage` | the libunwind link inputs remote actions link against, and the runtime closure shipped beside the staged `hermit` |
| `xz-devel` | `stage-re-inputs` | `liblzma`, which `//hermit-cli:hermit-release` links on remote execution |
| `cmake` | `stage` | the host Cargo build of `reverie-dbt`, which builds DynamoRIO (remote actions use the pinned cmake wheel `stage-re-inputs` stages instead) |
| `patchelf` | `stage` | the `DT_RPATH` through which the staged `hermit` finds the libunwind closure beside it |
| `binutils` | `stage` | `strip` for the staged harness, and `readelf`, with which `ci/publish-hermit-e2e-artifact.sh` checks the staged `hermit`'s runtime closure |
| `podman` | `ci/buck-e2e/cell.sh` | privileged-lane, pinned-root-only and local DBT cells, which run inside `ci/hermetic/run-in-pinned-root.sh` exactly as the Cargo flow runs them |

Those cells also need the pinned root image: build it once with
`ci/hermetic/build-image.sh`. Without it they fail with `pinned-root image
unavailable`; they never fall back to running on the host. A missing package
stops `stage-re-inputs` or `stage` before anything is built, with a message
naming the package; nothing downloads a substitute. `stage-re-inputs`
downloads its pinned cmake wheel from `files.pythonhosted.org`, so on a Meta
host run it under `with-proxy`.

## On a Meta host

A Meta devserver needs the following, which the steps above do not mention. All
are host facts rather than repository defects; a machine with direct internet
access and no internal `dotslash` needs none of them.

**Every network-touching command needs `with-proxy`** — the clone, the
crates.io index fetch, the Buck2 release download, and any rustup toolchain
install.

**`/usr/bin/dotslash` is the internal DotSlash2 and cannot read this
descriptor.** `./bootstrap/buck2` fails with:

```
dotslash error: problem with .../bootstrap/buck2
caused by: failed to parse DotSlash file
caused by: missing field `scheme`
```

That is a launcher-dialect difference, not a defect in the pin. Internal
descriptors carry a per-platform `scheme` field (for example `"scheme": "cas"`)
and slash-form platform keys (`linux/x86_64`); the public schema has neither,
using `providers[].url` and hyphen-form keys (`linux-x86_64`). Fetch a public
launcher and invoke it explicitly rather than putting it on `PATH`, so nothing
internal is shadowed:

Unpack it **outside** the checkout, so it does not show up as untracked files:

```sh
mkdir -p ~/.local/dotslash && cd ~/.local/dotslash
with-proxy curl -sSL -o ds.tgz \
  https://github.com/facebook/dotslash/releases/download/v0.5.9/dotslash-linux-musl.x86_64.v0.5.9.tar.gz
tar xzf ds.tgz && rm ds.tgz     # yields ~/.local/dotslash/dotslash
cd -
with-proxy ~/.local/dotslash/dotslash ./bootstrap/buck2 build reverie//:reverie-ptrace
```

**`regenerate-rust-deps` needs two Cargo environment variables.** Without the
first, the pinned Reindeer's bundled libcurl does not find the system CA bundle
and fails with `[60] SSL peer certificate ... unable to get local issuer
certificate`, even though system `curl` reaches `index.crates.io` normally.
Without the second it fails with `[7] CONNECT tunnel failed, response 407`,
because the host's `~/.cargo/config.toml` sets `proxy = "fwdproxy:8080"` with
no URL scheme:

```sh
CARGO_HTTP_CAINFO=/etc/pki/tls/certs/ca-bundle.crt \
CARGO_HTTP_PROXY=http://fwdproxy:8080 \
  ./bootstrap/regenerate-rust-deps
```

**A proxy that refuses `github.com` to the build needs local git mirrors.**
`Cargo.lock` locks some crates to git commits (`rust-shed`, `reverie` and
`agent-utils` today), and Reindeer's Cargo fetches them from GitHub even when the
host's `~/.cargo/git` already holds them. If the proxy refuses that fetch
(`CONNECT tunnel failed, response 403`), mirror each source with whatever
route does reach GitHub, then point `HERMIT_GIT_DEP_MIRRORS` at the directory:

```sh
mirrors=~/.cache/hermit-git-mirrors
mkdir -p "$mirrors"
for url in $(sed -n 's/^source = "git+\([^?#"]*\).*/\1/p' Cargo.lock | sort -u); do
  name=${url##*/}
  with-proxy git clone --mirror "$url" "$mirrors/${name%.git}.git"
done
HERMIT_GIT_DEP_MIRRORS=$mirrors \
CARGO_HTTP_CAINFO=/etc/pki/tls/certs/ca-bundle.crt \
CARGO_HTTP_PROXY=http://fwdproxy:8080 \
  ./bootstrap/regenerate-rust-deps
```

Each mirror is named after its URL's last component without `.git`, plus
`.git`. Once the variable is set, every git source must come from it:
`regenerate-rust-deps` refuses a missing mirror, or one that lacks a commit
`Cargo.lock` pins, before Reindeer runs, and prints the `git clone` or `git
fetch` that fixes it. Because each source is pinned to a commit, a mirror
changes only where the objects come from, never what is built. After a
`Cargo.lock` change, `git -C <mirror> fetch` brings a mirror up to date.

The recursive submodule fetch has the same problem one level down, and
`HERMIT_GIT_DEP_MIRRORS` does not cover it: `git clone --recursive` (or
`git submodule update --init --recursive`) also fetches the `agent-utils`
submodule's nested submodules — `ext/minibeads`
(`https://github.com/rrnewton/minibeads`) and, inside it, `beads` and
`.claude_template` (relative `../beads` and `../claude_template`,
resolving to `https://github.com/rrnewton/beads` and
`https://github.com/rrnewton/claude_template`). Where `github.com` is
refused, mirror those three into the same directory and rewrite their
URLs *before* the recursive fetch:

```sh
for name in minibeads beads claude_template; do
  with-proxy git clone --mirror "https://github.com/rrnewton/$name" "$mirrors/$name.git"
  git config --global "url.$mirrors/$name.git.insteadOf" "https://github.com/rrnewton/$name"
done
git -c protocol.file.allow=always submodule update --init --recursive
```

Without the rewrites the recursive fetch fails on the nested submodules
even when every Cargo git dependency is mirrored.

## Pinned versions

The wrappers use immutable versions rather than live branch tips:

- Buck2 release `2026-08-01`, through Buck2's upstream DotSlash descriptor with
  a BLAKE3 digest and size for each supported platform. The descriptor's size
  and digest describe the compressed `.zst` artifact, not the decompressed
  binary in the cache — those two numbers differing is expected.
- Reindeer `e3d72748131d3a70378055f091e0647c1edad85e`, with the local patches in
  `bootstrap/patches/reindeer` (below)
- Reindeer's own Rust toolchain `nightly-2026-05-22`
- The build compiler, `1.100.0` in `rust-toolchain.toml`

The compiler pin matters as much as the others. The shim uses
`system_rust_toolchain`, which runs whatever `rustc` is on `PATH`; under rustup
that resolves through `rust-toolchain.toml`. While that file said `nightly`, a
reviewer building on a different day got a different compiler, which left every
other pin here without effect.

Note that `reverie/rust-toolchain.toml` may select a different compiler for
standalone Cargo work. Under Buck2 this is inert — actions run from the outer
project root, so the Hermit pin governs the whole build.

The first Reindeer invocation downloads the pinned source revision, installs the
pinned Rust toolchain if needed, and compiles Reindeer into the user cache
(about 1m25s cold). Set `HERMIT_BUCK2_TOOL_CACHE` to place that cache
elsewhere. Each build is named by the tool revision, the toolchain and the
build recipe in `bootstrap/run-pinned-tool`: its source checkout, target
directory and lock all carry that name. Concurrent first invocations of one
build compile it once under the lock, and a checkout left by an interrupted
build is started again. The build ignores the caller's `RUSTFLAGS`,
`RUSTC_WRAPPER` and `CARGO_PROFILE_*` settings, which are not part of the name.
`HERMIT_BUCK2_SHARED_TOOL_CACHE` names a cache shared with other checkouts,
such as one per validation host, and takes precedence over
`HERMIT_BUCK2_TOOL_CACHE`; older checkouts, which lack the lock, ignore it. A
shared cache trusts every checkout that writes to it: a hit runs the cached
binary without checking it. Nothing is evicted; each build takes about 1 GB.

`bootstrap/run-pinned-tool` applies every `bootstrap/patches/<tool>/*.patch` to
the pinned revision, in name order, before it builds, and the patches' names and
contents are part of the build's name, so a patched Reindeer never shares a cache
entry with another patch set or with the unpatched build. A patch that no longer
applies stops the build and names the patch. Each patch file says why it exists
and when to drop it. Today there is one,
`0001-path-crates-outside-the-workspace-are-first-party.patch`. Hermit
path-depends on the crates of its `reverie` submodule and keeps them out of its
workspace. Pinned Reindeer treats such a crate as third-party and fails ("crate
sources would be inaccessible from the generated BUCK file") because its sources
are outside `shim/third-party/rust`. The `reverie` cell's own BUCK files build
those crates, so the patch makes Reindeer walk them for their dependencies and
emit no rules for them, as it does for workspace members. A per-crate
`omit_targets` fixup is not a substitute: it stops the walk, so crates only
Reverie uses (`derive_more`, `tokio-stream`, `tokio-util` among them) lose their
rules. The patch goes away when Reindeer can be told this by configuration.

DotSlash downloads and verifies the platform-specific Buck2 release
binary; `DOTSLASH_CACHE` relocates its cache.

`regenerate-rust-deps` starts without generated dependency output, vendors the
versions in the tracked root `Cargo.lock`, generates
`shim/third-party/rust/BUCK` twice, and refuses the result if two consecutive
outputs differ. It also refuses changes to the lockfile. Both Hermit and
Reverie consume this graph. The repository-root `.gitignore` excludes generated
paths. Those patterns must not move into `shim/.gitignore`: pinned Reindeer
reads ignore files through the shim cell root and would otherwise generate
empty crates.

What Reindeer generates (the vendored crates, its BUCK before the
postprocessing, and the vendored-sources `.cargo/config.toml`) is kept in a
cache entry named by everything Reindeer reads. `bootstrap/rust-deps-cache-key.rs`
computes the name and lists what it covers: `Cargo.lock` (which pins git
dependencies by commit), every `Cargo.toml` Git lists and each workspace member
manifest `cargo metadata` names, ignored or not, the toolchain file and cargo
version, the compiler Reindeer queries (`RUSTC`, else `rustc`) with its
`-vV` output and its `--print=cfg` output for each platform target in
`reindeer.toml`, every file under `shim/third-party/rust` whether Git ignores it
or not and following links (apart from the generated `vendor`, `BUCK` and
`.cargo` and Cargo's `registry`, `git`, `target` and `.package-cache`), the
ignore files on the way to them, and the Reindeer pin, scripts and local
patches. It reads
`reindeer.toml` and the `cargo metadata` output with TOML and JSON parsers, so
quoting and escapes do not hide a setting or a path from it. A `reindeer.toml`
that makes Reindeer read something the key does not cover (`fixups_dir`,
`cargo.cargo`, `cargo.rustc`, `vendor.gitignore_checksum_exclude`, or a key the
helper does not know) or that defines no platform table (Reindeer then uses
built-in platforms) is not cached: the run warns and vendors. So is a checkout
whose key cannot be computed, because a command fails, an input cannot be read
or something does not parse: the run warns, vendors and stores nothing.

A checkout whose inputs match an earlier run's restores the entry instead of
vendoring, about 2.5 s instead of 26 s with local mirrors (the key itself takes
about 0.3 s), and then runs the postprocessing and its comparison as a
generated checkout does. The two-run comparison of Reindeer's own output ran
when the entry was generated. Output is stored only when `Cargo.lock` is
unchanged after Reindeer ran and the key computed again then matches the one
computed before, so a run that rewrites the lock or whose inputs change while
it runs stores nothing, and so does one whose inputs can no longer be read. An
entry is built in a staging directory, published and evicted by renaming it in
and out of place under the cache lock, and a restore requires its raw BUCK, so
an interrupted publish or eviction leaves nothing a restore accepts. A publish
holds a lock on its staging directory until it is renamed in, and a later
publish removes only staging whose lock nobody holds. The cache
lives at `rust-deps/` under the Buck2 tool cache root above, so
`HERMIT_BUCK2_SHARED_TOOL_CACHE` shares it across a validation host's
checkouts; it trusts its writers as that cache does. Each entry takes about
400 MB and the newest `HERMIT_RUST_DEPS_CACHE_KEEP` (default 3) by last use are
kept. `HERMIT_RUST_DEPS_CACHE=off` vendors every time; the release build sets
it. Cargo's download caches under `shim/third-party/rust/.cargo` are removed
after vendoring, so a generated and a restored checkout hold the same files.

## What a reproduction should produce

Measured 2026-09-20 on x86_64 Linux with warm tool and crate caches:

| Step | Result |
|---|---|
| `regenerate-rust-deps` | exit 0, 300 crates; `Cargo.lock` SHA-256 `02e7643d7a5e8339bad982f9443d1289a02197bc0a8b130d2a8c5b37d686b0e2`; generated `BUCK` SHA-256 `4a73386cc01c33b308f8b915a2757b57dfd37912251895da50749f9fbbe31b7d` |
| build Reverie's ptrace, RPC transport, LiteInst, and KVM libraries together | exit 0 |
| `build //hermit-cli:hermit` | exit 0 |

The two cells do not compile separate copies of third-party crates.
`.buckconfig` maps the `reverie_shim` cell onto the Hermit shim cell, so
Reverie's BUCK files resolve their third-party crates through the same generated
targets as Hermit. `shared-cell-aliases.txt` provides the unversioned names used
by Reverie's hand-written BUCK targets.

## Shared action cache on team hosts

By default each checkout keeps its own `buck-out/` and daemon, so N
checkouts of the same commit re-execute the same actions N times (the table
under "Public nightly evidence" above: a fresh second checkout re-executes
all ~2,220). On team hosts, one shared REAPI ActionCache/CAS per host
removes that duplication. This is a host property, not a project default:
nothing changes for a checkout whose host has not installed the file below,
and `buck-out/` itself is never shared between checkouts.

The host installs one config file (path and endpoint are host values; the
cache byte cap lives in the service, not here):

```ini
# ~/.config/hermit/buckconfig.local  (team hosts; ports are host-chosen)
[build]
execution_platforms = gh_facebook_buck2_shims_meta//platforms:local-cache
[buck2_re_client]
address = 127.0.0.1:39291
tls = false
capabilities = true
[buck2]
default_allow_cache_upload = true
```

and each checkout links it as `.buckconfig.local` (gitignored):

```sh
ln -s ~/.config/hermit/buckconfig.local /path/to/hermit/.buckconfig.local
```

How it fits together:

- `shim//platforms:local-cache` executes locally only, with
  `remote_cache_enabled` and `allow_cache_uploads`: check the shared cache
  first, run locally on a miss, upload the result. The plain local executor
  never consults the cache (measured: 0 B uploaded with only
  `[buck2_re_client]` set), and `hybrid`/`remote` would attempt remote
  *execution*, which a cache-only service cannot serve. A user-level
  `~/.buckconfig.d/` file cannot select the platform (the project's
  `[build] execution_platforms` wins over the user layer; measured with
  `buck2 audit config`), which is why the per-checkout link exists.
- The service is any REAPI ActionCache+CAS on localhost. Team hosts run
  `bazel-remote` (single static binary, built-in LRU with a hard GiB cap)
  as a user systemd unit with its own CPU/memory bounds; the cap (20 GiB on
  current hosts) and data directory are host config values. With the link
  present and the service down, builds fail fast (the RE client's
  capabilities query is refused; measured) — remove the link to opt a
  checkout out; there is no silent local fallback.
- Checkouts that share a cache must agree on the action-digest inputs:
  the same isolation-dir name (the default `v2` — a custom name changes
  output paths embedded in commands and defeats reuse), the same pinned
  Buck2 binary (`bootstrap/buck2`), project config, and toolchain.
- The OSS release-provenance path is unaffected: it passes
  `--no-remote-cache` and refuses remote results, and the binary is
  byte-identical in linked and truly unlinked checkouts (measured
  below). Linked and unlinked checkouts select different execution
  platforms, so exec-platform actions (proc macros, build scripts)
  get different action keys and `.rmeta` bytes: the two modes do not
  share cache entries for those actions, even though the final
  binary matches.
  Public CI installs no such file and builds exactly as before. The
  internal Buck2's Meta RE routing is also unaffected: measured with the
  link present, an `@shim/modes/hybrid` build still executes on Meta RE
  (its thrift RE client ignores the gRPC `address`) and the localhost
  cache sees no traffic.

Measured 2026-11-08 on one team host at `f08e4082d`, pinned public Buck2,
empty 20 GiB-capped localhost cache, two clean worktrees at the same
commit building `//hermit-cli:hermit //:hermit-inguest-engine`:

| Build | Actions | Wall | `buck-out` |
| --- | --- | --- | --- |
| Worktree A (populate) | 1,204 local, 0 cached | 2 m 13 s | 4.8 GiB |
| Worktree B (fresh) | 2 local, 1,202 cached | 2.6 s | 294 MiB |

The `hermit` binaries from A (locally executed), B (cache hits), and an
independent `--no-remote-cache` build are byte-identical (SHA-256
`9bdce2a49c1f…`). A later check at `fabd9416` compared the case the
table does not cover — clean `--no-remote-cache` builds of
`//hermit-cli:hermit` in linked and truly unlinked checkouts:
byte-identical again (`cmp` clean, SHA-256
`9bdce2a49c1f5bed2309abfa643f60314ca41a9f9cf1d193b31a658d4cdb80a4`;
118 s unlinked, 113 s linked). Intermediate exec-platform outputs do
differ between the modes (leaf `//detcore-model` `.rmeta` SHA-256:
`b846034a…` unlinked, `469c4317…` linked, even with
`--no-remote-cache` on both), which is why the modes do not share
cache entries above; the linked binary's bytes do not depend on the
choice. The 2 non-cached actions are
`reverie//:reverie-linuxemu-terminal-read` (compile + archive): their
command environment embeds the checkout's absolute path, so their digests
differ per checkout — a hermeticity fix in Reverie, tracked as a
follow-up. The full binary's cache footprint is 650 MiB compressed
(2.7 GiB uncompressed). Two simultaneous builds of an uncached target
family (`//ci/manifest-plan/...`) both succeed with byte-identical
outputs; racing uploads of one digest are idempotent. So the marginal
cost of another slot at the same commit is its sources plus ~0.3 GiB of
materialized outputs, behind one capped cache — not another `target/`.
