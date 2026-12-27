# Testing Environments: VM, Container, and Bare-Metal Expectations

Hermit documents **x86-64 Linux** as its supported platform, but the
architecture alone does not predict whether deterministic execution or the full
Cargo test suite will pass. Whether a given test runs depends on several
*independent* host capabilities — CPU model, hardware performance counters
(PMU), `perf_event_open` permissions, CPUID interception, and user/mount
namespaces. This document is the environment contract: it says which tests need
which capabilities, where each test tier is expected to run, what an
environment-related failure looks like, and how to tell an environment problem
apart from a genuine Hermit or Reverie bug.

This document is **documentation only**. It does not add capability detection or
conditional test execution; if those are wanted, track them in a separate
implementation issue and link it here.

> The headline rule: **not every x86-64 Linux machine can run every Hermit
> test.** A green `cargo test --workspace` on a portable VM demonstrates the
> environment-independent subset only, not the PMU- and namespace-dependent
> integration matrix.

## `scripts/validate.rs` levels

`./scripts/validate.rs` accepts one optional validation level. With no level argument
and no other mode flag, it runs selective validation: docs-only changes skip,
a change confined to the DBT crates (`detcore-dbt/**`, `detcore-dbt-cdylib/**`,
or `reverie-dbt/**` in an expanded Reverie pin) runs the common-core nodes
plus every E2E bucket containing a DBT cell, and everything else runs the
full label. It fails safe to the full label when no trustworthy baseline
exists. Scoped kvm, ptrace, liteinst, sabre and e9patch routes are residual
future work, not v1 routes. Name `full` or `--all`/`--full-run` for the
complete suite.

| Level | Typical estimate | Coverage |
| --- | --- | --- |
| `quick` | About 3 minutes | Builds the workspace, runs Detcore's core unit tests, and exercises ptrace run, repeat-output, verify, record, and replay smoke tests. It does not execute DBT or KVM or build the optimized binary. |
| `portable-only` | About 8 minutes | Constructs the portable plan also selected by the integration-branch and manually dispatched GitHub-managed portable workflow: build, portable workspace tests, Hermit and Detcore library/binary tests, docs, Clippy, and rustfmt. It does not require PMU or guest namespaces. |
| `full` | About 20-70 minutes | Constructs the portable and privileged plan from the committed validation data. This includes the portable product gates plus the focused CPUID, PMU, KVM, and record/replay capability partition. |
| `super` | About 30-90 minutes | Builds Hermit and repeats each bounded determinism probe 20 times by default. It reports `passed/total` for every probe and fails if any iteration fails. Available KVM and DBT verify probes join the ptrace strict-verify, pipeline, and record/replay probes. |

Select a level positionally or with `VALIDATE_LEVEL`. The long-form aliases are
useful in scripts and make the intended capability tier explicit:

```sh
./scripts/validate.rs --quick
./scripts/validate.rs --portable
VALIDATE_LEVEL=portable-only ./scripts/validate.rs
```

`--quick` is an alias for `quick`; `--portable` and `--portable-only` are aliases
for `portable-only`. The script prints the selected profile and its estimate
before starting any gate. Treat estimates as planning guidance: a cold Cargo
cache and host contention can increase elapsed time.

Super mode defaults to `SUPER_REPETITIONS=20` and a concurrency limit of about
1.5 times the online CPU count. Override those with positive integers in
`SUPER_REPETITIONS` and `SUPER_JOBS`; lower values are useful for a local smoke
run. The runner prints the host OS from `/etc/os-release`, repetition count,
concurrency, and online CPU count so pass-rate reports retain their execution
context.

### Relaxed-mode flag matrix

The `super` tier includes an occasional ptrace matrix that checks every
meaningful combination from strict deterministic execution through the
passthrough endpoints. The 56-state cross-product is:

| Axis | States |
| --- | --- |
| Policy | relaxed; strict (which requires sequentialization, deterministic I/O and virtual time) |
| Thread scheduling | sequentialized; non-sequentialized (relaxed only) |
| I/O | deterministic; host behavior (relaxed only) |
| Time and metadata | both virtualized; time only; neither (relaxed only: metadata cannot be virtualized without time, and `--strict` refuses `--no-virtualize-time`) |
| CPUID | virtualized; host behavior |
| Verification | off; two-run verification on |

Three endpoint configurations add `--strace-only`, `--strace-only --verify`,
and `--namespace-only`. Verification is invalid with `--namespace-only` and is
therefore not presented as a runnable state. Each of the 59 configurations runs
`/bin/true`, fixed stdio, and a threaded workload that observes clocks, file
metadata, CPUID, and randomness: 177 bounded cases in total.

Run the matrix directly with:

```sh
HERMIT_FLAG_MATRIX_REPORT=target/relaxed-flag-matrix/results.tsv \
  cargo test -p hermit-run --test relaxed_flag_matrix \
  meaningful_flag_combinations_run_without_crashing -- \
  --exact --ignored --test-threads=1 --nocapture
```

The TSV report records the configuration, program, verification setting,
outcome, and elapsed milliseconds. A valid non-verifying run must exit zero.
A verifying run must either carry Hermit's deterministic success marker or its
explicit nondeterminism result; timeouts, signals, panics, and unexplained
nonzero exits fail the test. This distinction makes relaxed and passthrough
verification useful without pretending those modes promise determinism.

The exact strict/no-time `clock_gettime` failure is temporarily ratcheted as an
expected failure linked to [issue #1176](https://github.com/rrnewton/hermit/issues/1176).
Only that diagnostic signature is accepted, and the test requires its expected
count so a fix prompts removal of the exception instead of silently leaving a
stale waiver.

The full and super backend gates probe actual runtime capability: KVM requires
a readable and writable `/dev/kvm`; DBT must complete a bounded `/bin/true`
smoke using either its bundled DynamoRIO runtime or explicit environment
configuration. An unavailable alternate backend is reported as `SKIP`, not as
a ptrace failure.

The full compatibility matrices invoke system utilities by their Linux paths
or command names. Ubuntu and Fedora split those tools across different
packages (notably `coreutils`, `util-linux`, `bsdextrautils`/`util-linux`, and
compression packages). The OS name printed at startup must accompany results;
install missing utilities rather than interpreting `command not found` as a
Hermit determinism regression.

## Capability axes

These axes are orthogonal. A host can satisfy some and not others, and each
gates a different set of tests.

| Axis | What it means | How to check |
| --- | --- | --- |
| **Architecture support** | Hermit targets x86-64 Linux. AArch64 is incomplete; macOS is unsupported. | `uname -m` reports `x86_64` |
| **CPU-model support** | The Reverie timer/perf layer must recognize the specific processor model. Newer CPUs can still be rejected even on bare metal. | `lscpu`; watch for timer/perf errors at startup |
| **PMU availability** | Deterministic preemption counts **retired conditional branches (RCBs)** via the CPU performance-monitoring unit. Many VMs and restricted containers do not expose a usable PMU. | `perf stat -e branches true`; see failure signatures below |
| **perf permissions** | Even with a PMU, the kernel must allow `perf_event_open` for the user. | `cat /proc/sys/kernel/perf_event_paranoid` (lower is more permissive; `<= 1` is typically required for unprivileged use) |
| **CPUID interception** | RDRAND/RDSEED masking and CPUID virtualization rely on CPUID faulting. Some virtualized hosts prevent the fault from taking effect or expose unexpected feature bits. | Requires CPUID-faulting support; see `rdrand_rdseed_is_masked` below |
| **User/mount namespaces** | Hermit builds the guest container from user, mount, PID, IPC, and UTS namespaces. Many container runtimes and hardened hosts block these. | `unshare --user --map-root-user --ipc --mount true` |

Because the axes are independent, describe an environment by its capabilities,
not by a single "supported/unsupported" label.

## Environment support matrix

Expected outcome of the public Cargo suite per environment. "Env-independent
subset" = the crates and tests that do **not** require PMU, CPUID faulting, or
namespaces (see the [CI tiers](#ci-tiers-what-runs-where) below).

| Environment | Arch | CPU-model | PMU | perf perms | CPUID faulting | Namespaces | Expected outcome |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **Bare metal (supported CPU)** | ✅ | ✅ (if recognized) | ✅ | ✅ (if `perf_event_paranoid` permits) | usually ✅ | ✅ | Full suite can pass, including PMU + namespace integration tests |
| **Bare metal (newer/unrecognized CPU)** | ✅ | ❌ maybe | ✅ | ✅ | ✅ | ✅ | Timer/perf layer may reject the model → PMU tests fail; file a CPU-support bug (see below) |
| **Portable VM (typical cloud)** | ✅ | varies | ❌ usually | n/a | ❌ often | often ✅ | Env-independent subset passes; PMU and CPUID/RDRAND tests fail or skip |
| **Privileged VM with virtualized PMU** | ✅ | ✅ | ✅ (if configured) | ✅ | varies | ✅ | Approaches bare metal; validate PMU tests explicitly before trusting them |
| **Container (shares host CPU)** | ✅ | inherits host | inherits host, but | ❌ often restricted | inherits host | ❌ often blocked | CPU/PMU capabilities come from the host, but perf perms and namespaces are commonly restricted independently |
| **WSL** | ✅ | varies | ❌ usually | n/a | varies | varies | Treat like a portable VM; PMU-dependent tests are not expected to pass |

Notes:

- A container **shares the host's physical CPU and PMU**, but the runtime and
  kernel config can still block `perf_event_open` and namespace creation, so a
  container on a PMU-capable host is not automatically PMU-capable for tests.
- "Skip" vs "fail": some hardware-sensitive tests now guard their prerequisites
  and print a skip message instead of failing (see
  [Hardware-sensitive tests](#hardware-sensitive-cargo-tests)). Older reports of
  hard failures on VMs may predate those guards.

## CI tiers: what runs where

Local exact-head `scripts/validate.rs` is the canonical validation and landing
path. The portable workflow also runs automatically after pushes to
`integration`; that run is a second signal and never gates a pull request or a
landing. Portable and privileged workflows remain manually dispatchable for
comparing an ordinary GitHub Actions runner with a capability-bearing runner:

### `regular` — GitHub-managed portable (`ubuntu-latest`)

Runs after a push to `integration` or `main` (`main` since owner Slack 6324,
2026-11-12), or by `workflow_dispatch`. It asks
`scripts/validate.rs` for selected step tags from the constructed portable plan and covers the
**environment-independent subset**:

- `cargo build --workspace`
- `cargo nextest run --profile ci --workspace` **excluding** `hermit-detcore`,
  `hermit`, and `hermetic_infra_hermit_flaky-tests`
- `cargo test -p hermit-run --lib --bins` (no namespace-dependent integration tests)
- `cargo test -p hermit-detcore --lib --bins`
- doc tests (`cargo test --workspace --doc`), `cargo doc`, Clippy, rustfmt

GitHub-managed portable runners have **no usable PMU and no CPUID faulting**, so the
detcore and hermit integration suites are deliberately excluded here.

They also have **no dev-hermit parent repository**: the checkout is bare Hermit.
One checker needs that parent, the way a KVM test needs `/dev/kvm`: the accept
arm of the canonical ledger adapter contract in
`scripts/test_validate_stop_paths.py`, which drives the parent's real
`ci-hub/ledger/validate_rows.py`. It is not run in this tier and is not counted
as passed here. `check.lint_checks` runs that file with
`--exclude-canonical-adapter-accept-arm`, which prints `NOT COVERED BY THIS RUN`
and names the node that does cover it: `check.canonical_adapter_accept`,
labelled `full` only, so it runs in local `scripts/validate.rs full` from a
checkout nested under the parent. From a checkout without the parent that node
reports NO RESULT (exit 75), never a pass. `make lint-parent-checks` runs the
same arm by hand.

### `privileged` — capability runner (`[Linux, X64, hermit, pmu]`)

Runs only by `workflow_dispatch`.
Requires PMU access, CPUID faulting, and read/write `/dev/kvm`. It is a focused
sub-five-minute sentinel: one CPUID test, one direct PMU overflow/skid probe,
and one KVM multi-mode E2E cell. Broad product and stress coverage remains in
portable or local validation.

## Named measurement hosts

`scripts/check-portable-paths.sh` refuses a literal hostname in a file that
**builds or runs** — its scope predicate is `is_build_or_run_file`, and its own
self-test pins that arbitrary text evidence is deliberately outside it. The harm it
exists to prevent is a build or a run breaking on another machine; prose cannot do
that. So this file is out of scope BY DESIGN, and that is what makes it the right
home for a host identity.

⚠️ **"The scanner does not look here" would NOT be a good enough reason.** Unscanned
is not the same as permitted, and treating it as such is how a rule gets evaded by
relocation. The claim above is the stronger one — the scope is deliberate, named and
tested — and `scripts/check-portable-paths.sh` names this section as the designated
destination, with a self-test, so the permission is declared rather than inferred.

A measurement whose host is unrecorded cannot be re-run, compared, or challenged.
Four fixes on 2026-08-25 (#2646, #2647, #2648, #2652) each satisfied the checker by
erasing the host; this table is where the erased identities go back.

| lane / node | measured on | what was measured |
| --- | --- | --- |
| `quick`/`super` lanes, nodes `quick-super-build.rust_scripts` and `quick-super-build.rust_scripts_in_pinned_root` (`RUST_SCRIPT_PRODUCER_QUICK_SUPER_CPU_SECONDS` in `ci/manifest-plan/src/validation_dag_static.rs`; guard test `quick_super_producer_cpu_cap_covers_cold_build`) | `devbig014` | Cold producer re-derivation 2026-11-04: front-door run at Hermit 4627d1d9 in a fresh tool root CPU-killed above the former 1200 s cap in 126.53 s wall; remeasured cold (pristine worktree, warm registry, width 16, host load 61-89) at 1415.37 CPU seconds (1319.02 user, 96.35 system) over 147.6 s wall; cap reset to 2400 (next 300-second bucket above 1.5x that peak) in https://github.com/rrnewton/hermit/pull/5169 |
| `privileged` lane, node `privileged-test.binder_cli_cases` | `devbig030` | First execution of the original two host-limited binder CLI tests inside a QEMU Binderfs guest (binder IPC plus binderfs kernel): the six host-limited binder CLI cases passed 6/6 at the PR 4742 head then current; see the binder CLI tests rows below |
| `super` lane, node `super.release_barrier_held_past_thirty_seconds` (description in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig014` | On 2026-11-22, the node's counted command run by hand at load average 198 on 316 CPUs: the one selected test, `the_release_barrier_valve_lets_a_thread_held_in_a_stop_past_thirty_seconds`, passed in 31.8 s wall with 4.44 CPU seconds (cgroup v2), inside the ordinary 22-second per-test CPU cap |
| `FINALIZE_BUDGET` in `hermit-cli/src/bin/hermit/owned_container.rs` | a development host | Publication-to-reap latency of trace-level `hermit run --record-preemptions-to` of rustbin_heap_ptrs through safehermit, 10,782 runs at 1-1264 concurrent: max 1.52s (316 concurrent plus 316 CPU stress workers); https://github.com/rrnewton/hermit/issues/3414; the 300s wall backstop is sized instead by the kernel teardown wait (a container init blocked more than 122s in `generic_shutdown_super`, while the host's own unmounts waited 122 to 368s there, kernel hung-task reports, 2026-12-08), so it doesn't cover the longest cited wait; below the backstop only the inner tier decides, and `FINALIZE_CPU_BUDGET` is CPU time |
| `privileged` lane, node `test.cli_kvm` | `devbig014` | `/dev/kvm` mode 666; `open(O_RDWR)` succeeds; `KVM_GET_API_VERSION` = 12; `hermit --backend kvm run` exits 0 |
| `privileged` lane, cell `applications/kvm-python-examples` | `devbig014`, `devbig030` | Retained passing validations measured 14.87-56.51 seconds; the same SHA measured 16.29 and 39.85 seconds respectively, so 15-second and 30-second bounds both cut valid L2 work |
| `scripts/check-reverie-pin.rs` git-env lock | `devbig014` | 30x no-guard run failed 0 times; mutation of `under_git_env` failed 9 of 10 at load average ~39 |
| `scripts/bisect-probe.rs` cost split | `devbig014` | BUILD 36.33s (hermit binary 36.21 + guest 0.12/id) vs TEST 3.53s per cell, range 1.6-10.9; `run --prebuilt` 6 cells 21.76s serial vs 11.55s at `--jobs 6`; 237 portable test ids expand to 304 required cells |
| validation DAG node `gate.manifest` and the five `selftest.*` nodes split from it (descriptions in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig014` | On 2026-09-29 between 20:39Z and 21:05Z, at Hermit 98a621f4 plus https://github.com/rrnewton/hermit/issues/3381, at load average 215-233: `test-harness validate` took 2.88 s wall and 2.53 CPU seconds, and the tool self-test timings quoted in each node description |
| validation DAG node `setup.manifest_plan` (memory caps in its description in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig030`, `devbig014` | 2026-11-05 memory-cap raise (https://github.com/rrnewton/hermit/pull/5165): retained donor runs on `devbig030` sat at the former 4-GiB cap in 19 of 19 runs (across 195 retained runs memory.events max reached 15032, so the recorded peak was censored by the cap); fresh uncapped cold builds at the change's head on `devbig014` (step command, j8, fresh target, user-scope cgroup `memory.peak`, cache-inclusive) peaked at 5.00 and 4.54 GiB in two independent runs and 4.28 GiB with warm source caches, always 0 max events, so the baseline was the 5 GiB worst observed peak and the hard cap was 6 GiB; the hard cap is 9 GiB since 2026-11-25 (retained-profile look-back; see the node description) |
| validation DAG node `check.musl_detcore` (limits in its description in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig014` | On 2026-11-25, on compile inputs identical to Hermit `0c29ffbf` (pinned Reverie `3271496c`): three cold runs of the node command (`./ci/check-musl-detcore.sh`, a fresh target directory each, `CARGO_BUILD_JOBS=8`, an 8-core CPU quota, a 12-GiB `memory.max`, `nice -n 19`), each in its own transient user service. Cgroup `memory.peak` 4,174,577,664, 3,758,686,208 and 3,619,250,176 B with memory.events max 0; CPU 121.4, 120.3 and 122.5 s; wall 59.0, 59.5 and 61.3 s. Hence the 6-GiB hard cap (the next GiB at or above 1.5 times the worst peak), the 390-second CPU bound (the bucket at or above 3 times the worst CPU, for a node that also runs on GitHub-hosted runners) and the 600-second wall bound |
| pinned authority outage, validation DAG node `check.lint_checks` | `devbig014` | On 2026-09-04, an HTTP 504 fetching the check-status authority made `make lint-checks` exit 2 and the node report FAILED; an unreachable review-label contract raised `RuntimeError` and made `make lint-checks` exit 1. Two gates went red on four consecutive hourly runs of a tree that had passed 267/267 earlier that day. |
| pre-push submodule diagnosis | `devbig014` | On 2026-09-04, a fresh detached worktree with unpopulated submodules made Cargo fail before linting a Python-and-Makefile-only change; the hook incorrectly described that as a compile failure until the diagnosis was made explicit. |
| `portable` lane, node `test.hermit_unit` | `devbig030` | Warm repeats at `a6b0c37648df`: nextest `-j1` 27.0s and 27.3s; `-j16` 14.4s and 13.7s; `CARGO_BUILD_JOBS=8` unchanged |
| `refusal_detail_tests::REAL` in `scripts/validate.rs`, run 1838 | `devbig014` | On 2026-09-17, validation of `158a89f6217b25db9540237f9c1e256cdbaf785c` recorded `parity history changes candidate identity` for `portable/backend-parity-c/backend-parity-c/aio-refusal/verify@kvm`, run `validate-ops-tick-158a89f6217b-088d91951315`, outer attempt 2. The original 407-byte diagnostic is preserved unchanged in `tests/fixtures/scorecard-writeback/refusal.txt` and included as test data; its historical artifact path is evidence, not a runtime filesystem dependency. |
| `privileged` lane, node `privileged-test.pmu_ptrace_completion_cases` | `devbig014` | The five `ptrace_completion::tests::real_random_` cases pass in 1.94 s wall with a 33 MB peak RSS |
| `privileged` lane, node `privileged-test.pmu_cli_cases` | `devbig014` | `skid_overshoot_and_guest_failure_have_different_exit_codes` passes in 0.44 s. On 2026-09-29, after the preempted nonleader-exec fixture switched to PAUSE spin loops, nextest took 23.2-30.7 s for all five of the node's cases over 20 runs, at one-minute load averages of 63-226; `run_ptrace_nonleader_exec_preserves_preemption` used 5.95-7.48 CPU-seconds of its 22. On 2026-10-06, with seven cases (`run_chaos_preemption_replay_reuses_the_recorded_epoch` and `max_log_bytes_preemption_stacktrace_exits_promptly_when_stderr_is_a_full_pipe` added), nextest took 40.6-41.6 s for all seven over 5 runs, at one-minute load averages of 286-322. On 2026-10-14, on another development host, with fifteen cases (the CPU-bound futex SIGCHLD case of https://github.com/rrnewton/hermit/issues/4132 the latest), nextest took 90.5 s for all fifteen at -j 1 in one run, at one-minute load averages of 37-69; the new case took 13.9 s with no skid retry |
| validation CPU placement, `scripts/lib/safe_ci_scope.rs` (https://github.com/rrnewton/hermit/issues/3265) | `devbig014` | A ptrace-stop-heavy cell costs 7.6-7.9x the CPU on the CPUs the AMD uncore and L3 PMUs are bound to |
| `portable` cell `data-handling/dd-partial-transfers` payload, `tests/e2e/manifests/data-handling.yaml` (https://github.com/rrnewton/hermit/issues/3337) | `devbig014` | 2026-09-28 at Hermit `ad21724d5f64`, ptrace verify: payload 4096 -> 512 bytes; debug median CPU 18.59 s -> 4.76 s, release 4.39 s -> 1.14 s over 5 runs each |
| `portable` cell `applications/kvm-python-examples` verify/ptrace CPU budget, `tests/e2e/manifests/applications.yaml` | `devbig014` | 2026-10-30 at the 338-cell flip head (test-harness run): one local sample measured 40.920 CPU seconds and 42.271 wall seconds across the two verify runs; configured bounds ceil(1.5x CPU)=62 and ceil(3x wall)=127; the cell was also CLEAN on the nightly pressure sweeps of 2026-10-29 and 2026-10-30 |
| `portable` cell `data-handling/zstd-multithread` verify/dbt CPU budget, `tests/e2e/manifests/data-handling.yaml` | `devbig014` | 2026-10-30 at the 338-cell flip head (test-harness run): 21.372 CPU seconds and 23.036 wall seconds in one passing run and 27.269 CPU seconds and 29.307 wall seconds in an uncapped passing run, with one run stopped at the default 22 CPU s; configured bounds ceil(1.5x CPU)=41 and ceil(3x wall)=88; the cell was also CLEAN on the nightly pressure sweeps of 2026-10-29 and 2026-10-30 |
| `portable` cell `language-runtimes/python-io-subprocess-time` verify/dbt CPU budget, `tests/e2e/manifests/language-runtimes.yaml` | `devbig014` | 2026-10-30 at the 338-cell flip head (test-harness run): 19.841 CPU seconds and 21.226 wall seconds in an uncapped passing run, with one run stopped at the default 22 CPU s; configured bounds ceil(1.5 x 22.0)=33 and ceil(3x wall)=64; the cell was also CLEAN on the nightly pressure sweeps of 2026-10-29 and 2026-10-30 |
| `privileged` lane, cell `system-utils/sysfs-sanitized-prefixes`, nodes `privileged-e2e.manifest_system_utils` and `privileged-only-e2e.manifest_system_utils` (plus `_on_host`) | `devbig014` | Wall per run from the validation ledger series, 2026-08 to 2026-09: verify/ptrace 148 samples, median 2096 ms, max 15438 ms; verify/kvm 29 samples, median 2316 ms, max 3467 ms. This is the evidence cited by the nodes' descriptions in `ci/manifest-plan/src/validation_dag_static.rs` |
| scorecard parity fixture `ci/compat-envelope/testdata/parity-ledger/` (https://github.com/rrnewton/hermit/issues/3301) | `devbig014` | Its source, validate run `validate-coord-s17-d3a0a4ae3d16-1790649970094317174-3328074-da07a1da` at Hermit `d3a0a4ae3d16`, is retained there under dev-hermit `ignored/validate/artifacts/<run_id>/` and was never published: 190 portable and 2 privileged parity records. The fixture's own `host` value is the neutral `fixture-host-b` (see its `provenance.json`) |
| Buck-only validation node `e2e.buck_s0`, buck2 daemon-scope memory bound `BUCK_S0_DAEMON_MEMORY_MAX_BYTES` in `ci/manifest-plan/src/validation_dag.rs` | `devbig014` | On 2026-11-17, cold `scripts/validate.rs --buck-s0` runs of the s0 subset (`ci/buck-e2e/subsets/s0.json`) peaked at 12.4-21.3 GiB of daemon-scope `memory.peak`; the bound, 32 GiB, is 1.5 times the 21.3 GiB peak |
| patchelf fallback in `ci/buck-e2e/stage` | `devbig030` | On 2026-10-02 (commit `ab5f0c8ec33`) the host had no patchelf package, so staging took the fallback: the static binary from the pinned PyPI wheel `patchelf==0.19.1.0`, which printed `patchelf 0.19.1`; with a wrong pinned hash the step exits 1 with "does not match its pinned sha256" |
| `_FRAME_IDENTITY_DEPTH` in `hermit-cli/src/bin/hermit-dap-reverse.py` (https://github.com/rrnewton/hermit/pull/3545) | `devbig030` | GDB 17.2, Reverie `4f125805`, commit `7006270446e`: one `continue` past a recursion 1000 calls deep took 121.79 s when the frame identity unwound every frame and 4.77 s with the newest 8; at 300 calls deep, 12.15 s and 1.59 s |
| `DAP_HELPER_CHAIN_SOURCE` in `hermit-cli/tests/cli.rs` (https://github.com/rrnewton/hermit/pull/3545) | `devbig030` | GDB 17.2, commit `f4055eb9cae`, checked with `bt` and `gdb.Frame.read_register("sp")`: at line 5 of `h0`, frames 0 to 6 have the same pc and sp in both activations; only frame 7, `main`, differs, 0x4011e9 against 0x4011f6 at the same sp, 0x7fffffffb060 |
| `hermit_dap_replay_continue_through_deep_recursion_is_fast_and_lands_exactly` in `hermit-cli/tests/cli.rs` (https://github.com/rrnewton/hermit/pull/3545) | `devbig030` | GDB 17.2, Reverie `4f125805`, one test thread, commit `f4055eb9cae`: the test's one `continue` (about 2000 line arrivals, depth up to 1000) took 2.51 s to 2.66 s in eight runs with the newest 8 frames, and 63.45 s with every frame |
| `PassLedgerHistory` in `scripts/validate.rs` (full runs skip the run-ledger read) | `devbig014` | Coordinator full validations of 2026-10-14 with a 951 MB run ledger: the pre-DAG history read took 386 s of one core with the streamed reader and 65-80 s with the row replay cache; at Hermit `6a3798b79e9e`, which skips it for `full` runs, the two "preparation used" lines were 58 s and 62 s, a 4 s gap |
| `portable` lane, node `test.detcore_time` (description in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig014` | 2026-09-29 at Hermit `905903e0a7ed`: five serial runs of `cargo nextest run -p hermit-detcore-tests --test tests_time -j 1`, each in its own scope, ran 28 of 28 tests; cgroup memory.peak 111661056-115081216 bytes and -j1 wall 5.32-6.12 s, the figures behind the node's memory baseline and est_duration_s. 2026-10-03 at Hermit `c3f7b2bcfa00`, after the node kept only the two cases that disable `max_timeslice` (https://github.com/rrnewton/hermit/issues/3663): five runs of the node's filter ran 2 tests with 29 filtered out in 1.09-1.20 s wall, largest process 96-106 MB RSS |
| local `full` validation only (label `full`; not selected by `.github/workflows/ci-privileged.yml`), node `privileged-test.pmu_detcore_time_cases` (description in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig014` | 2026-10-03 at Hermit `c3f7b2bcfa00`: five runs of `cargo nextest run -p hermit-detcore-tests --test tests_time -j 1` with the node's filter ran the 29 cases that enable `max_timeslice`, with 2 filtered out, in 4.72-5.90 s wall (4.15-5.00 s of nextest time), largest process 68-76 MB RSS |
| local `full` validation only (labels `full` and `cpuid-faulting`; not selected by `.github/workflows/ci-privileged.yml`), node `privileged-cpuid.cpu_profile_v3` (description in `ci/manifest-plan/src/validation_dag_static.rs`) | one development host | 2026-10-14, at the change that added the node: one run of the node's command through `ci/run-nextest-counted.sh` with `HERMIT_TEST_REQUIRE_CPU_PROFILE_V3=1` and an expected count of 6 ran the six x86-64-v3 CLI cases at `-j 1`, all passing, in 42.9 s of nextest time and 96 s of wall time including the build check; the 15-minute load average was 57 shortly afterwards. Expanded 2026-12-15 to eighteen cases, adding the twelve later cases that record a named skip on a refusing host (all twelve also stay in `test.cli` and `test.cli_on_host` behind their existing runtime named skip, because a portable profile selects `test.cli` without this node, any generated continuous copy follows that selection, and the hosted lane isn't the same configuration; `auto_names_a_c_library_that_declares_x86_64_v3` plus `record_start_keeps_or_states_what_auto_chose_by_the_host` also assert the refusing branch before skipping): on a qualifying AMD EPYC 9D85 host with `cpuid_fault`, all eighteen at `-j 1` with `HERMIT_TEST_REQUIRE_CPU_PROFILE_V3=1` and retries off passed in 24.216 s of nextest time, with no skip sidecar. That host qualifies, so the run doesn't explain the refusing CI hosts. The wall limit is 600 s, because each case starts with the host qualification and a loaded host retries it |
| local `full` validation only (label `full`; not selected by `.github/workflows/ci-privileged.yml`), node `test.pmu_integration_cases` (description in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig014` | 2026-10-07 at Hermit `827ba1f2478d`: three runs of `cargo nextest run --profile ci` with `test.hermit_integration`'s selection, `-j 1` and the node's filter ran the 25 `external_signal_interrupt` ptrace cases that need the PMU timer, 25 of 25 passing, in 76.3-94.2 s of nextest time at one-minute load averages of 21-31; the same selection listed 287 tests, 262 with `test.hermit_integration`'s filter |
| `SUPER_PROBE_MEM_BYTES` in `scripts/lib/validate_super.rs` | `devbig030` | Super stress probes, 20 repetitions at once, each Hermit call in its own safehermit cgroup: per-repetition peaks summed to 1052, 1226 and 1433 MiB for the strict, pipeline and record probes (largest single repetition 73 MiB); the KVM probe with the release binary summed to 1363 MiB (largest 71 MiB) |
| `GUEST_PRELOAD_GLIBC_MINOR_FLOOR` in `ci/publish-hermit-e2e-artifact.sh` and `ci/verify-hermit-e2e-artifact.sh` (https://github.com/rrnewton/hermit/issues/3652, https://github.com/rrnewton/hermit/issues/3967, https://github.com/rrnewton/reverie/issues/980) | `devbig030` | The oldest supported host: glibc 2.34, kernel 7.1.3. On 2026-10-03 the SaBRe plugin built in the pinned root (glibc 2.42) required GLIBC_2.38 and did not load into guests there; at 4e05a36ee985 the plugin requires nothing newer than GLIBC_2.34 and `--backend sabre run` of `/usr/bin/echo` exits 0 with `reach_state=sabre-exercised`. On 2026-10-09 the in-guest LiteInst runtime built in the pinned root recorded the Nix RUNPATH, so `LD_PRELOAD` of it into `/usr/bin/whoami` loaded the glibc-2.42 `libm.so.6` and stopped with "version `GLIBC_ABI_DT_RELR' not found"; built with `detcore-liteinst/build.rs` it records no RUNPATH, needs nothing newer than GLIBC_2.34, and reaches its constructor in `/usr/bin/whoami` (host `libm.so.6`) and in Nix coreutils `echo` (glibc-2.42 `libm.so.6`). Reverie's `libreverie_liteinst.so` built there at Reverie ae8a078e recorded the same Nix RUNPATH and needed the root's gcc 15 `libgcc_s.so.1`, which needs GLIBC_2.35 and loaded into `/usr/bin/whoami` only through this host's backported GLIBC_2.35 node; at Reverie 255d2e0b it needs only `libc.so.6` and `ld-linux-x86-64.so.2`, nothing newer than GLIBC_2.34, and loads into both programs without any `libgcc_s` |
| `named_host_seeds_are_excluded` in `detcore-model/src/procfs.rs` (https://github.com/rrnewton/hermit/pull/3219) | `devbig030` | A 20-minute `/proc/self/mountinfo` churn log, 2026-10-04 09:05:42Z to 09:25:42Z, recorded 13 row changes. Six were SquashFUSE seed mounts named for a host tool rather than `nspid<d>_cgpid<d>` (`chef`, `fb-pcie-error-log`, `devserver-cleanup_hg_cache`); they lived 4-5 s and `chef` was remounted under a new mount ID. The test's three named-seed rows are copied from that log |
| validation DAG node `check.lint_checks`: `default_lint_jobs` in `ci/lint-checks-node.sh` and the node description in `ci/manifest-plan/src/validation_dag_static.rs` (mirrored in `ci/dag/validate.json`) | `devbig030` | 2026-10-05 at Hermit `32e2d4bb3e`, 44 checkers: anonymous memory peaked at 1.46 GB with `-j8` and 4.18 GB with `-j44`; the largest single checker process (lint-check-shellcheck) reached 230 MiB |
| shard count in `scripts/core-review-protocol-lint-test.sh` | `devbig030` | 316 cores, 670 cases: all cases serially took 42 s; 1/4/8 shards took 39.1/10.2/5.3 s wall with 104/290/542 MB peak anonymous memory |
| concurrent jobs in `scripts/test-authority-obtained-once.sh` | `devbig030` | Run serially the checks took 66 s, 41 s of it the core-review self-test, the longest single path in `check.lint_checks` |
| `portable` cell `applications/timed-progress-bar`, mode `verify`, `slow_reason.ptrace` in `tests/e2e/manifests/applications.yaml` | `devbig030`, one Buck remote-execution host | On 2026-10-05 the default 50 x 20 ms workload took about 7 CPU seconds on `devbig030` but reached the 32-second CPU bound on one Buck remote-execution host, where zstd-multithread verify/ptrace ran 5.7x slower than at `3446e8af` |
| `portable` lane, node `doc.rustdoc` memory cap (description in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig014` | 2026-10-06 at Hermit `cbef0ac85172` and `04b389291e0d`: cold pinned-root `cargo doc` peaks of 3.10-4.06 GiB (cgroup `memory.peak`), basis for the 7 GiB cap |
| validation DAG node `check.script_unit_tests`: `rss_baseline_bytes` and the node description in `ci/manifest-plan/src/validation_dag_static.rs` (mirrored in `ci/dag/validate.json`) | `devbig030` | 2026-10-06 at Hermit `9b495ceb3f`, clean checkout, `build.rust_scripts` run first, three runs of `scripts/run-script-tests.sh` with 8 jobs under an 8-core quota and an 8 GiB bound, all 25 suites passing: anonymous memory peaked at 4.87, 5.05 and 4.80 GiB; memory.peak read 6.50, 6.53 and 6.63 GiB; the largest process, the `ci/compat-envelope/pressure-test.rs` harness, held 1.6 to 2.5 GiB. An earlier run with a stale rust-script cache peaked at 5.60 GiB. Three alternating runs with the Nextest fixture's CPU wrapper built at four Cargo jobs peaked at 4.73 to 4.86 GiB and took 225 to 226 seconds against 217 to 221 |
| validation DAG node `check.script_unit_tests`: `preferred_inner_jobs`, `SCRIPT_UNIT_TESTS_WALL_SECONDS` and the node description in `ci/manifest-plan/src/validation_dag_static.rs` (mirrored in `ci/dag/validate.json`) | `devbig014` | Two 2026-11-25 readings size the five-job width cut. Alone at export `acfef161`, 8 jobs, about-1-second memory.stat samples of the step cgroup (406 samples over 412 s, TMPDIR outside the clone; selftest.scorecard_commands ran beside it for the first 131 s): memory.peak 8,122,761,216 bytes; at the highest-current sample anonymous memory 5,410,996,224 and file cache 2,197,815,296; anonymous memory peaked at 6,321,909,760 in some sample. In full validation (full validation run 122, profile run_id 18eb6d8a2cdcd85b002575d2, machine AMD EPYC 9D85; that run failed on other nodes, and this node passed), at Hermit `0c29ffbf`, 8 jobs, load average about 104: peak 10,052,136,960 uncensored, 0 OOM kills, 313.303 s wall, 1,987 CPU-s |
| validation DAG nodes `check.script_unit_tests` and `check.script_unit_tests_on_host`: the hosted twin's 2400-second wall (1500 seconds until 2026-11-25) (`HOSTED_SCRIPT_UNIT_TESTS_WALL_SECONDS` and its description in `ci/manifest-plan/src/validation_dag_static.rs`), and the opt-level 0 compile of the submodule service-result fixture child in `scripts/validate.rs` | GitHub-hosted `ubuntu-latest` runner, `devbig014` | Hosted: https://github.com/rrnewton/hermit/actions/runs/37543769782 at Hermit `d7441caea790` killed the node at 900.16 s, with the fixture child's opt-level 3 compile 266.96 s into its own 300-second bound. `devbig014`, 2026-10-06, load average about 310-350 on 316 CPUs, so wall times are noisy: the whole node at three CPUs with a cold rust-script cache took 724.57 s; a cold three-CPU release build of the fixture's copied package took 147.71 s wall at opt-level 3 and 50.85 s at opt-level 0, and the fixture test alone at four CPUs 146.19 s and 84.17 s. Historical since 2026-10-17: that fixture test no longer runs in `check.script_unit_tests`; the real bracket runs only in `selftest.validate_rs` |
| validation DAG node `selftest.scorecard_commands`: `cpu_timeout`, `memory_bytes`, `rss_baseline_bytes`, `inner_jobs` and the node description in `ci/manifest-plan/src/validation_dag_static.rs` (mirrored in `ci/dag/validate.json`), and the default `--parts 4` of `ci/compat-envelope/scorecard.rs self-test-commands` | `devbig030` | 2026-10-06 at Hermit `6a029e95` plus the parts change, prepared scorecard binary, each run in a systemd scope, alternating with main's single-process tier: four parts under a 6-core quota and a 14 GiB bound took 77.68-78.90 s wall and 396.5-403.1 CPU seconds in four runs, peaking at 5.96-6.29 GB anonymous and 8.22-8.66 GB memory.peak (GB is 10^9 bytes); before the per-segment Git-state check they took 72.45-81.85 s and 363.6-402.3 CPU seconds in six runs at load average 14-36, and 95.74 s and 521.1 CPU seconds in one run at load average 73, peaking at 6.15-6.38 GB anonymous and 7.94-9.71 GB memory.peak; main's tier under a 2-core quota and a 5 GiB bound took 207.10-209.36 s and 274.3-276.3 CPU seconds in five runs, peaking at 2.15-2.20 GB anonymous. Before the decoded corpus was freed, four parts peaked at 6.95-7.43 GB anonymous and 9.40-9.94 GB memory.peak (six runs, under 4- and 6-core quotas). Four parts under a 4-core quota took 91.26-93.84 s; under the old 5 GiB bound four parts hit memory.max 56,776 times and eight parts thrashed |
| `make validate` front door: `AGENT_ENV_MARKERS` in `scripts/validate-front-door.sh` and `DECISION_CPU_BUDGET` in `scripts/test-validate-front-door.sh` | `devbig014` | On 2026-11-21 at Hermit `e5732acc483d`, load average ~185-191 on 316 CPUs: a Claude Code tool shell carried `CLAUDECODE`, `AI_AGENT`, `AGENT` and `CODING_AGENT_METADATA`; a Muse tool shell carried `AGENT`, `CODING_AGENT_METADATA`, `META_3PAI_AGENT_PLATFORM` and `MUSE_SESSION_ID`; `herdr pane get` of an agent pane reported `"agent":"claude"`. The front door's agent refusal took 0.07 s wall and 0.06 CPU s, against 4.4 s wall (warm), 82.5 s wall and 313 CPU s (after a pull) and 249.8 s wall and 782 CPU s (cold) for the old refusal behind the driver build |
| validation DAG nodes `selftest.verify_submodules` and `pre.submodules` (descriptions and bounds in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig014` | On 2026-11-21 at Hermit `e5732acc483d`, load average 185-250 on 316 CPUs: `ci/verify-submodules.sh --self-test` took 86.34 s wall and 71.99 CPU seconds in the slowest of three runs and 38.58 s and 36.63 CPU seconds in the fastest, with the telemetry git wrapper first on PATH, and 35.00 s and 31.43 CPU seconds with stock git first; largest process RSS 10228 KiB. The check alone took 2.70 s wall and 2.61 CPU seconds. In a focused validation the combined `pre.submodules` node took 86.58 s |
| `HERMIT_E2E_KVM_SLOTS` default in `ci/buck-e2e/cell.sh` | `devbig014` | On 2026-10-17, 48 copies of applications/timed-progress-bar verify/kvm through test-harness: harness CPU 1.39 s at 8 slots, 1.72 s at 16, 3.25 s at 24, 5.50 s at 48 (max 5.73 s); 48 c-programs KVM verify cells ran 5.25 cells/s at 8 slots and 9.16 at 16, about 1.3 CPU-s each |
| validation DAG node `lint.clippy`: `preferred_inner_jobs` 16, `rss_baseline_bytes` and `hard_mem_max_bytes` (description in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig014` | On 2026-10-17, cold `cargo clippy --workspace --all-targets --all-features` in transient cgroups at CPUQuota = jobs x 100%, load average 288-419: 8 jobs 197-243 s, 16 jobs 152-180 s, 1,014-1,296 CPU-s either way; largest anonymous memory 3.0 GiB at 8 and 3.8 GiB at 16 under a 6-GiB MemoryMax |
| `RR_THREAD_STRESS_CPU_SECONDS` in `ci/nextest-timeout-config.rs` (node `test.rr_suite_contract`) | `devbig014` | 36 recorded cgroup attempts of `hermit-run::rr_suite rr_thread_stress`, 2026-10-19/21: 8.0-9.3 CPU seconds in `devbig014`'s ops-tick validations, 15.3-21.10 in its coordinator validations (corrected 2026-10-22: the ops-tick validations' cell rows record `machine_shortname` `devbig014`, not `devbig030`), at most 23.2 s wall; `devbig014`'s full validation of `73805952` was stopped by the 22-second cap at 22.16 (23.7 s wall, 16.2 s system time) during disk-backup I/O at a load near 260 |
| `ESI_POLL_DEADLINE_CPU_SECONDS`, `LIT_CHAOS_VERIFY_CPU_SECONDS`, `DBT_VIRTUAL_KERNEL_FILES_CPU_SECONDS`, `CPU_PROFILE_V3_GUEST_CPU_SECONDS`, `PARITY_POST_PASS_NO_GUEST_CPU_SECONDS`, and (2026-10-23, 164 validations from 2026-10-18) `EPOLL_PWAIT2_STRICT_CPU_SECONDS`, `EPOLL_PWAIT_MASK_CPU_SECONDS` in `ci/nextest-timeout-config.rs` (nodes `test.hermit_integration_2`, `test.cli`, `privileged-cpuid.cpu_profile_v3`, `test.regular_crates`) | `devbig014` | The cgroup CPU of every attempt in the 122-128 full validations per test recorded under `ignored/validate` from 2026-10-18 to 2026-10-22, all with `machine_shortname` `devbig014`: its coordinator validations cost two to four times its ops-tick validations (for example 8.7-21.84 against 4.5-7.5 CPU seconds for the four external-signal poll-deadline tests). Attempts of these tests stopped by the 22-second CPU cap at 22.00-23.99 CPU seconds and 22.1-41.7 s wall (21 attempts); per-test ranges are in the constants' comments. `SIGNAL_DISCARD_CPU_SECONDS` was retired on 2026-10-26, when its 45-row test was split into three tests of 15 that keep the default 22-second cap, and `CROSS_PROCESS_SIGKILL_CPU_SECONDS` on 2026-10-27, when its 15-mode test was split into three tests of 5 (https://github.com/rrnewton/hermit/issues/4783) |
| `LONE_BACKSTOP_CPU_SECONDS` in `ci/nextest-timeout-config.rs` (node `test.pmu_integration_cases`) | a 316-CPU AMD EPYC development host, name withheld (the repository is public) | 2026-10-27, `hermit-run::deadline_slice_cap skipped_slice_ends_survive_the_backstop` alone, validate profile: 12 runs before its backstop-counting run, 9 without a skid-overshoot retry at 8.4-9.3 CPU seconds and 3 with one retry at 16.9-17.1, then 6 runs with it, without a retry, at 8.8-9.2; two retries would take about 26, past the default 22-second cap |
| The move of `RENDERED_PROCFS_CPU_SECONDS` in `ci/nextest-timeout-config.rs` (node `test.cli`) to `detcore_renders_its_procfs_files_on_dbt_as_on_ptrace` (https://github.com/rrnewton/hermit/issues/4783) | a 316-CPU development host, name withheld (the repository is public) | 2026-10-26, Hermit at `6387f99b0d1` plus this change, validate profile, one test at a time. Quiet, `detcore_renders_its_procfs_files_on_every_backend` took 18.1 s and 5.9 CPU seconds before the split; the DBT part that now carries the 36-second CPU allowance takes 14.9 s and 3.9, and the part that keeps the name, now at the default 22-second cap, 4.4 s and 2.9. Pinned to 2 CPUs shared with 16 CPU-bound spinners, the whole test took 54.9-58.1 s (three of five runs past 57 s, the one under nextest stopped there); the DBT part 35.4-36.8 s and the part that keeps the name 23.4-34.5 s |
| DBT verify-cell budgets `DBT_FLIP_2026_10_27_TIMEOUT_CALIBRATIONS` in `ci/manifest-plan/src/timeouts.rs`, the compat `git`/`ld`/`pkg-config`/`node` slow group in `tests/e2e/manifests/compat.yaml`, `language-runtimes/node-v8-jit` `slow_reason.dbt` in `tests/e2e/manifests/language-runtimes.yaml`, and the `compat/node` evidence in `ci/buck-e2e/re_exclusions.json` | `devbig014` | On 2026-10-27, local single `test-harness run` samples at the 288-cell DBT flip head: git 12.465, ld 14.868, pkg-config 13.172, node-v8-jit 20.173 CPU s (walls at most 31.5 s); `compat/node` verify/dbt PASS at 16.219 CPU s and 27.415 wall s on the local Buck route, and five Buck-cell runs of `compat/node` at 25d8071f6aa measured 13.487-14.242 CPU s (max wall 24.838 s) |
| `portable` lane, cell `c-programs/fp-reduction-nondeterminism` (the dated power/weight comment above its entry in `tests/e2e/manifests/c-programs.yaml`) | `devbig014` | 2026-11-20 at Hermit 7b5809a84133 (validate profile, ptrace): strict chaos CPU 28.40 s (one sample) before vs median 19.85 s of 3 after the 65536 -> 16384 element shrink; verify ptrace/kvm and replay ptrace L2 with identical compared INFO counts (1269/1270/1253) |
| chaos cell budgets `CHAOS_2026_12_23_TIMEOUT_CALIBRATIONS` in `ci/manifest-plan/src/timeouts.rs` and the six chaos `slow_reason.ptrace` entries | `devbig449` | 2026-12-23 at the optimized Buck bundle of the then-current master (316 CPUs, host load 46-112): the six cells stock in one `buck2 test` passed at 9.915-11.688 CPU s, three alone repeats each at a 4x CPU multiplier were typically 11-14 CPU s with a neighbor spike taking thread-contention to 40.593, and exactly 4/8/16 copies of order-violation at once gave medians of 14.083/15.350/23.413 CPU s, every copy at 16 between 22.699 and 24.060 |
| validation DAG node `check.unsafe_census` (its budget and description in `ci/manifest-plan/src/validation_dag_static.rs`) | `devbig014` | A cold measurement of the step under load, carried into the node when the census landed on 2026-12-26: CPU 405 s, a 5.1 GB memory peak and a 2.0e9-byte target directory, about 1.5 times under the node's 600 s wall, 650 CPU-second and 8 GiB caps. The census change's own later cold compiler pass over Hermit used 242 CPU seconds for `compare-dep-info` alone. The tree has grown since, so a cold run that exceeds the caps is evidence to resize from |
| the compatibility-site nightly behind `.github/workflows/docs.yml` | `devbig449` | The nightly that builds the site and dispatches the Docs workflow with a registry asset, which is why the schedule went registry-only on 2026-12-27: the build peaks near 80 GB and runs for over two hours, while the registry dispatch behind a cancelled scheduled run finished in under seven minutes on `ubuntu-latest`, including unpacking a 498 MB archive |

## Hardware-sensitive Cargo tests

Named tests and the capabilities they require. Paths are relative to the repo
root.

| Test / group | File | Requires | Notes |
| --- | --- | --- | --- |
| `has_rdrand_without_detcore` | `detcore/tests/misc/mod.rs` | Host RDRAND | Probes host features; returns early if RDRAND absent |
| `rdrand_rdseed_is_masked` | `detcore/tests/misc/mod.rs` | RDRAND/RDSEED **and** CPUID faulting | Runs without PMU (`det_test_fn_without_pmu`); skips if faulting unsupported |
| `getrandom_intercepted` | `detcore/tests/misc/mod.rs` | None (PMU-free) | Uses `ret_without_perf!`; belongs in portable validation |
| the 39 in-guest LiteInst CLI cases in `HOSTED_PORTABLE_CPUID_FAULTING_CLI_TESTS` (`ci/manifest-plan/src/validation_dag.rs`) | `hermit-cli/tests/cli.rs`, `hermit-cli/tests/common/liteinst_in_guest_programs.rs` | CPUID faulting | The in-guest LiteInst runtime refuses without it (`CPUID faulting is unavailable: No such device`). Local `test.cli` runs them in the pinned root; the hosted `test.cli_on_host` excludes them with an exact-name filterset |
| the six `forced_gate_*` rows in `HOSTED_PORTABLE_CPUID_FAULTING_HERMIT_UNIT_TESTS` (`ci/manifest-plan/src/validation_dag.rs`) | `hermit-cli/src/in_guest_delivery_harness.rs` | CPUID faulting; unprivileged user and PID namespaces (`unshare`); a C compiler (`cc`) | Each launches an in-guest-trap guest with the in-guest delivery gate forced on, and counts a skip as a failure. Local `test.hermit_unit` runs them in the pinned root; the hosted `test.hermit_unit_on_host` excludes them with an exact-name filterset and runs `the_parent_runner_never_forces_the_gate` |
| `tests_time`, the 29 cases that enable `max_timeslice` | `detcore/tests/time/mod.rs` | PMU (RCB counters); `tod_gettimeofday_faulting_tz_pkey_write_disabled_leaves_tv_unchanged` also needs PKU | Not ignored. Local `full` validation runs them in `privileged-test.pmu_detcore_time_cases`, after `privileged-pmu.preemption`; hosted CI does not run them. The two that disable `max_timeslice` run in `test.detcore_time` and its hosted twin (https://github.com/rrnewton/hermit/issues/3663) |
| `external_signal_interrupt`, the 25 `ptrace_` cases that bound a guest-observed wait or need a spinning thread to progress | `hermit-cli/tests/external_signal_interrupt.rs` | PMU (the preemption timer) | Not ignored. Without a PMU hermit continues with `--max-timeslice=disabled` and their 300 ms waits take 454-895 virtual ms (https://github.com/rrnewton/hermit/actions/runs/37631051557). Local `full` validation runs them in `test.pmu_integration_cases`, after `privileged-pmu.preemption`; `test.hermit_integration` and hosted CI skip them by exact name and run the binary's other 44 |
| `tests_parallelism` `futex_wait_parent`, `mem_race::`, `mem_print_race::` (`--ignored`) | `detcore/tests/parallelism*` | PMU (RCB counters) | |
| chaos schedule-bisection tests (`--ignored`) | `hermit-cli/tests/analyze.rs` | PMU **and** mount/user namespaces | `#[ignore]`: "requires PMU branch counters and working mount namespaces" |
| `strict_mode_matrix` PMU case (`--ignored`) | `hermit-cli/tests/hermit_modes.rs` | PMU and namespaces | |
| PMU-dependent slow stress tier (`--ignored`) | `hermit-cli/tests/stress_suite.rs` | PMU and namespaces | Also fast/slow stress tiers gated `#[ignore]` |
| `*_determinism`, `arbitrary_binaries`, `record_replay_matrix_*` | `hermit-cli/tests/` | User/mount namespaces (PMU for scheduling fidelity) | |
| language-runtime determinism | `hermit-cli/tests/language_runtime_determinism.rs` | Optional toolchains (Go, Ruby, Node.js, OpenJDK, OCaml, CPython) | `#[ignore]` per missing toolchain |
| `python_stdlib` | `hermit-cli/tests/python_stdlib.rs` | System CPython 3 + full `Lib/test` | |
| `leveldb`, `redis_strict`, `sqlite_veryquick` | `hermit-cli/tests/` | Network/build to fetch+build pinned LevelDB/Redis/SQLite | Slow; `#[ignore]` by default. For LevelDB, `hermit-cli/tests/prepare_leveldb.sh SOURCE_DIR BUILD_DIR` builds the fixture, and `HERMIT_LEVELDB_BUILD_DIR=BUILD_DIR cargo nextest run -p hermit-run --test leveldb --run-ignored only -E 'test(=focused_leveldb_tests_are_deterministic_under_strict)'` requests the focused case alone; an explicit request without the variable, or with an empty or wrong one, panics by name. `super.full_leveldb_strict_determinism` is where CI runs LevelDB, the unfiltered `leveldb_tests`, because it's the node that builds the fixture; `c_test` stays in the focused case until a fixture run shows it |
| the strict binder CLI tests (`--ignored`): `a_fresh_strict_run_refuses_binder`, `a_strict_replay_refuses_binder`, `a_strict_run_started_with_a_binder_descriptor_is_refused`, `a_strict_run_refuses_a_binder_device_a_thread_opens_in_a_table_of_its_own` | `hermit-cli/tests/cli.rs` | What the binder CLI tests need; the second also needs a branch counter `--strict` accepts (see PMU availability above) | `#[ignore]` as host-limited, so no validation node counts them. The first two run the guest as a client alone under Hermit against a context manager outside it, and expect `--strict`'s refusal where it opens the binder device; the third passes the device as standard input and expects the refusal at the run's start; the fourth has a thread with a descriptor table of its own open the device. Run them where that holds with `cargo nextest run -p hermit-run --test cli --run-ignored only -E 'test(strict) & test(binder)'`. Only these ignored tests cover the new binder-admission wiring end to end; they are selected by `privileged-test.binder_cli_cases`, which no scheduled host runs yet (scheduled misc-device coverage is tracked in minibeads dh-6e7lk) |
| `a_strict_preemption_replay_that_leaves_its_readmissions_ends_there` (`--ignored`) | `hermit-cli/tests/cli.rs` | A branch counter `--strict` accepts (see PMU availability above) | `#[ignore]` as host-limited, so no validation node counts it. Run it where `--strict` runs with `cargo nextest run -p hermit-run --test cli --run-ignored only -E 'test(a_strict_preemption_replay_that_leaves_its_readmissions_ends_there)'`. The decision it exercises end to end is pinned by the Detcore unit `a_strict_replay_ends_where_it_leaves_its_readmissions`, which runs everywhere |
| the binder CLI tests (`--ignored`): `a_descriptor_received_in_a_binder_transaction_is_usable`, `a_blocking_binder_read_does_not_hold_the_guests_turn`, `an_exhausted_binder_read_does_not_hold_the_guests_turn`, `a_descriptor_a_binder_read_delivers_off_the_turn_is_usable`, `a_binder_read_that_waits_beside_another_thread_is_refused_by_name`, `a_binder_write_and_read_that_waits_is_refused_by_name` | `hermit-cli/tests/cli.rs` | A binder filesystem (`CONFIG_ANDROID_BINDERFS`) that an unprivileged user and mount namespace may mount (`unshare`); a C compiler (`cc`) | `#[ignore]` as host-limited. `a_descriptor_received_in_a_binder_transaction_is_usable` and `a_blocking_binder_read_does_not_hold_the_guests_turn` are wired into `privileged-test.binder_cli_cases` (privileged lane; it selects exactly the six ignored binder identities, count pin 6, and refuses loudly, naming the missing filesystem, on a host that cannot mount binderfs). No scheduled host runs that node yet: it needs a Binderfs-capable kernel, which no current validate host has. The other four still have no validation node. Each runs the guest's context manager or sender alone under Hermit with the other side outside it, except the first, which runs both under Hermit. Run them where that holds with `cargo nextest run -p hermit-run --test cli --run-ignored only -E 'test(binder)'`; such a run fails, naming the missing filesystem, on a host without it. The binder decisions they exercise end to end are also pinned by Detcore units in `detcore/src/syscalls/binder.rs` and `detcore/src/syscalls/files.rs`, which run everywhere |
| `store_exclusive::runtime::tests::` `the_rewrite_writes_only_this_private_mapping_through_proc_mem`, `a_mapping_whose_name_now_leads_elsewhere_is_not_written`, `the_plan_follows_the_files_bytes_through_the_cache`, `a_mapping_holding_an_unsupported_mapping_symbol_is_named_unproven` (`--ignored`, aarch64 only) | `detcore/src/store_exclusive.rs` | `HERMIT_AARCH64_TEST_ROOT` names an executable disk directory with proven mapping identity; the write tests also need a forced write to a read-only private page through `/proc/self/mem`, which Linux 6.12's `proc_mem.force_override` can refuse | `#[ignore]`. Run with `cargo nextest run -p hermit-detcore --lib --run-ignored all -E 'test(store_exclusive::runtime::tests::)'`; on a host without these each fails with "this host cannot run this test: <reason>" |
| `aarch64_exclusive_rewrite` `the_in_memory_rewrite_replaces_a_provable_guests_loop_and_it_still_counts`, `a_c_library_guests_loop_is_left_with_its_reason_and_it_still_counts` (`--ignored`, aarch64 only) | `hermit-cli/tests/aarch64_exclusive_rewrite.rs` | `HERMIT_AARCH64_TEST_ROOT` names an executable disk directory; btrfs/overlayfs require actual mapped-object access through `/proc/<pid>/map_files`; `HERMIT_AARCH64_TEST_LAUNCHER` selects the supported runner; a C compiler (`cc`); ptrace | `#[ignore]`. Run with `cargo nextest run -p hermit-run --test aarch64_exclusive_rewrite --run-ignored all`; on a host without these it fails with "this host cannot run this test: <reason>" |
| `aarch64_lse::rewrite::tests::on_a_read_only_word_a_failed_exclusive_compare_exits_and_a_cas_faults` (aarch64 only) | `detcore/src/aarch64_lse/rewrite.rs` | FEAT_LSE (`HWCAP_ATOMICS`), which every host the rewrite targets has | Runs by default on aarch64; on a host without FEAT_LSE it fails with "this host cannot run this test: it lacks the FEAT_LSE atomics a CAS needs" |
| the autofs mount-introspection tests (`--ignored`): `autofs_missing_name_is_enoent_under_hermit`, `autofs_privileged_fixture_measures_triggers_and_eloop_notice` | `hermit-cli/tests/mount_introspection.rs` | An autofs mount outside `/proc` and `/sys` whose missing names answer ENOENT natively in the execution environment, plus the sudo synthetic-autofs fixture (`HERMIT_TEST_ALLOW_SUDO=1` and passwordless `sudo`) | `#[ignore]` as host-limited. Both are wired into `privileged-test.autofs_cases` (privileged lane; it proves both conditions up front in the environment that runs the tests, refuses loudly naming the missing condition, then runs exactly the two ignored identities with the node-set `HERMIT_REQUIRE_*` variables, count pin 2 executed and 0 skipped). No scheduled host runs that node yet: the pinned-root validate environment exposes neither condition, so its execution waits for an autofs-capable privileged host (tracked as P1 minibeads dh-b1go3k). Run them manually where both hold with `HERMIT_TEST_ALLOW_SUDO=1 HERMIT_REQUIRE_AUTOFS=1 HERMIT_REQUIRE_AUTOFS_FIXTURE=1 cargo nextest run -p hermit-run --test mount_introspection --run-ignored only -E 'test(autofs)'`; with the REQUIRE variables set, a missing condition fails by name instead of recording a skip |

`#[ignore]` tests are excluded from a plain `cargo test`. Scheduled or explicit
local validation may opt into them; running them requires the matching
capability, not just removing `--ignored`.

### KVM memory-hash repeatability: why the guest must be statically linked

`kvm_memory_hashes_repeat_for_a_static_guest`
(`hermit-cli/tests/kvm_info_log_determinism.rs`) asserts that KVM produces
identical stack and heap **content** hashes across two runs of the same guest. It
uses a **statically linked** guest deliberately, and that restriction is the
whole scope of the claim.

**A dynamically linked guest fails this property today, and not marginally.**
Measured on **devbig030**:

| guest | backend | stack-content hashes differing run to run |
| --- | --- | --- |
| `/bin/echo hello` (dynamic) | KVM | **98 of 113** |
| `/bin/echo hello` (dynamic) | ptrace | **0 of 193** |

The cause is known and tracked rather than papered over: the KVM backend never
delivers `rdtsc` to the Reverie `Tool`, so Detcore's existing virtualization never
runs and the guest reads a raw host-derived cycle counter, which the dynamic
loader then leaves on the stack. See
<https://github.com/rrnewton/reverie/issues/448>.

A static binary executes **zero** `rdtsc` (measured: 0, against 10 for every
dynamically linked guest tested), which is exactly why the property holds there
and only there.

When #448 lands, the static restriction should be removed and that test should
pass for a dynamic guest too — that is the intended signal.

> **Why this measurement lives here and not beside the test.** The figures above
> are only meaningful with the host they were taken on, and this project's
> reporting standard requires naming it. `scripts/check-portable-paths.sh`
> forbids literal hostnames in `.rs`, `.sh`, `.py` and similar build/run files —
> correctly, because a hostname in code is how a real host dependency starts —
> but it does not scan `.md`. Recording the provenance here keeps the measurement
> auditable without weakening that gate or writing a hostname into a test file.
> Renaming the host to something generic was rejected: it would leave a sentence
> that reads as evidence and carries none.

## Expected failure signatures

Match observed output to a cause before filing a bug. Exact strings live in
[docs/ERROR_CATALOG.md](ERROR_CATALOG.md).

### Missing or blocked PMU / perf permissions

- `--max-timeslice requires user-space perf counters ... continuing with timer preemption disabled`
- `perf_event_open is unavailable; continuing with --max-timeslice=disabled. Check the host perf_event_paranoid value ...` (`hermit-cli/src/bin/hermit/run.rs`)
- `Hardware perf counters are not supported on this machine. Records/Replays may randomly fail`
- Guest **hangs after a PMU warning**: timer preemption is disabled and a
  CPU-bound thread reaches no scheduling event.

**Action:** lower `/proc/sys/kernel/perf_event_paranoid`, grant PMU access, or
accept `--max-timeslice=disabled` (weaker scheduling fidelity). This is an
**environment** condition, not a Hermit bug.

### Unsupported / unrecognized CPU model

- `prehook: PMU RCB overshoot! ...` at ERROR means a precise PMU timer trapped
  after its expected RCB target. Detcore preserves the timer state and continues
  through normal timer handling. Add `--panic-on-rbc-overshoot` (also accepted
  as `--panic-on-rcb-overshoot`) to stop at the detection point for debugging.
- Startup timer/perf invariant errors such as `Couldn't read clock`,
  `end_of_timeslice is None`, `Timer invariant broken`, or `Failed to set timer`,
  on a host that *does* have a PMU.

**Action:** capture `lscpu` and the exact message. A PMU-capable bare-metal host
that repeatedly overshoots or rejects the model is a **CPU-support bug** worth
filing (include the diagnostic block below).

### CPUID interception / RDRAND/RDSEED mismatch

- `rdrand_rdseed_is_masked` fails an assertion like
  `virtual CPU should expose basic feature information`, or the post-mask
  `assert!(!feature.has_rdrand())` fails — the environment prevented CPUID
  faulting from taking effect or exposed an unexpected feature combination.
- `cpuid leaf 0x... subleaf 0x... not in deterministic table; returning zero
  result` — a guest probed a CPUID leaf with no deterministic table entry; the
  reported subleaf is the guest's ECX input.

**Action:** on a VM this is usually an **environment** limitation (no CPUID
faulting). On bare metal with faulting support, a reproducible mismatch may be a
product bug — report it with `grep -m1 '^flags' /proc/cpuinfo`. Do **not** weaken
the assertion to make a VM green.

### Missing namespaces

- Hermit integration tests fail to construct the container, or the CI
  mount-namespace probe reports unavailable and the job runs unit tests only.

**Action:** enable user/mount namespaces, or run on a host/runner that permits
them. Container runtimes frequently block these independently of CPU/PMU.

## Standard diagnostic block

Collect this before reporting any environment-related failure. It captures the
capability axes without leaking unrelated host detail.

```bash
uname -a
lscpu
grep -m1 '^flags' /proc/cpuinfo
cat /proc/sys/kernel/perf_event_paranoid
systemd-detect-virt || true
cargo test --workspace --no-fail-fast
cargo test -p hermit-detcore-tests --test tests_misc -- --nocapture
```

What matters in the output:

- `uname -a` / `systemd-detect-virt`: kernel version and whether you are on bare
  metal, a VM, a container, or WSL.
- `lscpu`: CPU vendor/model — the key input for CPU-model support.
- `/proc/cpuinfo` flags: presence of `rdrand`/`rdseed` and related features.
- `perf_event_paranoid`: whether unprivileged `perf_event_open` is permitted.
- The two `cargo test` lines: which specific tests pass, fail, or skip.

**Redaction:** `lscpu`, `uname -a`, and `/proc/cpuinfo` can include hostnames,
serial numbers, microcode revisions, or internal identifiers. Post only the
CPU model, feature flags, kernel version, and virtualization type relevant to
the failure; remove hostnames and any internal identifiers before sharing.
An `x86-64-v3` refusal that says `XINUSE is not stable across a host FPU
reload` also ends with the host's CPU signature and microcode revision; keep
the CPU signature and redact the microcode revision there too if you remove
it elsewhere.

## Troubleshooting flow

1. **Reproduce** with the diagnostic block above.
2. **Classify** the failure using the signatures:
   - PMU/perf or namespace signature → **adjust the environment** (grant perf
     access, enable namespaces, or use a privileged/bare-metal runner). Not a
     bug.
   - VM/container without PMU or CPUID faulting → **expected limitation**. Run
     the environment-independent subset only, or move to a capable host.
   - PMU-capable **bare-metal** host that still rejects the CPU model, or a
     reproducible CPUID/RDRAND mismatch **with** faulting support → likely a
     **product bug**; file it.
3. **Do not** delete or weaken a hardware-sensitive test to make a VM or
   restricted container green. Document the host-dependent skip instead.

## Bug-report checklist

When filing an environment-related bug, include:

- [ ] Output of the [standard diagnostic block](#standard-diagnostic-block)
      (redacted).
- [ ] The exact failing `hermit` command or `cargo test` invocation.
- [ ] The full error text and any preceding PMU/CPU/namespace warnings.
- [ ] Hermit revision (`git rev-parse HEAD`) and toolchain
      (`rustc --version`).
- [ ] Whether the failure reproduces on a second run and on a different host.
- [ ] Your classification from the [troubleshooting flow](#troubleshooting-flow)
      (environment vs suspected product bug), with reasoning.

## Related work and cross-links

- **Cargo integration-test port:** the public Cargo build does not yet cover
  Meta's 700+ internal Buck integration tests (see `AGENTS.md` → *Test*). A
  green `cargo test --workspace` is not full coverage.
- **Environment-related open issues** (current `rrnewton/hermit` tracker):
  - [#21](https://github.com/rrnewton/hermit/issues/21) — chaos stress wrapper
    falsely skips PMU-capable hosts
  - [#14](https://github.com/rrnewton/hermit/issues/14) — PMU parallelism tests
    emit unfiltered per-instruction timer traces
  - [#9](https://github.com/rrnewton/hermit/issues/9) — `vng` cannot discover the
    host kernel because Hermit virtualizes `uname -r`
  - [#6](https://github.com/rrnewton/hermit/issues/6) — virtualized host time
    corrupts QEMU guest clock calibration
  - [#94](https://github.com/rrnewton/hermit/issues/94) — privileged CI stays
    red after mount fix (statfs replay)
- **This issue:** [#11](https://github.com/rrnewton/hermit/issues/11).
- [docs/ERROR_CATALOG.md](ERROR_CATALOG.md) — exact error text → cause → fix.
- [docs/USER_GUIDE.md](USER_GUIDE.md) — host setup, PMU access, and
  troubleshooting for end users.
- [README.md](../README.md) — supported environment and quick troubleshooting.

> **Note on issue references:** issue #11's original text cited `#24`, `#40`,
> `#47`, and `#28` as bare-metal CPU failures and the Cargo-port tracker. In the
> current `rrnewton/hermit` tracker those numbers map to unrelated issues, so the
> concrete cross-links above point to the environment issues that actually exist
> today rather than to the stale numbers.

### AArch64 exclusive-rewrite fixture storage and launcher

The host-limited Detcore mapping tests and `aarch64_exclusive_rewrite` require
`HERMIT_AARCH64_TEST_ROOT` to name an existing absolute disk directory. They
inspect the actual root descriptor, reject tmpfs/ramfs and `noexec`, and never
fall back to `/tmp`, `/dev/shm` or `/run/user`. Keep generated guests, copied
libraries, summaries, recordings and caches under the registered on-disk slot.
The compiler and Hermit launcher receive the owned fixture directory as
`TMPDIR`, so their temporary output does not fall back to a host temporary
filesystem.
Disk storage does not waive mapping proof: the Detcore fixture uses its real
proc-maps identity and the normal `open_mapped` proof. On btrfs/overlayfs the
CLI probes its owned guest's actual map_files entry; the guest's complete
rewrite results remain the decisive check. Missing capabilities fail by name
when the ignored test is explicitly selected.

The CLI test honors the maintained `HERMIT_BIN` selection. For an ad-hoc agent
run, set `HERMIT_AARCH64_TEST_LAUNCHER` to the absolute path of the parent's
`bin/safehermit`; the test passes `--sh-deadline 120 --sh-bin <selected Hermit>`.
Do not set `HERMIT_BIN` to the wrapper or wrap either command in `timeout`.
Only an official validation/manifest runner that already owns execution bounds
may set the launcher to `official` for the direct selected binary. That explicit
caller declaration does not prove bounds, and agents must not select it for
ad-hoc runs. These fixtures remain ARM-only; an x86 zero-test integration build
is wiring evidence, not an ARM execution result.

### AArch64 test coverage in Cargo and Buck

Cargo discovers `hermit-cli/tests/aarch64_exclusive_rewrite.rs`, whose physical
ARM tests are ignored by default and has no scheduled CI node. Its manual,
host-limited status is recorded in `ci/undeclared-test-binaries.tsv`. The Buck
library rules do not auto-discover this integration binary: no ARM Buck
integration target or execution coverage is claimed.

The portable CLI library test and the physical integration share
`tests/common/exclusive_rewrite_summary.rs`. Both Buck library `test_srcs`
lists include that helper explicitly, just as they include other common test
sources.

Cargo's `reverie-inguest` exec-stop dev dependency is x86_64-only. The two
internal-autocargo dev-dependency overrides in `hermit-cli/BUCK` remain
unconditional: this is an **unsynchronized export exception**, not completed
Cargo/Buck metadata parity. A supported target-specific override schema and
maintained synchronization tool were not established in this public export;
no guessed metadata table is used. Internal autocargo synchronization remains
required before claiming the corresponding ARM Buck test build is supported.
