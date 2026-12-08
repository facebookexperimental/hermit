/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::process::Output;

/// Compiles `tests/c/{source}.c` to `output`.
fn compile_guest(source: &str, output: &Path) {
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).expect("failed to create random guest build directory");
    }
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let result = Command::new("cc")
        .args(["-O2", "-g", "-pthread", "-Wall", "-Wextra", "-Werror"])
        .arg(repository.join(format!("tests/c/{source}.c")))
        .arg("-o")
        .arg(output)
        .output()
        .expect("failed to start random guest compilation");
    assert!(
        result.status.success(),
        "{source} guest compilation failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

/// One `hermit run` of the guest with `options` before it.
fn hermit_run(guest: &Path, options: &[String]) -> Output {
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args([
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
        ])
        .args(options)
        .arg(guest);
    hermit_test::configure_guest_execution(&mut command);
    hermit_test::hermit_output(&format!("{command:?}"), &mut command)
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "random guest failed for {label}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_guest(guest: &Path, seed: u64) -> Vec<u8> {
    let output = hermit_run(guest, &[format!("--rng-seed={seed}")]);
    assert_success(&output, &format!("seed {seed}"));
    output.stdout
}

fn assert_guest_l2(guest: &Path) {
    let mut command = Command::new("timeout");
    command
        .args(["--kill-after", "10s", "60s"])
        .arg(hermit_test::hermit_binary())
        .arg("--log=info")
        .arg("run")
        .args([
            "--strict",
            "--verify",
            // x86-64-v2 beside --no-virtualize-cpuid: see hermit_run.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--preemption-timeout=disabled",
            "--",
        ])
        .arg(guest);
    hermit_test::configure_guest_execution(&mut command);
    let output = hermit_test::hermit_output(&format!("{command:?}"), &mut command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "random guest did not reach L2 under strict verification: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        stdout.contains("Determinism verified") || stderr.contains("Determinism verified"),
        "random guest exited 0 without Hermit's determinism marker\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn random_sources_repeat_across_runs_and_change_with_seed() {
    let guest = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "random-determinism/random-sources-{}",
        std::process::id()
    ));
    compile_guest("random_sources", &guest);

    let expected = run_guest(&guest, 17);
    assert!(!expected.is_empty());
    for _ in 1..5 {
        assert_eq!(run_guest(&guest, 17), expected);
    }
    assert_ne!(run_guest(&guest, 18), expected);
}

/// A schedule replay hands the guest the random values its recording read.
/// `--seed` seeds the guest's randomness as well as the scheduler, so a
/// preemption record stores the run's `--rng-seed`. A replay that omits
/// `--rng-seed` adopts it, under either replay flag, and a different explicit
/// one is refused before the guest runs.
#[test]
fn a_schedule_replay_hands_the_guest_the_recorded_random_values() {
    let guest = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "random-determinism/random-sources-replay-{}",
        std::process::id()
    ));
    compile_guest("random_sources", &guest);
    let schedule = guest.with_extension("preemptions.json");
    let recorded = hermit_run(
        &guest,
        &[
            "--seed=17".to_owned(),
            format!("--record-preemptions-to={}", schedule.display()),
        ],
    );
    assert_success(&recorded, "the recording at --seed=17");
    let unseeded = hermit_run(&guest, &[]);
    assert_success(&unseeded, "the default seed");
    assert_ne!(
        recorded.stdout, unseeded.stdout,
        "the premise: the default seed hands the guest other values"
    );

    for flag in ["--replay-preemptions-from", "--replay-schedule-from"] {
        let replayed = hermit_run(&guest, &[format!("{flag}={}", schedule.display())]);
        assert_success(&replayed, flag);
        assert_eq!(
            String::from_utf8_lossy(&replayed.stdout),
            String::from_utf8_lossy(&recorded.stdout),
            "{flag} handed the guest other random values than the recording"
        );
    }

    let refused = hermit_run(
        &guest,
        &[
            "--rng-seed=18".to_owned(),
            format!("--replay-preemptions-from={}", schedule.display()),
        ],
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    // EXIT-CLASS: hermit
    assert_eq!(refused.status.code(), Some(122), "{stderr}");
    assert!(
        stderr.contains("HERMIT_POLICY_REFUSAL class=policy-refusal"),
        "{stderr}"
    );
    assert!(
        stderr.contains("--rng-seed=18 differs from the seed 17"),
        "{stderr}"
    );
    assert!(
        refused.stdout.is_empty(),
        "the guest ran despite the refusal: {}",
        String::from_utf8_lossy(&refused.stdout)
    );
}

#[test]
#[ignore = "e2e: requires hermit + mount namespaces"]
fn random_sources_are_deterministic_under_strict_verify() {
    let guest = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "random-determinism/random-sources-strict-{}",
        std::process::id()
    ));
    compile_guest("random_sources", &guest);
    assert_guest_l2(&guest);
}

/// What a run showed from outside the guest: its exit status, its standard
/// output and standard error, and every file it wrote in the directory it was
/// given, by name.
#[derive(Debug, PartialEq)]
struct GuestVisible {
    status: Option<i32>,
    stdout: String,
    stderr: String,
    files: BTreeMap<String, Vec<u8>>,
}

/// One log configuration of a run: `log` among Hermit's global options,
/// `RUST_LOG` set to `rust_log` or removed, and `run_options` after `run`.
struct LogConfiguration {
    label: String,
    log: &'static [&'static str],
    rust_log: Option<&'static str>,
    run_options: &'static [&'static str],
}

/// One strict run of the log-configuration guest under `configuration`.
/// Hermit's own log goes to a file, so standard error holds what the guest
/// wrote there and nothing of Hermit's tracing.
fn guest_visible_under(
    guest: &Path,
    run_directory: &Path,
    configuration: &LogConfiguration,
) -> GuestVisible {
    let LogConfiguration {
        label,
        log,
        rust_log,
        run_options,
    } = configuration;
    let files = run_directory.join("files");
    fs::create_dir_all(&files).expect("failed to create the guest's output directory");
    let mut command = Command::new("timeout");
    command
        // A deadlock backstop only: a run takes about a second.
        .args(["--kill-after", "10s", "120s"])
        .arg(hermit_test::hermit_binary())
        .arg("--log-file")
        .arg(run_directory.join("hermit.log"))
        .args(*log)
        .args(["run", "--strict", "--base-env=minimal"])
        .args(*run_options)
        .arg("--")
        .arg(guest)
        .arg(&files)
        .env_remove("RUST_LOG")
        .env_remove("HERMIT_LOG")
        .env_remove("HERMIT_LOG_FILE");
    if let Some(filter) = *rust_log {
        command.env("RUST_LOG", filter);
    }
    hermit_test::configure_guest_execution(&mut command);
    let output = hermit_test::hermit_output(&format!("{label}: {command:?}"), &mut command);
    let mut written = BTreeMap::new();
    for entry in fs::read_dir(&files).expect("failed to list the guest's output directory") {
        let entry = entry.expect("failed to read the guest's output directory");
        written.insert(
            entry.file_name().to_string_lossy().into_owned(),
            fs::read(entry.path()).expect("failed to read a file the guest wrote"),
        );
    }
    GuestVisible {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        files: written,
    }
}

/// What tests/c/log_config_invariance.c prints, on Linux and under Hermit:
/// counts, errnos, canaries and copied bytes, which Linux defines. The random
/// bytes' digests and the futex wake count, which Hermit chooses, go to the
/// guest's observed.txt instead, compared between runs only.
const LOG_CONFIG_GUEST_STDOUT: &str = "\
rng readv over its iovecs: 20 -, canary a5
rng readv cut short by an unmapped page: 16 -
rng readv into an unmapped page: -1 EFAULT
rng preadv at 19: 16 -
rng preadv2 at the cursor: 16 -
getrandom: 32 -
pipe readv over its iovecs: 20 -, ABCDEFGHIJKLMNOP|QRST canary a5
pipe readv short: 5 -, hel|lo.
file preadv at 6 of 10: 4 -, 6789....|........
brk grow and shrink: ok
futex handoff: joined
alarm ends pause: -1 EINTR, handled 1
";

/// Logging must never change what a guest sees. Detcore asks whether a log
/// record is wanted to decide whether to observe a syscall's buffers, and an
/// observation can decide the syscall's result: a random-device vectored read
/// once asked at the handler's target (detcore::syscalls::files) whether to
/// keep the extents it wrote, and the observer asked again at its own
/// (detcore::io_buffers), so a filter enabling only the observer's records
/// made a successful read whose output overwrote its iovec array return
/// EFAULT (fixed in 41e06bf4).
///
/// So tests/c/log_config_invariance.c, which drives those reads (overwriting
/// their iovec arrays, cut short by an unmapped page, at an offset), pipe and
/// file vectored reads (short, and one overwriting its iovec array),
/// getrandom, brk, a futex handoff and an alarm ending a pause, must show the
/// same exit status, standard output, standard error and written files under
/// every log configuration: the default level, --log=info, --log=debug, and
/// RUST_LOG filters enabling only detcore::io_buffers or only
/// detcore::syscalls::files, each with --detlog-io-buffers on and off; TRACE
/// for detcore::syscalls::threads alone, where a futex wait's posthook reads
/// the word only to log it; and --log=info with the mapping observers
/// (--detlog-stack, --detlog-heap). Standard output must also be what Linux
/// prints (measured natively).
#[test]
fn a_guests_results_do_not_depend_on_the_log_configuration() {
    let directory = tempfile::Builder::new()
        .prefix("log-config-invariance-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("failed to create the test's directory");
    let guest = directory.path().join("log_config_invariance");
    compile_guest("log_config_invariance", &guest);

    let mut configurations = Vec::new();
    for io_buffers in [&[][..], &["--no-detlog-io-buffers"][..]] {
        for (log, rust_log) in [
            (&[][..], None),
            (&["--log=info"][..], None),
            (&["--log=debug"][..], None),
            (&[][..], Some("detcore::io_buffers=info")),
            (&[][..], Some("detcore::syscalls::files=info")),
        ] {
            let label = format!(
                "{} {} {}",
                log.first().copied().unwrap_or("default level"),
                rust_log.map_or_else(
                    || "without RUST_LOG".to_owned(),
                    |filter| format!("RUST_LOG={filter}")
                ),
                io_buffers.first().copied().unwrap_or("--detlog-io-buffers")
            );
            configurations.push(LogConfiguration {
                label,
                log,
                rust_log,
                run_options: io_buffers,
            });
        }
    }
    configurations.push(LogConfiguration {
        label: "RUST_LOG=detcore::syscalls::threads=trace".to_owned(),
        log: &[],
        rust_log: Some("detcore::syscalls::threads=trace"),
        run_options: &[],
    });
    configurations.push(LogConfiguration {
        label: "--log=info --detlog-stack --detlog-heap".to_owned(),
        log: &["--log=info"],
        rust_log: None,
        run_options: &["--detlog-stack", "--detlog-heap"],
    });

    let mut reference: Option<(String, GuestVisible)> = None;
    for (index, configuration) in configurations.iter().enumerate() {
        let label = &configuration.label;
        let seen = guest_visible_under(
            &guest,
            &directory.path().join(format!("run-{index}")),
            configuration,
        );
        assert_eq!(seen.status, Some(0), "{label}: {seen:?}");
        assert_eq!(seen.stdout, LOG_CONFIG_GUEST_STDOUT, "{label}: {seen:?}");
        assert_eq!(
            seen.stderr, "guest stderr: 431 report bytes, 260 observed bytes\n",
            "{label}: {seen:?}"
        );
        assert_eq!(
            seen.files.keys().map(String::as_str).collect::<Vec<_>>(),
            ["data.bin", "observed.txt", "report.txt"],
            "{label}"
        );
        assert_eq!(seen.files["report.txt"], seen.stdout.as_bytes(), "{label}");
        assert_eq!(seen.files["data.bin"], b"0123456789", "{label}");
        match &reference {
            None => reference = Some((label.clone(), seen)),
            Some((first, expected)) => assert_eq!(
                &seen, expected,
                "{label} showed the guest something {first} did not"
            ),
        }
    }
}
