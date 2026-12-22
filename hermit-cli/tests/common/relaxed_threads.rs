/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A glibc guest under the runs that do not sequentialize threads
//! (`--no-sequentialize-threads`, which `--strace-only` lowers to). Detcore
//! issues no clone3 from the guest's memory there, since a sibling thread could
//! rewrite the copies of its arguments inside the call and put them back where
//! no check after the call sees it: it answers ENOSYS, as a kernel without
//! clone3 does, and names the answer in the log once per run, at warn level.
//! A C library that knows clone3 (glibc 2.34 and later) calls clone on ENOSYS,
//! whose arguments are in registers, so a guest that makes its threads with
//! pthread_create runs to the same end as natively. A guest that calls clone3
//! itself with no fallback sees ENOSYS, and a run that sequentializes threads
//! is not changed: its clone3 is issued. These are real CLI/ptrace controls.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::sync::OnceLock;

use super::assert_success;
use super::hermit_test;
use super::own_pid_namespace_unavailable;
use super::process_build_root;
use super::stderr;
use super::stdout;

static GUEST: OnceLock<PathBuf> = OnceLock::new();

fn guest() -> &'static Path {
    GUEST.get_or_init(|| {
        let build_root = process_build_root("relaxed-threads");
        std::fs::create_dir_all(&build_root).expect("create relaxed-threads directory");
        let executable = build_root.join("relaxed_threads");
        let output = Command::new("cc")
            .args(["-O0", "-g", "-Wall", "-Wextra", "-Werror", "-pthread"])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/relaxed_threads.c"))
            .arg("-o")
            .arg(&executable)
            .output()
            .expect("compile relaxed-threads guest");
        assert!(
            output.status.success(),
            "relaxed-threads compilation failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        executable
    })
}

/// The flags of a run that sequentializes threads (the default), of one that
/// does not, and of `--strace-only`, which lowers to one that does not.
const SEQUENTIALIZED: &[&str] = &[];
const UNSEQUENTIALIZED: &[&str] = &["--max-timeslice=disabled", "--no-sequentialize-threads"];
const STRACE_ONLY: &[&str] = &["--strace-only"];

/// What the first call that is answered ENOSYS writes to the log, at warn level.
const NAMED: &str = "clone3 is answered ENOSYS: threads are not sequentialized";

fn native(mode: &str) -> Output {
    Command::new(guest())
        .arg(mode)
        .output()
        .expect("run the relaxed-threads guest natively")
}

fn hermit(mode: &str, flags: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermit"));
    command
        .args([
            "--backend=ptrace",
            "--log=warn",
            "run",
            "--base-env=minimal",
        ])
        .args(flags)
        .arg("--")
        .arg(guest())
        .arg(mode);
    hermit_test::hermit_output(
        &format!("relaxed-threads guest, {mode}, {flags:?}: {command:?}"),
        &mut command,
    )
}

/// The version of the C library that the guest printed on its first line.
fn libc_version(output: &str) -> (u32, u32) {
    let line = output
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("libc: "))
        .expect("the guest names its C library first");
    let (major, minor) = line.split_once('.').expect("a version of two numbers");
    (
        major.parse().expect("a major version"),
        minor.parse().expect("a minor version"),
    )
}

/// A guest that makes four threads with `pthread_create` ends as natively in
/// every mode. Where threads are not sequentialized its C library tries clone3
/// for each thread, is answered ENOSYS and calls clone, and Hermit names the
/// answer once, whatever the number of threads; the run that sequentializes
/// threads issues the clone3 and names nothing.
#[test]
fn threads_made_with_pthread_create_run_to_the_native_end_in_every_mode() {
    if own_pid_namespace_unavailable(
        "threads_made_with_pthread_create_run_to_the_native_end_in_every_mode",
    ) {
        return;
    }
    let native = native("threads");
    assert_success(&native, &["native", "threads"]);
    let expected = stdout(&native);
    assert!(
        expected.ends_with("threads: 1 2 5 10 sum 18\n"),
        "{expected}"
    );
    let version = libc_version(&expected);
    assert!(
        version >= (2, 34),
        "this host's C library, {version:?}, does not make threads with clone3, so this test \
         cannot show the fallback"
    );
    for (name, flags, named) in [
        ("a run that sequentializes threads", SEQUENTIALIZED, false),
        ("--no-sequentialize-threads", UNSEQUENTIALIZED, true),
        ("--strace-only", STRACE_ONLY, true),
    ] {
        let run = hermit("threads", flags);
        assert_success(&run, &[name, "threads"]);
        assert_eq!(stdout(&run), expected, "{name}: {}", stderr(&run));
        let log = stderr(&run);
        assert_eq!(
            log.matches(NAMED).count(),
            usize::from(named),
            "{name}: {log}"
        );
    }
}

/// A guest that calls clone3 itself, once, with no fallback, makes its child
/// natively and in a run that sequentializes threads, which Hermit does not
/// change; where threads are not sequentialized Hermit does not issue the call
/// and the guest sees ENOSYS, which is the named limit of that answer.
#[test]
fn a_clone3_called_directly_is_answered_enosys_where_threads_are_not_sequentialized() {
    if own_pid_namespace_unavailable(
        "a_clone3_called_directly_is_answered_enosys_where_threads_are_not_sequentialized",
    ) {
        return;
    }
    let native = native("direct");
    assert_success(&native, &["native", "direct"]);
    assert_eq!(
        stdout(&native),
        "direct clone3: child made, exit status 7\n",
        "{}",
        stderr(&native)
    );
    let run = hermit("direct", SEQUENTIALIZED);
    assert_success(&run, &["a run that sequentializes threads", "direct"]);
    assert_eq!(stdout(&run), stdout(&native), "{}", stderr(&run));
    assert!(!stderr(&run).contains(NAMED), "{}", stderr(&run));
    for (name, flags) in [
        ("--no-sequentialize-threads", UNSEQUENTIALIZED),
        ("--strace-only", STRACE_ONLY),
    ] {
        let run = hermit("direct", flags);
        assert_success(&run, &[name, "direct"]);
        assert_eq!(
            stdout(&run),
            "direct clone3: ENOSYS\n",
            "{name}: {}",
            stderr(&run)
        );
        assert_eq!(
            stderr(&run).matches(NAMED).count(),
            1,
            "{name}: {}",
            stderr(&run)
        );
    }
}
