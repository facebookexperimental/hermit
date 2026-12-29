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
unfinished) printf 'no newline' >&2; exit 0 ;;
refused_midline) printf 'no newline%s' "$REFUSED_STDERR" >&2; exit 122 ;;
guest122) echo 'the guest exits 122 itself' >&2; exit 122 ;;
refused) printf %s "$REFUSED_STDERR" >&2; exit 122 ;;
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

/// What Hermit wrote to stderr when it refused `date` on an Intel host whose
/// XSAVE state is not repeatable, from a run that exited 122, with the boot ID
/// replaced.
const REFUSED_STDERR: &str = "HERMIT_POLICY_REFUSAL class=policy-refusal
Error: --cpu-profile x86-64-v3 refused: XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 against 0x2e7, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (decided-cached: boot 00000000-0000-4000-8000-000000000000) (host CPU GenuineIntel family 0x6 model 0x8f stepping 0x8, microcode 0x2b000620 on cpu0)
     > Hermit refused the run: a fail-closed policy stopped it before completion. This is not a hermit failure; the refusal reason is above.
";

const REFUSED: i32 = detcore_model::HERMIT_POLICY_REFUSAL_EXIT;

/// What the scripted Hermit's `skid` and `internal` runs write to stderr.
const SKID_STDERR: &str =
    "HERMIT_SKID_OVERSHOOT rcb_actual=240935 rcb_target=240682 skid_margin=1000 overshoot=253
HERMIT_POLICY_REFUSAL class=policy-refusal cause=skid-overshoot count=1
";
const INTERNAL_STDERR: &str = "HERMIT_INTERNAL_FAILURE class=container-child-panic\n";

/// Every way hermit-verify runs Hermit twice and compares the runs.
const COMPARING_MODES: [&[&str]; 8] = [
    &["run"],
    &["run", "--isolate-workdir", "--hermit-arg=--chaos"],
    &["trace-replay"],
    &["trace-replay", "--strip-times"],
    &["trace-replay", "--strip-times", "--chaos"],
    &["trace-replay", "--split-branches"],
    &["chaos-replay"],
    &["chaos-replay", "--isolate-workdir", "--hermit-arg=--chaos"],
];

/// `hermit-verify OPTIONS MODE /bin/true` against [`SCRIPTED_HERMIT`] with
/// OUTCOMES, and the number of Hermit runs it made. The stand-in also records
/// a schedule where it is asked to and finds no difference between two logs,
/// so a mode's outcome depends on OUTCOMES alone. A counting harness's skid
/// record file, which `run_probed.py` always gives hermit-verify, is there if
/// COUNTED.
fn verify_with(counted: bool, options: &[&str], mode: &[&str], outcomes: &str) -> (Output, u32) {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().expect("failed to create a directory for the stand-in");
    let hermit = directory.path().join("hermit");
    let script = SCRIPTED_HERMIT.replacen(
        "#!/bin/sh\n",
        "#!/bin/sh
case $* in *log-diff*) exit 0 ;; esac
for arg; do
  case $arg in --record-preemptions-to=*) cp \"$SCHEDULE\" \"${arg#*=}\" ;; esac
done
",
        1,
    );
    std::fs::write(&hermit, script).unwrap();
    std::fs::set_permissions(&hermit, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::new(hermit_verify_bin());
    command
        .arg("--hermit-bin")
        .arg(&hermit)
        .args(options)
        .args(mode)
        .arg("/bin/true")
        .env("OUTCOMES", outcomes)
        .env("SCHEDULE", schedule(PASSING_SCHEDULE))
        .env("REFUSED_STDERR", REFUSED_STDERR)
        .env_remove("HERMIT_SKID_RETRY_FILE");
    if counted {
        let record = directory.path().join("retries");
        std::fs::write(&record, "").unwrap();
        command.env("HERMIT_SKID_RETRY_FILE", record);
    }
    let output = command.output().expect("failed to run hermit-verify");
    let runs = std::fs::read_to_string(directory.path().join("runs"))
        .map_or(0, |runs| runs.trim().parse().expect("run count"));
    (output, runs)
}

#[test]
fn a_refused_run_exits_122_with_hermit_s_own_lines_in_every_mode() {
    for (mode, counted) in COMPARING_MODES
        .into_iter()
        .flat_map(|mode| [(mode, false), (mode, true)])
    {
        // The control: without a refusal, this mode passes here.
        let (output, runs) = verify_with(counted, &[], mode, "pass pass");
        assert_success(&output, &format!("{mode:?} of two passing runs"));
        assert_eq!(runs, 2, "{mode:?}");

        // --allow-nonzero-exit accepts a guest's status, never a refusal: two
        // refused runs are alike, and comparing them would pass.
        for options in [&[][..], &["--allow-nonzero-exit"]] {
            for (outcomes, expected_runs) in [("refused refused", 1), ("pass refused", 2)] {
                let case = format!("counted={counted} {options:?} {mode:?} {outcomes}");
                let (output, runs) = verify_with(counted, options, mode, outcomes);
                assert_eq!(output.status.code(), Some(REFUSED), "{case}: {output:?}");
                assert_eq!(runs, expected_runs, "{case}");
                assert_eq!(
                    String::from_utf8_lossy(&output.stderr),
                    format!(
                        "{REFUSED_STDERR}Error: Hermit refused the run: \
                         HERMIT_POLICY_REFUSAL class=policy-refusal\n"
                    ),
                    "{case}"
                );
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(!stdout.contains("Success!"), "{case}: {stdout}");
            }
        }
    }
}

/// A caller that reads a refusal as a limit of the host also looks for any
/// other failure of Hermit's, so an accepted one must reach it too.
#[test]
fn a_refusal_does_not_hide_an_earlier_failure_of_hermit_s() {
    for mode in COMPARING_MODES {
        let (output, runs) = verify_with(true, &["--allow-nonzero-exit"], mode, "internal refused");
        assert_eq!(output.status.code(), Some(REFUSED), "{mode:?}: {output:?}");
        assert_eq!(runs, 2, "{mode:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "{INTERNAL_STDERR}{REFUSED_STDERR}Error: Hermit refused the run: \
                 HERMIT_POLICY_REFUSAL class=policy-refusal\n"
            ),
            "{mode:?}"
        );
    }
}

#[test]
fn a_refusal_on_an_unfinished_guest_line_never_passes() {
    for mode in COMPARING_MODES {
        let (output, _) = verify_with(
            true,
            &["--allow-nonzero-exit"],
            mode,
            "refused_midline refused_midline",
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(REFUSED), "{mode:?}: {stderr}");
        assert!(
            stderr.starts_with(&format!("no newline{REFUSED_STDERR}")),
            "{mode:?}: {stderr}"
        );
    }
    let (output, runs) = verify_with(true, &[], &["chaos-stress"], "pass refused_midline");
    assert_eq!(output.status.code(), Some(REFUSED), "{output:?}");
    assert_eq!(runs, 2);
}

#[test]
fn an_exhausted_skid_budget_exits_122_with_hermit_s_own_lines_in_every_mode() {
    let attempts = detcore_model::SKID_RETRY_MAX_ATTEMPTS;
    for mode in COMPARING_MODES {
        let skids = "skid ".repeat(attempts as usize);
        let (output, runs) = verify_with(true, &[], mode, &skids);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(REFUSED), "{mode:?}: {stderr}");
        assert_eq!(runs, attempts, "{mode:?}");
        let (retries, own) = stderr.split_once(SKID_STDERR).expect(&stderr);
        assert!(
            retries.lines().count() == attempts as usize - 1
                && retries.lines().all(|line| line.starts_with("SKID-RETRY ")),
            "{mode:?}: {stderr}"
        );
        assert!(
            own.starts_with("Error: ") && own.contains(detcore_model::SKID_INFRA_VERDICT),
            "{mode:?}: {stderr}"
        );
    }
}

#[test]
fn any_other_nonzero_exit_is_a_failure_in_every_mode() {
    for mode in COMPARING_MODES {
        // `guest122` is a guest that exits 122 itself, with no line of Hermit's.
        for outcome in ["guest122", "fail", "internal"] {
            for outcomes in [outcome.to_owned(), format!("pass {outcome}")] {
                let (output, _) = verify_with(true, &[], mode, &outcomes);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(1), "{mode:?} {outcomes}");
                assert!(
                    stderr.starts_with("Error: Nonzero exit not allowed."),
                    "{mode:?} {outcomes}: {stderr}"
                );
            }
        }
        let (output, _) = verify_with(true, &["--allow-nonzero-exit"], mode, "guest122 guest122");
        assert_success(&output, &format!("{mode:?} allowing a guest's own 122"));
    }
}

#[test]
fn chaos_stress_exits_122_with_hermit_s_own_lines_for_a_refused_run() {
    for (outcomes, expected_runs) in [("refused", 1), ("pass refused", 2), ("fail refused", 2)] {
        let (output, runs) = verify_with(true, &[], &["chaos-stress"], outcomes);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(REFUSED), "{outcomes}: {stderr}");
        assert_eq!(runs, expected_runs, "{outcomes}");
        // Untagged and once, before the one line hermit-verify adds.
        let own = stderr
            .strip_prefix(REFUSED_STDERR)
            .unwrap_or_else(|| panic!("{outcomes}: the refusal is not intact:\n{stderr}"));
        assert!(
            own.starts_with(&format!("Error: [run #{expected_runs} seed="))
                && own.ends_with(
                    "]: Hermit refused the run: HERMIT_POLICY_REFUSAL class=policy-refusal\n"
                )
                && own.lines().count() == 1,
            "{outcomes}: {own}"
        );
    }
}

#[test]
fn chaos_stress_relays_a_refusal_after_an_unfinished_line_on_its_own_line() {
    let (output, runs) = verify_with(true, &[], &["chaos-stress"], "unfinished refused");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(REFUSED), "{stderr}");
    assert_eq!(runs, 2);
    let (before, _) = stderr.split_once(REFUSED_STDERR).expect(&stderr);
    assert!(
        before.starts_with("[run #1 seed=") && before.ends_with("] no newline\n"),
        "{stderr}"
    );
}

#[test]
fn parallel_chaos_stress_relays_each_refusal_once() {
    let mode = ["chaos-stress", "--jobs", "2"];
    // The stand-in's run counter is not atomic, so every run is refused.
    let (output, _) = verify_with(true, &[], &mode, &["refused"; 100].join(" "));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(REFUSED), "{stderr}");
    let relayed = stderr.matches(REFUSED_STDERR).count();
    assert!((1..=2).contains(&relayed), "{stderr}");
    let refusal = REFUSED_STDERR.lines().next().unwrap();
    for (marker, count) in [
        (
            refusal,
            stderr.lines().filter(|line| *line == refusal).count(),
        ),
        (
            "--cpu-profile x86-64-v3 refused: ",
            stderr.matches("--cpu-profile x86-64-v3 refused: ").count(),
        ),
    ] {
        assert_eq!(count, relayed, "{marker}: {stderr}");
    }
}

#[test]
fn chaos_stress_relays_a_skid_refusal_only_when_its_budget_is_spent() {
    let attempts = detcore_model::SKID_RETRY_MAX_ATTEMPTS;
    let skids = "skid ".repeat(attempts as usize);
    let (output, runs) = verify_with(true, &[], &["chaos-stress"], &skids);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(REFUSED), "{stderr}");
    assert_eq!(runs, attempts);
    // The retried attempts stay tagged; only the last one is Hermit's own text.
    assert_eq!(
        stderr.matches(&format!("\n{SKID_STDERR}")).count(),
        1,
        "{stderr}"
    );
    let untagged = |prefix: &str| {
        stderr
            .lines()
            .filter(|line| line.starts_with(prefix))
            .count()
    };
    assert_eq!(untagged("HERMIT_SKID_OVERSHOOT "), 1, "{stderr}");
    assert_eq!(untagged("HERMIT_POLICY_REFUSAL "), 1, "{stderr}");
    let tagged = |text: &str| text.matches("] HERMIT_SKID_OVERSHOOT ").count();
    assert_eq!(tagged(&stderr), attempts as usize - 1, "{stderr}");
    // Every held line was on stdout as soon as it arrived.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(tagged(&stdout), attempts as usize, "{stdout}");
    assert!(
        stderr.contains(detcore_model::SKID_INFRA_VERDICT),
        "{stderr}"
    );
}

#[test]
fn chaos_stress_counts_a_guest_s_own_122_as_the_guest() {
    let (output, _) = verify_with(true, &[], &["chaos-stress"], "pass guest122");
    assert_success(&output, "chaos-stress of a passing and a failing guest");
    for outcome in ["guest122", "fail"] {
        let mode = ["chaos-stress", "--max-iterations-count", "3"];
        let (output, runs) = verify_with(true, &[], &mode, &[outcome; 3].join(" "));
        assert_eq!(output.status.code(), Some(1), "{outcome}: {output:?}");
        assert_eq!(runs, 3, "{outcome}");
    }
    // Held lines of a run that was not refused are printed tagged after all.
    let (output, runs) = verify_with(true, &[], &["chaos-stress"], "internal");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(runs, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!("] {INTERNAL_STDERR}")), "{stderr}");
}
