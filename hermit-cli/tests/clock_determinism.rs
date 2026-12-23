/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

mod common;

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;

use common::hermit_binary;
use common::nondeterminism::NondeterminismCase;

const DETERMINISM_RUNS: usize = 5;
const REPEATABLE_EPOCH: &str = "2000-12-31T23:59:59.123456789Z";

static HERMIT_CLOCK_LOCK: Mutex<()> = Mutex::new(());
static CLOCK_GUEST: OnceLock<PathBuf> = OnceLock::new();
static REPLAY_EPOCH_GUEST: OnceLock<PathBuf> = OnceLock::new();
static CALLBACK_BOUNDARY_GUEST: OnceLock<PathBuf> = OnceLock::new();

fn command_output(mut command: Command, label: &str) -> Output {
    hermit_binary::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = common::hermit_binary::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "{label} failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

fn hermit_clock_lock() -> MutexGuard<'static, ()> {
    HERMIT_CLOCK_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn clock_guest() -> &'static Path {
    CLOCK_GUEST
        .get_or_init(|| {
            let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("hermit-cli should be inside the repository");
            let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("clock-determinism-{}", std::process::id()));
            fs::create_dir_all(&build_root)
                .expect("failed to create clock determinism build directory");
            let binary = build_root.join("clock_determinism");

            let mut command = Command::new("cc");
            command
                .args([
                    "-O0",
                    "-g",
                    "-D_GNU_SOURCE",
                    "-std=c11",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                ])
                .arg(repository.join("tests/c/clock_determinism.c"))
                .arg("-o")
                .arg(&binary);
            command_output(command, "clock determinism guest compilation");
            binary
        })
        .as_path()
}

/// Two spinning threads plus eight absolute CLOCK_REALTIME samples; see
/// `tests/c/replay_epoch_probe.c`.
fn replay_epoch_guest() -> &'static Path {
    REPLAY_EPOCH_GUEST
        .get_or_init(|| {
            let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("hermit-cli should be inside the repository");
            let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("clock-determinism-{}", std::process::id()));
            fs::create_dir_all(&build_root)
                .expect("failed to create clock determinism build directory");
            let binary = build_root.join("replay_epoch_probe");

            let mut command = Command::new("cc");
            command
                .args([
                    "-O0",
                    "-g",
                    "-pthread",
                    "-D_GNU_SOURCE",
                    "-std=c11",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                ])
                .arg(repository.join("tests/c/replay_epoch_probe.c"))
                .arg("-o")
                .arg(&binary);
            command_output(command, "replay epoch guest compilation");
            binary
        })
        .as_path()
}

/// Direct, unrolled syscalls give software callbacks distinct progress/time
/// coordinates without advancing the conditional-branch counter.
fn callback_boundary_guest() -> &'static Path {
    CALLBACK_BOUNDARY_GUEST
        .get_or_init(|| {
            let repository = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
            let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("clock-callback-boundaries-{}", std::process::id()));
            fs::create_dir_all(&build_root).unwrap();
            let binary = build_root.join("clock_unrolled");
            let mut command = Command::new("cc");
            command
                .args([
                    "-std=gnu11",
                    "-O2",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-nostdlib",
                    "-static",
                    "-fno-stack-protector",
                    "-fno-pie",
                    "-no-pie",
                    "-Wl,--build-id=none",
                ])
                .arg(repository.join("tests/c/preemption_callback_boundaries.c"))
                .arg("-o")
                .arg(&binary);
            command_output(command, "unrolled callback guest compilation");
            binary
        })
        .as_path()
}

/// One run of the replay-epoch guest. Only `epoch_env` may supply
/// `HERMIT_EPOCH`, so an omitted epoch really is omitted.
fn run_replay_epoch_guest(options: &[String], epoch_env: Option<&str>) -> Output {
    let mut command = Command::new(hermit_binary::hermit_binary());
    command.env_remove("HERMIT_EPOCH");
    if let Some(epoch) = epoch_env {
        command.env("HERMIT_EPOCH", epoch);
    }
    command.args([
        "run",
        "--base-env=minimal",
        // `--no-virtualize-cpuid` serves the host's CPUID, so the guest sees no
        // profile's table. x86-64-v2 is named because it is the one profile
        // admitted without CPUID virtualization: unnamed, `--cpu-profile=auto`
        // picks x86-64-v3 for a guest that declares it (as CentOS 10 binaries and
        // crt objects do), and v3 is refused without CPUID virtualization.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
    ]);
    command.args(options).arg("--").arg(replay_epoch_guest());
    hermit_binary::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    common::hermit_binary::hermit_output(&rendered, &mut command)
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// Whether the run warned that it drew its epoch from the host clock. Hermit
/// reports nothing of an explicit epoch or one adopted from a recording.
fn warns_of_a_host_clock_epoch(output: &Output) -> bool {
    String::from_utf8_lossy(&output.stderr)
        .contains(" WARN hermit::controller: this run drew its epoch from the host")
}

/// The probe's clock trajectory: all eight samples and the completion marker.
fn assert_full_trajectory(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let samples = stdout
        .lines()
        .filter(|line| line.starts_with("sample "))
        .count();
    assert_eq!(samples, 8, "stdout:\n{stdout}");
    assert!(
        stdout.ends_with("replay-epoch-probe-ok\n"),
        "stdout:\n{stdout}"
    );
}

fn schedule_path(name: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("clock-determinism-{}", std::process::id()));
    fs::create_dir_all(&directory).expect("failed to create schedule directory");
    let path = directory.join(name);
    let _ = fs::remove_file(&path);
    path
}

fn run_clock_matrix(iteration: usize) -> Vec<u8> {
    let mut command = Command::new(hermit_binary::hermit_binary());
    command.args([
        "run",
        "--base-env=minimal",
        // x86-64-v2 beside --no-virtualize-cpuid: see run_replay_epoch_guest.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
    ]);
    command.arg(format!("--epoch={REPEATABLE_EPOCH}")).arg("--");
    command.arg(clock_guest());
    let output = command_output(
        command,
        &format!("clock determinism matrix, iteration {}", iteration + 1),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "CLOCK_REALTIME ",
        "CLOCK_MONOTONIC ",
        "CLOCK_PROCESS_CPUTIME_ID ",
        "CLOCK_THREAD_CPUTIME_ID ",
        "CLOCK_BOOTTIME ",
        "gettimeofday consistent ",
        "clock matrix success\n",
    ] {
        assert!(
            stdout.contains(expected),
            "clock matrix iteration {} omitted {expected:?}\nstdout:\n{stdout}\nstderr:\n{}",
            iteration + 1,
            String::from_utf8_lossy(&output.stderr),
        );
    }
    output.stdout
}

fn run_date_at_epoch(epoch: Option<&str>) -> Output {
    let mut command = Command::new(hermit_binary::hermit_binary());
    // Keep the omitted-input case independent of the caller's valid override.
    // Environment precedence is covered separately in isolated parser children.
    command.env_remove("HERMIT_EPOCH");
    command.args([
        "run",
        "--base-env=minimal",
        // x86-64-v2 beside --no-virtualize-cpuid: see run_replay_epoch_guest.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
    ]);
    if let Some(epoch) = epoch {
        command.arg(format!("--epoch={epoch}"));
    }
    command.args(["--", "/bin/date", "+%s.%N"]);
    command_output(command, "virtual epoch date probe")
}

#[test]
fn default_virtual_epoch_tracks_invocation_start_and_is_reported() {
    let _guard = hermit_clock_lock();
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let output = run_date_at_epoch(None);
    let after = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let observed = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<f64>()
        .unwrap();
    assert!(
        observed >= before && observed <= after + 1.0,
        "default virtual epoch {observed} was not captured near host now [{before}, {after}]"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(warns_of_a_host_clock_epoch(&output), "{stderr}");
    assert!(stderr.contains("; rerun it with: "), "{stderr}");
}

#[test]
fn explicit_virtual_epoch_reproduces_identical_observed_time() {
    let _guard = hermit_clock_lock();
    let first = run_date_at_epoch(Some(REPEATABLE_EPOCH));
    let second = run_date_at_epoch(Some(REPEATABLE_EPOCH));
    assert_eq!(first.stdout, second.stdout);
    let rendered = String::from_utf8_lossy(&first.stdout);
    let (seconds, nanos) = rendered.trim().split_once('.').unwrap();
    let observed = seconds.parse::<u64>().unwrap() * 1_000_000_000 + nanos.parse::<u64>().unwrap();
    let epoch = 978_307_199_123_456_789;
    assert!(
        (epoch..epoch + 1_000_000_000).contains(&observed),
        "explicit epoch did not seed the expected virtual-time trajectory: {observed}"
    );
    for output in [first, second] {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("hermit::controller"), "{stderr}");
    }
}

#[test]
fn clock_apis_are_deterministic_across_five_runs() {
    let _guard = hermit_clock_lock();
    let baseline = run_clock_matrix(0);

    for iteration in 1..DETERMINISM_RUNS {
        assert_eq!(
            run_clock_matrix(iteration),
            baseline,
            "clock matrix changed output on iteration {}",
            iteration + 1,
        );
    }
}

// NONDET_SOURCE: timestamp
#[test]
fn strict_mode_eliminates_native_clock_nondeterminism() {
    let _guard = hermit_clock_lock();
    let case =
        NondeterminismCase::new("timestamp", Path::new("/bin/date"), &["+%s%N"]).with_retries(5);

    case.assert_nondeterministic_without_hermit();
    case.assert_nondeterministic_with_noop_verify();
    case.assert_deterministic_with_strict();
}

const REPEATABLE_EPOCH_RFC3339: &str = "2000-12-31T23:59:59.123456789+00:00";

/// <https://github.com/rrnewton/hermit/issues/3411>: a preemption record holds
/// absolute virtual times measured from the recording's epoch, so a replay
/// whose epoch was omitted must start its clock there instead of at a fresh
/// host-clock sample. The replayed run then prints the same eight absolute
/// clock samples, for both replay flags. (With `--max-timeslice=disabled` the
/// samples advance by per-syscall charges; the PMU-driven chaos case that
/// replays real preemption points is `run_chaos_preemption_replay_reuses_the_recorded_epoch`
/// in cli.rs.)
#[test]
fn replay_with_an_omitted_epoch_starts_from_the_recorded_epoch() {
    let _guard = hermit_clock_lock();
    for flag in ["--replay-preemptions-from", "--replay-schedule-from"] {
        let schedule = schedule_path("recorded-at-explicit-epoch.json");
        let recorded = run_replay_epoch_guest(
            &[
                format!("--epoch={REPEATABLE_EPOCH}"),
                format!("--record-preemptions-to={}", schedule.display()),
            ],
            None,
        );
        assert_success(&recorded, "recording");
        assert_full_trajectory(&recorded);
        assert!(!warns_of_a_host_clock_epoch(&recorded));

        let replayed = run_replay_epoch_guest(&[format!("{flag}={}", schedule.display())], None);
        assert_success(&replayed, flag);
        // Adopted from the recording, not drawn from the host clock; the
        // identical clock samples below show which epoch it was.
        assert!(!warns_of_a_host_clock_epoch(&replayed), "{flag}");
        assert_eq!(
            String::from_utf8_lossy(&replayed.stdout),
            String::from_utf8_lossy(&recorded.stdout),
            "{flag} did not reproduce the recorded clock trajectory"
        );
    }
}

/// The hermit-verify shape of <https://github.com/rrnewton/hermit/issues/3411>:
/// both runs omit the epoch, so the recording samples the host clock and the
/// replay, a separate process started later, must reuse that sample.
#[test]
fn replay_of_a_host_clock_recording_reuses_its_epoch() {
    let _guard = hermit_clock_lock();
    let schedule = schedule_path("recorded-at-host-now.json");
    let recorded = run_replay_epoch_guest(
        &[format!("--record-preemptions-to={}", schedule.display())],
        None,
    );
    assert_success(&recorded, "recording");
    assert!(warns_of_a_host_clock_epoch(&recorded));

    let replayed = run_replay_epoch_guest(
        &[format!("--replay-preemptions-from={}", schedule.display())],
        None,
    );
    assert_success(&replayed, "replay");
    assert!(!warns_of_a_host_clock_epoch(&replayed));
    assert_full_trajectory(&replayed);
    assert_eq!(replayed.stdout, recorded.stdout);
}

/// <https://github.com/rrnewton/hermit/issues/3413>: an explicit epoch that
/// contradicts the recording used to panic mid-replay with "Cannot set end of
/// timeslice". It is now refused before the guest starts, naming both epochs,
/// whether it came from `--epoch` or `HERMIT_EPOCH`, and with or without
/// virtual time. An explicit epoch equal to the recorded one is accepted.
#[test]
fn replay_refuses_an_explicit_epoch_that_contradicts_the_recording() {
    let _guard = hermit_clock_lock();
    let schedule = schedule_path("recorded-for-refusal.json");
    let recorded = run_replay_epoch_guest(
        &[
            format!("--epoch={REPEATABLE_EPOCH}"),
            format!("--record-preemptions-to={}", schedule.display()),
        ],
        None,
    );
    assert_success(&recorded, "recording");
    let replay = format!("--replay-preemptions-from={}", schedule.display());

    for (options, epoch_env) in [
        (
            vec!["--epoch=2026-01-01T00:00:00Z".to_owned(), replay.clone()],
            None,
        ),
        (vec![replay.clone()], Some("2026-01-01T00:00:00Z")),
        // Detcore's logical clock, which the recorded timeslice ends are
        // measured on, starts at the epoch even without virtual time.
        (
            vec![
                "--no-virtualize-time".to_owned(),
                "--no-virtualize-metadata".to_owned(),
                "--epoch=2026-01-01T00:00:00Z".to_owned(),
                replay.clone(),
            ],
            None,
        ),
    ] {
        let refused = run_replay_epoch_guest(&options, epoch_env);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        // EXIT-CLASS: hermit
        assert_eq!(refused.status.code(), Some(122), "{options:?}: {stderr}");
        assert!(
            stderr.contains("HERMIT_POLICY_REFUSAL class=policy-refusal"),
            "{stderr}"
        );
        assert!(
            stderr.contains("the explicit virtual-time epoch 2026-01-01T00:00:00+00:00"),
            "{stderr}"
        );
        assert!(
            stderr.contains(&format!("pass --epoch={REPEATABLE_EPOCH_RFC3339}")),
            "{stderr}"
        );
        assert!(!stderr.contains("Cannot set end of timeslice"), "{stderr}");
        assert!(
            !stderr.contains("HERMIT_SKID_OVERSHOOT preemption replay"),
            "{stderr}"
        );
        assert!(
            refused.stdout.is_empty(),
            "the guest ran despite the refusal: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
    }

    let agreeing = run_replay_epoch_guest(&[format!("--epoch={REPEATABLE_EPOCH}"), replay], None);
    assert_success(&agreeing, "replay with the recorded epoch");
    assert!(!warns_of_a_host_clock_epoch(&agreeing));
    assert_eq!(agreeing.stdout, recorded.stdout);
}

/// With `--no-virtualize-time` the guest reads the host clock and there is no
/// epoch notice, but detcore's logical clock -- which recorded timeslice ends
/// are measured on -- still starts at the epoch. So an omitted epoch is adopted
/// from the recording there too, which the replay's own recording shows. The
/// guest is `/bin/true` because strict mode refuses a host clock read without
/// virtual time.
#[test]
fn replay_without_virtual_time_adopts_the_recorded_epoch() {
    let _guard = hermit_clock_lock();
    let schedule = schedule_path("true-recorded-at-explicit-epoch.json");
    let rerecorded = schedule_path("true-rerecorded-without-virtual-time.json");
    let run = |options: &[String]| {
        let mut command = Command::new(hermit_binary::hermit_binary());
        command.env_remove("HERMIT_EPOCH").args([
            "run",
            "--base-env=minimal",
            // x86-64-v2 beside --no-virtualize-cpuid: see run_replay_epoch_guest.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=disabled",
        ]);
        command.args(options).args(["--", "/bin/true"]);
        command_output(command, &format!("{options:?}"))
    };
    run(&[
        format!("--epoch={REPEATABLE_EPOCH}"),
        format!("--record-preemptions-to={}", schedule.display()),
    ]);
    run(&[
        "--no-virtualize-time".to_owned(),
        "--no-virtualize-metadata".to_owned(),
        format!("--replay-preemptions-from={}", schedule.display()),
        format!("--record-preemptions-to={}", rerecorded.display()),
    ]);
    let rerecord = hermit_binary::recorded_preemption_json(&rerecorded);
    assert_eq!(
        rerecord["epoch"], "2000-12-31T23:59:59.123456789Z",
        "a --no-virtualize-time replay did not start from the recorded epoch: {rerecord}"
    );
}

/// <https://github.com/rrnewton/hermit/issues/4082>: RCB0 is not a callback
/// identity. An Exec point must not fire at ThreadStart, and successive clock
/// syscalls at the same RCB must retain their actual phase/progress/time.
#[test]
fn preemption_replay_preserves_equal_rcb_software_callback_boundaries() {
    let _guard = hermit_clock_lock();
    let recorded_path = schedule_path("unrolled-clock-record.json");
    let replayed_path = schedule_path("unrolled-clock-replay.json");
    let run = |record: &Path, replay: Option<&Path>| {
        let mut command = Command::new(hermit_binary::hermit_binary());
        command.args([
            "run",
            "--strict",
            "--base-env=minimal",
            "--epoch=2026-10-25T00:00:00Z",
            "--clock-multiplier=.1",
            "--target-timeslice=20000",
            "--max-timeslice=100000",
            "--target-timeslice-syscalls-only",
            "--futex-wake-yields",
            "--seed=1",
            "--chaos",
            "--sched-seed=1",
        ]);
        if let Some(replay) = replay {
            command.arg(format!("--replay-preemptions-from={}", replay.display()));
        } else {
            command.arg("--imprecise-timers");
        }
        command
            .arg(format!("--record-preemptions-to={}", record.display()))
            // This test asserts Hermit stderr exactly; a `--pinned-cpu`
            // notice (another run holds the CPU) is placement, not what it
            // checks.
            .arg("--pinned-cpu-notice=off")
            .arg("--")
            .arg(callback_boundary_guest());
        hermit_binary::configure_guest_execution(&mut command);
        let rendered = format!("{command:?}");
        // This branchless guest needs no physical timer delivery or retry.
        let output = hermit_binary::hermit_output_attempts(&rendered, 1, &mut command);
        assert_success(&output, &rendered);
        assert_eq!(output.stdout, b"CLOCK_OK\n");
        // The read-only /proc warning is host placement, like the
        // pinned-CPU notice above: this guest never writes procfs.
        assert!(
            output.stderr.is_empty()
                || output.stderr == hermit::proc_mount::READONLY_WARNING.as_bytes(),
            "{output:?}"
        );
        output
    };
    let recorded = run(&recorded_path, None);
    let original = fs::read(&recorded_path).unwrap();
    let record = hermit_binary::recorded_preemption_json(&recorded_path);
    let checkpoints = record["callback_checkpoints"].as_object().unwrap();
    let mut exec_at_rcb_zero = false;
    let mut distinct_equal_rcb_endpoints = false;
    for points in checkpoints.values() {
        let points = points.as_array().unwrap();
        exec_at_rcb_zero |= points.iter().any(|point| {
            let origin = &point["origin"];
            origin["callback"] == "Exec"
                && origin["site"] == "Prehook"
                && origin["rcbs"].as_u64() == Some(0)
                && origin["progress"].as_u64() == Some(3)
        });
        distinct_equal_rcb_endpoints |= points.windows(2).any(|pair| {
            let left = &pair[0]["origin"];
            let right = &pair[1]["origin"];
            right["callback"] == serde_json::json!({ "Syscall": 228 })
                && right["site"] == "Posthook"
                && left["rcbs"].as_u64().unwrap() == right["rcbs"].as_u64().unwrap()
                && left["progress"].as_u64().unwrap() < right["progress"].as_u64().unwrap()
                && left["time"].as_u64().unwrap() < right["time"].as_u64().unwrap()
        });
    }
    assert!(
        exec_at_rcb_zero,
        "the recording missed the startup counterexample"
    );
    assert!(
        distinct_equal_rcb_endpoints,
        "the recording did not exercise distinct equal-RCB callback boundaries"
    );
    let replayed = run(&replayed_path, Some(&recorded_path));
    assert_eq!(replayed.stdout, recorded.stdout);
    assert_eq!(fs::read(&recorded_path).unwrap(), original);
    // Compare the complete wire bytes, including every event, callback, clock,
    // priority and register field. No normalization or summary-only oracle.
    assert_eq!(fs::read(&replayed_path).unwrap(), original);
}

/// The notice for an inoperative `--imprecise-timers` is debug-only in
/// the real binary: with `--log debug --log-file` it lands in the log
/// exactly once, because the run emits it after its tracing subscriber
/// exists, and a default-level run says nothing on stderr or in its
/// log. No PMU is needed: the notice's predicate reads only the
/// imprecise-timers and recording flags, so this test records with
/// `--max-timeslice=disabled`, the portable shape this file's other
/// recording tests use. With a timeslice armed, a host without a
/// usable performance counter would downgrade it with a stderr
/// warning, which is placement, not what this test measures.
#[test]
fn imprecise_timers_notice_is_once_in_the_debug_log_and_never_on_stderr() {
    let _guard = hermit_clock_lock();
    const NOTICE: &str = "--imprecise-timers does not apply to recorded slice ends";
    let run = |label: &str, debug: bool| -> String {
        let record = schedule_path(&format!("imprecise-notice-{label}-record.json"));
        let log = schedule_path(&format!("imprecise-notice-{label}.log"));
        let mut command = Command::new(hermit_binary::hermit_binary());
        command.env_remove("HERMIT_EPOCH");
        if debug {
            command.args(["--log", "debug"]);
        }
        command.arg("--log-file").arg(&log);
        command.args([
            "run",
            "--strict",
            "--base-env=minimal",
            // x86-64-v2 beside --no-virtualize-cpuid: see
            // run_replay_epoch_guest.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=disabled",
            "--imprecise-timers",
        ]);
        command
            .arg(format!("--epoch={REPEATABLE_EPOCH}"))
            .arg(format!("--record-preemptions-to={}", record.display()))
            .args(["--", "/bin/true"]);
        hermit_binary::configure_guest_execution(&mut command);
        let rendered = format!("{command:?}");
        let output = hermit_binary::hermit_output_attempts(&rendered, 1, &mut command);
        assert_success(&output, &rendered);
        assert!(output.stdout.is_empty(), "{label} run: {output:?}");
        assert!(
            output.stderr.is_empty(),
            "{label} run wrote to stderr: {output:?}"
        );
        fs::read_to_string(&log)
            .unwrap_or_else(|error| panic!("{label} run left no log file at {log:?}: {error}"))
    };

    let debug_log = run("debug", true);
    assert_eq!(
        debug_log.matches(NOTICE).count(),
        1,
        "debug log:\n{debug_log}"
    );
    assert!(
        debug_log
            .lines()
            .any(|line| line.contains("DEBUG") && line.contains(NOTICE)),
        "debug log:\n{debug_log}"
    );

    let default_log = run("default", false);
    assert_eq!(
        default_log.matches(NOTICE).count(),
        0,
        "default log:\n{default_log}"
    );
}

/// A verification leg installs its own tracing subscriber, so it must
/// emit the same debug-only notice after that subscriber exists. With
/// canonical verification and an explicit debug level, the golden
/// verification log contains the notice exactly once; with the default
/// canonical level (INFO when no `--log` is given) it contains none.
/// Neither invocation writes the notice to stderr. No PMU is needed:
/// as in the non-verification notice test above, recording uses
/// `--max-timeslice=disabled`.
#[test]
fn imprecise_timers_notice_is_once_in_a_debug_verification_leg_and_absent_by_default() {
    let _guard = hermit_clock_lock();
    const NOTICE: &str = "--imprecise-timers does not apply to recorded slice ends";
    let run = |label: &str, debug: bool| -> String {
        let record = schedule_path(&format!("imprecise-notice-verify-{label}-record.json"));
        let logs = schedule_path(&format!("imprecise-notice-verify-{label}.logs"));
        if logs.exists() {
            fs::remove_dir_all(&logs)
                .unwrap_or_else(|error| panic!("{label} verification log directory: {error}"));
        }
        fs::create_dir_all(&logs)
            .unwrap_or_else(|error| panic!("{label} verification log directory: {error}"));
        let mut command = Command::new(hermit_binary::hermit_binary());
        command.env_remove("HERMIT_EPOCH");
        if debug {
            command.args(["--log", "debug"]);
        }
        command.args([
            "run",
            "--strict",
            "--verify",
            "--verify-strict",
            "--keep-logs",
            "--base-env=minimal",
            // x86-64-v2 beside --no-virtualize-cpuid: see
            // run_replay_epoch_guest.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=disabled",
            "--imprecise-timers",
        ]);
        command
            .arg(format!("--epoch={REPEATABLE_EPOCH}"))
            .arg(format!("--record-preemptions-to={}", record.display()))
            .arg("--verify-log-dir")
            .arg(&logs)
            .args(["--", "/bin/true"]);
        hermit_binary::configure_guest_execution(&mut command);
        let rendered = format!("{command:?}");
        let output = hermit_binary::hermit_output_attempts(&rendered, 1, &mut command);
        assert_success(&output, &rendered);
        assert!(output.stdout.is_empty(), "{label} run: {output:?}");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains(NOTICE),
            "{label} run wrote the notice to stderr: {output:?}"
        );
        let mut retained = fs::read_dir(&logs)
            .unwrap_or_else(|error| panic!("{label} verification logs at {logs:?}: {error}"))
            .map(|entry| {
                entry
                    .unwrap_or_else(|error| {
                        panic!("{label} verification log entry at {logs:?}: {error}")
                    })
                    .path()
            })
            .filter(|path| path.is_file())
            .collect::<Vec<_>>();
        retained.sort();
        assert_eq!(
            retained.len(),
            1,
            "{label} verification retained logs: {retained:?}"
        );
        fs::read_to_string(&retained[0])
            .unwrap_or_else(|error| panic!("{label} verification log at {retained:?}: {error}"))
    };

    let debug_log = run("debug", true);
    assert_eq!(
        debug_log.matches(NOTICE).count(),
        1,
        "debug verification log:\n{debug_log}"
    );
    assert!(
        debug_log
            .lines()
            .any(|line| line.contains("DEBUG") && line.contains(NOTICE)),
        "debug verification log:\n{debug_log}"
    );

    let default_log = run("default", false);
    assert_eq!(
        default_log.matches(NOTICE).count(),
        0,
        "default verification log:\n{default_log}"
    );
}
