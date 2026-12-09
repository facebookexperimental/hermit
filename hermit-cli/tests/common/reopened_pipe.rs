/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Reading a pipe that the guest REOPENED BY PATH must not deadlock the
//! scheduler, on every backend.
//!
//! `/dev/stdin`, `/dev/fd/N`, `/proc/self/fd/N` and bash's process
//! substitution (`< <(cmd)` reads `/dev/fd/63`) all reach an existing pipe
//! through `openat`, which creates a new open file description. `handle_pipe2`
//! made the original description physically nonblocking so that a read waiting
//! for its writer takes the deterministic nonblockize-and-retry path. The
//! reopened description has neither that O_NONBLOCK nor the Pipe type until
//! Detcore recognizes it as the same pipe by the kernel's `fstat`; unrecognized,
//! a read that waits for the writer blocks in the kernel while holding the
//! scheduler turn, and the writer never runs
//! (https://github.com/rrnewton/hermit/issues/1850). Every nixpkgs fixupPhase
//! does this (`while read ...; done < <(find ...)`), and so does rustc's
//! jobserver client, which reopens the pipe cargo hands it through `/dev/fd/N`
//! and waits there for a token while rustc builds.
//!
//! Each scenario makes the writer wait first, so the reader is certain to reach
//! an empty pipe. This asserts PROGRESS: the failure signal is `timeout`
//! killing the run (exit 124). Two scenarios also run with metadata
//! virtualization off ([`NO_METADATA_VIRTUALIZATION`]), where Detcore keeps no
//! `fstat` of the pipe's ends and must ask the guest for them.
//!
//! The converse is pinned too: a pipe whose writer is a HOST process (hermit's
//! own stdin) is outside the scheduler, so reopening it must keep the
//! deterministic fill-the-buffer read rather than return whatever the host had
//! written so far.
//!
//! `reopened_pipe_progress.rs` runs the scenarios on ptrace, and `cli.rs` runs
//! them on KVM (`run_kvm_reopened_pipe_*`), where its KVM cases run. A KVM case
//! fails on a host without `/dev/kvm`: it cannot cover the backend it names.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::time::Duration;

use super::hermit_test;

/// A healthy bash scenario finishes in about a second. A deadlocked run never
/// finishes, so this bound only has to be generous enough to never fire on a
/// loaded box.
const TIMEOUT_SECONDS: u64 = 60;

/// The cargo scenario builds one crate, a few seconds even on KVM; the same
/// rule as [`TIMEOUT_SECONDS`] sets its wall backstop.
const CARGO_TIMEOUT_SECONDS: u64 = 300;

/// `{ sleep; echo hi; } | cat /dev/fd/0`: the descriptor link of the pipe on
/// stdin, the spelling rustc's jobserver client uses.
pub(crate) const DEV_FD_0: &str = "{ /bin/sleep 0.2; echo hi; } | /bin/cat /dev/fd/0";

/// `/proc/self/fd/0`, the same pipe through procfs.
pub(crate) const PROC_SELF_FD: &str = "{ /bin/sleep 0.2; echo hi; } | /bin/cat /proc/self/fd/0";

/// bash's process substitution: bash itself reads `/dev/fd/63`.
pub(crate) const PROCESS_SUBSTITUTION: &str = "n=0; while read -r line; do n=$((n+1)); done \
     < <(/bin/sleep 0.2; printf 'a\\nb\\nc\\n'); echo n=$n";

/// The jobserver's shape: a pipe end above fd 2 that a process holds and hands
/// to a child across fork and exec, which reopens it by its own descriptor
/// number, as rustc reopens the descriptor cargo hands it.
pub(crate) const INHERITED_DESCRIPTOR: &str =
    "{ /bin/sleep 0.2; echo hi; } | { exec 5<&0; /bin/cat /dev/fd/5; }";

/// `run`'s setting with metadata virtualization off. Detcore then records no
/// `fstat` of a pipe's ends at `pipe2`, so it can identify a reopen only by
/// asking the guest for each managed end's `fstat` when the reopen happens.
pub(crate) const NO_METADATA_VIRTUALIZATION: &[&str] = &["--no-virtualize-metadata"];

/// A KVM case FAILS on a host without `/dev/kvm`: it cannot exercise the
/// backend it claims to cover, and the device's absence is not a pass.
fn require_backend(backend: &str) {
    if backend == "kvm" {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .expect("this KVM case requires /dev/kvm; its absence is a failure, not a pass");
    }
}

/// `run`'s flags on `backend`. On ptrace, `--no-virtualize-cpuid` serves the
/// host's CPUID, so the guest sees no profile's table, and x86-64-v2 is named
/// because it is the one profile admitted without CPUID virtualization:
/// unnamed, `--cpu-profile=auto` picks x86-64-v3 for a guest that declares it
/// (as CentOS 10 binaries and crt objects do), and v3 is refused without CPUID
/// virtualization. KVM's virtual CPU always virtualizes CPUID, so it runs as
/// Hermit runs by default.
fn run_flags(backend: &str) -> &'static [&'static str] {
    match backend {
        "ptrace" => &["--no-virtualize-cpuid", "--cpu-profile=x86-64-v2"],
        "kvm" => &[],
        other => panic!("no reopened-pipe scenario runs on backend {other}"),
    }
}

/// `timeout <seconds> hermit --backend <backend> run --base-env=minimal ...
/// <extra> -- <guest>`.
fn hermit_guest(backend: &str, seconds: u64, extra: &[&str], guest: &[&str]) -> Command {
    require_backend(backend);
    let mut command = Command::new("timeout");
    command
        .arg("--kill-after=2s")
        .arg(format!("{seconds}s"))
        .arg(hermit_test::hermit_binary())
        .args(["--backend", backend, "run", "--base-env=minimal"])
        .args(run_flags(backend))
        .args(extra)
        .arg("--")
        .args(guest);
    hermit_test::configure_guest_execution(&mut command);
    command
}

fn hermit_bash(backend: &str, extra: &[&str], script: &str) -> Command {
    hermit_guest(
        backend,
        TIMEOUT_SECONDS,
        extra,
        &["/bin/bash", "-c", script],
    )
}

/// Run `script` under `extra` on `backend` and require it to exit 0 with
/// `expected_stdout`.
pub(crate) fn run_bash(backend: &str, extra: &[&str], script: &str, expected_stdout: &str) {
    let mut command = hermit_bash(backend, extra, script);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    check_output(&rendered, &output, expected_stdout);
}

fn check_output(rendered: &str, output: &Output, expected_stdout: &str) {
    assert_ne!(
        output.status.code(),
        Some(124),
        "read from a reopened pipe deadlocked the scheduler (timed out): {rendered}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        output.status.success(),
        "guest failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout,
        "wrong guest output: {rendered}"
    );
}

/// L2 on `backend`: the canonical comparator must report bitwise parity over a
/// nonzero number of compared INFO messages.
pub(crate) fn passes_strict_verify(backend: &str, script: &str, expected_stdout: &str) {
    let report_directory = tempfile::tempdir().expect("failed to create verify report directory");
    let report_path = report_directory.path().join("verify.json");
    let verify_json = format!("--verify-json={}", report_path.display());
    run_bash(
        backend,
        &["--strict", "--verify", "--verify-strict", &verify_json],
        script,
        expected_stdout,
    );
    let report = std::fs::read_to_string(&report_path).expect("failed to read verify report");
    let report: serde_json::Value =
        serde_json::from_str(&report).expect("verify report is not JSON");
    assert_eq!(
        report["bitwise_parity"],
        serde_json::Value::Bool(true),
        "{backend}: the reopened pipe did not meet canonical parity: {report}"
    );
    for side in ["left", "right"] {
        assert!(
            report["compared_log_messages"][side]
                .as_u64()
                .is_some_and(|count| count > 0),
            "{backend}: verify compared no {side} INFO messages: {report}"
        );
    }
}

/// Hermit's stdin is a HOST pipe whose writer sends one byte, pauses, then
/// sends the second. The guest reopens it through `stdin_path` and makes ONE
/// 4096-byte read (`dd count=1`). Deterministic IO fills that read until the
/// buffer is full or EOF, so the guest always sees both bytes. Typing the host
/// pipe as a scheduler-managed pipe would instead return the first byte alone,
/// a count that depends on host timing.
///
/// The test can only catch that regression if the guest's read starts during
/// the pause, so the pause is long: a healthy run reaches the read in well
/// under a second. It cannot fail falsely; a late read sees both bytes either
/// way.
pub(crate) fn reopened_host_pipe_keeps_the_deterministic_full_read(
    backend: &str,
    stdin_path: &str,
) {
    let script = format!("/bin/dd if={stdin_path} bs=4096 count=1 2>/dev/null | /usr/bin/wc -c");
    let mut command = hermit_bash(backend, &[], &script);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let rendered = format!("{command:?}");
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("failed to start guest: {rendered}: {error}"));
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin.write_all(b"a").expect("write the first byte");
    stdin.flush().expect("flush the first byte");
    std::thread::sleep(Duration::from_secs(3));
    // The guest may already have exited if it returned the short read.
    let _ = stdin.write_all(b"b");
    drop(stdin);
    let output = child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("failed to wait for guest: {rendered}: {error}"));
    check_output(&rendered, &output, "2\n");
}

/// Whether `path` is a regular file with an execute bit.
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// The first executable `name` in an absolute directory of this process's
/// PATH, as a shell finds a program. An empty or relative entry is skipped, so
/// the case never runs whatever its working directory holds.
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|candidate| is_executable_file(candidate))
}

/// The cargo this case is given: `$CARGO`, which Cargo sets to its own binary
/// for the tests it runs, else the `cargo` first on PATH, where fbsource's
/// runner stages its pinned cargo for the cases that its policy's CASE_TOOLS
/// lists. With neither, the case fails by name: it has nothing to build with,
/// and a skip would be no signal.
fn given_cargo() -> PathBuf {
    let Some(cargo) = std::env::var_os("CARGO").filter(|cargo| !cargo.is_empty()) else {
        return find_on_path("cargo").expect(
            "no cargo given: this case needs $CARGO (Cargo sets it for the tests it runs) or \
             a cargo first on PATH (fbsource's runner stages one for the cases its CASE_TOOLS \
             lists)",
        );
    };
    let cargo = PathBuf::from(cargo);
    assert!(
        cargo.is_absolute() && is_executable_file(&cargo),
        "CARGO={} is not an absolute path to an executable file",
        cargo.display()
    );
    cargo
}

/// The rustc of the given cargo's toolchain: the one beside it (a toolchain's
/// `bin/` holds both), else the `rustc` first on PATH (fbsource's runner stages
/// cargo and rustc in a directory each).
fn given_rustc(cargo: &Path) -> PathBuf {
    cargo
        .parent()
        .map(|directory| directory.join("rustc"))
        .filter(|rustc| is_executable_file(rustc))
        .or_else(|| find_on_path("rustc"))
        .unwrap_or_else(|| {
            panic!(
                "no rustc given beside {} or first on PATH: this case builds with its cargo's \
                 own toolchain",
                cargo.display()
            )
        })
}

/// The first line that `program args` prints, run on the host before Hermit
/// starts, under the cargo scenario's wall backstop.
fn host_first_line(program: &Path, args: &[&str]) -> String {
    let mut command = Command::new("timeout");
    command
        .arg("--kill-after=2s")
        .arg(format!("{CARGO_TIMEOUT_SECONDS}s"))
        .arg(program)
        .args(args)
        .stdin(Stdio::null());
    let rendered = format!("{command:?}");
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to start {rendered}: {error}"));
    assert!(
        output.status.success(),
        "{rendered} failed: {}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .map(str::to_owned)
        .unwrap_or_else(|| panic!("{rendered} printed nothing"))
}

/// The `bin/` directory whose cargo and rustc the guest runs: the sysroot's
/// `bin/` of the given cargo's rustc. The guest runs these binaries, not the
/// programs it is given. A launcher (a rustup proxy, or the script by which
/// fbsource's runner runs a DotSlash file) needs programs and caches of its
/// own, which the guest's minimal environment does not carry. The sysroot's
/// cargo must be the given cargo, by its version line.
fn toolchain_bin() -> PathBuf {
    let cargo = given_cargo();
    let rustc = given_rustc(&cargo);
    let bin = PathBuf::from(host_first_line(&rustc, &["--print", "sysroot"])).join("bin");
    for program in ["cargo", "rustc"] {
        assert!(
            is_executable_file(&bin.join(program)),
            "the toolchain of {} has no {program} in {}",
            rustc.display(),
            bin.display()
        );
    }
    assert_eq!(
        host_first_line(&cargo, &["--version"]),
        host_first_line(&bin.join("cargo"), &["--version"]),
        "the given cargo {} is not the cargo of the toolchain in {}",
        cargo.display(),
        bin.display()
    );
    bin
}

/// The jobserver end to end: cargo hands rustc its jobserver pipe, and rustc's
/// jobserver client reopens the read end through `/dev/fd/N`, where its helper
/// thread waits for a token while rustc builds. One crate with no dependencies,
/// built offline by the given toolchain ([`toolchain_bin`]); the build must
/// finish and leave its library.
pub(crate) fn cargo_builds_with_its_jobserver(backend: &str) {
    let directory = tempfile::Builder::new()
        .prefix(&format!("reopened-pipe-cargo-{backend}-"))
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("failed to create the crate's directory");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("failed to create src/");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"reopened-pipe-jobserver\"\nversion = \"0.1.0\"\n\
         edition = \"2021\"\nlicense = \"BSD-3-Clause\"\n\n[workspace]\n",
    )
    .expect("failed to write Cargo.toml");
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn weighted_sum(values: &[u64]) -> u64 {\n    values\n        .iter()\n        \
         .enumerate()\n        .map(|(index, value)| (index as u64 + 1) * value)\n        \
         .sum()\n}\n",
    )
    .expect("failed to write src/lib.rs");
    let bin = toolchain_bin();
    let cargo = bin.join("cargo");
    let path = format!("PATH={}:/usr/bin:/bin", bin.display());
    let cargo_home = format!("CARGO_HOME={}", root.join("cargo-home").display());
    let target = root.join("target");
    let target_dir = format!("CARGO_TARGET_DIR={}", target.display());
    let manifest = root.join("Cargo.toml");
    let mut command = hermit_guest(
        backend,
        CARGO_TIMEOUT_SECONDS,
        &[],
        &[
            "/usr/bin/env",
            &path,
            &cargo_home,
            &target_dir,
            "CARGO_NET_OFFLINE=true",
            cargo.to_str().expect("cargo's path is UTF-8"),
            "build",
            "--offline",
            "--release",
            "--manifest-path",
            manifest.to_str().expect("the crate's path is UTF-8"),
        ],
    );
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    check_output(&rendered, &output, "");
    let library = target.join("release/libreopened_pipe_jobserver.rlib");
    assert!(
        library.is_file(),
        "{backend}: cargo exited 0 but left no {}: {rendered}",
        library.display()
    );
}
