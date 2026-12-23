/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Runtime coverage for scheduler-owned terminal child selectors.

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;

static GUEST: OnceLock<PathBuf> = OnceLock::new();
static HERMIT_RUN_LOCK: Mutex<()> = Mutex::new(());

fn hermit_run_guard() -> MutexGuard<'static, ()> {
    HERMIT_RUN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn selector_guest() -> &'static Path {
    GUEST.get_or_init(|| {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli should be inside the repository");
        let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("terminal-child-selectors-{}", std::process::id()));
        fs::create_dir_all(&build_root).expect("failed to create selector guest build directory");
        let guest = build_root.join("terminal_child_selectors");
        let source = repository.join("tests/c/terminal_child_selectors.c");
        let output = Command::new("cc")
            .args(["-O2", "-std=c11", "-Wall", "-Wextra", "-Werror", "-pthread"])
            .arg(&source)
            .arg("-o")
            .arg(&guest)
            .output()
            .expect("failed to compile terminal selector guest");
        assert!(
            output.status.success(),
            "selector guest compilation failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        guest
    })
}

fn run_selector_guest(backend: &str, guest_args: &[&str]) -> std::process::Output {
    run_selector_guest_with(backend, &[], guest_args)
}

fn run_selector_guest_with(
    backend: &str,
    hermit_args: &[&str],
    guest_args: &[&str],
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermit"));
    command.args([&format!("--backend={backend}"), "run"]);
    // Hermit refuses --strict beside --allow-unsupported-syscalls, so the
    // allowed-refusal run keeps the default ordered scheduling without it.
    if !hermit_args.contains(&"--allow-unsupported-syscalls") {
        command.arg("--strict");
    }
    command.args(hermit_args);
    if backend == "kvm" {
        command.arg("--max-timeslice=disabled");
    }
    command.arg("--tmp=/tmp");
    command.arg("--").arg(selector_guest()).args(guest_args);
    hermit_test::hermit_output(&format!("{command:?}"), &mut command)
}

#[test]
fn ptrace_terminal_child_selectors_follow_linux_contract() {
    let _guard = hermit_run_guard();
    let output = run_selector_guest("ptrace", &[]);
    assert!(
        output.status.success(),
        "ptrace selector guest failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "wait4-groups=ok waitid-groups=ok nothread=ok clone-parent=ok\n"
    );
}

#[test]
fn kvm_same_group_terminal_child_selectors_follow_linux_contract() {
    if !Path::new("/dev/kvm").exists() {
        eprintln!("skipping KVM selector test: /dev/kvm is unavailable");
        return;
    }

    let _guard = hermit_run_guard();
    let output = run_selector_guest("kvm", &["--groups-only"]);
    assert!(
        output.status.success(),
        "KVM selector guest failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "wait4-pgid0=ok waitid-pgid0=ok\n"
    );
}

#[test]
fn ptrace_no_event_stop_and_continue_polls_follow_linux() {
    let _guard = hermit_run_guard();
    let output = run_selector_guest("ptrace", &["--no-event-polls"]);
    assert!(
        output.status.success(),
        "ptrace no-event guest failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "no-event-polls=ok\n"
    );
}

#[test]
fn kvm_no_event_stop_and_continue_polls_follow_linux() {
    if !Path::new("/dev/kvm").exists() {
        eprintln!("skipping KVM no-event test: /dev/kvm is unavailable");
        return;
    }

    let _guard = hermit_run_guard();
    let output = run_selector_guest("kvm", &["--no-event-polls-group"]);
    assert!(
        output.status.success(),
        "KVM no-event guest failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "no-event-polls=ok\n"
    );
}

#[test]
fn kvm_blocking_stop_only_wait_on_one_child_ends_in_echild() {
    if !Path::new("/dev/kvm").exists() {
        eprintln!("skipping KVM blocking exact test: /dev/kvm is unavailable");
        return;
    }

    let _guard = hermit_run_guard();
    let output = run_selector_guest("kvm", &["--blocking-exact-stop"]);
    assert!(
        output.status.success(),
        "KVM blocking exact guest failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "blocking-exact-stop=ok\n"
    );
}

/// The one blocking case the emulated path can't serve names itself on
/// stderr and ends the run, and answers EOPNOTSUPP through the zeroed
/// siginfo copy when the run allows unsupported syscalls.
#[test]
fn kvm_blocking_stop_only_broad_wait_is_refused_by_name() {
    if !Path::new("/dev/kvm").exists() {
        eprintln!("skipping KVM broad refusal test: /dev/kvm is unavailable");
        return;
    }

    let _guard = hermit_run_guard();
    let refused = run_selector_guest("kvm", &["--blocking-broad-refusal"]);
    // EXIT-CLASS: hermit
    assert_eq!(
        refused.status.code(),
        Some(122),
        "broad blocking wait didn't fail closed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr),
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("Detcore refuses waitid: a blocking wait for stop or continue")
            && stderr.contains("broad"),
        "the refusal didn't name itself on stderr:\n{stderr}"
    );

    let allowed = run_selector_guest_with(
        "kvm",
        &["--allow-unsupported-syscalls"],
        &["--blocking-broad-refusal"],
    );
    assert!(
        allowed.status.success(),
        "allowed broad blocking wait failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&allowed.stdout),
        String::from_utf8_lossy(&allowed.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&allowed.stdout),
        "blocking-broad-refusal=ok\n"
    );
}
