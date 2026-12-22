/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! dh-ng607m: a caught signal from another thread ends an infinite
//! `poll`/`ppoll` with EINTR on every backend that runs here (ptrace as the
//! reference, KVM as the acceptance cell). DBT and LiteInst cells remain
//! named gaps until their paired artifacts run this guest; no skipped cell
//! is counted as a pass.

#[path = "common/hermit_binary.rs"]
mod hermit_test;
use std::fs;
use std::path::Path;
use std::process::Command;

use hermit_test::test_skip;

const MODES: [(&str, &str); 5] = [
    ("poll", "mode=poll rc=-1 errno=4 fired=1\n"),
    ("poll-restart", "mode=poll-restart rc=-1 errno=4 fired=1\n"),
    ("ppoll", "mode=ppoll rc=-1 errno=4 fired=1\n"),
    ("poll-finite", "mode=poll-finite rc=-1 errno=4 fired=1\n"),
    ("poll-blocked", "mode=poll-blocked rc=0 errno=0 fired=0\n"),
];

fn compile_guest(backend: &str) -> std::path::PathBuf {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    // Per-backend directories: the two test functions run in one process
    // under plain cargo test and must never compile onto the same path.
    let build_root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "poll-negative-timeout-{backend}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&build_root).expect("failed to create poll guest build directory");
    let binary = build_root.join("poll_negative_timeout");
    let output = Command::new("cc")
        .args([
            "-std=c11", "-O2", "-g", "-Wall", "-Wextra", "-Werror", "-pthread",
        ])
        .arg(repository.join("tests/c/poll_negative_timeout.c"))
        .arg("-o")
        .arg(&binary)
        .output()
        .expect("failed to compile poll negative-timeout guest");
    assert!(
        output.status.success(),
        "poll guest compilation failed:\n{}",
        String::from_utf8_lossy(&output.stderr),
    );
    binary
}

fn run_cell(backend: &str, program: &str, mode: &str, expected: &str) {
    let report = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "poll-negative-timeout-{backend}-{mode}-{}.json",
        std::process::id()
    ));
    let verified = hermit_test::hermit_output(
        "hermit run",
        Command::new("timeout")
            .args(["--kill-after", "10s", "90s"])
            .arg(hermit_test::hermit_binary())
            .args(["--backend", backend])
            .args([
                "run",
                "--strict",
                "--verify",
                "--verify-strict",
                "--verify-json",
            ])
            .arg(&report)
            .args([
                detcore_model::config::CANONICAL_TEST_EPOCH_ARG,
                "--",
                program,
                mode,
            ]),
    );
    assert!(
        verified.status.success(),
        "{backend} {mode}: run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&verified.stdout),
        String::from_utf8_lossy(&verified.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&verified.stdout),
        expected,
        "{backend} {mode}: unexpected guest outcome"
    );
    let report_text = fs::read_to_string(&report)
        .unwrap_or_else(|error| panic!("{backend} {mode}: no verify report: {error}"));
    assert!(
        report_text.contains("\"bitwise_parity\": true")
            || report_text.contains("\"bitwise_parity\":true"),
        "{backend} {mode}: verify report does not establish L2:\n{report_text}"
    );
    // L2 also requires nonzero compared INFO-message counts.
    let compared = report_text
        .split("\"compared_log_messages\":{\"left\":")
        .nth(1)
        .and_then(|tail| tail.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|digits| digits.parse::<u64>().ok())
        .unwrap_or_else(|| {
            panic!("{backend} {mode}: no compared_log_messages in report:\n{report_text}")
        });
    assert!(
        compared > 0,
        "{backend} {mode}: zero compared INFO messages:\n{report_text}"
    );
}

/// Whether this host can run the ptrace backend's CPUID virtualization:
/// the `cpuid_fault` flag in /proc/cpuinfo. A host without it gets a named
/// skip (never counted as a pass), not a hard failure.
fn host_has_cpuid_faulting() -> bool {
    fs::read_to_string("/proc/cpuinfo").is_ok_and(|cpuinfo| cpuinfo.contains("cpuid_fault"))
}

/// Whether /dev/kvm is openable for read/write on this host. The
/// existence probe is spelled so the Buck policy generator recognises
/// this case as a KVM-device case and routes it to a KVM-required node.
fn host_has_kvm() -> bool {
    if !Path::new("/dev/kvm").exists() {
        return false;
    }
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

#[test]
fn poll_negative_timeout_ptrace_reference() {
    if !host_has_cpuid_faulting() {
        test_skip::record_test_skip(
            "poll_negative_timeout_ptrace_reference",
            "host lacks CPUID faulting (no cpuid_fault in /proc/cpuinfo); ptrace cell not run",
        );
        return;
    }
    let binary = compile_guest("ptrace");
    let program = binary.to_str().expect("guest path should be UTF-8");
    for (mode, expected) in MODES {
        run_cell("ptrace", program, mode, expected);
    }
}

#[test]
fn poll_negative_timeout_kvm() {
    if !host_has_kvm() {
        assert!(
            std::env::var_os("HERMIT_REQUIRE_KVM").is_none(),
            "HERMIT_REQUIRE_KVM is set, but this host has no openable /dev/kvm, so \
             poll_negative_timeout_kvm cannot exercise the backend it claims to cover."
        );
        test_skip::record_test_skip(
            "poll_negative_timeout_kvm",
            "host has no openable /dev/kvm; KVM cell not run",
        );
        return;
    }
    let binary = compile_guest("kvm");
    let program = binary.to_str().expect("guest path should be UTF-8");
    for (mode, expected) in MODES {
        run_cell("kvm", program, mode, expected);
    }
}
