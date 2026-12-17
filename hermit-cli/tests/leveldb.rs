/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;

const LEVELDB_BUILD_DIR: &str = "HERMIT_LEVELDB_BUILD_DIR";

// These cases exercise database creation, reads/writes, snapshots, recovery,
// compaction, locks, filters, manifests, logs, write batches, and in-memory I/O
// without LevelDB's long time-based concurrent stress loops.
const FOCUSED_FILTER: &str = concat!(
    "DBTest.ReadWrite:",
    "DBTest.PutDeleteGet:",
    "DBTest.GetSnapshot:",
    "DBTest.Recover:",
    "DBTest.ManualCompaction:",
    "DBTest.Locking:",
    "DBTest.BloomFilter:",
    "DBTest.DestroyOpenDB:",
    "DBTest.FilesDeletedAfterCompaction:",
    "RecoveryTest.ManifestReused:",
    "RecoveryTest.MultipleLogFiles:",
    "LogTest.ReadWrite:",
    "WriteBatchTest.Multiple:",
    "MemEnvTest.ReadWrite:",
    "TableTest.ApproximateOffsetOfPlain",
);

fn configured_build_dir() -> Option<PathBuf> {
    // An empty value is unset, not a path relative to the working
    // directory that happens to hold a c_test.
    env::var_os(LEVELDB_BUILD_DIR)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn required_build_dir() -> PathBuf {
    configured_build_dir().unwrap_or_else(|| {
        panic!(
            "ignored LevelDB test was explicitly requested without setting \
             {LEVELDB_BUILD_DIR}; run hermit-cli/tests/prepare_leveldb.sh first"
        )
    })
}

fn executable(build_dir: &Path, name: &str) -> PathBuf {
    let path = build_dir.join(name);
    let metadata = fs::metadata(&path).unwrap_or_else(|error| {
        panic!(
            "cannot inspect {}: {error}; {LEVELDB_BUILD_DIR} must name the \
             fixture hermit-cli/tests/prepare_leveldb.sh built",
            path.display()
        )
    });
    assert!(
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        "{} is not an executable file; {LEVELDB_BUILD_DIR} must name the \
         fixture hermit-cli/tests/prepare_leveldb.sh built",
        path.display()
    );
    path
}

fn strict_run(binary: &Path, args: &[&str]) -> Output {
    hermit_test::hermit_output(
        "hermit run",
        Command::new(env!("CARGO_BIN_EXE_hermit"))
            .args([
                "--log=info",
                "run",
                "--strict",
                "--verify",
                "--base-env=minimal",
                "--",
            ])
            .arg(binary)
            .args(args),
    )
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn assert_deterministic(binary: &Path, args: &[&str], label: &str) -> Output {
    let output = strict_run(binary, args);
    assert_success(&output, label);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Success: deterministic. Determinism verified."),
        "{label} did not report successful deterministic verification\nstderr:\n{stderr}",
    );
    output
}

/// Every GoogleTest passed-count the guest printed, from its summary lines.
fn gtest_passed_counts(stdout: &str) -> Vec<usize> {
    stdout
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("[  PASSED  ] ")?;
            rest.split_whitespace().next()?.parse().ok()
        })
        .collect()
}

/// A GoogleTest binary that selected nothing still exits 0, so exit 0
/// alone can't tell a stale filter from the suite it names.
fn assert_gtest_count(output: &Output, label: &str, expected: Option<usize>) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let counts = gtest_passed_counts(&stdout);
    assert!(
        !counts.is_empty(),
        "{label} printed no GoogleTest passed count\nstdout:\n{stdout}"
    );
    for count in counts {
        match expected {
            Some(expected) => assert_eq!(
                count, expected,
                "{label} passed {count} guest tests, not the {expected} it names"
            ),
            None => assert!(count > 0, "{label} passed no guest tests"),
        }
    }
}

#[test]
fn gtest_passed_counts_reads_only_the_summary() {
    assert_eq!(
        gtest_passed_counts(
            "[==========] 15 tests from 7 test suites ran. (12 ms total)\n\
             [  PASSED  ] 15 tests.\n"
        ),
        [15]
    );
    assert_eq!(gtest_passed_counts("[  PASSED  ] 0 tests.\n"), [0]);
    assert!(gtest_passed_counts("no summary here\n").is_empty());
}

// Ordinary runners never build the pinned LevelDB fixture, so this case
// can't execute where it's ordinarily selected. A runtime skip returned Ok
// there, which a plain test runner reads as a pass, so the case is
// #[ignore] like redis_strict and sqlite_veryquick, whose fixtures are
// fetched and built the same way (docs/TESTING_ENVIRONMENTS.md). Ordinary
// counted selections therefore stop listing it, which the commit's
// Test-Dropped record names, and an explicit request without the fixture
// panics by name. c_test stays in this case alone for now: nobody has run
// it under Hermit with a fixture, so this change doesn't schedule it in
// the blocking super node either.
#[test]
#[ignore = "needs the pinned LevelDB fixture in HERMIT_LEVELDB_BUILD_DIR (hermit-cli/tests/prepare_leveldb.sh); run with --run-ignored only (docs/TESTING_ENVIRONMENTS.md)"]
fn focused_leveldb_tests_are_deterministic_under_strict() {
    let build_dir = required_build_dir();

    // The suite first, so a c_test failure can't keep the focused
    // GoogleTest cases from running in the same request.
    let filter = format!("--gtest_filter={FOCUSED_FILTER}");
    let output = assert_deterministic(
        &executable(&build_dir, "leveldb_tests"),
        &[&filter],
        "focused LevelDB suite",
    );
    assert_gtest_count(
        &output,
        "focused LevelDB suite",
        Some(FOCUSED_FILTER.matches(':').count() + 1),
    );

    assert_deterministic(&executable(&build_dir, "c_test"), &[], "LevelDB c_test");
}

#[test]
#[ignore = "the full LevelDB suite contains long concurrent and randomized stress cases"]
fn full_leveldb_suite_is_deterministic_under_strict() {
    let build_dir = required_build_dir();
    let output = assert_deterministic(
        &executable(&build_dir, "leveldb_tests"),
        &[],
        "full LevelDB suite",
    );
    assert_gtest_count(&output, "full LevelDB suite", None);
}

#[test]
#[ignore = "LevelDB's repeated fork+exec close-on-exec checks are slow under ptrace"]
fn leveldb_env_posix_is_deterministic_under_strict() {
    let build_dir = required_build_dir();
    let output = assert_deterministic(
        &executable(&build_dir, "env_posix_test"),
        &[],
        "LevelDB env_posix_test",
    );
    assert_gtest_count(&output, "LevelDB env_posix_test", None);
}
