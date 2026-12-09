/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! copy_file_range answers as Linux does. The target keeps the name the
//! validation DAG lists from when its subject was Detcore's ENOSYS refusal of
//! every call.

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::path::Path;
use std::process::Command;

/// Linux's answers (5.19 and later; measured on 7.1, on btrfs and on tmpfs)
/// for tests/c/copy_file_range_refusal_probe.c's cases, one line each.
const LINUX_ANSWERS: &str = "\
own offsets: copied=15 source offset=15 destination offset=15 bytes=copy-file-range
explicit offsets: copied=11 in_off=15 out_off=11 source offset=15 destination offset=15 \
bytes=-file-rangeange
at the source's end: copied=0
flags 1: EINVAL
read-only destination: EBADF
directory source: EISDIR
overlapping ranges of one file: EINVAL
procfs source on another filesystem: EXDEV
failures=0
";

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-copy-file-range)
/// tests/c/copy_file_range_refusal_probe.c: a copy on one filesystem by the
/// descriptors' own offsets and by explicit ones (the offsets written back,
/// the descriptors' own unmoved), 0 at the source's end, EINVAL for a flag,
/// EBADF for a read-only destination, EISDIR for a directory, EINVAL for
/// overlapping ranges of one file, and EXDEV from procfs to another
/// filesystem: natively, in a directory of the test's own, and on ptrace at
/// L2 (`--strict --verify --verify-strict`, bitwise parity), in the run's
/// /tmp, each with [`LINUX_ANSWERS`]; then recorded and replayed on ptrace
/// (`record start --verify --verify-strict`), the replay matching. Detcore
/// hands each call to the kernel in the caller's turn, and answers a copy
/// from procfs from its model, which a replay shares; before, it answered
/// every call with ENOSYS, so the probe counted 8 failures and the run was
/// refused.
#[test]
fn copy_file_range_answers_as_linux() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let source = repository.join("tests/c/copy_file_range_refusal_probe.c");
    let guest = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "copy-file-range-refusal-probe-{}",
        std::process::id()
    ));

    let compile = Command::new("cc")
        .args(["-O2", "-std=c11", "-Wall", "-Wextra", "-Werror"])
        .arg(source)
        .arg("-o")
        .arg(&guest)
        .output()
        .expect("failed to compile copy_file_range probe");
    assert!(
        compile.status.success(),
        "probe compilation failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let native_directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let native = Command::new(&guest)
        .arg(native_directory.path())
        .output()
        .expect("run the copy_file_range probe natively");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        LINUX_ANSWERS,
        "natively: {native:?}"
    );
    assert!(native.status.success(), "natively: {native:?}");

    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let report = directory.path().join("verify.json");
    let verify = hermit_test::hermit_output(
        "hermit run",
        Command::new("timeout")
            .args(["--kill-after", "5s", "90s"])
            .arg(env!("CARGO_BIN_EXE_hermit"))
            .args([
                "--backend=ptrace",
                "run",
                "--strict",
                "--epoch=2026-01-01T00:00:00Z",
                "--base-env=minimal",
                "--verify",
                "--verify-strict",
                "--verify-json",
            ])
            .arg(&report)
            .arg("--")
            .arg(&guest)
            .arg("/tmp"),
    );
    let stdout = String::from_utf8_lossy(&verify.stdout);
    let stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(
        verify.status.success(),
        "strict verification failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        verify.status
    );
    assert_eq!(stdout, LINUX_ANSWERS, "ptrace: {stderr}");
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    let compared = &report["compared_log_messages"];
    assert_eq!(report["bitwise_parity"], true, "{report}");
    assert!(
        compared["left"].as_u64().is_some_and(|left| left > 0)
            && compared["left"] == compared["right"],
        "{report}"
    );

    let data = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let recorded = hermit_test::hermit_output(
        "hermit record",
        Command::new("timeout")
            .args(["--kill-after", "5s", "90s"])
            .arg(env!("CARGO_BIN_EXE_hermit"))
            .args([
                "--backend=ptrace",
                "record",
                "start",
                "--strict",
                "--base-env=minimal",
                "--verify",
                "--verify-strict",
                "--data-dir",
            ])
            .arg(data.path())
            .arg("--")
            .arg(&guest)
            .arg("/tmp"),
    );
    let stdout = String::from_utf8_lossy(&recorded.stdout);
    let stderr = String::from_utf8_lossy(&recorded.stderr);
    assert!(
        recorded.status.success(),
        "record and replay failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        recorded.status
    );
    assert_eq!(stdout, LINUX_ANSWERS, "recorded: {stderr}");
    assert!(
        stderr.contains("Success: replay matched recording."),
        "the replay must match the recording:\n{stderr}"
    );
}
