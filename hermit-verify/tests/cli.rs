/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;
use std::process::Command;
use std::process::Output;

const PASSING_SCHEDULE: &str = "flaky_cas_sequence_schedules-passing.json";
const FAILING_SCHEDULE: &str = "flaky_cas_sequence_schedules-failing.json";

fn hermit_verify_bin() -> PathBuf {
    std::env::var_os("CARGO_BIN_EXE_hermit-verify")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_hermit-verify")))
}

fn schedule(name: &str) -> PathBuf {
    if let Some(dir) = std::env::var_os("HERMIT_TEST_RESOURCES") {
        return PathBuf::from(dir).join("test-resources").join(name);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-verify should be inside the repository")
        .join("hermit-cli/test-resources")
        .join(name)
}

fn hermit_verify(args: &[&str]) -> Output {
    Command::new(hermit_verify_bin())
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to run hermit-verify with {args:?}: {error}"))
}

fn assert_success(output: &Output, command: &str) {
    assert!(
        output.status.success(),
        "{command} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn help_lists_verification_and_trace_commands() {
    let output = hermit_verify(&["--help"]);
    assert_success(&output, "hermit-verify --help");
    let help = String::from_utf8(output.stdout).expect("help should be UTF-8");

    assert!(help.contains("[OPTIONS] <COMMAND>"));
    for command in [
        "run",
        "trace-replay",
        "chaos-replay",
        "sched-trace",
        "chaos-stress",
    ] {
        assert!(help.contains(command), "missing {command:?} in:\n{help}");
    }
}

#[test]
fn schedule_diff_reports_stable_trace_distances() {
    let passing = schedule(PASSING_SCHEDULE);
    let failing = schedule(FAILING_SCHEDULE);
    let output = Command::new(hermit_verify_bin())
        .args(["sched-trace", "diff"])
        .arg(passing)
        .arg(failing)
        .output()
        .expect("failed to compare schedule traces");
    assert_success(&output, "hermit-verify sched-trace diff");

    let stdout = String::from_utf8(output.stdout).expect("diff stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("diff stderr should be UTF-8");
    assert!(stdout.contains("first schedule length: 432"));
    assert!(stdout.contains("second schedule length: 433"));
    assert!(
        stderr.contains("Swap distance  = 201"),
        "unexpected diff:\n{stderr}"
    );
    assert!(
        stderr.contains("Edit distance = 270"),
        "unexpected diff:\n{stderr}"
    );
}

#[test]
fn schedule_inspect_reports_context_switches_per_thread() {
    let passing = schedule(PASSING_SCHEDULE);
    let output = Command::new(hermit_verify_bin())
        .args(["sched-trace", "inspect"])
        .arg(passing)
        .output()
        .expect("failed to inspect schedule trace");
    assert_success(&output, "hermit-verify sched-trace inspect");

    let stdout = String::from_utf8(output.stdout).expect("inspect stdout should be UTF-8");
    for expected in [
        "Schedule length: 432",
        "Context-switch/preemption events: 7",
        "tid 3: 3 preemptions",
        "tid 5: 2 preemptions",
        "tid 7: 1 preemptions",
        "tid 9: 1 preemptions",
    ] {
        assert!(
            stdout.contains(expected),
            "missing {expected:?} in:\n{stdout}"
        );
    }
}

#[test]
fn schedule_print_filters_thread_and_strips_times() {
    let passing = schedule(PASSING_SCHEDULE);
    let output = Command::new(hermit_verify_bin())
        .args([
            "sched-trace",
            "print",
            "--indices",
            "--tid",
            "3",
            "--strip-times",
        ])
        .arg(passing)
        .output()
        .expect("failed to print schedule trace");
    assert_success(&output, "hermit-verify sched-trace print");

    let stdout = String::from_utf8(output.stdout).expect("print stdout should be UTF-8");
    assert!(
        stdout.starts_with("(0,0)     (tid3"),
        "unexpected output:\n{stdout}"
    );
    assert!(
        !stdout.contains(" time="),
        "times were not stripped:\n{stdout}"
    );
    for line in stdout.lines().filter(|line| !line.is_empty()) {
        assert!(line.contains("(tid3"), "unexpected thread in line: {line}");
    }
}

/// A stand-in for Hermit whose Nth run ends as the Nth word of OUTCOMES says:
/// the guest passing or failing, the guest killed by a signal, or one of
/// Hermit's own outcomes with the stderr line Hermit prints for it.
const SCRIPTED_HERMIT: &str = r#"#!/bin/sh
dir=$(dirname "$0")
n=$(($(cat "$dir/runs" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/runs"
set -- $OUTCOMES
eval "outcome=\${$n:-pass}"
case $outcome in
pass) exit 0 ;;
fail) exit 1 ;;
killed) kill -KILL $$ ;;
skid)
  echo 'HERMIT_SKID_OVERSHOOT rcb_actual=240935 rcb_target=240682 skid_margin=1000 overshoot=253' >&2
  echo 'HERMIT_POLICY_REFUSAL class=policy-refusal cause=skid-overshoot count=1' >&2
  exit 122 ;;
internal)
  echo 'HERMIT_INTERNAL_FAILURE class=container-child-panic' >&2
  exit 125 ;;
esac
"#;

/// `hermit-verify chaos-stress` of `/bin/true` against [`SCRIPTED_HERMIT`]
/// with OUTCOMES, and the number of Hermit runs it made.
fn chaos_stress_with(outcomes: &str) -> (Output, u32) {
    chaos_stress_with_args(outcomes, &[])
}

fn chaos_stress_with_args(outcomes: &str, extra_args: &[&str]) -> (Output, u32) {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().expect("failed to create a directory for the stand-in");
    let hermit = directory.path().join("hermit");
    std::fs::write(&hermit, SCRIPTED_HERMIT).unwrap();
    std::fs::set_permissions(&hermit, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(hermit_verify_bin())
        .arg("--hermit-bin")
        .arg(&hermit)
        .args(["chaos-stress", "--max-iterations-count", "5"])
        .args(extra_args)
        .arg("/bin/true")
        .env("OUTCOMES", outcomes)
        .output()
        .expect("failed to run hermit-verify chaos-stress");
    let runs = std::fs::read_to_string(directory.path().join("runs"))
        .map_or(0, |runs| runs.trim().parse().expect("run count"));
    (output, runs)
}

#[test]
fn chaos_stress_retries_a_skid_refusal_instead_of_counting_it() {
    let (output, runs) = chaos_stress_with("pass skid skid pass");
    assert!(
        !output.status.success(),
        "a refusal counted as a failing guest:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(runs, 7, "5 iterations and 2 retries");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("5 passing and 0 failing runs; 2 skid refusals retried"),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.lines().any(|line| line.contains("[run #2 seed=")
            && line.contains("SKID-RETRY attempt 2: HERMIT_POLICY_REFUSAL")),
        "{stderr}"
    );
}

#[test]
fn chaos_stress_finds_a_race_between_guest_outcomes() {
    let (output, runs) = chaos_stress_with("skid pass killed");
    assert_success(&output, "hermit-verify chaos-stress");
    assert_eq!(runs, 3);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Found a passing and a failing run; 1 skid refusals retried"),
        "{stdout}"
    );
}

#[test]
fn chaos_stress_parallel_jobs_run_every_iteration() {
    // The stand-in's run counter is not atomic, so only the aggregate
    // outcome is asserted: with every run passing, the search must
    // exhaust its iterations and report all five, whatever order the
    // workers finished in.
    let (output, _runs) = chaos_stress_with_args("pass pass pass pass pass", &["--jobs", "2"]);
    assert!(
        !output.status.success(),
        "no failing run was found, so the search must not succeed"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("5 passing and 0 failing runs; 0 skid refusals retried"),
        "{stdout}"
    );
}

#[test]
fn chaos_stress_refuses_zero_jobs() {
    let (output, runs) = chaos_stress_with_args("pass", &["--jobs", "0"]);
    assert!(!output.status.success());
    assert_eq!(runs, 0);
}

#[test]
fn chaos_stress_stops_when_hermit_itself_fails() {
    let (output, runs) = chaos_stress_with("pass internal fail");
    assert!(
        !output.status.success(),
        "an internal failure counted as a failing guest"
    );
    assert_eq!(runs, 2);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Hermit itself ended the run with status 125")
            && stderr.contains("HERMIT_INTERNAL_FAILURE class=container-child-panic"),
        "{stderr}"
    );
}

/// `sched-trace interpolate` refuses an input that cannot be decoded, and whose
/// slice-boundary stream header states a version this Hermit does not read or
/// version 2 (a stop-anchor table), as the policy refusal (exit 122), named, in
/// either position. A version-1 input that fails keeps its own error.
#[test]
fn interpolate_refuses_an_undecodable_stream_record_by_its_header() {
    let directory = tempfile::tempdir().unwrap();
    let valid = schedule(PASSING_SCHEDULE);
    let record = |name: &str, version: u32, record_count: u32| {
        let path = directory.path().join(name);
        std::fs::write(
            &path,
            serde_json::json!({
                "slice_boundary_recording": {
                    "preemptions": {"per_thread": {}, "global": []},
                    "schedule": {
                        "protocol": "hermit-slice-boundaries", "version": version,
                        "record_count": record_count, "boundary_count": 0, "records": []
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        path
    };
    let interpolate = |a: &PathBuf, b: &PathBuf| {
        hermit_verify(&[
            "sched-trace",
            "interpolate",
            "50",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
        ])
    };
    let mut unrefused = Vec::new();
    for (refused, named) in [
        (record("version-3.json", 3, 0), "UnsupportedProtocol"),
        (record("version-2-no-table.json", 2, 0), "version-2 stream"),
    ] {
        for (a, b) in [(&refused, &valid), (&valid, &refused)] {
            let output = interpolate(a, b);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if output.status.code() != Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
                || !stderr.contains(named)
            {
                unrefused.push(format!("{a:?} {b:?}: {}: {stderr}", output.status));
            }
        }
    }
    assert!(
        unrefused.is_empty(),
        "{} inputs not refused by name:\n{}",
        unrefused.len(),
        unrefused.join("\n")
    );
    let broken = record("version-1-broken.json", 1, 99);
    let output = interpolate(&broken, &valid);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert_ne!(
        output.status.code(),
        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        "{stderr}"
    );
    assert!(!stderr.contains("version-2 stream"), "{stderr}");
}

/// The run use case against a scripted Hermit, with the skid record file a
/// counting harness gives it when `record` is set.
fn run_use_case_with(outcomes: &str, record: bool) -> (Output, u32, String) {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().expect("failed to create a directory");
    let hermit = directory.path().join("hermit");
    std::fs::write(
        &hermit,
        SCRIPTED_HERMIT.replace(
            "dir=$(dirname \"$0\")",
            "case $* in *log-diff*) exit 0;; esac\ndir=$(dirname \"$0\")",
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hermit, std::fs::Permissions::from_mode(0o755)).unwrap();
    let record_path = directory.path().join("retries");
    std::fs::write(&record_path, "").unwrap();
    let mut command = Command::new(hermit_verify_bin());
    command
        .arg("--hermit-bin")
        .arg(&hermit)
        .args(["run", "--run-count", "1", "/bin/true"])
        .env("OUTCOMES", outcomes)
        .env_remove("HERMIT_SKID_RETRY_FILE");
    if record {
        command.env("HERMIT_SKID_RETRY_FILE", &record_path);
    }
    let output = command.output().expect("failed to run hermit-verify run");
    let runs = std::fs::read_to_string(directory.path().join("runs"))
        .map_or(0, |runs| runs.trim().parse().expect("run count"));
    let retries = std::fs::read_to_string(&record_path).unwrap();
    (output, runs, retries)
}

#[test]
fn the_run_use_case_retries_a_skid_only_for_a_counting_harness() {
    let (output, runs, retries) = run_use_case_with("skid pass", true);
    assert_success(&output, "hermit-verify run with a skid then a pass");
    assert_eq!(runs, 2);
    assert_eq!(retries.lines().count(), 1, "{retries}");
    assert!(
        retries.contains("SKID-RETRY hermit-verify: attempt 1"),
        "{retries}"
    );

    // Without the record file the caller owns the retry, as replay_modes
    // does, so the refusal reaches it exactly as it always did.
    let (output, runs, _) = run_use_case_with("skid pass", false);
    assert!(!output.status.success());
    assert_eq!(runs, 1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("HERMIT_POLICY_REFUSAL"), "{stdout}");
}

#[test]
fn the_run_use_case_exhausts_the_skid_budget_by_name() {
    let (output, runs, retries) = run_use_case_with("skid skid skid skid skid pass", true);
    assert!(!output.status.success());
    assert_eq!(runs, 5);
    assert_eq!(retries.lines().count(), 4, "{retries}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("SKID-INFRA"), "{stderr}");
}

#[test]
fn the_run_use_case_keeps_a_non_skid_failure() {
    let (output, runs, retries) = run_use_case_with("internal pass", true);
    assert!(!output.status.success());
    assert_eq!(runs, 1);
    assert!(retries.is_empty(), "{retries}");
}
