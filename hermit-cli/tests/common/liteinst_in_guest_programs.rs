/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Real programs under in-guest LiteInst (`--backend=liteinst`), which runs
//! Detcore's Tool inside the guest through the `detcore-liteinst` preload
//! (https://github.com/rrnewton/hermit/issues/3520).
//!
//! These tests were `hermit-cli/tests/liteinst_advanced.rs`, which ran the same
//! programs under the ptrace-hosted LiteInst hybrid. When Hermit's LiteInst
//! became in-guest only they moved here, into the `cli` test binary, and kept
//! their programs, inputs and expected output. Three things differ, each
//! because in-guest LiteInst refuses what the hybrid accepted (see
//! `refuse_unqualified_liteinst_in_guest_options` in
//! `hermit-cli/src/bin/hermit/run.rs`):
//!
//! - Every run passes `--max-timeslice=disabled`. The in-guest Tool host
//!   cannot deliver Detcore's preemption timer yet, so a run with a maximum
//!   timeslice is refused. None of these guests depends on preemption.
//! - No run passes `--verify` yet. The exact expected output each test
//!   asserts remains; the determinism verdict does not. The in-guest Tool now
//!   forwards its records (see
//!   `liteinst_in_guest_verify_compares_the_records_the_guest_forwards` in
//!   `cli.rs`), so restoring it is the next step of
//!   https://github.com/rrnewton/hermit/issues/3520.
//! - The hybrid's activation banner and `--verify` banner are gone, so each
//!   run instead asserts Hermit's in-guest selection line and the absence of
//!   any host-hybrid line.
//!
//! The runtime library is the `libdetcore_liteinst.so` beside the Hermit this
//! binary was built with. The validation builds put it there:
//! `build.workspace_compile_in_pinned_root` and `build.workspace_on_host` run
//! `cargo build --profile validate --workspace --all-targets`, which builds the
//! `detcore-liteinst` cdylib next to `target/validate/hermit`. A plain
//! `cargo nextest run -p hermit-run --test cli` does not build it; run
//! `cargo build -p detcore-liteinst` (in the same profile) first, or Hermit
//! refuses the run and names that command.

use std::fs;
use std::io::Read;
use std::io::Seek;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use super::dispatch_stats;
use super::hermit_run_guard;
use super::process_build_root;

static LITEINST_ADVANCED_GUEST: OnceLock<PathBuf> = OnceLock::new();
static LITEINST_MMAP_GUEST: OnceLock<PathBuf> = OnceLock::new();
static USERFAULTFD_GUEST: OnceLock<PathBuf> = OnceLock::new();
static CONSTRUCTOR_MUTATION_GUEST: OnceLock<PathBuf> = OnceLock::new();
static EXIT_REAPING_GUEST: OnceLock<PathBuf> = OnceLock::new();
static UNSCHEDULED_EXIT_GUEST: OnceLock<PathBuf> = OnceLock::new();
static SELF_SIGNAL_DEATH_GUEST: OnceLock<PathBuf> = OnceLock::new();
static RESERVED_SIGNAL_GUEST: OnceLock<PathBuf> = OnceLock::new();
static HOST_TIMED_PRODUCER_GUEST: OnceLock<PathBuf> = OnceLock::new();
static DUP_ALIAS_GUEST: OnceLock<PathBuf> = OnceLock::new();
static CLOSE_RANGE_PORT_GUEST: OnceLock<PathBuf> = OnceLock::new();
static IOV_OVERWRITTEN_GUEST: OnceLock<PathBuf> = OnceLock::new();
static LITEINST_COMPAT_FIXTURE: OnceLock<PathBuf> = OnceLock::new();
static LITEINST_SEMANTIC_FIXTURE: OnceLock<PathBuf> = OnceLock::new();
static LITEINST_COMPRESSED_FIXTURES: OnceLock<[PathBuf; 2]> = OnceLock::new();
static MODE_PROBE: OnceLock<PathBuf> = OnceLock::new();
static STATIC_EXIT_GUEST: OnceLock<PathBuf> = OnceLock::new();

const COMPAT_FIXTURE_CONTENT: &[u8] = b"liteinst compatibility fixture\n";
const COMPAT_FIXTURE_SHA256: &str =
    "e5c4447a0a9f796a0b72bb47875e9879aa7722c74e601385e74058f029ae60cd";
const COMPAT_FIXTURE_SHA1: &str = "41396e2c2d5ce6332143190b04e78ba101db58f8";
const COMPAT_FIXTURE_SHA224: &str = "344c0ace4382f9d738db9a385af4435e493e876fdc334c21485917ba";
const COMPAT_FIXTURE_SHA384: &str = "38184361b2dbdee2b75d92506acf3ab1dba402eed33cc0691841d5b33521382e5752437b3cfa2232d2241ad6baaf5fa9";
const COMPAT_FIXTURE_SHA512: &str = "2c856cc937ac0a50cedf2a3d3d0a6c10570791ace2e3cd44374a1308844bc2acca0fd6e100b38306da9844c7248bebcca3fd46a1c2651b98d36f588126925078";
const COMPAT_FIXTURE_BLAKE2: &str = "d69629a852f326482ab1e50881d63a17028e3205b66a6a54d7d85c0cb9ceff149ba03c45585a6a94e1a1edd120fe50c44e9dfce62830ffac3460a57bde29c5aa";
const SEMANTIC_FIXTURE_CONTENT: &[u8] = b"gamma:3\nalpha:1\nalpha:1\nbeta:2\n";
const SEMANTIC_FIXTURE_MD5: &str = "c61c6cb65c4b5e1a6f3eb32b601db629";

/// The line Hermit prints when it runs the guest under in-guest LiteInst
/// (`RunOpts::main` in `hermit-cli/src/bin/hermit/run.rs`).
const IN_GUEST_SELECTED: &str =
    "hermit: [liteinst in-guest] selected: the guest preload is to host the Detcore Tool";

fn hermit_binary() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_hermit"))
}

fn group_name_by_gid<'a>(contents: &'a str, gid: &str) -> Option<&'a str> {
    contents.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        fields.next()?;
        (fields.next()? == gid).then_some(name)
    })
}

fn advanced_guest() -> &'static Path {
    LITEINST_ADVANCED_GUEST.get_or_init(|| {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli should be inside the repository");
        let build_root = process_build_root("liteinst-advanced");
        fs::create_dir_all(&build_root).expect("failed to create LiteInst guest directory");
        let guest = build_root.join("liteinst_advanced");
        let output = Command::new("cc")
            .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror", "-pthread"])
            .arg(repository.join("tests/c/liteinst_advanced.c"))
            .arg("-o")
            .arg(&guest)
            .output()
            .expect("failed to compile LiteInst advanced guest");
        assert!(
            output.status.success(),
            "LiteInst advanced guest compilation failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        guest
    })
}

fn mmap_guest() -> &'static Path {
    LITEINST_MMAP_GUEST.get_or_init(|| {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli should be inside the repository");
        let build_root = process_build_root("liteinst-advanced");
        fs::create_dir_all(&build_root).expect("failed to create LiteInst guest directory");
        let guest = build_root.join("mmap_determinism");
        let output = Command::new("cc")
            .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
            .arg(repository.join("tests/c/mmap_determinism.c"))
            .arg("-o")
            .arg(&guest)
            .output()
            .expect("failed to compile LiteInst mmap guest");
        assert!(
            output.status.success(),
            "LiteInst mmap guest compilation failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        guest
    })
}

fn compatibility_fixture() -> &'static Path {
    LITEINST_COMPAT_FIXTURE.get_or_init(|| {
        let build_root = process_build_root("liteinst-advanced");
        fs::create_dir_all(&build_root).expect("failed to create LiteInst fixture directory");
        let fixture = build_root.join("compatibility-fixture.txt");
        fs::write(&fixture, COMPAT_FIXTURE_CONTENT).expect("failed to write LiteInst fixture");
        fixture
    })
}

fn semantic_fixture() -> &'static Path {
    LITEINST_SEMANTIC_FIXTURE.get_or_init(|| {
        let build_root = process_build_root("liteinst-advanced");
        fs::create_dir_all(&build_root).expect("failed to create LiteInst fixture directory");
        let mut fixture = tempfile::Builder::new()
            .prefix("semantic-fixture-")
            .tempfile_in(build_root)
            .expect("failed to create LiteInst semantic fixture");
        fixture
            .write_all(SEMANTIC_FIXTURE_CONTENT)
            .expect("failed to write LiteInst semantic fixture");
        let (_file, path) = fixture
            .keep()
            .expect("failed to retain LiteInst semantic fixture");
        path
    })
}

fn compressed_fixtures() -> &'static [PathBuf; 2] {
    LITEINST_COMPRESSED_FIXTURES.get_or_init(|| {
        let source = compatibility_fixture();
        let build_root = source
            .parent()
            .expect("compatibility fixture should have a parent directory");
        [
            (
                "/usr/bin/gzip",
                &["-n", "-c"][..],
                "compatibility-fixture.gz",
            ),
            ("/usr/bin/bzip2", &["-c"][..], "compatibility-fixture.bz2"),
        ]
        .map(|(program, args, filename)| {
            let output = Command::new(program)
                .args(args)
                .arg(source)
                .output()
                .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
            assert!(
                output.status.success(),
                "{program} failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            let path = build_root.join(filename);
            fs::write(&path, output.stdout).expect("failed to write compressed fixture");
            path
        })
    })
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(liteinst-c2-hermit): Review running a Nix wrapper's ELF directly.
/// The ELF that runs when `program` is executed. Nix installs some programs
/// (gzip in the pinned validation root) as a `#!` shell wrapper that execs
/// `.<name>-wrapped` beside it. Run the wrapped ELF directly, so that these
/// tests start one program image, as they do where the program is an ordinary
/// ELF, which is returned unchanged.
fn elf_program(program: &Path) -> PathBuf {
    fn is_elf(path: &Path) -> bool {
        let mut magic = [0_u8; 4];
        fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut magic))
            .is_ok()
            && magic == *b"\x7fELF"
    }
    if is_elf(program) {
        return program.to_path_buf();
    }
    let resolved = fs::canonicalize(program)
        .unwrap_or_else(|error| panic!("failed to resolve {}: {error}", program.display()));
    let name = resolved
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_else(|| panic!("{} has no UTF-8 file name", resolved.display()));
    let wrapped = resolved.with_file_name(format!(".{name}-wrapped"));
    assert!(
        is_elf(&wrapped),
        "{} is neither an ELF nor a Nix wrapper around {}",
        program.display(),
        wrapped.display()
    );
    wrapped
}

const VIRTUAL_TIME_EPOCH: &str = "2026-01-01T00:00:00Z";

fn liteinst_command_at_epoch(log_level: &str, epoch: Option<&str>) -> Command {
    let mut command = Command::new(hermit_binary());
    command
        .arg(format!("--log={log_level}"))
        .args(["--backend", "liteinst", "run"]);
    match epoch {
        Some(epoch) => {
            command.arg(format!("--epoch={epoch}"));
        }
        // `--strict` refuses an epoch drawn from the host clock. The CPU
        // profile pin keeps x86-64-v2 for every guest of this backend, even
        // one that declares more, here and when a launch helper pins again
        // after the caller adds the guest: Hermit admits x86-64-v3 on the
        // ptrace backend alone (`cpu_profile_admission::check_request`: the
        // in-guest runtime traps CPUID, but Detcore answers it only with
        // the x86-64-v2 table), so leaving such a guest to auto
        // would only trade the x86-64-v2 refusal for that one. On a host
        // whose programs declare x86-64-v3, these cases need a guest that
        // runs within x86-64-v2.
        None => super::hermit_test::pin_canonical_epoch(&mut command),
    }
    command.args([
        "--max-timeslice=disabled",
        "--strict",
        "--base-env=minimal",
        "--mount=type=tmpfs,target=/test",
        "--workdir=/test",
    ]);
    command
}

fn liteinst_command(log_level: &str) -> Command {
    liteinst_command_at_epoch(log_level, None)
}

#[test]
fn liteinst_in_guest_commands_use_minimal_environment_and_private_workdir() {
    let command = liteinst_command("off");
    let args = command
        .get_args()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        args,
        [
            "--log=off",
            "--backend",
            "liteinst",
            "run",
            "--max-timeslice=disabled",
            "--strict",
            "--base-env=minimal",
            "--mount=type=tmpfs,target=/test",
            "--workdir=/test",
        ]
    );
    let epoch_args = liteinst_command_at_epoch("off", Some(VIRTUAL_TIME_EPOCH))
        .get_args()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        epoch_args,
        [
            "--log=off",
            "--backend",
            "liteinst",
            "run",
            "--epoch=2026-01-01T00:00:00Z",
            "--max-timeslice=disabled",
            "--strict",
            "--base-env=minimal",
            "--mount=type=tmpfs,target=/test",
            "--workdir=/test",
        ]
    );
}

fn run_liteinst(program: &Path, args: &[&str]) -> Output {
    run_liteinst_with_input(program, args, None, None)
}

fn run_liteinst_with_input(
    program: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    epoch: Option<&str>,
) -> Output {
    let home = tempfile::tempdir().expect("failed to create isolated LiteInst HOME");
    let xdg_config_home = home.path().join(".config");
    fs::create_dir_all(&xdg_config_home).expect("failed to create isolated XDG config directory");
    let mut command = liteinst_command_at_epoch("info", epoch);
    command
        .arg(format!("--env=HOME={}", home.path().display()))
        .arg(format!(
            "--env=XDG_CONFIG_HOME={}",
            xdg_config_home.display()
        ))
        .arg("--env=PYTHONDONTWRITEBYTECODE=1")
        .env("HOME", home.path())
        .env("PYTHONDONTWRITEBYTECODE", "1");
    command.arg("--").arg(program).args(args);
    let Some(input) = input else {
        return command
            .stdin(Stdio::null())
            .output()
            .expect("failed to run Hermit LiteInst");
    };

    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run Hermit LiteInst with stdin");
    child
        .stdin
        .take()
        .expect("LiteInst stdin pipe should exist")
        .write_all(input)
        .expect("failed to write LiteInst stdin");
    child
        .wait_with_output()
        .expect("failed to collect Hermit LiteInst output")
}

/// Requires that Hermit ran the guest under in-guest LiteInst and never named
/// the retired host hybrid.
fn assert_in_guest_selected(stderr: &str) {
    assert!(
        stderr.lines().any(|line| line == IN_GUEST_SELECTED),
        "{stderr}"
    );
    assert!(!stderr.contains("liteinst host hybrid"), "{stderr}");
    assert!(!stderr.contains("LiteInst host hybrid"), "{stderr}");
}

fn assert_liteinst_in_guest_output(output: Output) -> Output {
    assert!(
        output.status.success(),
        "status={:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_in_guest_selected(&String::from_utf8_lossy(&output.stderr));
    output
}

/// A claimed in-guest run that recorded a determinism loss: Hermit printed its
/// `selected` line and never named the retired host hybrid, the guest ran to
/// completion and kept its output, and Hermit refused the result with exit
/// 122, a `determinism loss recorded:` line containing `reason`, and the
/// determinism-loss class line after it.
fn assert_liteinst_in_guest_loss_refusal(output: Output, selected: &str, reason: &str) -> Output {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        "status={:?}\nstdout={}\nstderr={stderr}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(stderr.lines().any(|line| line == selected), "{stderr}");
    assert!(!stderr.contains("liteinst host hybrid"), "{stderr}");
    assert!(!stderr.contains("LiteInst host hybrid"), "{stderr}");
    let loss = stderr
        .lines()
        .position(|line| line.starts_with("determinism loss recorded: ") && line.contains(reason))
        .unwrap_or_else(|| panic!("no loss line naming {reason:?}:\n{stderr}"));
    let class = stderr
        .lines()
        .position(|line| line == super::DETERMINISM_LOSS_REFUSAL_LINE)
        .unwrap_or_else(|| panic!("no determinism-loss class line:\n{stderr}"));
    assert!(
        loss < class,
        "the loss line, then the class line:\n{stderr}"
    );
    output
}

fn run_liteinst_in_guest(program: &Path, args: &[&str]) -> Output {
    assert_liteinst_in_guest_output(run_liteinst(program, args))
}

fn run_liteinst_in_guest_with_stdin(program: &Path, args: &[&str], input: &[u8]) -> Output {
    assert_liteinst_in_guest_output(run_liteinst_with_input(program, args, Some(input), None))
}

fn assert_liteinst_in_guest(program: &Path, args: &[&str], expected_stdout: &[u8]) {
    let output = run_liteinst_in_guest(program, args);
    assert_eq!(
        output.stdout,
        expected_stdout,
        "{} {args:?}: stdout={:?}",
        program.display(),
        String::from_utf8_lossy(&output.stdout),
    );
}

fn assert_liteinst_virtual_time_is_continuous() {
    const EPOCH_SECONDS: u64 = 1_767_225_600;
    const MAX_STARTUP_SECONDS: u64 = 60;

    // Whole seconds remain stable across LiteInst runs. Do not assert the old
    // exact epoch: that encoded #1095's reset-on-exec behavior and rejects
    // legitimate deterministic startup progress.
    let output = assert_liteinst_in_guest_output(run_liteinst_with_input(
        Path::new("/usr/bin/date"),
        &["-u", "+%s"],
        None,
        Some(VIRTUAL_TIME_EPOCH),
    ));
    let timestamp = String::from_utf8(output.stdout).expect("date output should be UTF-8");
    let seconds = timestamp
        .trim()
        .parse::<u64>()
        .expect("date seconds should be numeric");

    assert!(
        seconds >= EPOCH_SECONDS,
        "guest time preceded the configured epoch: {timestamp}"
    );
    assert!(
        seconds < EPOCH_SECONDS + MAX_STARTUP_SECONDS,
        "guest startup consumed an implausible amount of virtual time: {timestamp}"
    );
    // Verify continuous progression independently of the startup offset.
    let progress = assert_liteinst_in_guest_output(run_liteinst_with_input(
        advanced_guest(),
        &["clock-progress"],
        None,
        Some(VIRTUAL_TIME_EPOCH),
    ));
    assert_eq!(progress.stdout, b"clock-progress-ok\n");
}

/// Hermit passes the runtime its configuration and clock RPC fingerprint, and a
/// runtime built from the same tree accepts it and then removes it, as it does
/// the DETLOG variables: the value is zeroed in the environment block, so
/// `/proc/self/environ` keeps only the name, and a program reading `main`'s
/// initial environment, as bash does, sees the name with an empty value
/// (https://github.com/rrnewton/hermit/issues/3986). The fingerprint itself
/// never reaches the guest. A runtime from another tree would stop before the
/// guest's `main` instead.
#[test]
fn liteinst_in_guest_checks_and_hides_the_config_fingerprint() {
    let _guard = hermit_run_guard();
    const NAME: &str = "HERMIT_LITEINST_CONFIG_FINGERPRINT";
    let fingerprint = detcore::config_wire_fingerprint();

    // The value the guest's shell imported, by parameter expansion alone (no
    // child process). PYTHONDONTWRITEBYTECODE, which run_liteinst sets, shows
    // that the shell sees the environment.
    let shell = run_liteinst_in_guest(
        Path::new("/usr/bin/bash"),
        &[
            "-c",
            "printf '[%s] %s' \"${HERMIT_LITEINST_CONFIG_FINGERPRINT-unset}\" \"${!PYTHON*}\"",
        ],
    );
    let shell = String::from_utf8_lossy(&shell.stdout);
    assert_eq!(shell, "[unset] PYTHONDONTWRITEBYTECODE");

    let environ = run_liteinst_in_guest(
        Path::new("/usr/bin/head"),
        &["-c", "1048576", "/proc/self/environ"],
    );
    let entries = environ
        .stdout
        .split(|&byte| byte == 0)
        .filter(|entry| entry.starts_with(NAME.as_bytes()))
        .collect::<Vec<_>>();
    // Hermit sends the fingerprint in the sealed bootstrap, so the kernel
    // never copied it onto the guest's initial stack.
    assert!(
        entries.is_empty(),
        "{:?}",
        String::from_utf8_lossy(&environ.stdout)
    );
    assert!(
        !String::from_utf8_lossy(&environ.stdout).contains(&fingerprint),
        "{:?}",
        String::from_utf8_lossy(&environ.stdout)
    );
}

/// The runtime refuses a coordinator whose configuration fingerprint is not its
/// own, before it connects or decodes anything
/// (https://github.com/rrnewton/hermit/issues/3986). Run without Hermit, with a
/// coordinator address nothing listens on, so the refusal must come first: a
/// check moved after the connection would report the connection instead. This
/// needs no CPUID faulting, because the runtime refuses before it installs
/// anything. An empty value, which the removal leaves in `main`'s initial
/// environment, counts as absent and is not refused.
/// The status the runtime's constructor exits with when it refuses to install
/// (`fail` in `detcore-liteinst/src/lib.rs`, `libc::_exit(127)`). It is the
/// runtime's own code, not Hermit's `GUEST_PROGRAM_NOT_FOUND_EXIT`, which has
/// the same value; this test runs no Hermit.
const LITEINST_RUNTIME_REFUSAL_EXIT: i32 = 127;

#[test]
fn liteinst_runtime_refuses_another_trees_fingerprint_before_connecting() {
    let runtime = hermit_binary()
        .parent()
        .expect("the Cargo-built Hermit has a profile directory")
        .join("libdetcore_liteinst.so");
    assert!(
        runtime.is_file(),
        "{} is missing; build it with `cargo build -p detcore-liteinst` in this profile",
        runtime.display()
    );
    let run = |fingerprint: &str| {
        Command::new("/usr/bin/test")
            .env_clear()
            .env(
                "REVERIE_LITEINST_COORDINATOR",
                "/nonexistent/coordinator.sock",
            )
            .env("HERMIT_LITEINST_CONFIG_FINGERPRINT", fingerprint)
            .env("LD_PRELOAD", &runtime)
            .stdin(Stdio::null())
            .output()
            .expect("failed to start a program under the LiteInst runtime")
    };

    let other = run("0000000000000000");
    let stderr = String::from_utf8_lossy(&other.stderr);
    assert_eq!(
        other.status.code(),
        Some(LITEINST_RUNTIME_REFUSAL_EXIT),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "the runtime at {} was built from a different tree than the hermit running it",
            runtime.display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "its configuration and clock RPC fingerprint is {}, Hermit's is 0000000000000000",
            detcore::config_wire_fingerprint()
        )),
        "{stderr}"
    );

    let empty = run("");
    let stderr = String::from_utf8_lossy(&empty.stderr);
    assert!(!stderr.contains("built from a different tree"), "{stderr}");
}

#[test]
fn liteinst_in_guest_heap_growth_avoids_trampoline_mappings() {
    let _guard = hermit_run_guard();
    let output = run_liteinst_in_guest(mmap_guest(), &["heap"]);
    assert!(
        output.stdout.starts_with(b"heap "),
        "heap-growth guest omitted its success marker: {}",
        String::from_utf8_lossy(&output.stdout),
    );
}

/// Signal phase 1, step I3: with guest SIGALRM handlers admitted (and site
/// patching off, as phase 1 requires), the guest's handler is installed
/// virtually and Detcore learns of it: the phase 1 table then refuses a
/// socket, a fork and rt_sigpending with EOPNOTSUPP; an expiry while SIGALRM
/// is blocked is held in the scheduler's ledger, so a change to SIG_DFL is
/// refused with EPERM; SIG_IGN then discards it and the socket succeeds. With
/// handlers not admitted (the default), the installation is refused with
/// EPERM as before and nothing changes. Both runs are verified deterministic.
/// The table admits reads of a procfs file Detcore renders, whose descriptor
/// is a sealed memfd: /proc/loadavg reads as on Linux, beside /proc/uptime,
/// the phase's own admitted capture (the captured kernel loadavg was refused
/// before https://github.com/rrnewton/hermit/issues/4213's package K
/// rendered it), and so does /proc/diskstats, a capture that was refused
/// until Detcore rendered it too (the kvm lane's slice N3), while a capture
/// that may wait, /proc/net/sockstat, is still refused in the same process.
#[test]
fn liteinst_in_guest_sigalrm_handler_is_virtual_and_published() {
    let _guard = hermit_run_guard();
    let build_root = process_build_root("liteinst-sigalrm");
    fs::create_dir_all(&build_root).expect("failed to create the SIGALRM guest directory");
    let guest = build_root.join("sigalrm_virtual_handler");
    let compiled = Command::new("cc")
        .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/liteinst_sigalrm_virtual_handler.c"),
        )
        .arg("-o")
        .arg(&guest)
        .output()
        .expect("failed to compile the SIGALRM guest");
    assert!(compiled.status.success(), "{compiled:?}");
    for (admitted, expected) in [
        (
            "1",
            "install=0 errno=0\nquery_is_handler=1\nsigpending=-1 errno=95\n\
             socket=refused errno=95\nfork=refused errno=95\nto_default=-1 errno=1\n\
             ignore=0\nsocket_after=ok errno=0\n",
        ),
        (
            "0",
            "install=-1 errno=1\nquery_is_handler=0\nsigpending=0 errno=0\n\
             socket=ok errno=0\nfork=ok errno=0\nto_default=0 errno=0\n\
             ignore=0\nsocket_after=ok errno=0\n",
        ),
    ] {
        let output = super::hermit_test::hermit_output(
            "hermit run",
            liteinst_command("info")
                .arg("--verify")
                .arg("--env=REVERIE_LITEINST_SITE_PATCHING=0")
                .arg(format!(
                    "--env=REVERIE_LITEINST_SIGALRM_HANDLERS={admitted}"
                ))
                .arg("--")
                .arg(&guest)
                .stdin(Stdio::null()),
        );
        let output = assert_liteinst_in_guest_output(output);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "admitted={admitted}"
        );
    }
    // A signalfd inherited on stdin (a run without --verify keeps the
    // caller's stdin) refuses the handler although Detcore's model labels
    // stdin a regular file: the run then behaves as with handlers not
    // admitted.
    let not_admitted = "install=-1 errno=1\nquery_is_handler=0\nsigpending=0 errno=0\n\
                        socket=ok errno=0\nfork=ok errno=0\nto_default=0 errno=0\n\
                        ignore=0\nsocket_after=ok errno=0\n";
    let signalfd = {
        use std::os::fd::FromRawFd;
        let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe { libc::sigemptyset(&mut mask) };
        unsafe { libc::sigaddset(&mut mask, libc::SIGUSR2) };
        let raw = unsafe { libc::signalfd(-1, &mask, libc::SFD_CLOEXEC) };
        assert!(raw >= 0, "signalfd: {}", std::io::Error::last_os_error());
        unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) }
    };
    let output = super::hermit_test::hermit_output(
        "hermit run",
        liteinst_command("info")
            .arg("--env=REVERIE_LITEINST_SITE_PATCHING=0")
            .arg("--env=REVERIE_LITEINST_SIGALRM_HANDLERS=1")
            .arg("--")
            .arg(&guest)
            .stdin(Stdio::from(signalfd)),
    );
    let output = assert_liteinst_in_guest_output(output);
    assert_eq!(String::from_utf8_lossy(&output.stdout), not_admitted);

    let procfs_reader = sigalrm_fixture("liteinst_sigalrm_procfs_read");
    let output = liteinst_command("info")
        .arg("--verify")
        .arg("--proc=standard")
        .arg("--env=REVERIE_LITEINST_SITE_PATCHING=0")
        .arg("--env=REVERIE_LITEINST_SIGALRM_HANDLERS=1")
        .arg("--")
        .arg(&procfs_reader)
        .args([
            "/proc/loadavg",
            "/proc/uptime",
            "/proc/net/sockstat",
            "/proc/diskstats",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("failed to run Hermit LiteInst");
    let output = assert_liteinst_in_guest_output(output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines = stdout.lines().collect::<Vec<_>>();
    // The reader prints at most 255 bytes of a file, so /proc/diskstats, read
    // last, takes one line per block device it reaches.
    assert!(lines.len() >= 4, "{stdout}");
    assert_eq!(lines[0], "/proc/loadavg: 0.00 0.00 0.00 1/1 1", "{stdout}");
    assert!(
        lines[1].starts_with("/proc/uptime: ") && !lines[1].contains("errno"),
        "{stdout}"
    );
    assert_eq!(
        lines[2],
        format!("/proc/net/sockstat: read errno {}", libc::EOPNOTSUPP),
        "{stdout}"
    );
    // Its first row is a device with the sanitizer's fixed counters
    // (`procfs::sanitize_diskstats`): an empty table would not do.
    assert!(
        lines[3].starts_with("/proc/diskstats: ")
            && lines[3].contains(" 1 0 8 0 1 0 8 0")
            && !lines[3..].iter().any(|line| line.contains("errno")),
        "{stdout}"
    );
}

/// A run whose threads are not sequentialized (`--no-sequentialize-threads`,
/// or `--strace-only`, which turns sequentialization off) may not catch a
/// signal on the in-guest backends (A5 step 3c slice 0g, coordinator decision
/// D32): with phase 1's SIGALRM handlers admitted, the guest's handler
/// install gets EPERM and a WARN naming the reason, on in-guest-trap and on
/// liteinst with site patching off, and the guest carries on as with
/// handlers not admitted. Before, the EPERM was silent. A signal-free run
/// keeps running unsequentialized, a labelled relaxation as on ptrace, and
/// ptrace installs the handler in every mode. The sequentialized phase 1 path
/// is `liteinst_in_guest_sigalrm_handler_is_virtual_and_published`'s.
#[test]
fn in_guest_unsequentialized_runs_refuse_a_caught_handler_by_name() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_virtual_handler");
    let warning = "HERMIT_UNSEQUENTIALIZED_HANDLER_REFUSED signum=14 (SIGALRM) caller=";
    let run = |backend: &str, relaxation: &str, program: &[&std::ffi::OsStr]| {
        super::hermit_test::hermit_output(
            "hermit run",
            Command::new(hermit_binary())
                .args(["--log=info", "--backend", backend, "run"])
                .args([
                    "--max-timeslice=disabled",
                    "--epoch=2026-01-01T00:00:00Z",
                    "--base-env=minimal",
                    relaxation,
                    "--env=REVERIE_LITEINST_SITE_PATCHING=0",
                    "--env=REVERIE_LITEINST_SIGALRM_HANDLERS=1",
                    "--",
                ])
                .args(program)
                .env_remove("REVERIE_LITEINST_SITE_PATCHING")
                .env_remove("REVERIE_LITEINST_SIGALRM_HANDLERS")
                .stdin(Stdio::null()),
        )
    };
    let handler = [guest.as_os_str()];
    // A shell builtin: no exec, and bash is one of the pinned root's declared
    // guest programs.
    let signal_free = ["/usr/bin/bash", "-c", "printf 'ran\\n'"].map(std::ffi::OsStr::new);
    let refused = "install=-1 errno=1\nquery_is_handler=0\nsigpending=0 errno=0\n\
                   socket=ok errno=0\nfork=ok errno=0\nto_default=0 errno=0\n\
                   ignore=0\nsocket_after=ok errno=0\n";
    for relaxation in ["--no-sequentialize-threads", "--strace-only"] {
        for backend in ["in-guest-trap", "liteinst"] {
            let output = run(backend, relaxation, &handler);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "{backend} {relaxation}: status={:?}\nstderr={stderr}",
                output.status
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                refused,
                "{backend} {relaxation}: {stderr}"
            );
            assert_eq!(
                stderr.matches(warning).count(),
                1,
                "{backend} {relaxation}: {stderr}"
            );
            assert!(
                stderr.contains("threads are not sequentialized"),
                "{backend} {relaxation}: {stderr}"
            );

            let output = run(backend, relaxation, &signal_free);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "{backend} {relaxation} signal-free: status={:?}\nstderr={stderr}",
                output.status
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout), "ran\n");
            assert!(
                !stderr.contains(warning),
                "{backend} {relaxation}: {stderr}"
            );
        }
        let output = run("ptrace", relaxation, &handler);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "ptrace {relaxation}: status={:?}\nstderr={stderr}",
            output.status
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).starts_with("install=0 errno=0\n"),
            "ptrace {relaxation}: {stderr}"
        );
        assert!(!stderr.contains(warning), "ptrace {relaxation}: {stderr}");
    }
}

/// Compiles one of the SIGALRM guests in `tests/fixtures`.
fn sigalrm_fixture(name: &str) -> std::path::PathBuf {
    let build_root = process_build_root(&format!("liteinst-{name}"));
    fs::create_dir_all(&build_root).expect("failed to create the SIGALRM guest directory");
    let guest = build_root.join(name);
    let compiled = Command::new("cc")
        .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(format!("{name}.c")),
        )
        .arg("-o")
        .arg(&guest)
        .output()
        .expect("failed to compile the SIGALRM guest");
    assert!(compiled.status.success(), "{compiled:?}");
    guest
}

/// Runs a SIGALRM fixture with exact outputs and current typed canonical
/// verification. The official CLI runner owns these Hermit invocations.
fn strict_sigalrm_fixture_run(
    guest: &Path,
    backend: &str,
    admission: Option<&str>,
    patching: &str,
    mode: &str,
) -> Vec<u8> {
    use hermit::canonical_verdict::VerificationReport;

    use super::kvm_cancellation::bounded_command_with_timeout;
    use super::kvm_cancellation::bounded_read;

    let directory = process_build_root(&format!("sigalrm-fixture-{backend}-{mode}"));
    fs::create_dir_all(&directory).expect("SIGALRM verification directory");
    let report_path = directory.join("verify.json");
    let mut command = Command::new(hermit_binary());
    command
        .args(["--log=info", "--backend", backend, "run"])
        .arg(format!("--epoch={VIRTUAL_TIME_EPOCH}"))
        .args([
            "--strict",
            "--max-timeslice=disabled",
            "--base-env=minimal",
            "--verify",
            "--verify-strict",
        ])
        .arg(format!("--verify-json={}", report_path.display()))
        .arg(format!("--env=REVERIE_LITEINST_SITE_PATCHING={patching}"))
        .env_remove("REVERIE_LITEINST_SIGALRM_HANDLERS")
        .env_remove("RUST_LOG")
        .env_remove("HERMIT_LOG")
        .env_remove("HERMIT_LOG_FILE")
        .stdin(Stdio::null());
    if let Some(value) = admission {
        command.arg(format!("--env=REVERIE_LITEINST_SIGALRM_HANDLERS={value}"));
    }
    command.arg("--").arg(guest).arg(mode);
    let status = bounded_command_with_timeout(&mut command, &directory, Duration::from_secs(57));
    let stdout = bounded_read(&directory.join("stdout"), 1024 * 1024);
    let stderr = bounded_read(&directory.join("stderr"), 16 * 1024 * 1024);
    assert_eq!(
        status.code(),
        Some(0),
        "{backend}/{mode}: stdout={} stderr={}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr),
    );
    let report =
        VerificationReport::from_current_json_slice(&bounded_read(&report_path, 16 * 1024 * 1024))
            .expect("complete current SIGALRM verification report");
    report
        .require_canonical_match()
        .expect("nonempty canonical INFO comparison must match");
    report
        .require_exact_output_match()
        .expect("exact status/stdout/stderr comparison must match");
    assert_eq!(report.guest_exit_code, Some(0));
    assert!(report.guest_signal.is_none());
    stdout
}

/// Only four existing virtual-root scalar queries are admitted by this slice.
/// Every raw value/errno and the one-shot alarm/handler/pause lifecycle must
/// match ptrace, including queries made inside the installed handler.
#[test]
fn in_guest_trap_sigalrm_scalar_identity_matches_ptrace() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_scalar_identity");
    let mut expected = String::from(
        "install=0 errno=0 alarm=0 errno=0 pause=-1 errno=4 hits=1 signal=14 remove=0 errno=0\n",
    );
    for stage in [
        "before",
        "installed",
        "handler",
        "after_delivery",
        "removed",
    ] {
        for query in ["getuid", "geteuid", "getgid", "getegid"] {
            expected.push_str(&format!("{stage} {query} value=0 errno=0\n"));
        }
    }
    let mut outputs = Vec::new();
    for backend in ["ptrace", "in-guest-trap"] {
        let stdout = strict_sigalrm_fixture_run(&guest, backend, Some("1"), "0", "handled");
        assert_eq!(stdout, expected.as_bytes(), "{backend} scalar lifecycle");
        outputs.push(stdout);
    }
    assert_eq!(
        outputs[0], outputs[1],
        "same scalar guest/input under both backends"
    );
}

/// Opt-in alone is insufficient: no opt-in and true patched LiteInst both
/// retain EPERM installation refusal, leaving the scalar queries unchanged.
#[test]
fn liteinst_sigalrm_scalar_identity_keeps_handler_admission_controls() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_scalar_identity");
    let mut expected = String::from("install=-1 errno=1 hits=0\n");
    for stage in ["before", "after_refusal"] {
        for query in ["getuid", "geteuid", "getgid", "getegid"] {
            expected.push_str(&format!("{stage} {query} value=0 errno=0\n"));
        }
    }
    for (backend, admission, patching) in
        [("in-guest-trap", None, "0"), ("liteinst", Some("1"), "1")]
    {
        let stdout = strict_sigalrm_fixture_run(&guest, backend, admission, patching, "refused");
        assert_eq!(stdout, expected.as_bytes(), "{backend} admission control");
    }
}

/// A default-fatal virtual alarm ends the actual child by SIGALRM and reports
/// its exit callbacks. No guest handler opt-in is needed. Patched LiteInst is
/// exercised as well as the trap backend; nanosleep's inaccessible remainder
/// must not be written after the fatal wake.
#[test]
fn liteinst_in_guest_default_fatal_alarms_end_emulated_sleeps_and_verify() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_sleep");
    let expected = concat!(
        "before action=0 blocked=0 pending=0\n",
        "alarm_previous=0\n",
        "child_signal=14 child_exit=-1 core=0\n",
        "parent_alarm=0\n",
    );
    for (backend, patching) in [("ptrace", "0"), ("in-guest-trap", "0"), ("liteinst", "1")] {
        for mode in ["default-pause", "default-nanosleep"] {
            let stdout = strict_sigalrm_fixture_run(&guest, backend, None, patching, mode);
            assert_eq!(stdout, expected.as_bytes(), "{backend}/{mode}");
        }
    }
}

/// Ignored and blocked alarms do not interrupt a sleep. A blocked alarm stays
/// pending after cancellation; canceling an unexpired alarm prevents delivery.
/// The child inherits disposition and mask, but has its own alarm state.
#[test]
fn liteinst_in_guest_noninterrupting_alarms_preserve_sleep_and_pending_state() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_sleep");
    for (mode, disposition, blocked, pending, canceled) in [
        ("ignored-nanosleep", 1, 0, 0, false),
        ("blocked-nanosleep", 0, 1, 1, false),
        ("cancelled-nanosleep", 0, 0, 0, true),
    ] {
        let mut expected =
            format!("before action={disposition} blocked={blocked} pending=0\nalarm_previous=0\n");
        if canceled {
            expected.push_str("cancel_before_sleep=1\n");
        }
        expected.push_str(&format!(
            "nanosleep=0 errno=0\nafter_sleep action={disposition} blocked={blocked} pending={pending}\n\
             cancel_after_sleep=0\nafter_cancel action={disposition} blocked={blocked} pending={pending}\n\
             child_signal=0 child_exit=0 core=0\nparent_alarm=0\n"
        ));
        for (backend, patching) in [("ptrace", "0"), ("in-guest-trap", "0"), ("liteinst", "1")] {
            let stdout = strict_sigalrm_fixture_run(&guest, backend, None, patching, mode);
            assert_eq!(stdout, expected.as_bytes(), "{backend}/{mode}");
        }
    }
}

/// A child's exit SIGCHLD that Linux discards (its default action, or
/// SIG_IGN) or keeps pending (blocked) leaves a `pause` asleep until its
/// SIGALRM, whose handler runs first, as on Linux; only a caught, unblocked
/// signal ends a sleep. Before, in-guest LiteInst woke the pause at the
/// child's exit and it returned EINTR with no handler run
/// (https://github.com/rrnewton/hermit/issues/5338). Each backend's output is
/// Linux's, apart from the in-guest backends' refusal (EOPNOTSUPP) of
/// `waitpid` and `sigtimedwait` in a process with a SIGALRM handler, so the
/// blocked SIGCHLD that Linux keeps pending is shown taken by
/// `sigtimedwait` under ptrace only. True patched LiteInst refuses the
/// handler itself (`liteinst_sigalrm_scalar_identity_keeps_handler_admission_controls`).
#[test]
fn liteinst_in_guest_pause_sleeps_through_a_discarded_or_blocked_sigchld() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_pause_scheduler_signal");
    for (mode, linux, in_guest) in [
        (
            "default",
            "default: waitpid=child errno=0\n",
            "default: waitpid=-1 errno=95\n",
        ),
        (
            "ignored",
            "ignored: waitpid=-1 errno=10\n",
            "ignored: waitpid=-1 errno=95\n",
        ),
        (
            "blocked",
            "blocked: sigtimedwait=17 from_child=1\nblocked: waitpid=child errno=0\n",
            "blocked: sigtimedwait=-1 errno=95\nblocked: waitpid=-1 errno=95\n",
        ),
    ] {
        let paused = format!("{mode}: pause=-1 errno=4 at_alarm=1 handled_first=1\n");
        for backend in ["ptrace", "in-guest-trap", "liteinst"] {
            let rest = if backend == "ptrace" { linux } else { in_guest };
            let stdout = strict_sigalrm_fixture_run(&guest, backend, Some("1"), "0", mode);
            assert_eq!(
                String::from_utf8_lossy(&stdout),
                format!("{paused}{rest}"),
                "{backend}/{mode}"
            );
        }
    }
}

/// A POSIX timer's signal that Linux discards (SIGURG at its default action,
/// SIGUSR1 set to SIG_IGN) or keeps pending (SIGUSR1 blocked) leaves a
/// `pause` asleep, so the process dies of its default-fatal SIGALRM at 3 s,
/// as on Linux. Before, in-guest LiteInst woke the pause at the timer's
/// expiry and it returned EINTR at 1 s
/// (https://github.com/rrnewton/hermit/issues/5338).
#[test]
fn liteinst_in_guest_pause_sleeps_through_a_discarded_or_blocked_timer_signal() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_pause_scheduler_signal");
    for mode in ["timer-urg", "timer-ignored", "timer-blocked"] {
        for (backend, patching) in [
            ("ptrace", "0"),
            ("in-guest-trap", "0"),
            ("liteinst", "0"),
            ("liteinst", "1"),
        ] {
            let stdout = strict_sigalrm_fixture_run(&guest, backend, None, patching, mode);
            assert_eq!(
                String::from_utf8_lossy(&stdout),
                format!("{mode}: child_signal=14\n"),
                "{backend}/{mode} patching={patching}"
            );
        }
    }
}

/// One single `hermit run --strict` of a SIGALRM pipe-read fixture mode, with
/// no verification: its exit status, stdout and stderr. The stderr is where
/// a refusal's named reason, a warning, reaches the user; a verified run keeps
/// its internal runs' logs to itself.
fn single_sigalrm_pipe_read_run(
    guest: &Path,
    backend: &str,
    mode: &str,
) -> (std::process::ExitStatus, String, String) {
    use super::kvm_cancellation::bounded_command_with_timeout;
    use super::kvm_cancellation::bounded_read;

    let directory = process_build_root(&format!("sigalrm-pipe-read-single-{backend}-{mode}"));
    fs::create_dir_all(&directory).expect("SIGALRM pipe-read directory");
    let mut command = Command::new(hermit_binary());
    command
        .args(["--backend", backend, "run"])
        .arg(format!("--epoch={VIRTUAL_TIME_EPOCH}"))
        .args([
            "--strict",
            "--max-timeslice=disabled",
            "--base-env=minimal",
            "--env=REVERIE_LITEINST_SITE_PATCHING=0",
            "--env=REVERIE_LITEINST_SIGALRM_HANDLERS=1",
        ])
        .env_remove("REVERIE_LITEINST_SIGALRM_HANDLERS")
        .env_remove("RUST_LOG")
        .env_remove("HERMIT_LOG")
        .env_remove("HERMIT_LOG_FILE")
        .stdin(Stdio::null())
        .arg("--")
        .arg(guest)
        .arg(mode);
    let status = bounded_command_with_timeout(&mut command, &directory, Duration::from_secs(57));
    let stdout = bounded_read(&directory.join("stdout"), 1024 * 1024);
    let stderr = bounded_read(&directory.join("stderr"), 16 * 1024 * 1024);
    (
        status,
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

/// The fixture's `eintr` result on Linux: the read returns -1/EINTR after the
/// handler, whose frame holds -EINTR just past the syscall; a second read
/// returns the byte at the child's write.
const SIGALRM_PIPE_READ_EINTR: &str = concat!(
    "read=-1 errno=4 byte=- window=at_alarm hits_at_return=1\n",
    "frame result_eintr=1 ip_after_syscall=1\n",
    "read2=1 errno=0 byte=x window=at_write\n",
    "child_exit=0\n",
);

/// dev-hermit dh-ru056 slice 2 (T2.3, T2.6, T2.7, T1.6): a guest-handled
/// SIGALRM against a blocking read of a pipe whose other end a child holds
/// behaves, under in-guest-trap, exactly as Linux and ptrace do, each
/// verified at L2 on its own backend. The read returns EINTR after the
/// handler, whose frame holds -EINTR in its result register just past the
/// syscall (`eintr`). Data written before the alarm is returned first
/// (`data`), as is EOF from a child that closed its end (`eof`). The SIGCHLD
/// of a child that exits first interrupts nothing (`childexit`). A SIGALRM
/// blocked across the read does not interrupt it: the read returns the byte,
/// and the handler runs when SIGALRM is unblocked, before `sigprocmask`
/// returns (`blocked`).
///
/// EXPECTATION CORRECTION, for behaviour the pinned Reverie already has: the
/// unrelated-pipe control for `scmswitch` (`scmswitch_other`) is back here
/// from the refusal test, where the whole-vector over-refusal (every pipe
/// untracked when no `msg_len` of the batch is proven private) had put it.
/// The child rewrites shared control data during the parent's two-message
/// `sendmmsg` to name a third pipe, so the read end itself is never passed
/// and Linux returns EINTR after the handler. In-guest, while the runtime
/// holds a descriptor of its own (its coordinator connection, in every run),
/// reverie-inguest dispatches such a call one message at a time, each from a
/// copy taken after the earlier messages were sent and their `msg_len`
/// stored (`dispatch_with_scm_rights_copy`, Reverie d0cb83c1ca and
/// ae8ccf94fb). Detcore's batch rule never treats one message as a batch,
/// so each dispatch untracks only the pipe its message names, and the
/// unnamed read end stays admitted, as on Linux. A call the runtime passes
/// whole still meets the whole-vector rule. This row is the end-to-end guard
/// for that per-message dispatch: with the copy bypassed, the in-guest run
/// refuses the read with errno 95 before the alarm, which fails the exact
/// comparison with Linux's output. Each backend is verified at L2.
#[test]
fn in_guest_trap_sigalrm_interrupts_a_guest_held_pipe_read_as_ptrace_does() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_pipe_read");
    for (mode, linux) in [
        ("eintr", SIGALRM_PIPE_READ_EINTR),
        (
            "data",
            concat!(
                "read=1 errno=0 byte=x window=before_alarm hits_at_return=0\n",
                "pause=-1 errno=4 hits=1\n",
                "child_exit=0\n",
            ),
        ),
        (
            "eof",
            concat!(
                "read=0 errno=0 byte=- window=before_alarm hits_at_return=0\n",
                "alarm_left=2\n",
                "child_exit=0\n",
            ),
        ),
        (
            "childexit",
            concat!(
                "read=-1 errno=4 byte=- window=at_alarm hits_at_return=1\n",
                "frame result_eintr=1 ip_after_syscall=1\n",
                "child_exit=0\n",
            ),
        ),
        (
            "blocked",
            concat!(
                "read=1 errno=0 byte=x window=at_write hits_at_return=0\n",
                "unblock=0 hits_at_return=1\n",
                "child_exit=0\n",
            ),
        ),
        // Expectation correction: see the doc comment above.
        ("scmswitch_other", SIGALRM_PIPE_READ_EINTR),
    ] {
        for backend in ["ptrace", "in-guest-trap"] {
            let stdout = strict_sigalrm_fixture_run(&guest, backend, Some("1"), "0", mode);
            assert_eq!(String::from_utf8_lossy(&stdout), linux, "{backend}/{mode}");
        }
    }
}

/// dev-hermit dh-ru056 slice 2 (T2.4) and the reviews of ec9b2177, 8871d444
/// and 29b3e6a8: the pipe reads slice 2 does not place keep phase 1's
/// refusal under in-guest-trap, EOPNOTSUPP at the read's entry with no
/// handler run, each verified at L2, and the refusal names its reason on the
/// run's stderr. Under ptrace, where the kernel runs the handler, each runs
/// as Linux does, verified at L2. The reads:
/// - `restart`: under an SA_RESTART handler, which Linux runs and then
///   restarts the read.
/// - `fifo`: of a named FIFO, which a process outside the container could
///   fill.
/// - `setfl` and `fionbio`: of a pipe whose status the child changed after
///   the fork (review P1-b); Linux returns EAGAIN at once, since the
///   processes share the description's flags, while the reader's copy of the
///   model still says blocking.
/// - `setfl_exit`: as `setfl`, where the child that changed the status has
///   exited before the read; the description, and its status, live on in
///   the parent (finding 3 of rev5338-cx's review of 29b3e6a8).
/// - `scmsetfl`: as `setfl`, where the child changed the status through the
///   end the parent passed it over SCM_RIGHTS on a socketpair, a guest-held
///   channel; Linux's receiver holds the same description, so Linux returns
///   EAGAIN at once (finding 1 of coord7's review of 29b3e6a8).
/// - `scmsetfl_nowait` and `scmmsetfl_nowait`: as `scmsetfl`, where the
///   send, by `sendmsg` or a one-message `sendmmsg`, carries MSG_DONTWAIT and
///   so runs once in the turn, outside the retry loop: only the handler's
///   untracking reaches it (B2 of coord7's review of 4d17d5ab).
/// - `scmrecv`: the child passes its read end to the parent, which reads the
///   end it received while it still holds its own copy from the fork. The
///   receiver's Detcore records a description of its own, which it marks
///   guest-held; Linux's is the same blocking description, so Linux returns
///   EINTR after the handler (B1 of coord7's review of 4d17d5ab).
/// - `scmmrecv`: as `scmrecv`, where the parent receives with `recvmmsg`,
///   whose receipt untracks through its own call site (N1 of coord7's
///   review of 858541a9).
/// - `scmalias` and `scmalias_wait`: as `scmsetfl`, where the read end is
///   passed by a two-message `sendmmsg` whose second `SCM_RIGHTS` item lies
///   over the first entry's own `msg_len`, which names another pipe until
///   Linux stores the first message's byte count there, the read end's
///   number, before it copies the second message's control data. Sent with
///   MSG_DONTWAIT and without, so through the handler alone and through the
///   retry loop (finding 1 of rev5338-cx's review of 858541a9). Linux
///   returns EAGAIN; the ptrace backend does not yet (see the loop), so its
///   run is held to L2 repeatability only.
/// - `scmalias_shared` and `scmalias_shared_wait`: as `scmalias` and
///   `scmalias_wait`, where the batch lies in one memfd page mapped twice,
///   shared, and the second message reads its item through the other
///   mapping, so no two of the batch's addresses meet (finding 1 of
///   rev5338-cx's review of 8fec6777). Linux returns EAGAIN.
/// - `scmswitch`: as `scmsetfl`, where the end passed is named only after
///   the send waited: the second message of a `sendmmsg` batch, whose first
///   waited for room, has shared control data that the child rewrote from
///   another pipe's read end to the read end during the wait. Linux copies
///   it once the first message is sent, so the child receives the read end,
///   and Linux returns EAGAIN at once (finding 1 of rev5338-cx's review of
///   4d17d5ab).
/// - (`scmswitch_other`, the unrelated-pipe control for `scmswitch`, which
///   the whole-vector over-refusal refused here because no `msg_len` of the
///   batch was proven private, is compared with Linux and ptrace again in
///   `in_guest_trap_sigalrm_interrupts_a_guest_held_pipe_read_as_ptrace_does`,
///   an expectation correction: see there.)
/// - `stdin`: of the container's standard input, which phase 1's earlier
///   rule refuses as stdio that may wait. Under ptrace the guest's standard
///   input is the container's own, empty, so the read returns 0: the
///   ptrace result this row measures, not Linux's with a host pipe. This is
///   not T1.4 coverage: `hermit run` hands the guest no host pipe, and by
///   coord7's ruling in bead dh-ru056 T1.4 rests on the unit-test
///   unmarked-pipe rows.
#[test]
#[ignore = "dh-pdf19s: in-guest-trap sigalrm pipe-read refusal returns EINTR at the alarm instead of EOPNOTSUPP before it; the fix is in flight"]
fn in_guest_trap_refuses_by_name_the_sigalrm_pipe_reads_slice_2_does_not_place() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_pipe_read");
    let refused = concat!(
        "read=-1 errno=95 byte=- window=before_alarm hits_at_return=0\n",
        "child_exit=0\n",
    );
    let eagain = concat!(
        "read=-1 errno=11 byte=- window=before_alarm hits_at_return=0\n",
        "child_exit=0\n",
    );
    let diverged = "a pipe read whose status flags another process may have changed through a \
                    copy of the description that a fork or SCM_RIGHTS made, which this process's \
                    copy does not show";
    // In-guest-trap refuses `mode`'s read at its entry, verified at L2, and
    // names `reason` once on a single run's stderr.
    let refused_by_name_in_guest = |mode: &str, reason: &str| {
        let trap = strict_sigalrm_fixture_run(&guest, "in-guest-trap", Some("1"), "0", mode);
        assert_eq!(
            String::from_utf8_lossy(&trap),
            refused,
            "in-guest-trap/{mode}"
        );
        let (status, stdout, stderr) = single_sigalrm_pipe_read_run(&guest, "in-guest-trap", mode);
        assert_eq!(status.code(), Some(0), "in-guest-trap/{mode}: {stderr}");
        assert_eq!(stdout, refused, "in-guest-trap/{mode}");
        let named = format!(
            "read refused (EOPNOTSUPP) in a process that handles SIGALRM: {reason} (signal phase 1)."
        );
        assert_eq!(
            stderr.matches(&named).count(),
            1,
            "in-guest-trap/{mode}: the one refusal, by name: {stderr}"
        );
    };
    for (mode, under_ptrace, reason) in [
        (
            "restart",
            concat!(
                "read=1 errno=0 byte=x window=at_write hits_at_return=1\n",
                "frame result_eintr=0 ip_after_syscall=0\n",
                "child_exit=0\n",
            ),
            "a pipe read under an SA_RESTART SIGALRM handler: dh-ru056 slice 2 admits only a \
             handler without SA_RESTART",
        ),
        (
            "fifo",
            SIGALRM_PIPE_READ_EINTR,
            "a read or seek of a named FIFO, which a process outside the container may open and fill",
        ),
        ("setfl", eagain, diverged),
        ("fionbio", eagain, diverged),
        // The child that set the status has exited before the read: the
        // status stays the description's while the parent holds it (the
        // ledger keeps it until its last holder goes, and its creator holds
        // it from the `pipe2`).
        ("setfl_exit", eagain, diverged),
        // The child changed the status through a received end, which its
        // Detcore models as a description of its own: the send marked the
        // parent's description untracked.
        ("scmsetfl", eagain, diverged),
        // The read end was named only by the send's attempt after its wait,
        // which marked the parent's description untracked then.
        ("scmswitch", eagain, diverged),
        // Sent once, in the turn: the handler's untracking alone.
        ("scmsetfl_nowait", eagain, diverged),
        ("scmmsetfl_nowait", eagain, diverged),
        // The receiver's own description, untracked at the receipt.
        ("scmrecv", SIGALRM_PIPE_READ_EINTR, diverged),
        ("scmmrecv", SIGALRM_PIPE_READ_EINTR, diverged),
        // The batch's second item read through a second shared mapping of
        // the first entry's msg_len (finding 1 of rev5338-cx's review of
        // 8fec6777): its msg_len's page may be seen elsewhere, so the send
        // marked every pipe the parent holds untracked.
        ("scmalias_shared", eagain, diverged),
        ("scmalias_shared_wait", eagain, diverged),
        (
            "stdin",
            concat!(
                "read=0 errno=0 byte=- window=before_alarm hits_at_return=0\n",
                "child_exit=0\n",
            ),
            "I/O on the container's stdio that may wait",
        ),
    ] {
        let ptrace = strict_sigalrm_fixture_run(&guest, "ptrace", Some("1"), "0", mode);
        assert_eq!(
            String::from_utf8_lossy(&ptrace),
            under_ptrace,
            "ptrace/{mode}"
        );
        refused_by_name_in_guest(mode, reason);
    }
    // rev5338-cx's aliased batches (finding 1 of its review of 858541a9):
    // Linux returns EAGAIN (`eagain`, measured natively with this fixture).
    // The ptrace backend does not yet: the batch's msg_len overlaps its
    // control data, so Detcore gives up following the rights it sent
    // (`lose_peer_lockstep`), the receiver records a description of its
    // own, and the O_NONBLOCK it sets never reaches the sender's model,
    // whose read waits and returns EINTR (bead dh-lxp0wg, a pre-existing
    // ptrace divergence that slice 2 does not touch). So its
    // run is held to L2 repeatability, not compared with Linux.
    for mode in ["scmalias", "scmalias_wait"] {
        strict_sigalrm_fixture_run(&guest, "ptrace", Some("1"), "0", mode);
        refused_by_name_in_guest(mode, diverged);
    }
}

/// dev-hermit dh-ru056 slice 2, review P1-b with museli-lt's added
/// requirement: the child sets O_NONBLOCK on the shared read end while the
/// parent's admitted read waits, and the SIGALRM then falls due. Linux's
/// interrupted wait returns ERESTARTSYS before any O_NONBLOCK test, so under
/// ptrace the read returns EINTR after the handler and a second read EAGAIN
/// at once, verified at L2. In-guest, the reader's copy of the description
/// no longer shows its status, and the read's end stops the run by name,
/// with the policy refusal's status, before the guest sees any result. The
/// stop is a deliberate over-refusal, stricter than Linux, whose EINTR here
/// is the same as the in-guest result would have been (finding 6 of coord7's
/// review of 29b3e6a8): what it rules out is a silent result decided by a
/// stale copy.
#[test]
fn in_guest_trap_stops_by_name_when_a_waiting_pipe_reads_status_changes() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_pipe_read");
    let ptrace = strict_sigalrm_fixture_run(&guest, "ptrace", Some("1"), "0", "setfl_mid");
    assert_eq!(
        String::from_utf8_lossy(&ptrace),
        concat!(
            "read=-1 errno=4 byte=- window=at_alarm hits_at_return=1\n",
            "frame result_eintr=1 ip_after_syscall=1\n",
            "read2=-1 errno=11 byte=- window=at_alarm\n",
            "child_exit=0\n",
        ),
        "ptrace/setfl_mid"
    );
    let (status, stdout, stderr) =
        single_sigalrm_pipe_read_run(&guest, "in-guest-trap", "setfl_mid");
    assert_eq!(
        status.code(),
        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        "the policy refusal's status: {stderr}"
    );
    assert_eq!(stdout, "", "the guest saw no result of the read");
    assert!(
        stderr.contains(
            "hermit refused to continue the run (HERMIT_SIGALRM_PIPE_STATUS_DIVERGED): read in \
             thread 3 was admitted by signal phase 1 on a pipe whose status flags another \
             process may have changed while it waited"
        ),
        "{stderr}"
    );
}

/// dev-hermit dh-ru056 slice 2, review P1-a of 8871d444, finding 4 of
/// coord7's review of 29b3e6a8: while the parent's admitted read waits, the
/// child offers a descriptor over SCM_RIGHTS on an AF_UNIX socket that is not
/// connected. The send fails, but an export counts from the attempt: the
/// scheduler then trusts no guest-held mark, the parent's due SIGALRM finds
/// its read with no deterministic probe, and the turn loop ends the run by
/// name before the next selection (`Scheduler::take_sigalrm_stop`), status
/// 122, before the guest sees any result. Under ptrace nothing is
/// virtualized: the read returns EINTR after the handler, as in `eintr`,
/// verified at L2. The message is the scheduler's, which names the waiting
/// thread; the read's own end would name the call instead
/// (`sigalrm_pipe_authority_revoked_at_end_refusal`).
#[test]
fn in_guest_trap_stops_by_name_when_a_waiting_pipe_reads_authority_is_revoked() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_pipe_read");
    let ptrace = strict_sigalrm_fixture_run(&guest, "ptrace", Some("1"), "0", "revoke");
    assert_eq!(
        String::from_utf8_lossy(&ptrace),
        SIGALRM_PIPE_READ_EINTR,
        "ptrace/revoke"
    );
    let (status, stdout, stderr) = single_sigalrm_pipe_read_run(&guest, "in-guest-trap", "revoke");
    assert_eq!(
        status.code(),
        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        "the policy refusal's status: {stderr}"
    );
    assert_eq!(stdout, "", "the guest saw no result of the read");
    assert!(
        stderr.contains(
            "hermit refused to continue the run (HERMIT_SIGALRM_PIPE_AUTHORITY_REVOKED): thread 3 \
             waits in a pipe read that signal phase 1 admitted because only guests held the pipe"
        ),
        "{stderr}"
    );
    // The scheduler's stop, not the read's end: the end-of-read check names
    // its call instead (`sigalrm_pipe_authority_revoked_at_end_refusal`), and
    // would stop the same run with the same status had the scheduler's stop
    // not been taken (N2 of coord7's review of 4d17d5ab).
    assert!(
        !stderr.contains("was admitted by signal phase 1 because only guests held the pipe, and"),
        "the scheduler stopped the run, not the read's end: {stderr}"
    );
}

/// dev-hermit dh-ru056 slice 2, design D6 (T2.5): record and replay of a
/// SIGALRM-interrupted pipe read does not apply today, by named refusal.
/// `hermit record` refuses both in-guest backends, the only ones that
/// virtualize a guest SIGALRM handler, before any guest runs. Under ptrace,
/// where the kernel delivers the signal and applies its restart table, the
/// slice's restart checkpoint (`Detcore::sigalrm_restart_checkpoint`) never
/// engages: the recorded read finishes with the kernel's `ERESTARTSYS`, which
/// the checkpoint would have turned into `EINTR`, the guest sees Linux's
/// result, and the replay matches the recording.
#[test]
fn sigalrm_pipe_read_record_is_refused_in_guest_and_untouched_under_ptrace() {
    use super::kvm_cancellation::bounded_command_with_timeout;
    use super::kvm_cancellation::bounded_read;

    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_pipe_read");
    // Record mode's contract is a real host clock: it runs without virtual
    // time (`hermit::RECORD_REPLAY_VIRTUALIZES_TIME` is `false`,
    // hermit-cli/src/lib.rs:149), so the guest's `clock_gettime` reads the host
    // clock while its alarm and the child's sleep run on Detcore's timers, and
    // the fixture's `window=` labels measure the host's speed, not the program.
    // Only those labels are left out of the record comparisons, which still
    // require exactly two of them; every other field is the program's and
    // Linux's, and is compared exactly. Run mode, on virtual time, compares
    // the labels too.
    let without_windows = |text: &str| -> String {
        text.split_inclusive('\n')
            .map(|line| {
                let (body, end) = line
                    .strip_suffix('\n')
                    .map_or((line, ""), |body| (body, "\n"));
                let fields = body
                    .split(' ')
                    .filter(|field| !field.starts_with("window="))
                    .collect::<Vec<_>>();
                format!("{}{end}", fields.join(" "))
            })
            .collect()
    };
    let eintr = without_windows(SIGALRM_PIPE_READ_EINTR);
    let run = |name: &str, args: &[&str]| {
        let directory = process_build_root(&format!("sigalrm-pipe-record-{name}"));
        fs::create_dir_all(&directory).expect("SIGALRM record directory");
        let data = directory.join("data");
        let mut command = Command::new(hermit_binary());
        command
            .args(args)
            .arg(format!("--data-dir={}", data.display()))
            .arg("--")
            .arg(&guest)
            .arg("eintr")
            .env_remove("RUST_LOG")
            .env_remove("HERMIT_LOG")
            .env_remove("HERMIT_LOG_FILE")
            .stdin(Stdio::null());
        let status =
            bounded_command_with_timeout(&mut command, &directory, Duration::from_secs(57));
        let stdout = bounded_read(&directory.join("stdout"), 1024 * 1024);
        let stderr = bounded_read(&directory.join("stderr"), 64 * 1024 * 1024);
        (
            status,
            String::from_utf8_lossy(&stdout).into_owned(),
            String::from_utf8_lossy(&stderr).into_owned(),
        )
    };

    for backend in ["in-guest-trap", "liteinst"] {
        let (status, stdout, stderr) = run(
            backend,
            &["--log=error", "--backend", backend, "record", "start"],
        );
        assert_eq!(
            status.code(),
            Some(hermit::HERMIT_INTERNAL_FAILURE_EXIT),
            "{backend}: {stderr}"
        );
        assert!(stdout.is_empty(), "{backend}: no guest ran: {stdout}");
        let refusal = format!(
            "the LiteInst preload backend is available only through `hermit --backend {backend} \
             run`; other subcommands, including `analyze` and `bisect`, do not use the preload \
             runtime"
        );
        assert!(stderr.contains(&refusal), "{backend}: {stderr}");
    }

    let (status, stdout, stderr) = run("ptrace", &["--log=info", "record", "start"]);
    assert_eq!(status.code(), Some(0), "ptrace record: {stderr}");
    assert_eq!(
        stdout.matches(" window=").count(),
        2,
        "ptrace record: {stdout}"
    );
    assert_eq!(without_windows(&stdout), eintr, "ptrace record: {stdout}");
    let interrupted = stderr
        .lines()
        .filter(|line| line.contains("DETLOG") && line.contains(": read(3, "))
        .filter(|line| line.contains(", 1) = Err(Errno("))
        .collect::<Vec<_>>();
    assert_eq!(
        interrupted.len(),
        1,
        "one interrupted read: {interrupted:?}"
    );
    assert!(
        interrupted[0].contains("= Err(Errno(ERESTARTSYS))"),
        "the kernel's restart code, not the checkpoint's EINTR: {}",
        interrupted[0]
    );

    // Replay returns the clock values the recording observed (record mode's
    // real host clock, hermit-cli/src/lib.rs:149), so it must reproduce THIS
    // recording's `window=` labels exactly: the recording, not the fixture
    // constant, is the reference, and `without_windows` does not apply here.
    let windows = |text: &str| -> Vec<String> {
        text.split_whitespace()
            .filter(|field| field.starts_with("window="))
            .map(str::to_owned)
            .collect()
    };
    let recorded = stdout;
    let recording = process_build_root("sigalrm-pipe-record-ptrace").join("data");
    for attempt in 1..=2 {
        let directory = process_build_root(&format!("sigalrm-pipe-replay-{attempt}"));
        fs::create_dir_all(&directory).expect("SIGALRM replay directory");
        let mut command = Command::new(hermit_binary());
        command
            .args(["--log=info", "replay", "--autopilot"])
            .arg(format!("--data-dir={}", recording.display()))
            .env_remove("RUST_LOG")
            .env_remove("HERMIT_LOG")
            .env_remove("HERMIT_LOG_FILE")
            .stdin(Stdio::null());
        let status =
            bounded_command_with_timeout(&mut command, &directory, Duration::from_secs(57));
        let replayed = bounded_read(&directory.join("stdout"), 1024 * 1024);
        let replayed = String::from_utf8_lossy(&replayed).into_owned();
        let stderr = bounded_read(&directory.join("stderr"), 64 * 1024 * 1024);
        let stderr = String::from_utf8_lossy(&stderr);
        assert_eq!(status.code(), Some(0), "replay {attempt}: {stderr}");
        assert_eq!(
            windows(&replayed),
            windows(&recorded),
            "replay {attempt} reproduces the recording's labels: {replayed}"
        );
        assert_eq!(replayed, recorded, "replay {attempt}");
    }

    let (status, stdout, stderr) = run("ptrace-verify", &["record", "--verify"]);
    assert_eq!(status.code(), Some(0), "ptrace record --verify: {stderr}");
    assert_eq!(
        stdout.matches(" window=").count(),
        2,
        "ptrace record --verify: {stdout}"
    );
    assert_eq!(
        without_windows(&stdout),
        eintr,
        "ptrace record --verify: {stdout}"
    );
    assert!(
        stderr.contains("Success: replay matched recording."),
        "ptrace record --verify: {stderr}"
    );
}

/// This bridge covers emulated sleeps, not a running process's alarm. The
/// existing missing-exit check must still refuse an alarm outside the bridge.
#[test]
fn liteinst_in_guest_alarm_outside_emulated_sleep_keeps_its_loss() {
    use super::kvm_cancellation::bounded_command_with_timeout;
    use super::kvm_cancellation::bounded_read;

    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_sleep");
    for backend in ["in-guest-trap", "liteinst"] {
        let directory = process_build_root(&format!("alarm-outside-sleep-{backend}"));
        fs::create_dir_all(&directory).expect("excluded alarm directory");
        let mut command = Command::new(hermit_binary());
        command
            .args(["--log=info", "--backend", backend, "run"])
            .arg(format!("--epoch={VIRTUAL_TIME_EPOCH}"))
            .args([
                "--strict",
                "--max-timeslice=disabled",
                "--base-env=minimal",
                "--verify",
                "--verify-strict",
                "--",
            ])
            .arg(&guest)
            .arg("running-alarm")
            .env_remove("REVERIE_LITEINST_SIGALRM_HANDLERS")
            .env_remove("REVERIE_LITEINST_SITE_PATCHING")
            .stdin(Stdio::null());
        let status =
            bounded_command_with_timeout(&mut command, &directory, Duration::from_secs(57));
        let stderr = bounded_read(&directory.join("stderr"), 16 * 1024 * 1024);
        let stderr = String::from_utf8_lossy(&stderr);
        assert!(!status.success(), "{backend}: {stderr}");
        assert!(
            stderr.contains("exited without deregistering; its exit was not scheduled"),
            "{backend}: {status:?}: {stderr}",
        );
        assert!(
            !stderr.contains("Determinism verified"),
            "{backend}: {stderr}"
        );
    }
}

/// Runs a SIGALRM guest whose handler is delivered before a syscall that has
/// not run (the I4 addendum's point c), once without --verify, where its
/// output must be `expected` (the program's output on native Linux), then
/// with --verify, which must refuse the run: each such delivery records a
/// determinism loss, since the handler cannot see the interrupted rcx and r11
/// Linux would show it.
fn assert_entry_delivery_runs_and_refuses_verification(
    guest: &Path,
    extra_args: &[&str],
    expected: &str,
) {
    let output = super::hermit_test::hermit_output(
        "hermit run",
        liteinst_command("info")
            .args(extra_args)
            .arg("--env=REVERIE_LITEINST_SITE_PATCHING=0")
            .arg("--env=REVERIE_LITEINST_SIGALRM_HANDLERS=1")
            .arg("--")
            .arg(guest)
            .stdin(Stdio::null()),
    );
    let output = assert_liteinst_in_guest_loss_refusal(
        output,
        IN_GUEST_SELECTED,
        "before a syscall that has not run",
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    let output = super::hermit_test::hermit_output(
        "hermit run",
        liteinst_command("info")
            .arg("--verify")
            .args(extra_args)
            .arg("--env=REVERIE_LITEINST_SITE_PATCHING=0")
            .arg("--env=REVERIE_LITEINST_SIGALRM_HANDLERS=1")
            .arg("--")
            .arg(guest)
            .stdin(Stdio::null()),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "verification matched: {stderr}");
    assert!(
        stderr.contains("run 1: determinism loss recorded: ")
            && stderr.contains("before a syscall that has not run"),
        "{stderr}"
    );
    assert!(!stderr.contains("Determinism verified"), "{stderr}");
    assert_eq!(
        output.status.code(),
        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        "{stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line == super::DETERMINISM_LOSS_REFUSAL_LINE),
        "{stderr}"
    );
}

/// Signal phase 1, the I4 addendum: a SIGALRM that becomes pending while a
/// handler blocks it runs as soon as that handler returns, before the guest's
/// next syscall (a write, or exit_group), as Linux delivers it at the
/// handler's rt_sigreturn; never nested inside the handler. A handler that
/// adds SIGALRM to its saved mask returns with it blocked, and the next runs
/// when sigprocmask unblocks it (an ordinary completion delivery). The
/// handlers query their mask, and the guest's alarm and pause after them still
/// work. The output is the program's output on native Linux; --verify refuses
/// the run (see `assert_entry_delivery_runs_and_refuses_verification`).
#[test]
fn liteinst_in_guest_sigalrm_pending_at_handler_return_runs_before_the_next_syscall() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_entry_delivery");
    assert_entry_delivery_runs_and_refuses_verification(
        &guest,
        &[],
        "handler 1 start\nhandler 1 end\nhandler 2 blocked=1\nafter pause\n\
         handler 3 start\nhandler 3 end\nblocked after return\nhandler 4 blocked=1\n\
         after unblock\nhandler 5 start\nhandler 5 end\nhandler 6 blocked=1\n",
    );
}

/// Signal phase 1: a SIGALRM that expires while the guest runs only trapped
/// CPUID instructions. With a logical target timeslice the scheduler yields
/// at those traps and the alarm commits there; its handler runs before the
/// guest's next syscall (exit_group), as on Linux, where it runs during the
/// loop. The output matches native; --verify refuses the run (see
/// `assert_entry_delivery_runs_and_refuses_verification`).
#[test]
fn liteinst_in_guest_sigalrm_committed_at_an_instruction_trap_runs_before_exit() {
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_cpuid_loop_then_exit");
    assert_entry_delivery_runs_and_refuses_verification(
        &guest,
        &["--target-timeslice=100000"],
        "handler ran\n",
    );
}

/// Signal phase 1: a SIGALRM Detcore took that the runtime cannot deliver as
/// prepared. With Hermit started at RLIMIT_SIGPENDING 0 the kernel sends the
/// runtime's instance without its siginfo (a signal below SIGRTMIN is sent
/// even when its siginfo cannot be queued), so the trampoline refuses it and
/// the process ends before the guest resumes: it never prints "resumed". The
/// run records a determinism loss, which verification reports.
#[test]
fn liteinst_in_guest_an_undeliverable_sigalrm_is_a_loss_and_stops_the_guest() {
    use std::os::unix::process::CommandExt;
    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_delivery_lost");
    let mut command = liteinst_command("info");
    command
        .arg("--verify")
        .arg("--env=REVERIE_LITEINST_SITE_PATCHING=0")
        .arg("--env=REVERIE_LITEINST_SIGALRM_HANDLERS=1")
        .arg("--")
        .arg(&guest)
        .stdin(Stdio::null());
    // SAFETY: setrlimit is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            let mut limit: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_SIGPENDING, &mut limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            limit.rlim_cur = 0;
            if libc::setrlimit(libc::RLIMIT_SIGPENDING, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    };
    let output = super::hermit_test::hermit_output(&format!("{command:?}"), &mut command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stdout} {stderr}");
    assert!(!stdout.contains("resumed"), "{stdout} {stderr}");
    assert!(
        stderr.contains("run 1: determinism loss recorded: process "),
        "{stderr}"
    );
    assert!(!stderr.contains("Determinism verified"), "{stderr}");
}

/// Characterizes syscall-completion delivery and real SA_SIGINFO return masks
/// against native Linux on LiteInst fallback, ptrace, and in-guest-trap. Each
/// backend must pass strict typed verification with preemption disabled. The
/// return modes distinguish the saved mask, sa_mask activation, an optional
/// uc_sigmask edit, and the mask observed after returning through the restorer.
#[test]
fn liteinst_in_guest_sigalrm_handler_runs_at_syscall_completion() {
    use detcore::Digest;
    use hermit::canonical_verdict::VerificationReport;

    use super::kvm_cancellation::bounded_command_with_timeout;
    use super::kvm_cancellation::bounded_read;

    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("liteinst_sigalrm_delivery");
    let completion = b"install=0 errno=0\n\
         pause=-1 errno=4 runs=1 signal=14 code=128 blocked_inside=1 blocked_after=0\n\
         unblock: before=0 after=1 blocked_after=0\n";
    let unchanged = b"install=0 errno=0 before_alrm=0 before_usr1=0\n\
         pause=-1 errno=4 runs=1 signal=14 code=128\n\
         saved_alrm=0 saved_usr1=0 active_alrm=1 active_usr1=1\n\
         return_alrm=0 return_usr1=0\n\
         after_alrm=0 after_usr1=0\n";
    let edited = b"install=0 errno=0 before_alrm=0 before_usr1=0\n\
         pause=-1 errno=4 runs=1 signal=14 code=128\n\
         saved_alrm=0 saved_usr1=0 active_alrm=1 active_usr1=1\n\
         return_alrm=0 return_usr1=1\n\
         after_alrm=0 after_usr1=1\n";
    let mut failures = Vec::new();
    for (mode, expected) in [
        ("completion", completion.as_slice()),
        ("return-unchanged", unchanged.as_slice()),
        ("return-edit-usr1", edited.as_slice()),
    ] {
        let directory = process_build_root(&format!("sigalrm-native-{mode}"));
        let mut native = Command::new(&guest);
        native.arg(mode).stdin(Stdio::null());
        let status = bounded_command_with_timeout(&mut native, &directory, Duration::from_secs(57));
        let stdout = bounded_read(&directory.join("stdout"), 1024 * 1024);
        let stderr = bounded_read(&directory.join("stderr"), 16 * 1024 * 1024);
        assert_eq!(status.code(), Some(0), "native/{mode}: {stderr:?}");
        assert_eq!(stdout, expected, "native/{mode}");
        let expected_stderr = if mode == "completion" {
            vec![b'.'; 200]
        } else {
            Vec::new()
        };
        assert_eq!(stderr, expected_stderr, "native/{mode}");
        for backend in ["liteinst", "ptrace", "in-guest-trap"] {
            let result = std::panic::catch_unwind(|| {
                let verified = strict_sigalrm_fixture_run(&guest, backend, Some("1"), "0", mode);
                let retained = process_build_root(&format!("sigalrm-fixture-{backend}-{mode}"));
                if backend == "liteinst" {
                    let stderr = bounded_read(&retained.join("stderr"), 16 * 1024 * 1024);
                    assert_in_guest_selected(&String::from_utf8_lossy(&stderr));
                }
                let report = VerificationReport::from_current_json_slice(&bounded_read(
                    &retained.join("verify.json"),
                    16 * 1024 * 1024,
                ))
                .expect("complete current SIGALRM verification report");
                let outputs = report.compared_outputs.expect("compared guest outputs");
                for operand in [&outputs.left, &outputs.right] {
                    assert_eq!(operand.exit_code, status.code(), "{backend}/{mode}");
                    assert!(operand.signal.is_none(), "{backend}/{mode}");
                    assert_eq!(
                        operand.stdout_bytes,
                        stdout.len() as u64,
                        "{backend}/{mode}"
                    );
                    assert_eq!(
                        operand.stdout_sha256,
                        Digest::new(&stdout).to_string(),
                        "{backend}/{mode}"
                    );
                    assert_eq!(
                        operand.stderr_bytes,
                        stderr.len() as u64,
                        "{backend}/{mode}"
                    );
                    assert_eq!(
                        operand.stderr_sha256,
                        Digest::new(&stderr).to_string(),
                        "{backend}/{mode}"
                    );
                }
                assert_eq!(verified, expected, "{backend}/{mode}");
                assert_eq!(verified, stdout, "{backend}/{mode} versus native");
            });
            if result.is_err() {
                failures.push(format!("{backend}/{mode}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "signal characterization failed: {failures:?}"
    );
}

/// In-guest LiteInst runs the Detcore Tool inside the guest, so the Tool must
/// keep out of the guest's C library heap. Installing a SIGALRM handler makes
/// Detcore list the kernel's descriptor table; listed with glibc's opendir,
/// the freed buffer kept raw /proc inode numbers that the guest's next
/// opendir got back, so the padding of its getdents64 records (which Linux
/// never writes) differed between runs (how `iostat` failed --verify). The
/// fixture prints that padding; the run must verify and match native Linux.
#[test]
fn liteinst_in_guest_tool_directory_reads_stay_out_of_the_guest_heap() {
    let _guard = hermit_run_guard();
    let build_root = process_build_root("liteinst-guest-heap");
    fs::create_dir_all(&build_root).expect("failed to create the guest directory");
    let guest = build_root.join("tool_keeps_out_of_guest_heap");
    let compiled = Command::new("cc")
        .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/liteinst_tool_keeps_out_of_guest_heap.c"),
        )
        .arg("-o")
        .arg(&guest)
        .output()
        .expect("failed to compile the guest");
    assert!(compiled.status.success(), "{compiled:?}");
    let output = super::hermit_test::hermit_output(
        "hermit run",
        liteinst_command("info")
            .arg("--verify")
            .arg("--env=REVERIE_LITEINST_SITE_PATCHING=0")
            .arg("--env=REVERIE_LITEINST_SIGALRM_HANDLERS=1")
            .arg("--")
            .arg(&guest)
            .stdin(Stdio::null()),
    );
    let output = assert_liteinst_in_guest_output(output);
    let mut expected = String::from("install=0\nrecord 0 pad: 00 00 00\nrecord 1 pad: 00 00\n");
    for record in 2..10 {
        expected.push_str(&format!("record {record} pad: 00 00 00 00 00 00\n"));
    }
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
}

/// The in-guest runtime installs the Detcore Tool from a constructor that
/// runs before the program's `main`, inside the guest. Everything that
/// installation allocates (the coordinator's configuration, the Tool, the
/// runtime's tables) must stay out of the guest's C library heap: its sizes
/// follow host state, so the guest's heap layout, and every heap address its
/// syscalls pass, followed host state too. The configuration lists every mount
/// of the guest's mount namespace, which starts as a copy of the caller's.
/// Extra mounts, forced here with `--mount` (each adds one entry), move the
/// guest's heap. A host mount appearing or disappearing between the two runs
/// of `--verify` would move it the same way; that this is what made
/// compat/python3 under in-guest-trap fail 1 of 10 at its first syscall
/// (`readlink`, whose path buffer is on the heap) is inferred, not
/// observed: the failing run recorded no mount counts. The fixture
/// prints the heap at `main`'s entry and where its first allocation lands:
/// under both in-guest backends and with zero to three extra mounts, the heap
/// must hold exactly what it holds natively and the first allocation must
/// land at the same address every time.
#[test]
fn liteinst_in_guest_runtime_leaves_the_guest_heap_as_the_program_made_it() {
    let _guard = hermit_run_guard();
    let build_root = process_build_root("liteinst-guest-heap");
    fs::create_dir_all(&build_root).expect("failed to create the guest directory");
    let guest = build_root.join("runtime_leaves_guest_heap_empty");
    let compiled = Command::new("cc")
        .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/liteinst_runtime_leaves_guest_heap_empty.c"),
        )
        .arg("-o")
        .arg(&guest)
        .output()
        .expect("failed to compile the guest");
    assert!(compiled.status.success(), "{compiled:?}");

    let native = Command::new(&guest)
        .output()
        .expect("failed to run the guest natively");
    assert!(native.status.success(), "{native:?}");
    let native_stdout = String::from_utf8_lossy(&native.stdout).into_owned();
    let native_heap = native_stdout
        .lines()
        .next()
        .expect("the guest prints its heap at main")
        .to_owned();
    assert!(native_heap.starts_with("heap at main: "), "{native_stdout}");

    let mut first_run: Option<(String, String)> = None;
    for (backend, selected) in [
        ("liteinst", IN_GUEST_SELECTED),
        ("in-guest-trap", IN_GUEST_TRAP_SELECTED),
    ] {
        for extra_mounts in 0..=3 {
            let label = format!("--backend={backend} with {extra_mounts} extra mounts");
            let output = super::hermit_test::hermit_output(
                "hermit run",
                Command::new(hermit_binary())
                    .args(["--log=error", "--backend", backend, "run"])
                    .args([
                        "--max-timeslice=disabled",
                        "--strict",
                        "--base-env=minimal",
                        "--mount=type=tmpfs,target=/test",
                        "--workdir=/test",
                    ])
                    .args((0..extra_mounts).map(|_| "--mount=type=tmpfs,target=/test"))
                    .arg("--")
                    .arg(&guest)
                    .stdin(Stdio::null()),
            );
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "{label}: status={:?}\nstdout={stdout}\nstderr={stderr}",
                output.status,
            );
            assert!(
                stderr.lines().any(|line| line == selected),
                "{label}: {stderr}"
            );
            let mut lines = stdout.lines();
            let heap = lines.next().unwrap_or_default();
            assert_eq!(
                heap, native_heap,
                "{label}: the in-guest runtime left allocations in the guest's heap \
                 (native: {native_heap})\n{stdout}"
            );
            let first_allocation = lines.next().unwrap_or_default().to_owned();
            assert!(
                first_allocation.starts_with("first allocation: 0x"),
                "{label}: {stdout}"
            );
            match &first_run {
                None => first_run = Some((label, first_allocation)),
                Some((first_label, expected)) => assert_eq!(
                    &first_allocation, expected,
                    "{label} placed the guest's first allocation elsewhere than {first_label}"
                ),
            }
        }
    }
}

/// libc wrappers the in-guest runtime and Detcore once called while installing,
/// each replaced by a raw syscall: a preloaded definition of any of them would
/// run inside the guest before `main`, and this one allocates 4 KiB through
/// the guest's malloc and counts the call before delegating. (Wrappers that the
/// pinned LiteInst2 still calls while allocating its trampoline arenas, such as
/// `mmap`, `fcntl` and `syscall`, are a disclosed residual of that dependency
/// and are left out.)
const ALLOCATING_LIBC_WRAPPERS: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>
void *reverie_test_kept[64];
unsigned reverie_test_interposer_calls;
static void *note(const char *name) {
    reverie_test_kept[reverie_test_interposer_calls++ % 64] = malloc(4096);
    return dlsym(RTLD_NEXT, name);
}
pid_t getpid(void) { return ((pid_t (*)(void))note("getpid"))(); }
int prctl(int option, ...) {
    va_list arguments;
    va_start(arguments, option);
    unsigned long a = va_arg(arguments, unsigned long), b = va_arg(arguments, unsigned long),
                  c = va_arg(arguments, unsigned long), d = va_arg(arguments, unsigned long);
    va_end(arguments);
    return ((int (*)(int, unsigned long, unsigned long, unsigned long, unsigned long))note(
        "prctl"))(option, a, b, c, d);
}
int sigaltstack(const stack_t *stack, stack_t *old) {
    return ((int (*)(const stack_t *, stack_t *))note("sigaltstack"))(stack, old);
}
int mprotect(void *address, size_t length, int protection) {
    return ((int (*)(void *, size_t, int))note("mprotect"))(address, length, protection);
}
int pthread_sigmask(int how, const sigset_t *set, sigset_t *old) {
    return ((int (*)(int, const sigset_t *, sigset_t *))note("pthread_sigmask"))(how, set, old);
}
int fstat(int fd, struct stat *metadata) {
    return ((int (*)(int, struct stat *))note("fstat"))(fd, metadata);
}
int open(const char *path, int flags, ...) {
    /* The mode argument exists only with O_CREAT or O_TMPFILE, whose value
     * includes O_DIRECTORY, so all of its bits must be set. */
    unsigned mode = 0;
    if ((flags & O_CREAT) != 0 || (flags & O_TMPFILE) == O_TMPFILE) {
        va_list arguments;
        va_start(arguments, flags);
        mode = va_arg(arguments, unsigned);
        va_end(arguments);
    }
    return ((int (*)(const char *, int, unsigned))note("open"))(path, flags, mode);
}
int pipe2(int fds[2], int flags) { return ((int (*)(int *, int))note("pipe2"))(fds, flags); }
int socketpair(int domain, int type, int protocol, int fds[2]) {
    return ((int (*)(int, int, int, int *))note("socketpair"))(domain, type, protocol, fds);
}
ssize_t readlink(const char *path, char *buffer, size_t size) {
    return ((ssize_t (*)(const char *, char *, size_t))note("readlink"))(path, buffer, size);
}
"#;

/// With [`ALLOCATING_LIBC_WRAPPERS`] preloaded after the runtime, the heap
/// fixture must report what it reports natively with the same preload: an
/// untouched heap, no wrapper called before `main`, and the same first
/// allocation as without the preload, under both in-guest backends.
#[test]
fn liteinst_in_guest_runtime_calls_none_of_the_converted_libc_wrappers() {
    let _guard = hermit_run_guard();
    let build_root = process_build_root("liteinst-guest-heap");
    fs::create_dir_all(&build_root).expect("failed to create the guest directory");
    let guest = build_root.join("runtime_leaves_guest_heap_empty_wrapped");
    let compiled = Command::new("cc")
        .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/liteinst_runtime_leaves_guest_heap_empty.c"),
        )
        .arg("-o")
        .arg(&guest)
        .output()
        .expect("failed to compile the guest");
    assert!(compiled.status.success(), "{compiled:?}");
    let source = build_root.join("allocating_libc_wrappers.c");
    fs::write(&source, ALLOCATING_LIBC_WRAPPERS).expect("failed to write the wrappers");
    let wrappers = build_root.join("liballocating_libc_wrappers.so");
    let compiled = Command::new("cc")
        // No _FORTIFY_SOURCE: its inline open would clash with the wrapper's.
        .args([
            "-O2",
            "-U_FORTIFY_SOURCE",
            "-Wall",
            "-Werror",
            "-shared",
            "-fPIC",
            "-o",
        ])
        .arg(&wrappers)
        .arg(&source)
        .arg("-ldl")
        .output()
        .expect("failed to compile the wrappers");
    assert!(compiled.status.success(), "{compiled:?}");
    let wrappers = wrappers.to_str().expect("a UTF-8 path").to_owned();
    assert!(
        !wrappers.contains([' ', ':']),
        "LD_PRELOAD cannot name {wrappers}"
    );

    let native = Command::new(&guest)
        .env("LD_PRELOAD", &wrappers)
        .output()
        .expect("failed to run the guest natively");
    assert!(native.status.success(), "{native:?}");
    let native_stdout = String::from_utf8_lossy(&native.stdout).into_owned();
    let native_lines: Vec<&str> = native_stdout.lines().collect();
    assert_eq!(native_lines.len(), 3, "{native_stdout}");
    assert_eq!(native_lines[2], "interposed calls before main: 0");

    for (backend, selected) in [
        ("liteinst", IN_GUEST_SELECTED),
        ("in-guest-trap", IN_GUEST_TRAP_SELECTED),
    ] {
        let run = |preload: Option<&str>| {
            let mut command = Command::new(hermit_binary());
            command
                .args(["--log=error", "--backend", backend, "run"])
                .args([
                    "--max-timeslice=disabled",
                    "--strict",
                    "--base-env=minimal",
                    "--mount=type=tmpfs,target=/test",
                    "--workdir=/test",
                ]);
            if let Some(preload) = preload {
                command.arg(format!("--env=LD_PRELOAD={preload}"));
            }
            let output = super::hermit_test::hermit_output(
                "hermit run",
                command.arg("--").arg(&guest).stdin(Stdio::null()),
            );
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(
                output.status.success(),
                "{backend}: status={:?}\nstdout={stdout}\nstderr={stderr}",
                output.status,
            );
            assert!(
                stderr.lines().any(|line| line == selected),
                "{backend}: {stderr}"
            );
            stdout
        };
        let wrapped = run(Some(&wrappers));
        let plain = run(None);
        let wrapped_lines: Vec<&str> = wrapped.lines().collect();
        let plain_lines: Vec<&str> = plain.lines().collect();
        assert_eq!(
            (wrapped_lines.first(), wrapped_lines.get(2)),
            (native_lines.first(), native_lines.get(2)),
            "{backend}: a preloaded libc wrapper ran inside the guest before main\n{wrapped}"
        );
        assert_eq!(
            wrapped_lines.get(1),
            plain_lines.get(1),
            "{backend}: the preload moved the guest's first allocation\n{wrapped}"
        );
    }
}

/// A fork child's runtime state is rebuilt from the fork's return path inside
/// the child, outside any Tool callback, and binding the child's branch
/// counter there allocated its box through the child's malloc whenever the
/// host's PMU let it bind (and not when it could not): the child's heap then
/// held one more chunk than the parent's, and the child's first allocation
/// landed after it. The fixture prints the child's heap after one syscall and
/// its first allocation, and the parent's after the child exits. Under both
/// in-guest backends every line must match the native run once the addresses
/// are set aside, and the child's first allocation must land where the
/// parent's does.
///
/// This host's counter binds, so this covers the successful binding; Hermit
/// gives the guest no way to make it fail (the guest's own seccomp filters are
/// refused). Reverie's `clock_allocations` test covers binding that fails, by
/// denying perf_event_open to one thread.
#[test]
fn liteinst_in_guest_fork_child_heap_is_the_parents() {
    let _guard = hermit_run_guard();
    let build_root = process_build_root("liteinst-guest-heap");
    fs::create_dir_all(&build_root).expect("failed to create the guest directory");
    let guest = build_root.join("fork_child_heap");
    let compiled = Command::new("cc")
        .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/liteinst_fork_child_heap.c"),
        )
        .arg("-o")
        .arg(&guest)
        .output()
        .expect("failed to compile the guest");
    assert!(compiled.status.success(), "{compiled:?}");
    // Each line without its address, and the addresses of the child's and the
    // parent's first allocations.
    fn split(stdout: &str) -> (Vec<String>, Option<String>, Option<String>) {
        let mut lines = Vec::new();
        let (mut child, mut parent) = (None, None);
        for line in stdout.lines() {
            let (text, first) = match line.split_once(" first=") {
                Some((text, first)) => (text, Some(first.to_owned())),
                None => (line, None),
            };
            if text.starts_with("child:") {
                child = first;
            } else if text.starts_with("parent after wait:") {
                parent = first;
            }
            lines.push(text.to_owned());
        }
        (lines, child, parent)
    }

    let native = Command::new(&guest)
        .output()
        .expect("failed to run the guest natively");
    assert!(native.status.success(), "{native:?}");
    let native_stdout = String::from_utf8_lossy(&native.stdout).into_owned();
    let (native_lines, native_child, native_parent) = split(&native_stdout);
    assert_eq!(native_lines.len(), 4, "{native_stdout}");
    assert_eq!(native_child, native_parent, "{native_stdout}");

    for (backend, selected) in [
        ("liteinst", IN_GUEST_SELECTED),
        ("in-guest-trap", IN_GUEST_TRAP_SELECTED),
    ] {
        let output = super::hermit_test::hermit_output(
            "hermit run",
            Command::new(hermit_binary())
                .args(["--log=error", "--backend", backend, "run"])
                .args([
                    "--max-timeslice=disabled",
                    "--strict",
                    "--base-env=minimal",
                    "--mount=type=tmpfs,target=/test",
                    "--workdir=/test",
                    "--",
                ])
                .arg(&guest)
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{backend}: status={:?}\nstdout={stdout}\nstderr={stderr}",
            output.status,
        );
        assert!(
            stderr.lines().any(|line| line == selected),
            "{backend}: {stderr}"
        );
        let (lines, child, parent) = split(&stdout);
        assert_eq!(
            lines, native_lines,
            "{backend}: the in-guest runtime left allocations in a heap \
             (native:\n{native_stdout})\n{stdout}"
        );
        assert!(child.is_some(), "{backend}: {stdout}");
        assert_eq!(
            child, parent,
            "{backend}: the child's first allocation landed elsewhere than the parent's\n{stdout}"
        );
    }
}

/// With guest SIGALRM handlers admitted (REVERIE_LITEINST_SIGALRM_HANDLERS=1
/// with site patching off), installation also records which file is the C
/// library. It found it with `dlopen(RTLD_NOLOAD)`, which allocates through
/// the C library's malloc on the library's first direct open, so a chunk
/// stayed in the guest's heap before `main` (704 bytes in use instead of
/// none). The fixture allocates nothing itself; it reports the heap at
/// `main`'s entry, installs a SIGALRM handler, takes one SIGALRM and reports
/// the heap again. Under `--backend=in-guest-trap` and under
/// `--backend=liteinst` with site patching off, the handler must be admitted
/// and every line must match the native run.
#[test]
fn liteinst_in_guest_admitted_sigalrm_leaves_the_guest_heap_as_the_program_made_it() {
    let _guard = hermit_run_guard();
    let build_root = process_build_root("liteinst-guest-heap");
    fs::create_dir_all(&build_root).expect("failed to create the guest directory");
    let guest = build_root.join("sigalrm_heap");
    let compiled = Command::new("cc")
        .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/liteinst_sigalrm_heap.c"))
        .arg("-o")
        .arg(&guest)
        .output()
        .expect("failed to compile the guest");
    assert!(compiled.status.success(), "{compiled:?}");
    let native = Command::new(&guest)
        .output()
        .expect("failed to run the guest natively");
    assert!(native.status.success(), "{native:?}");
    let native_stdout = String::from_utf8_lossy(&native.stdout).into_owned();
    assert!(
        native_stdout
            .lines()
            .any(|line| line == "install=0 errno=0 runs=1"),
        "{native_stdout}"
    );

    for (backend, selected, site_patching) in [
        ("in-guest-trap", IN_GUEST_TRAP_SELECTED, None),
        (
            "liteinst",
            IN_GUEST_SELECTED,
            Some("--env=REVERIE_LITEINST_SITE_PATCHING=0"),
        ),
    ] {
        let output = super::hermit_test::hermit_output(
            "hermit run",
            Command::new(hermit_binary())
                .args(["--log=error", "--backend", backend, "run"])
                .args([
                    "--max-timeslice=disabled",
                    "--strict",
                    "--base-env=minimal",
                    "--mount=type=tmpfs,target=/test",
                    "--workdir=/test",
                    "--env=REVERIE_LITEINST_SIGALRM_HANDLERS=1",
                ])
                .args(site_patching)
                .arg("--")
                .arg(&guest)
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{backend}: status={:?}\nstdout={stdout}\nstderr={stderr}",
            output.status,
        );
        assert!(
            stderr.lines().any(|line| line == selected),
            "{backend}: {stderr}"
        );
        assert_eq!(
            stdout, native_stdout,
            "{backend}: the admitted in-guest runtime left allocations in the guest's heap"
        );
    }
}

#[test]
fn liteinst_in_guest_detcore_micro_suite() {
    let _guard = hermit_run_guard();
    assert_liteinst_in_guest(Path::new("/bin/true"), &[], b"");
    assert_liteinst_in_guest(Path::new("/bin/echo"), &["hello"], b"hello\n");

    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let readme = repository.join("README.md");
    let expected = fs::read(&readme).expect("read README fixture");
    assert_liteinst_in_guest(
        Path::new("/bin/cat"),
        &[readme.to_str().unwrap()],
        &expected,
    );
}

#[test]
fn liteinst_in_guest_identity_utilities() {
    let _guard = hermit_run_guard();
    assert_liteinst_in_guest(Path::new("/usr/bin/uname"), &["-s"], b"Linux\n");
    assert_liteinst_in_guest(Path::new("/usr/bin/id"), &["-u"], b"0\n");
    assert_liteinst_in_guest(Path::new("/usr/bin/whoami"), &[], b"root\n");
}

#[test]
fn liteinst_in_guest_virtual_identity_and_time() {
    let _guard = hermit_run_guard();
    assert_liteinst_virtual_time_is_continuous();
    assert_liteinst_in_guest(
        Path::new("/usr/bin/hostname"),
        &[],
        b"hermetic-container.local\n",
    );
    let group_file = fs::read_to_string("/etc/group").expect("failed to read host group database");
    let root_group = group_name_by_gid(&group_file, "0").expect("GID 0 should have a name");
    let overflow_group = group_name_by_gid(&group_file, "65534").unwrap_or("nobody");
    // Detcore reports both primary GIDs as zero. Container::map_root maps the
    // caller's effective GID to zero; other inherited supplementary groups
    // appear as the overflow GID. A group-file entry does not add membership.
    // The groups utility prints each distinct GID only once.
    let effective_gid = nix::unistd::getegid();
    let has_overflow_group = nix::unistd::getgroups()
        .expect("failed to read caller supplementary groups")
        .iter()
        .any(|gid| *gid != effective_gid);
    let expected_groups = if has_overflow_group {
        format!("{root_group} {overflow_group}\n")
    } else {
        format!("{root_group}\n")
    };
    assert_liteinst_in_guest(
        Path::new("/usr/bin/groups"),
        &[],
        expected_groups.as_bytes(),
    );
}

#[test]
fn liteinst_in_guest_file_and_text_utilities() {
    let _guard = hermit_run_guard();
    let fixture = compatibility_fixture();
    let fixture = fixture.to_str().expect("fixture path should be UTF-8");

    assert_liteinst_in_guest(
        Path::new("/usr/bin/printf"),
        &["liteinst-printf-ok\n"],
        b"liteinst-printf-ok\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/grep"),
        &["^liteinst", fixture],
        COMPAT_FIXTURE_CONTENT,
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/head"),
        &["-n", "1", fixture],
        COMPAT_FIXTURE_CONTENT,
    );

    let expected_wc = format!("{} {fixture}\n", COMPAT_FIXTURE_CONTENT.len());
    assert_liteinst_in_guest(
        Path::new("/usr/bin/wc"),
        &["-c", fixture],
        expected_wc.as_bytes(),
    );
    let expected_sha256 = format!("{COMPAT_FIXTURE_SHA256}  {fixture}\n");
    assert_liteinst_in_guest(
        Path::new("/usr/bin/sha256sum"),
        &[fixture],
        expected_sha256.as_bytes(),
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/stat"),
        &["-c", "%s", fixture],
        format!("{}\n", COMPAT_FIXTURE_CONTENT.len()).as_bytes(),
    );
}

#[test]
fn liteinst_in_guest_semantic_text_utilities() {
    let _guard = hermit_run_guard();
    let fixture = semantic_fixture();
    let fixture = fixture.to_str().expect("fixture path should be UTF-8");

    assert_liteinst_in_guest(
        Path::new("/usr/bin/tail"),
        &["-n", "2", fixture],
        b"alpha:1\nbeta:2\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/uniq"),
        &[fixture],
        b"gamma:3\nalpha:1\nbeta:2\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/cut"),
        &["-d", ":", "-f", "1", fixture],
        b"gamma\nalpha\nalpha\nbeta\n",
    );
    assert_liteinst_in_guest(Path::new("/usr/bin/diff"), &[fixture, fixture], b"");
    assert_liteinst_in_guest(
        Path::new("/usr/bin/sed"),
        &["-n", "2,3p", fixture],
        b"alpha:1\nalpha:1\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/sort"),
        &[fixture],
        b"alpha:1\nalpha:1\nbeta:2\ngamma:3\n",
    );
}

#[test]
fn liteinst_in_guest_semantic_file_and_sqlite_utilities() {
    let _guard = hermit_run_guard();
    let fixture = semantic_fixture();
    let fixture = fixture.to_str().expect("fixture path should be UTF-8");

    assert_liteinst_in_guest(
        Path::new("/usr/bin/find"),
        &[fixture, "-maxdepth", "0", "-type", "f", "-print"],
        format!("{fixture}\n").as_bytes(),
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/md5sum"),
        &[fixture],
        format!("{SEMANTIC_FIXTURE_MD5}  {fixture}\n").as_bytes(),
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/du"),
        &["-b", fixture],
        format!("{}\t{fixture}\n", SEMANTIC_FIXTURE_CONTENT.len()).as_bytes(),
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/sqlite3"),
        &[
            ":memory:",
            "CREATE TABLE t(v); INSERT INTO t VALUES(3),(1),(2); \
             SELECT v FROM t ORDER BY v;",
        ],
        b"1\n2\n3\n",
    );
}

#[test]
fn liteinst_in_guest_encoding_and_digest_utilities() {
    let _guard = hermit_run_guard();
    let fixture = compatibility_fixture();
    let fixture = fixture.to_str().expect("fixture path should be UTF-8");

    assert_liteinst_in_guest(
        Path::new("/usr/bin/base64"),
        &["--wrap=0", fixture],
        b"bGl0ZWluc3QgY29tcGF0aWJpbGl0eSBmaXh0dXJlCg==",
    );
    for (program, digest) in [
        ("/usr/bin/sha1sum", COMPAT_FIXTURE_SHA1),
        ("/usr/bin/sha224sum", COMPAT_FIXTURE_SHA224),
        ("/usr/bin/sha384sum", COMPAT_FIXTURE_SHA384),
        ("/usr/bin/sha512sum", COMPAT_FIXTURE_SHA512),
        ("/usr/bin/b2sum", COMPAT_FIXTURE_BLAKE2),
    ] {
        let expected = format!("{digest}  {fixture}\n");
        assert_liteinst_in_guest(Path::new(program), &[fixture], expected.as_bytes());
    }
    let expected_cksum = format!("2216041199 {} {fixture}\n", COMPAT_FIXTURE_CONTENT.len());
    assert_liteinst_in_guest(
        Path::new("/usr/bin/cksum"),
        &[fixture],
        expected_cksum.as_bytes(),
    );
}

#[test]
fn liteinst_in_guest_formatting_and_sequence_utilities() {
    let _guard = hermit_run_guard();
    let compat_fixture = compatibility_fixture();
    let compat_fixture = compat_fixture
        .to_str()
        .expect("fixture path should be UTF-8");
    let semantic_fixture = semantic_fixture();
    let semantic_fixture = semantic_fixture
        .to_str()
        .expect("fixture path should be UTF-8");

    assert_liteinst_in_guest(Path::new("/usr/bin/seq"), &["5"], b"1\n2\n3\n4\n5\n");
    assert_liteinst_in_guest(
        Path::new("/usr/bin/fmt"),
        &["--width=10", compat_fixture],
        b"liteinst\ncompatibility\nfixture\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/fold"),
        &["--width=8", compat_fixture],
        b"liteinst\n compati\nbility f\nixture\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/nl"),
        &["-ba", semantic_fixture],
        b"     1\tgamma:3\n     2\talpha:1\n     3\talpha:1\n     4\tbeta:2\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/tac"),
        &[semantic_fixture],
        b"beta:2\nalpha:1\nalpha:1\ngamma:3\n",
    );
}

#[test]
fn liteinst_in_guest_round2_encoding_and_comparison_utilities() {
    let _guard = hermit_run_guard();
    let fixture = compatibility_fixture();
    let fixture = fixture.to_str().expect("fixture path should be UTF-8");

    assert_liteinst_in_guest(
        Path::new("/usr/bin/base32"),
        &["--wrap=0", fixture],
        b"NRUXIZLJNZZXIIDDN5WXAYLUNFRGS3DJOR4SAZTJPB2HK4TFBI======",
    );
    let sum_output = run_liteinst_in_guest(Path::new("/usr/bin/sum"), &[fixture]);
    let sum_stdout = String::from_utf8(sum_output.stdout).expect("sum output should be UTF-8");
    let sum_fields = sum_stdout.split_whitespace().collect::<Vec<_>>();
    match sum_fields.as_slice() {
        ["04458", "1"] => {}
        ["04458", "1", output_path] => assert_eq!(*output_path, fixture),
        _ => panic!("unexpected sum output: {sum_stdout:?}"),
    }
    assert_liteinst_in_guest(Path::new("/usr/bin/cmp"), &[fixture, fixture], b"");
    assert_liteinst_in_guest(
        Path::new("/usr/bin/comm"),
        &[fixture, fixture],
        b"\t\tliteinst compatibility fixture\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/join"),
        &[fixture, fixture],
        b"liteinst compatibility fixture compatibility fixture\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/paste"),
        &[fixture, fixture],
        b"liteinst compatibility fixture\tliteinst compatibility fixture\n",
    );
}

#[test]
fn liteinst_in_guest_round2_representation_and_path_utilities() {
    let _guard = hermit_run_guard();
    let fixture = compatibility_fixture();
    let fixture = fixture.to_str().expect("fixture path should be UTF-8");

    assert_liteinst_in_guest(
        Path::new("/usr/bin/od"),
        &["-An", "-tx1", fixture],
        b" 6c 69 74 65 69 6e 73 74 20 63 6f 6d 70 61 74 69\n 62 69 6c 69 74 79 20 66 69 78 74 75 72 65 0a\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/pr"),
        &["-t", fixture],
        COMPAT_FIXTURE_CONTENT,
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/readlink"),
        &["-f", "/etc/../etc/hostname"],
        b"/etc/hostname\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/rev"),
        &[fixture],
        b"erutxif ytilibitapmoc tsnietil\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/strings"),
        &[fixture],
        COMPAT_FIXTURE_CONTENT,
    );
    let dd_input = format!("if={fixture}");
    assert_liteinst_in_guest(
        Path::new("/usr/bin/dd"),
        &[&dd_input, "bs=7", "count=2", "status=none"],
        b"liteinst compa",
    );
}

#[test]
fn liteinst_in_guest_round2_arithmetic_and_predicate_utilities() {
    let _guard = hermit_run_guard();
    let fixture = compatibility_fixture();
    let fixture = fixture.to_str().expect("fixture path should be UTF-8");

    assert_liteinst_in_guest(Path::new("/usr/bin/factor"), &["84"], b"84: 2 2 3 7\n");
    assert_liteinst_in_guest(Path::new("/usr/bin/expr"), &["6", "*", "7"], b"42\n");
    assert_liteinst_in_guest(
        Path::new("/usr/bin/numfmt"),
        &["--to=iec", "1024"],
        b"1.0K\n",
    );
    assert_liteinst_in_guest(Path::new("/usr/bin/test"), &["-f", fixture], b"");
    assert_liteinst_in_guest(Path::new("/usr/bin/pathchk"), &[fixture], b"");
}

#[test]
fn liteinst_in_guest_round3_portable_system_utilities() {
    let _guard = hermit_run_guard();
    assert_liteinst_in_guest(Path::new("/usr/bin/arch"), &[], b"x86_64\n");
    assert_liteinst_in_guest(Path::new("/usr/bin/getconf"), &["LONG_BIT"], b"64\n");
    assert_liteinst_in_guest(
        Path::new("/usr/bin/getopt"),
        &["-o", "ab:", "--", "-a", "-b", "value", "rest"],
        b" -a -b 'value' -- 'rest'\n",
    );
    assert_liteinst_in_guest(
        Path::new("/bin/bash"),
        &[
            "--noprofile",
            "--norc",
            "-c",
            "printf 'liteinst-bash-ok\\n'",
        ],
        b"liteinst-bash-ok\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/jq"),
        &["-nr", "[3,1,2] | sort | join(\",\")"],
        b"1,2,3\n",
    );

    let existing_directory = compatibility_fixture()
        .parent()
        .expect("compatibility fixture should have a parent directory");
    assert_liteinst_in_guest(
        Path::new("/usr/bin/mkdir"),
        &[
            "-p",
            existing_directory.to_str().expect("path should be UTF-8"),
        ],
        b"",
    );
}

#[test]
fn liteinst_in_guest_round3_encoding_and_compression_utilities() {
    let _guard = hermit_run_guard();
    let fixture = compatibility_fixture();
    let fixture = fixture.to_str().expect("fixture path should be UTF-8");
    assert_liteinst_in_guest(
        Path::new("/usr/bin/iconv"),
        &["-f", "UTF-8", "-t", "UTF-16LE", fixture],
        b"l\0i\0t\0e\0i\0n\0s\0t\0 \0c\0o\0m\0p\0a\0t\0i\0b\0i\0l\0i\0t\0y\0 \0f\0i\0x\0t\0u\0r\0e\0\n\0",
    );

    // xz is not here: it installs signal handlers before it decompresses,
    // and the in-guest runtime refuses every guest handler other than
    // SIG_DFL and SIG_IGN (https://github.com/rrnewton/reverie/issues/243).
    // It returns when that is fixed.
    let [gzip_fixture, bzip2_fixture] = compressed_fixtures();
    for (program, compressed_fixture) in [
        ("/usr/bin/gzip", gzip_fixture),
        ("/usr/bin/bzip2", bzip2_fixture),
    ] {
        assert_liteinst_in_guest(
            &elf_program(Path::new(program)),
            &[
                "-cd",
                compressed_fixture
                    .to_str()
                    .expect("compressed fixture path should be UTF-8"),
            ],
            COMPAT_FIXTURE_CONTENT,
        );
    }
}

#[test]
fn liteinst_in_guest_round3_stdin_filter_utilities() {
    let _guard = hermit_run_guard();
    let output = run_liteinst_in_guest_with_stdin(
        Path::new("/usr/bin/tr"),
        &["a-z", "A-Z"],
        b"gamma\nalpha\nbeta\n",
    );
    assert_eq!(output.stdout, b"GAMMA\nALPHA\nBETA\n");

    let output =
        run_liteinst_in_guest_with_stdin(Path::new("/usr/bin/tee"), &[], b"liteinst-tee-ok\n");
    assert_eq!(output.stdout, b"liteinst-tee-ok\n");

    let output = run_liteinst_in_guest_with_stdin(Path::new("/usr/bin/tsort"), &[], b"a b\nb c\n");
    assert_eq!(output.stdout, b"a\nb\nc\n");
}

#[test]
fn liteinst_in_guest_path_and_language_utilities() {
    let _guard = hermit_run_guard();
    assert_liteinst_in_guest(
        Path::new("/usr/bin/basename"),
        &["/tmp/hermit-example.txt", ".txt"],
        b"hermit-example\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/dirname"),
        &["/tmp/hermit-example.txt"],
        b"/tmp\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/realpath"),
        &["/etc/../etc/passwd"],
        b"/etc/passwd\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/ls"),
        &["-1", "/etc/hostname"],
        b"/etc/hostname\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/awk"),
        &["BEGIN { for (i = 1; i <= 10; ++i) sum += i; print sum }"],
        b"55\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/perl"),
        &["-e", r#"print join(q{,}, map { $_ * $_ } 1..5), qq{\n}"#],
        b"1,4,9,16,25\n",
    );
}

#[test]
fn liteinst_in_guest_shell_and_entropy_consumer() {
    let _guard = hermit_run_guard();
    assert_liteinst_in_guest(
        Path::new("/bin/sh"),
        &["-c", "printf 'liteinst-shell-ok\\n'"],
        b"liteinst-shell-ok\n",
    );
    assert_liteinst_in_guest(
        Path::new("/usr/bin/hexdump"),
        &["/dev/urandom", "--length", "16"],
        b"0000000 cba5 1dfe 5bc3 2d5e 03fd 5546 131b 75a6\n0000010\n",
    );
}

/// Without `--verify`, the second run stands in for the determinism verdict
/// the hybrid's verified run gave: the guest prints eight bytes of
/// `/dev/urandom`, which must be the same in both runs.
#[test]
fn liteinst_in_guest_python_entropy() {
    let _guard = hermit_run_guard();
    let run = || {
        let output = run_liteinst_in_guest(
            Path::new("/usr/bin/python3"),
            &[
                "-c",
                "import os; print(os.getpid(), len(os.urandom(8)), os.urandom(8).hex())",
            ],
        );
        String::from_utf8(output.stdout).expect("Python output should be UTF-8")
    };
    let stdout = run();
    let fields = stdout.split_whitespace().collect::<Vec<_>>();
    assert_eq!(fields.len(), 3, "stdout={stdout:?}");
    // The container init is PID 1. Synchronous tracing consumes TID 2 to
    // match the other logging paths, so the root guest starts as PID 3.
    assert_eq!(fields[0], "3", "stdout={stdout:?}");
    assert_eq!(fields[1], "8", "stdout={stdout:?}");
    assert_eq!(fields[2].len(), 16, "stdout={stdout:?}");
    assert!(
        fields[2].bytes().all(|byte| byte.is_ascii_hexdigit()),
        "stdout={stdout:?}"
    );
    assert_eq!(run(), stdout, "the second run printed different entropy");
}

/// `examples/rand.py` prints ten values, each in `1..=101`.
///
/// `random` imports `hashlib`, whose `_hashlib` extension loads
/// `libcrypto.so.3`, and libcrypto's initializer executes CPUID in code mapped
/// after the in-guest runtime started. Before the pinned Reverie emulated such
/// instructions through the Tool, the guest died there with SIGSEGV (exit 139);
/// `liteinst_in_guest_cpuid_in_a_late_loaded_library_runs` covers the same path
/// without Python.
#[test]
fn liteinst_in_guest_python_random_example() {
    let _guard = hermit_run_guard();
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let output = run_liteinst_in_guest(&repository.join("examples/rand.py"), &[]);
    let stdout = String::from_utf8(output.stdout).expect("Python output should be UTF-8");
    let values = stdout
        .split_whitespace()
        .map(|field| field.parse::<u8>().expect("random value should be decimal"))
        .collect::<Vec<_>>();
    assert_eq!(values.len(), 10, "stdout={stdout:?}");
    assert!(
        values.iter().all(|value| (1..=101).contains(value)),
        "stdout={stdout:?}"
    );
}

static LATE_CPUID_GUEST: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

/// Builds `tests/c/dlopen_cpuid_vendor.c` and the shared library
/// `tests/c/dlopen_cpuid_vendor_lib.c` it loads, under `CARGO_TARGET_TMPDIR`.
fn late_cpuid_guest() -> &'static (PathBuf, PathBuf) {
    LATE_CPUID_GUEST.get_or_init(|| {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli should be inside the repository");
        let build_root = process_build_root("dlopen-cpuid-vendor");
        fs::create_dir_all(&build_root).expect("failed to create late-CPUID guest directory");
        let library = build_root.join("libdlopen_cpuid_vendor.so");
        let guest = build_root.join("dlopen_cpuid_vendor");
        for (source, output, flags) in [
            (
                "tests/c/dlopen_cpuid_vendor_lib.c",
                &library,
                &["-shared", "-fPIC"][..],
            ),
            ("tests/c/dlopen_cpuid_vendor.c", &guest, &[][..]),
        ] {
            let compiled = Command::new("cc")
                .args(["-O2", "-Wall", "-Wextra", "-Werror"])
                .args(flags)
                .arg(repository.join(source))
                .arg("-o")
                .arg(output)
                .arg("-ldl")
                .output()
                .unwrap_or_else(|error| panic!("failed to compile {source}: {error}"));
            assert!(
                compiled.status.success(),
                "{source} compilation failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&compiled.stdout),
                String::from_utf8_lossy(&compiled.stderr),
            );
        }
        (guest, library)
    })
}

/// CPUID executed by a library the guest loads with `dlopen` after start-up.
///
/// The guest executes CPUID leaf 0 in its main executable, then dlopens a
/// library whose constructor executes it again, and prints both vendor
/// strings. Both must be present and equal: Detcore answers CPUID the same way
/// wherever the instruction is. The ptrace backend runs the same guest first as
/// the control, so a failure here is not a broken guest.
///
/// The library is mapped after the in-guest runtime started, so its CPUID has
/// no patch arena; the runtime must emulate it through the Tool. Without that
/// (Reverie before the late-code CPUID fix), the guest printed the main
/// executable's line and then died with SIGSEGV (exit 139) in the constructor,
/// the defect that also broke `import hashlib`
/// (`liteinst_in_guest_python_random_example`).
#[test]
fn liteinst_in_guest_cpuid_in_a_late_loaded_library_runs() {
    let _guard = hermit_run_guard();
    let (guest, library) = late_cpuid_guest();
    let check = |output: &Output, backend: &str| {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{backend}: status={:?}\nstdout={stdout}\nstderr={stderr}",
            output.status
        );
        let lines = stdout.lines().collect::<Vec<_>>();
        let [main, loaded] = lines[..] else {
            panic!("{backend}: expected two vendor lines, got {stdout:?}");
        };
        let main = main
            .strip_prefix("main-vendor=")
            .unwrap_or_else(|| panic!("{backend}: no main-vendor line in {stdout:?}"));
        let loaded = loaded
            .strip_prefix("library-vendor=")
            .unwrap_or_else(|| panic!("{backend}: no library-vendor line in {stdout:?}"));
        assert!(!main.is_empty(), "{backend}: empty vendor in {stdout:?}");
        assert_eq!(main, loaded, "{backend}: {stdout:?}");
    };

    let control = super::hermit_test::hermit_output(
        "hermit run",
        Command::new(hermit_binary())
            .args(["--log=error", "--backend=ptrace", "run"])
            .args([
                "--strict",
                "--max-timeslice=disabled",
                "--base-env=minimal",
                "--",
            ])
            .arg(guest)
            .arg(library)
            .stdin(Stdio::null()),
    );
    check(&control, "ptrace");

    let output = super::hermit_test::hermit_output(
        "hermit run",
        liteinst_command("error")
            .arg("--")
            .arg(guest)
            .arg(library)
            .stdin(Stdio::null()),
    );
    check(&output, "liteinst");
    assert_in_guest_selected(&String::from_utf8_lossy(&output.stderr));
}

/// A forking guest finishes under in-guest LiteInst.
///
/// `fork-ok` is the guest's own end-of-mode line, printed only after the child
/// has been created, run and reaped (see `tests/c/liteinst_advanced.c`), so a
/// regression that skips the child cannot satisfy this by exiting zero. The
/// negative assertions carry the two failure shapes the hybrid test existed
/// for: `ENOTSUPP` is a refused task creation, and `Bad system call` is a
/// SIGSYS the guest must never receive. The guest's `threads` mode is not run
/// here: in-guest LiteInst refuses thread clone ("clone injection requires
/// ptrace fallback").
#[test]
fn liteinst_in_guest_fork_runs_without_hanging() {
    let _guard = hermit_run_guard();
    let mut command = liteinst_command("error");
    let mut child = command
        .arg("--")
        .arg(advanced_guest())
        .arg("fork")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start Hermit LiteInst fork guest");
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("failed to poll Hermit LiteInst") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("Hermit LiteInst hung running fork");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let output = child
        .wait_with_output()
        .expect("failed to collect Hermit LiteInst fork output");
    assert_eq!(output.status, status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        status.code(),
        Some(0),
        "status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status,
    );
    assert!(
        stdout.contains("fork-ok"),
        "guest did not reach the end of fork\nstdout={stdout}\nstderr={stderr}",
    );
    assert!(
        !stderr.contains("ENOTSUPP (Operation is not supported)"),
        "{stderr}"
    );
    assert!(!stderr.contains("Bad system call"), "{stderr}");
    assert_in_guest_selected(&stderr);
}

#[test]
fn liteinst_in_guest_abnormal_exit_after_registration_does_not_hang() {
    let _guard = hermit_run_guard();
    // INFO-level Detcore diagnostics can exceed a pipe's capacity before the
    // guest reaches its fatal signal. Keep draining out of the child process
    // while retaining the diagnostics for the scheduler-start assertion.
    let mut stderr = tempfile::tempfile().expect("create LiteInst diagnostic sink");
    let stderr_sink = stderr.try_clone().expect("clone LiteInst diagnostic sink");
    let mut command = liteinst_command("info");
    let mut child = command
        .args(["--", "/bin/sh", "-c", "kill -9 $$"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_sink))
        .spawn()
        .expect("failed to start Hermit LiteInst fatal-exit guest");
    let deadline = Instant::now() + Duration::from_secs(5);

    let status = loop {
        if let Some(status) = child.try_wait().expect("failed to poll Hermit LiteInst") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("Hermit LiteInst hung after a registered guest exited by signal");
        }
        thread::sleep(Duration::from_millis(10));
    };

    let output = child
        .wait_with_output()
        .expect("failed to collect Hermit LiteInst output");
    stderr.rewind().expect("rewind LiteInst diagnostic sink");
    let mut diagnostics = String::new();
    stderr
        .read_to_string(&mut diagnostics)
        .expect("read LiteInst diagnostics");
    assert_eq!(
        status.signal(),
        Some(libc::SIGKILL),
        "{output:?}\nstderr={diagnostics}"
    );
    assert_eq!(output.status, status);
    assert!(
        diagnostics.contains("[scheduler] guest in queue"),
        "stderr={diagnostics}",
    );
    assert_in_guest_selected(&diagnostics);
}

// Regression coverage for https://github.com/rrnewton/hermit/issues/3338: the
// LiteInst runtime's preload constructor issues a few hundred syscalls before
// the guest's main runs. Charging them as guest syscalls pushed sysinfo(2)
// uptime from 121 to 123 under --max-timeslice=disabled, where each syscall is
// charged at the no-PMU rate.
static BOOTSTRAP_TIME_HOST_IDENTITY: OnceLock<PathBuf> = OnceLock::new();

fn bootstrap_time_host_identity() -> &'static Path {
    // The unchanged host-identity fixture. It asserts sysinfo.uptime == 121.
    BOOTSTRAP_TIME_HOST_IDENTITY.get_or_init(|| {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli should be inside the repository");
        let build_root = process_build_root("liteinst-bootstrap-time");
        fs::create_dir_all(&build_root).expect("failed to create bootstrap-time guest directory");
        let guest = build_root.join("host_identity");
        // -D_GNU_SOURCE matches the build flags that the c-programs/host-identity
        // cell in tests/e2e/manifests/c-programs.yaml gives host_identity.c.
        let output = Command::new("cc")
            .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror", "-D_GNU_SOURCE"])
            .arg(repository.join("tests/c/host_identity.c"))
            .arg("-o")
            .arg(&guest)
            .output()
            .expect("failed to compile tests/c/host_identity.c");
        assert!(
            output.status.success(),
            "tests/c/host_identity.c compilation failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        guest
    })
}

/// The runtime's own bootstrap is not charged to the guest's virtual time.
/// The hybrid version also ran `--verify --verify-strict --verify-json` and
/// required a matched, bitwise-parity report; that half is not restored yet
/// (https://github.com/rrnewton/hermit/issues/3520).
#[test]
fn liteinst_in_guest_runtime_bootstrap_is_not_charged_to_host_identity_uptime() {
    let _guard = hermit_run_guard();
    let home = tempfile::tempdir().expect("failed to create bootstrap-time HOME");
    let output = super::hermit_test::hermit_output(
        "hermit run",
        liteinst_command_at_epoch("info", Some(VIRTUAL_TIME_EPOCH))
            .args(["--env=LC_ALL=C", "--env=TZ=UTC"])
            .arg(format!("--env=HOME={}", home.path().display()))
            .env("HOME", home.path())
            .arg("--")
            .arg(bootstrap_time_host_identity())
            .stdin(Stdio::null()),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status,
    );
    assert!(
        stdout.lines().any(|line| line == "sysinfo.uptime=121"),
        "LiteInst host_identity must observe uptime 121:\nstdout={stdout}\nstderr={stderr}"
    );
    assert_in_guest_selected(&stderr);
}

/// LiteInst's dispatch record: it measures its patch candidates and finds some
/// in the guest. `--max-timeslice=disabled` because in-guest LiteInst refuses
/// a maximum timeslice.
#[test]
fn liteinst_in_guest_dispatch_record_reports_patched_sites() {
    let _guard = hermit_run_guard();
    let guest = dispatch_stats::build_guest("guest-liteinst", &[]);
    let record = dispatch_stats::dispatch_record(
        "liteinst",
        hermit_binary(),
        &["--max-timeslice=disabled"],
        &[],
        &guest,
    );
    let candidates = record
        .sites
        .candidates
        .expect("LiteInst measures its candidates");
    assert!(candidates > 0, "{record}");
}

/// The line Hermit prints when it runs the guest under `--backend=in-guest-trap`
/// (`RunOpts::main` in `hermit-cli/src/bin/hermit/run.rs`).
const IN_GUEST_TRAP_SELECTED: &str = "hermit: [in-guest-trap] selected: the guest preload is to \
     host the Detcore Tool, with syscall site patching off (REVERIE_LITEINST_SITE_PATCHING=0)";

/// `--backend=in-guest-trap` is in-guest LiteInst with syscall site patching
/// off, which Hermit sets itself: its dispatch record, named `in-guest-trap`,
/// reports no site considered for patching and none patched, and every
/// dispatch arrives as an in-guest `SIGSYS` trap rather than a patched direct
/// call. The same guest under `--backend=liteinst`, with no variable
/// set by the caller in either run, patches sites: that control shows the
/// count can see patching, so the zero is the backend's doing.
#[test]
fn in_guest_trap_dispatch_record_reports_no_patched_sites() {
    let _guard = hermit_run_guard();
    let guest = dispatch_stats::build_guest("guest-in-guest-trap", &[]);
    let record = dispatch_stats::dispatch_record(
        "in-guest-trap",
        hermit_binary(),
        &["--max-timeslice=disabled"],
        &[],
        &guest,
    );
    assert_eq!(record.sites.patched, Some(0), "{record}");
    // With patching off the runtime makes no patch decision, so it records no
    // candidate either.
    assert_eq!(record.sites.candidates, Some(0), "{record}");
    assert_eq!(record.counters.patched_direct_calls, Some(0), "{record}");
    assert!(
        record
            .counters
            .signal_traps
            .is_some_and(|traps| traps >= dispatch_stats::GUEST_SYSCALLS),
        "{record}"
    );

    let control = dispatch_stats::dispatch_record(
        "liteinst",
        hermit_binary(),
        &["--max-timeslice=disabled"],
        &[],
        &guest,
    );
    assert!(
        control.sites.patched.is_some_and(|patched| patched > 0),
        "liteinst patched nothing, so a zero proves nothing about in-guest-trap: {control}"
    );
}

/// A real program verifies deterministically under `--backend=in-guest-trap`:
/// `--verify --verify-strict` matches with canonical bitwise parity over
/// nonzero INFO messages, and both runs' dispatch records report no syscall
/// site patched.
#[test]
fn in_guest_trap_verifies_a_program_with_no_site_patched() {
    let _guard = hermit_run_guard();
    let report_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let report_path = report_dir.path().join("verify.json");
    let listed = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common");
    let output = super::hermit_test::hermit_output(
        "hermit run",
        Command::new(hermit_binary())
            .args(["--log=info", "--backend", "in-guest-trap", "run"])
            .args([
                "--max-timeslice=disabled",
                "--strict",
                "--base-env=minimal",
                "--verify",
                "--verify-strict",
            ])
            .arg(format!("--verify-json={}", report_path.display()))
            .arg("--")
            .args(["/bin/ls", "-1"])
            .arg(&listed)
            .env_remove("RUST_LOG")
            .env_remove("HERMIT_LOG")
            .env_remove("HERMIT_LOG_FILE")
            .stdin(Stdio::null()),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status={:?}\nstdout={}\nstderr={stderr}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(
        stderr.lines().any(|line| line == IN_GUEST_TRAP_SELECTED),
        "{stderr}"
    );
    assert!(!stderr.contains(IN_GUEST_SELECTED), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line == "liteinst_in_guest_programs.rs"),
        "{stdout}"
    );

    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(&report_path).expect("--verify-json report")).unwrap();
    assert!(
        report["verified"] == true
            && report["bitwise_parity"] == true
            && report["verdict"] == "matched"
            && report["comparison"]["strictness"] == "canonical"
            && report["comparison"]["compare_logs"] == true,
        "{report}"
    );
    let messages = &report["compared_log_messages"];
    assert!(
        messages["left"].as_u64().is_some_and(|left| left > 0)
            && messages["left"] == messages["right"],
        "{report}"
    );
    for run in ["run1", "run2"] {
        let dispatch = &report["runtime"][run]["dispatch"];
        assert_eq!(dispatch["backend"], "in-guest-trap", "{run}: {report}");
        assert_eq!(dispatch["sites"]["patched"], 0, "{run}: {report}");
        assert_eq!(
            dispatch["counters"]["patched_direct_calls"], 0,
            "{run}: {report}"
        );
    }
}

/// Hermit, not the caller, decides site patching under `--backend=in-guest-trap`:
/// its selection (off) travels in the sealed bootstrap, so the guest does not
/// see `REVERIE_LITEINST_SITE_PATCHING` at all, even when the caller passed
/// `0`, which is accepted. Any other caller value is refused before the
/// guest starts (exit 122) with a message that names the value and the two
/// ways out.
#[test]
fn in_guest_trap_sets_site_patching_off_and_refuses_a_caller_who_turns_it_on() {
    let _guard = hermit_run_guard();
    let run = |env: Option<&str>| {
        let mut command = Command::new(hermit_binary());
        command
            .args(["--log=info", "--backend", "in-guest-trap", "run"])
            .args(["--max-timeslice=disabled", "--strict", "--base-env=minimal"]);
        if let Some(value) = env {
            command.arg(format!("--env=REVERIE_LITEINST_SITE_PATCHING={value}"));
        }
        super::hermit_test::hermit_output(
            "hermit run",
            command
                // A shell builtin prints the guest's value: no exec, and bash is
                // one of the pinned root's declared guest programs.
                .args([
                    "--",
                    "/usr/bin/bash",
                    "-c",
                    "printf '%s\\n' \"${REVERIE_LITEINST_SITE_PATCHING-unset}\"",
                ])
                .env_remove("REVERIE_LITEINST_SITE_PATCHING")
                .stdin(Stdio::null()),
        )
    };
    for env in [None, Some("0")] {
        let output = run(env);
        assert!(
            output.status.success(),
            "{env:?}: status={:?}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "unset\n",
            "{env:?}"
        );
    }
    let refused = run(Some("1"));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(
        refused.status.code(),
        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        "stderr={stderr}"
    );
    assert!(refused.stdout.is_empty(), "the guest ran: {refused:?}");
    assert!(
        stderr.contains(
            "--backend=in-guest-trap (in-guest LiteInst, site patching off) refuses this run: \
             the guest environment sets REVERIE_LITEINST_SITE_PATCHING=1,"
        ),
        "{stderr}"
    );
    assert!(stderr.contains("select --backend=liteinst"), "{stderr}");
}

/// The program of `hermit-cli/tests/fixtures/in_guest_trap_constructor_main.c`,
/// linked against the shared library of
/// `in_guest_trap_constructor_lib.c`, whose constructor changes the in-guest
/// runtime's site-patching switch before the runtime's constructor runs.
fn constructor_mutation_guest() -> &'static Path {
    CONSTRUCTOR_MUTATION_GUEST.get_or_init(|| {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let build_root = process_build_root("in-guest-trap-constructor");
        fs::create_dir_all(&build_root).expect("failed to create the fixture directory");
        let library = build_root.join("libin_guest_trap_constructor.so");
        let compiled = Command::new("cc")
            .args(["-O2", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC"])
            .arg(fixtures.join("in_guest_trap_constructor_lib.c"))
            .arg("-o")
            .arg(&library)
            .output()
            .expect("failed to compile the constructor library");
        assert!(compiled.status.success(), "{compiled:?}");
        let guest = build_root.join("in_guest_trap_constructor");
        let linked = Command::new("cc")
            .args(["-O2", "-Wall", "-Wextra", "-Werror"])
            .arg(fixtures.join("in_guest_trap_constructor_main.c"))
            .arg(&library)
            .arg(format!("-Wl,-rpath,{}", build_root.display()))
            .arg("-o")
            .arg(&guest)
            .output()
            .expect("failed to link the constructor guest");
        assert!(linked.status.success(), "{linked:?}");
        guest
    })
}

fn run_constructor_mutation_guest(backend: &str, mode: &str) -> Output {
    super::hermit_test::hermit_output(
        "hermit run",
        Command::new(hermit_binary())
            // Quiet, so the guest's refusal message is not interleaved with
            // Detcore's own records on the same stderr.
            .args(["--log=error", "--backend", backend, "run"])
            .args(["--max-timeslice=disabled", "--strict", "--base-env=minimal"])
            .arg(format!("--env=IN_GUEST_TRAP_FIXTURE_CONSTRUCTOR={mode}"))
            .arg("--")
            .arg(constructor_mutation_guest())
            .env_remove("REVERIE_LITEINST_SITE_PATCHING")
            .stdin(Stdio::null()),
    )
}

/// The programs a shell starts run under both in-guest backends. The shell
/// forks a child that executes each program, and at the end replaces itself
/// with the last one, so the run covers an exec by a child and by the first
/// process. The programs' output and exit status reach the shell, which goes
/// on after the exec of a program that doesn't exist.
///
/// Each clock reading is made by a new program image, and shows that Detcore
/// runs in it, with the state the process had before the exec: the readings
/// lie within a minute of the run's epoch, where the host's clock does not,
/// and each is later than the one before, which a clock that starts over in
/// the new image would not be. `--verify --verify-strict` runs the guest twice
/// and requires the same output and the same records.
#[test]
fn in_guest_backends_run_the_programs_a_shell_starts() {
    let _guard = hermit_run_guard();
    const EPOCH_NANOSECONDS: u64 = 1_767_225_600_000_000_000;
    const MINUTE_NANOSECONDS: u64 = 60_000_000_000;
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let listed = scratch.path().join("listed");
    fs::create_dir(&listed).unwrap();
    for name in ["alpha", "beta"] {
        fs::write(listed.join(name), "").unwrap();
    }
    for (backend, selected) in [
        ("liteinst", IN_GUEST_SELECTED),
        ("in-guest-trap", IN_GUEST_TRAP_SELECTED),
    ] {
        let report_path = scratch.path().join(format!("{backend}.json"));
        let output = super::hermit_test::hermit_output(
            "hermit run",
            Command::new(hermit_binary())
                .args(["--log=info", "--backend", backend, "run"])
                .arg(format!("--epoch={VIRTUAL_TIME_EPOCH}"))
                .args([
                    "--max-timeslice=disabled",
                    "--strict",
                    "--base-env=minimal",
                    "--verify",
                    "--verify-strict",
                ])
                .arg(format!("--verify-json={}", report_path.display()))
                .arg(format!("--workdir={}", listed.display()))
                .args(["--", "/bin/sh", "-c"])
                .arg(
                    "/bin/ls; /bin/date +%s%N; /bin/date +%s%N; \
                     /bin/sh -c 'exit 7'; echo \"status $?\"; \
                     /bin/no-such-program 2>&-; echo \"status $?\"; \
                     exec /bin/date +%s%N",
                )
                .env_remove("RUST_LOG")
                .env_remove("HERMIT_LOG")
                .env_remove("HERMIT_LOG_FILE")
                .env_remove("REVERIE_LITEINST_SITE_PATCHING")
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{backend}: {:?}\nstdout={stdout}\nstderr={stderr}",
            output.status
        );
        assert!(
            stderr.lines().any(|line| line == selected),
            "{backend}: {stderr}"
        );

        let lines = stdout.lines().collect::<Vec<_>>();
        let [
            "alpha",
            "beta",
            first,
            second,
            "status 7",
            "status 127",
            last,
        ] = lines[..]
        else {
            panic!("{backend}: unexpected guest output:\n{stdout}\nstderr={stderr}");
        };
        let clocks = [first, second, last].map(|line| {
            line.parse::<u64>()
                .unwrap_or_else(|error| panic!("{backend}: {line:?}: {error}"))
        });
        assert!(
            clocks.iter().all(|clock| {
                (EPOCH_NANOSECONDS..EPOCH_NANOSECONDS + MINUTE_NANOSECONDS).contains(clock)
            }),
            "{backend}: a program read a clock that is not the run's: {clocks:?}"
        );
        assert!(
            clocks[0] < clocks[1] && clocks[1] < clocks[2],
            "{backend}: the clock did not continue across an exec: {clocks:?}"
        );

        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(&report_path).expect("--verify-json report")).unwrap();
        assert!(
            report["verified"] == true
                && report["bitwise_parity"] == true
                && report["verdict"] == "matched"
                && report["comparison"]["compare_logs"] == true,
            "{backend}: {report}"
        );
    }
}

/// Compiles the C program `source` with `flags` into `name`, in a directory of
/// this test process.
fn compile_exec_guest(name: &str, source: &Path, flags: &[&str]) -> PathBuf {
    let build_root = process_build_root("in-guest-exec");
    fs::create_dir_all(&build_root).expect("failed to create the exec guest directory");
    let guest = build_root.join(name);
    let compiled = Command::new("cc")
        .args(["-O1", "-Wall", "-Wextra", "-Werror"])
        .arg(source)
        .args(flags)
        .arg("-o")
        .arg(&guest)
        .output()
        .expect("failed to compile the exec guest");
    assert!(compiled.status.success(), "{name}: {compiled:?}");
    guest
}

fn run_exec_guest(backend: &str, program: &Path, args: &[&str]) -> Output {
    super::hermit_test::hermit_output(
        "hermit run",
        Command::new(hermit_binary())
            .args(["--log=error", "--backend", backend, "run"])
            .args(["--max-timeslice=disabled", "--strict", "--base-env=minimal"])
            .arg("--")
            .arg(program)
            .args(args)
            .env_remove("REVERIE_LITEINST_SITE_PATCHING")
            .stdin(Stdio::null()),
    )
}

/// Every form of `execveat` in `tests/fixtures/exec_forms.c` gives a guest of
/// both in-guest backends what Linux gives the program natively.
#[test]
fn in_guest_backends_run_every_form_of_execveat() {
    let _guard = hermit_run_guard();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/exec_forms.c");
    let guest = compile_exec_guest("exec_forms", &source, &[]);
    let native = Command::new(&guest)
        .output()
        .expect("run the guest natively");
    let expected = "below a directory descriptor\n\
                    child exit 0\n\
                    missing: -1, errno 2\n\
                    named by an empty path\n";
    assert_eq!(String::from_utf8_lossy(&native.stdout), expected, "native");
    for backend in ["liteinst", "in-guest-trap"] {
        let output = run_exec_guest(backend, &guest, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{backend}: {:?}: {stderr}",
            output.status
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "{backend}: {stderr}"
        );
    }
}

/// A program whose own loader doesn't load the runtime runs outside Detcore to
/// its end, since only the end shows that no runtime started in it. Its output
/// has happened by then. The run then fails as Hermit's own failure, naming
/// the process and the reason, and the shell that started it doesn't go on.
#[test]
fn in_guest_backends_end_a_run_whose_program_skips_the_runtime_by_name() {
    let _guard = hermit_run_guard();
    let sources = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let program = sources.path().join("program.c");
    fs::write(&program, "int main(void) { return 0; }\n").unwrap();
    // The kernel starts a program at its interpreter, and this one exits.
    let interpreter = static_exit_guest().display();
    let guest = compile_exec_guest(
        "own_loader",
        &program,
        &[&format!("-Wl,--dynamic-linker={interpreter}")],
    );
    let script = format!("{}; echo \"after $?\"", guest.display());
    for backend in ["liteinst", "in-guest-trap"] {
        let output = run_exec_guest(backend, Path::new("/bin/sh"), &["-c", &script]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(detcore_model::HERMIT_INTERNAL_FAILURE_EXIT),
            "{backend}: {stderr}"
        );
        assert!(
            stderr.contains("the image it executed died before its runtime started")
                && stderr.contains("so it ran outside the runtime"),
            "{backend}: {stderr}"
        );
        assert!(
            output.stdout.is_empty(),
            "{backend}: the guest went on: {output:?}"
        );
    }
}

/// A program with no program interpreter, so that no loader starts a runtime
/// in it. It exits 7 if it ever runs.
fn static_exit_guest() -> &'static Path {
    STATIC_EXIT_GUEST.get_or_init(|| {
        let sources = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let source = sources.path().join("static_exit.c");
        fs::write(
            &source,
            "void _start(void) {\n\
             \x20 __asm__ volatile(\"syscall\" : : \"a\"(231), \"D\"(7) : \"rcx\", \"r11\", \"memory\");\n\
             \x20 __builtin_unreachable();\n\
             }\n",
        )
        .expect("failed to write the static guest");
        compile_exec_guest("static_exit", &source, &["-static", "-nostdlib"])
    })
}

/// An exec of a statically linked program and a thread creation, which the
/// in-guest runtime cannot perform, end the run as Hermit's named policy
/// refusal (exit 122) on both in-guest backends, naming the call or the
/// process and the backend's reason. Neither may fail in the guest with an
/// error Linux never returns for it, or end the run with no reason
/// (liteinst) or as missing LiteInst statistics (in-guest-trap), because the
/// fail-closed exit runs inside the guest process. The shell runs the static
/// program in a forked child, which execs it, and the shell does not go on.
#[test]
fn liteinst_in_guest_refuses_a_static_exec_and_thread_creation_by_name() {
    let _guard = hermit_run_guard();
    let static_exec = format!("{}; echo after", static_exit_guest().display());
    let cases: [(&str, &[&str], &str, &str); 2] = [
        (
            "/bin/sh",
            &["-c", &static_exec],
            // The runtime refuses it before the exec, or the launcher at it.
            "refuse",
            "the new image has no program interpreter (PT_INTERP)",
        ),
        (
            "/usr/bin/python3",
            &[
                "-I",
                "-B",
                "-c",
                "import threading; t = threading.Thread(target=print); t.start(); t.join()",
            ],
            "refuses this run: clone",
            "this run does not admit guest threads",
        ),
    ];
    for backend in ["liteinst", "in-guest-trap"] {
        for (program, args, refusal, reason) in cases {
            let output = super::hermit_test::hermit_output(
                "hermit run",
                Command::new(hermit_binary())
                    .args(["--log=error", "--backend", backend, "run"])
                    .args(["--max-timeslice=disabled", "--strict", "--base-env=minimal"])
                    .arg("--")
                    .arg(program)
                    .args(args)
                    .env_remove("REVERIE_LITEINST_SITE_PATCHING")
                    .stdin(Stdio::null()),
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
                "{backend} {program}: {stderr}"
            );
            assert!(
                stderr.contains("HERMIT_POLICY_REFUSAL class=policy-refusal"),
                "{backend} {program}: {stderr}"
            );
            assert!(
                stderr.contains(&format!("--backend={backend} (")) && stderr.contains(refusal),
                "{backend} {program}: {stderr}"
            );
            assert!(stderr.contains(reason), "{backend} {program}: {stderr}");
            assert!(
                output.stdout.is_empty(),
                "{backend} {program}: the guest went on: {output:?}"
            );
            assert!(
                !stderr.contains("exited without deregistering")
                    && !stderr.contains("no guest process reported LiteInst statistics"),
                "{backend} {program}: {stderr}"
            );
        }
    }
}

/// The epoch the mode probe's runs use.
const MODE_PROBE_EPOCH: &str = "2026-01-01T00:00:00Z";

/// `tests/fixtures/liteinst_mode_probe.c`: reports whether the runtime of its
/// own process image patched a syscall site in that image's text, by
/// comparing the bytes of its one syscall function before and after calling
/// through it. It reads no runtime state, configuration or clock.
fn mode_probe() -> &'static Path {
    MODE_PROBE.get_or_init(|| {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let build_root = process_build_root("liteinst-mode-probe");
        fs::create_dir_all(&build_root).expect("failed to create the mode probe directory");
        let probe = build_root.join("liteinst_mode_probe");
        let compiled = Command::new("cc")
            .args(["-O2", "-Wall", "-Wextra", "-Werror"])
            .arg(fixtures.join("liteinst_mode_probe.c"))
            .arg("-o")
            .arg(&probe)
            .output()
            .expect("failed to compile the mode probe");
        assert!(compiled.status.success(), "{compiled:?}");
        probe
    })
}

/// Runs the mode probe as the first image under `backend`, strict, with the
/// timer off and the mode probe's epoch; `tag` is the probe's one argument.
fn run_mode_probe(backend: &str, tag: &str) -> Output {
    let mut command = Command::new(hermit_binary());
    command
        .args(["--log=error", "--backend", backend, "run"])
        .args(["--max-timeslice=disabled", "--strict", "--base-env=minimal"])
        .arg("--")
        .arg(mode_probe())
        .arg(tag)
        .env("HERMIT_EPOCH", MODE_PROBE_EPOCH)
        .env_remove("REVERIE_LITEINST_SITE_PATCHING")
        .stdin(Stdio::null());
    super::hermit_test::hermit_output("hermit run", &mut command)
}

/// The mode probe's controls, each the run's only image: under
/// `--backend=liteinst` (site patching on) its syscall site is patched, which
/// shows the site is patchable; under `--backend=in-guest-trap` (patching off)
/// it is not. An unpatchable site fails this test; it never skips.
#[test]
fn the_mode_probe_sees_patching_under_liteinst_and_none_under_in_guest_trap() {
    let _guard = hermit_run_guard();
    for (backend, expected) in [
        ("liteinst", "root patched\n"),
        ("in-guest-trap", "root unpatched\n"),
    ] {
        let output = run_mode_probe(backend, "root");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{backend}: {:?}: {stderr}",
            output.status
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "{backend}: {stderr}"
        );
    }
}

/// A shared library's constructor runs before the in-guest runtime's and can
/// change the environment the runtime used to read its settings from. Under
/// `--backend=in-guest-trap` Hermit's site-patching selection (off) and the
/// statistics coordinator now travel in the sealed bootstrap, which the
/// runtime prefers and guest code cannot change. So no constructor turns
/// patching back on or statistics off: one that sets
/// REVERIE_LITEINST_SITE_PATCHING=1, one that removes it, one that sets it to
/// 1 while the library's interposed `getenv` sets it back to 0 (the runtime
/// no longer asks `getenv`, so nothing is restored), and one that removes the
/// statistics variable each reach `main`. The run passes in-guest-trap's
/// postcondition, which refuses any patched syscall site, so patching stayed
/// off. Each image's own check (`in_guest_site_patching`) still refuses a
/// runtime that captured patching on. Before, the guest saw the variable, and
/// these constructors could flip it, which Hermit refused only afterwards.
/// Controls: under liteinst, which takes the selection from the environment
/// because Hermit sets none, the restoring constructor still shows its
/// `getenv` put the variable back to 0 during startup, and the setting
/// constructor's 1 is honored.
#[test]
fn in_guest_trap_keeps_site_patching_off_whatever_a_guest_library_does() {
    let _guard = hermit_run_guard();
    for (mode, restored, seen) in [
        ("none", 0, "(unset)"),
        ("no-stats", 0, "(unset)"),
        ("set", 0, "1"),
        ("unset", 0, "(unset)"),
        ("set-then-restore", 0, "1"),
    ] {
        let output = run_constructor_mutation_guest("in-guest-trap", mode);
        assert!(output.status.success(), "{mode}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!(
                "main ran; constructor {mode}; restored {restored}; \
                 REVERIE_LITEINST_SITE_PATCHING={seen}\n"
            ),
            "{mode}"
        );
    }
    let restored = run_constructor_mutation_guest("liteinst", "set-then-restore");
    assert!(restored.status.success(), "{restored:?}");
    assert_eq!(
        String::from_utf8_lossy(&restored.stdout),
        "main ran; constructor set-then-restore; restored 1; REVERIE_LITEINST_SITE_PATCHING=0\n"
    );
    let liteinst = run_constructor_mutation_guest("liteinst", "set");
    assert!(liteinst.status.success(), "{liteinst:?}");
    assert_eq!(
        String::from_utf8_lossy(&liteinst.stdout),
        "main ran; constructor set; restored 0; REVERIE_LITEINST_SITE_PATCHING=1\n"
    );
}

fn userfaultfd_guest() -> &'static Path {
    USERFAULTFD_GUEST.get_or_init(|| {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli should be inside the repository");
        let build_root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("liteinst-advanced");
        fs::create_dir_all(&build_root).expect("failed to create LiteInst guest directory");
        let guest = build_root.join("userfaultfd_self_service");
        let output = Command::new("cc")
            .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
            .arg(repository.join("tests/c/userfaultfd_self_service.c"))
            .arg("-o")
            .arg(&guest)
            .output()
            .expect("failed to compile the userfaultfd guest");
        assert!(
            output.status.success(),
            "tests/c/userfaultfd_self_service.c compilation failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        guest
    })
}

/// Coord ruling D.2: userfaultfd stays supported under in-guest LiteInst,
/// whose exits hold the schedule until they are physically complete. One
/// process serves its own faults from one thread (tests/c/
/// userfaultfd_self_service.c, which c-programs.yaml runs on ptrace): it
/// resolves its registered pages ahead of use with `UFFDIO_COPY`, reads them,
/// and exits still registered. The run completes, matches under strict
/// verification, and prints what the pages hold. Skipped, with the reason
/// printed, where the kernel refuses an unprivileged userfaultfd.
#[test]
fn liteinst_in_guest_serves_its_own_userfaultfd_and_exits_registered() {
    // Skip only when the host itself refuses an unprivileged userfaultfd, so
    // a backend failure can never pass as an unavailable host.
    let native =
        super::hermit_test::hermit_output("hermit run", &mut Command::new(userfaultfd_guest()));
    let native_stdout = String::from_utf8_lossy(&native.stdout);
    assert!(native.status.success(), "native run failed: {native:?}");
    if let Some(reason) = native_stdout.strip_prefix("userfaultfd-unavailable ") {
        eprintln!(
            "skipping: this host refuses an unprivileged userfaultfd ({})",
            reason.trim()
        );
        return;
    }
    assert_eq!(native_stdout, "userfaultfd-served pages=2 sum=798720\n");
    let _guard = hermit_run_guard();
    let output = super::hermit_test::hermit_output(
        "hermit run",
        liteinst_command("info")
            .args(["--verify", "--verify-strict"])
            .arg("--")
            .arg(userfaultfd_guest())
            .stdin(Stdio::null()),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status,
    );
    assert_eq!(
        stdout, "userfaultfd-served pages=2 sum=798720\n",
        "{stderr}"
    );
    assert!(
        stderr.contains("Success: deterministic. Determinism verified."),
        "{stderr}"
    );
    assert!(stderr.contains("bitwise parity established"), "{stderr}");
    assert_in_guest_selected(&stderr);
}

/// Coord ruling A: a guest that holds a FUSE device could be the server
/// another guest's exit-time flush waits for, which can never be answered
/// while Hermit holds every turn until that exit completes. In-guest LiteInst
/// refuses the open by name, before the guest's next line runs; ptrace runs
/// the same program. Skipped, with the reason printed, without /dev/fuse.
#[test]
fn liteinst_in_guest_refuses_a_guest_that_opens_dev_fuse() {
    if let Err(error) = fs::File::open("/dev/fuse") {
        eprintln!("skipping: /dev/fuse cannot be opened on this host ({error})");
        return;
    }
    let _guard = hermit_run_guard();
    let output = liteinst_command("info")
        .args(["--", "/bin/sh", "-c", ": < /dev/fuse; echo opened"])
        .stdin(Stdio::null())
        .output()
        .expect("failed to run Hermit LiteInst");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(!stdout.contains("opened"), "{stdout}");
    // Detcore names the capability; the in-guest runtime adds the backend.
    assert!(
        stderr.contains("refusing a guest that holds a FUSE device (/dev/fuse)"),
        "{stderr}"
    );
    assert!(
        stderr.contains("this backend completes process exits asynchronously"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "in-guest LiteInst (--backend=liteinst or --backend=in-guest-trap) cannot run \
             this program; run it with --backend=ptrace."
        ),
        "{stderr}"
    );
    assert_in_guest_selected(&stderr);

    // ptrace runs the same program: the refusal is in-guest LiteInst's.
    let output = super::hermit_test::hermit_output(
        "hermit run",
        Command::new(hermit_binary())
            .args(["--log=info", "run", "--strict", "--"])
            .args(["/bin/sh", "-c", ": < /dev/fuse; echo opened"])
            .stdin(Stdio::null()),
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "opened\n");
}

/// The other half of ruling A: a plain file on a FUSE filesystem is not
/// refused. Its server is outside the guest set, so no exit waits for a guest.
/// Uses the first regular file at the root of a FUSE mount this host has;
/// skipped, with the reason printed, on a host with none.
#[test]
fn liteinst_in_guest_reads_a_plain_file_on_a_fuse_filesystem() {
    let mounts = fs::read_to_string("/proc/self/mounts").expect("reading /proc/self/mounts");
    let file = mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let mount = fields.nth(1)?;
            let kind = fields.next()?;
            (kind.starts_with("fuse") && kind != "fusectl").then(|| PathBuf::from(mount))
        })
        .find_map(|mount| {
            fs::read_dir(&mount).ok()?.flatten().find_map(|entry| {
                let path = entry.path();
                let metadata = fs::metadata(&path).ok()?;
                (metadata.is_file() && metadata.len() > 0 && fs::File::open(&path).is_ok())
                    .then_some(path)
            })
        });
    let Some(file) = file else {
        eprintln!("skipping: this host has no readable regular file at a FUSE mount's root");
        return;
    };
    let mut expected = vec![0u8; 16];
    let read = fs::File::open(&file)
        .and_then(|mut opened| opened.read(&mut expected))
        .expect("reading the FUSE file natively");
    expected.truncate(read);
    let _guard = hermit_run_guard();
    let output = super::hermit_test::hermit_output(
        "hermit run",
        liteinst_command("info")
            .args(["--", "/usr/bin/head", "-c", "16"])
            .arg(&file)
            .stdin(Stdio::null()),
    );
    let output = assert_liteinst_in_guest_output(output);
    assert_eq!(output.stdout, expected, "{}", file.display());
}

/// Compiles `tests/c/<name>.c` once into this test process's private directory.
/// Nextest processes must not replace the executable another test is running.
fn c_guest(cell: &'static OnceLock<PathBuf>, name: &str) -> &'static Path {
    cell.get_or_init(|| {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli should be inside the repository");
        let build_root = process_build_root("liteinst-advanced");
        fs::create_dir_all(&build_root).expect("failed to create LiteInst guest directory");
        let guest = build_root.join(name);
        let source = repository.join(format!("tests/c/{name}.c"));
        let output = Command::new("cc")
            .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
            .arg(&source)
            .arg("-o")
            .arg(&guest)
            .output()
            .expect("failed to run cc");
        assert!(
            output.status.success(),
            "{} compilation failed:\nstdout:\n{}\nstderr:\n{}",
            source.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        guest
    })
}

/// The C3.5 auto-reap and SIGCHLD cases (dev-hermit
/// ai_docs/transient/liteinst-inguest-exit-control-design-20261006.md,
/// "Evidence planned"), under strict verification on ptrace and on in-guest
/// LiteInst, whose exits hold the schedule until they are physically
/// complete. The parent blocks SIGCHLD and learns of each exit from EOF on a
/// pipe the child held. Every run is checked against Linux's output, per
/// backend; the two backends print the same lines in the first two modes and
/// differ, by one named LiteInst deviation, in the third:
///
/// - SA_NOCLDWAIT: wait reports ECHILD (auto-reaped) and SIGCHLD is pending,
///   as on Linux, on both backends.
/// - a raw exit system call: SIGCHLD is pending and wait returns status 7, as
///   on Linux, on both backends.
/// - SIGCHLD ignored: wait reports ECHILD, as on Linux. Linux sends no
///   SIGCHLD to a parent that ignores it (`do_notify_parent`), so nothing is
///   pending. ptrace prints that since SIGCHLD Phase A; in-guest LiteInst
///   still leaves SIGCHLD pending, a known deviation pinned at its current
///   value (dev-hermit
///   ignored/parity-green-issues/liteinst-sigign-sigchld-pending.md). This
///   mode is not a parity check; the name predates it.
#[test]
fn liteinst_in_guest_exit_reaping_matches_ptrace() {
    let _guard = hermit_run_guard();
    let guest = c_guest(&EXIT_REAPING_GUEST, "exit_reaping_probe");
    // Each backend's expected SIGCHLD-pending value, which is Linux's (the
    // fixture's header) except where a backend's deviation is named.
    //
    // sigign: Linux sends no SIGCHLD when the parent explicitly ignores it,
    // even while it is blocked (do_notify_parent sets sig = 0), so nothing is
    // pending. ptrace matches Linux since SIGCHLD Phase A stopped its
    // scheduler sending a synthetic SIGCHLD there. In-guest LiteInst still
    // leaves SIGCHLD pending: a known deviation, dev-hermit
    // ignored/parity-green-issues/liteinst-sigign-sigchld-pending.md. It is
    // pinned at its current value, which is what this test enforced before
    // through ptrace's (then equally wrong) output.
    for (mode, ptrace_pending, liteinst_pending, wait, status) in [
        ("sigign", "0", "1", "ECHILD", -1),
        ("nocldwait", "1", "1", "ECHILD", -1),
        ("rawexit", "1", "1", "child", 7),
    ] {
        let mut outputs = Vec::new();
        for backend in ["ptrace", "liteinst"] {
            let pending = if backend == "ptrace" {
                ptrace_pending
            } else {
                liteinst_pending
            };
            let mut command = Command::new(hermit_binary());
            command.args(["--log=info", "--backend", backend, "run"]);
            if backend == "liteinst" {
                command.arg("--max-timeslice=disabled");
            }
            let output = super::hermit_test::hermit_output(
                "hermit run",
                command
                    .args(["--strict", "--verify", "--verify-strict", "--"])
                    .arg(guest)
                    .arg(mode)
                    .stdin(Stdio::null()),
            );
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "{backend} {mode}: status={:?}\nstdout={stdout}\nstderr={stderr}",
                output.status
            );
            assert!(
                stderr.contains("bitwise parity established"),
                "{backend} {mode}: {stderr}"
            );
            let lines: Vec<&str> = stdout.lines().collect();
            assert_eq!(lines.len(), 3, "{backend} {mode}: {stdout}");
            for (round, line) in lines.iter().enumerate() {
                let prefix = format!("{mode} round={round} read=0 sigchld_pending=");
                let suffix = format!(" wait={wait} status={status}");
                assert!(
                    line.starts_with(&prefix) && line.ends_with(&suffix),
                    "{backend} {mode}: {line}"
                );
                assert_eq!(
                    *line,
                    format!("{prefix}{pending}{suffix}"),
                    "{backend} {mode}"
                );
            }
            outputs.push(stdout);
        }
        if ptrace_pending == liteinst_pending {
            assert_eq!(
                outputs[0], outputs[1],
                "{mode}: ptrace and in-guest LiteInst differ"
            );
        }
    }
}

/// What `self_signal_death_probe children` prints, as Linux runs it: six
/// children end themselves with a signal they send themselves, and three send
/// themselves one that does not end them (blocked, then two ignored) and exit.
const SELF_SIGNAL_DEATH_CHILDREN: &str = "abort: signal 6\n\
    raise-sigterm: signal 15\n\
    kill-sigkill: signal 9\n\
    tgkill-sigusr1: signal 10\n\
    tkill-sigquit: signal 3\n\
    raise-sigtrap: signal 5\n\
    blocked-sigusr2: exit 3\n\
    ignored-sigusr2: exit 4\n\
    ignored-sigtrap: exit 5\n";

/// One in-guest run of `self_signal_death_probe` (`tests/c`) under `backend`,
/// at log level `info`, with `extra` run options.
fn run_self_signal_death_probe(backend: &str, extra: &[&str], mode: &str) -> Output {
    let guest = c_guest(&SELF_SIGNAL_DEATH_GUEST, "self_signal_death_probe");
    super::hermit_test::hermit_output(
        "hermit run",
        Command::new(hermit_binary())
            .args(["--log=info", "--backend", backend, "run"])
            .args([
                "--max-timeslice=disabled",
                "--strict",
                "--base-env=minimal",
                "--mount=type=tmpfs,target=/test",
                "--workdir=/test",
            ])
            .args(extra)
            .arg("--")
            .arg(guest)
            .arg(mode)
            .stdin(Stdio::null()),
    )
}

/// A process that ends itself with a signal it sends itself (`abort`, `raise`,
/// `kill` of its own pid, raw `tgkill` and `tkill` of its own thread) dies at
/// a point of its own program order, in its own turn. The in-guest runtime
/// runs the Tool's signal and exit callbacks before sending such a signal, so
/// the process deregisters, and reports its statistics, before it dies, as
/// for an exit. Before, it died without deregistering: Detcore recorded a
/// determinism loss ("process N exited without deregistering; its exit was
/// not scheduled"), and `--backend=in-guest-trap` refused every run because
/// no process had reported LiteInst statistics. That ended the verify cells
/// of every program that aborts (the sigtimedwait tests and ruby, whose
/// signal-handler installs in-guest LiteInst refuses) with that loss instead
/// of the program's own status.
///
/// Both in-guest backends must now verify the probe, print what Linux prints,
/// and record no loss. The three control children prove the prediction is
/// not "every self-sent signal": a blocked and an ignored signal leave the
/// child running to its own exit code. The SIGTRAP child's death is judged by
/// its own action (the default), not by the handler LiteInst installs for
/// SIGTRAP to route its own breakpoints (on `liteinst`; `in-guest-trap`, with
/// site patching off, installs none): before Reverie judged it so, that
/// child still died without deregistering.
#[test]
fn liteinst_in_guest_self_signal_deaths_are_scheduled_and_verify() {
    let _guard = hermit_run_guard();
    for (backend, selected) in [
        ("liteinst", IN_GUEST_SELECTED),
        ("in-guest-trap", IN_GUEST_TRAP_SELECTED),
    ] {
        let output =
            run_self_signal_death_probe(backend, &["--verify", "--verify-strict"], "children");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{backend}: status={:?}\nstdout={stdout}\nstderr={stderr}",
            output.status
        );
        assert!(
            stderr.lines().any(|line| line == selected),
            "{backend}: {stderr}"
        );
        assert_eq!(stdout, SELF_SIGNAL_DEATH_CHILDREN, "{backend}");
        assert!(
            stderr.contains("Determinism verified"),
            "{backend}: {stderr}"
        );
        assert!(!stderr.contains("determinism loss"), "{backend}: {stderr}");
        assert!(
            !stderr.contains("exited without deregistering"),
            "{backend}: {stderr}"
        );
    }
}

/// A root process that aborts ends the run with its own status, SIGABRT, on
/// both in-guest backends, and verification refuses it for that status,
/// as on ptrace: never for a recorded determinism loss, and never, under
/// `--backend=in-guest-trap`, because no process reported LiteInst statistics
/// (which is what both did before the runtime ran the exit callbacks of a
/// process that ends itself with a signal).
#[test]
fn liteinst_in_guest_a_root_that_aborts_ends_with_its_own_status() {
    let _guard = hermit_run_guard();
    for backend in ["liteinst", "in-guest-trap"] {
        let output = run_self_signal_death_probe(backend, &[], "root-abort");
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Hermit ends itself with the signal that ended its guest.
        assert_eq!(
            output.status.signal(),
            Some(libc::SIGABRT),
            "{backend}: status={:?}\n{stderr}",
            output.status
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "root aborts\n");
        assert!(
            !stderr.contains("no guest process reported LiteInst statistics"),
            "{backend}: {stderr}"
        );

        let output =
            run_self_signal_death_probe(backend, &["--verify", "--verify-strict"], "root-abort");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{backend}: {stderr}");
        assert!(
            stderr.contains("First run during --verify terminated by signal 6 (SIGABRT)"),
            "{backend}: {stderr}"
        );
        assert!(!stderr.contains("determinism loss"), "{backend}: {stderr}");
        assert!(
            !stderr.contains("no guest process reported LiteInst statistics"),
            "{backend}: {stderr}"
        );
    }
}

/// The self-signal contract excludes the runtime-owned SIGSEGV and SIGSYS
/// handlers. Run both excluded cases on both in-guest backends: a parent's
/// normal exit must not hide its child's missing exit callbacks or allow
/// strict verification to report a match.
#[test]
fn liteinst_in_guest_runtime_owned_self_signals_refuse_verification() {
    let _guard = hermit_run_guard();
    for backend in ["liteinst", "in-guest-trap"] {
        for mode in ["excluded-sigsegv", "excluded-sigsys"] {
            let output =
                run_self_signal_death_probe(backend, &["--verify", "--verify-strict"], mode);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success(),
                "{backend} {mode}: verification matched: {stderr}"
            );
            assert!(
                stderr.contains("run 1: determinism loss recorded: process ")
                    && stderr.contains(" exited without deregistering; its exit was not scheduled"),
                "{backend} {mode}: {stderr}"
            );
            assert!(
                !stderr.contains("Determinism verified"),
                "{backend} {mode}: {stderr}"
            );
        }
    }
}

/// The send calls `reserved_signal_send_probe` (`tests/c`) makes, in its
/// order, and the three signals the in-guest runtime may keep for itself with
/// their numbers ([`reserved_under`] says which it keeps on each backend).
const RESERVED_SEND_CALLS: [&str; 6] = [
    "kill",
    "tkill",
    "tgkill",
    "rt_sigqueueinfo",
    "rt_tgsigqueueinfo",
    "pidfd_send_signal",
];
const RESERVED_SIGNALS: [(&str, i32); 3] = [
    ("SIGSYS", libc::SIGSYS),
    ("SIGSEGV", libc::SIGSEGV),
    ("SIGTRAP", libc::SIGTRAP),
];
/// The signals of [`RESERVED_SIGNALS`] the in-guest runtime keeps for itself
/// under `backend`, Hermit's default route: SIGSYS and SIGSEGV (a default
/// run traps instructions) on both in-guest backends, and SIGTRAP only on
/// `liteinst`, whose site patching installs LiteInst's guard router;
/// `in-guest-trap` runs with site patching off and no router, so SIGTRAP is
/// the guest's (A5 step 3c slice 0c). None under ptrace.
fn reserved_under(backend: &str) -> &'static [i32] {
    match backend {
        "liteinst" => &[libc::SIGSYS, libc::SIGSEGV, libc::SIGTRAP],
        "in-guest-trap" => &[libc::SIGSYS, libc::SIGSEGV],
        "ptrace" => &[],
        other => panic!("no reserved set for backend {other}"),
    }
}

/// The signals of [`RESERVED_SIGNALS`] that `backend` neither keeps nor can
/// schedule the death of when another process sends one: on `in-guest-trap`,
/// SIGTRAP. It is delivered as on Linux and its default action kills the
/// child, but an in-guest process killed by another process's signal dies
/// before its runtime can deregister it, which Detcore records as a
/// determinism loss ("exited without deregistering"), as it does for any
/// other default-fatal signal such as SIGTERM, until the death commit of
/// design section 16.12 (A5 step 3c). Under ptrace the tracer observes the
/// death, and `liteinst` keeps all three.
fn unscheduled_deaths_under(backend: &str) -> &'static [i32] {
    match backend {
        "in-guest-trap" => &[libc::SIGTRAP],
        _ => &[],
    }
}

/// The entries of [`RESERVED_SIGNALS`] whose number `keep` accepts.
fn signals_where(keep: impl Fn(i32) -> bool) -> Vec<(&'static str, i32)> {
    RESERVED_SIGNALS
        .into_iter()
        .filter(|&(_, number)| keep(number))
        .collect()
}

/// The arming calls `reserved_signal_send_probe armings` makes for each
/// reserved signal, in its order, with the call each one's WARN names.
const RESERVED_ARMINGS: [(&str, &str); 5] = [
    ("fcntl(F_SETSIG)", "fcntl(F_SETSIG)"),
    ("timer_create(SIGEV_SIGNAL)", "timer_create"),
    ("timer_create(SIGEV_THREAD)", "timer_create"),
    ("timer_create(SIGEV_THREAD_ID)", "timer_create"),
    ("prctl(PR_SET_PDEATHSIG)", "prctl(PR_SET_PDEATHSIG)"),
];

/// What `reserved_signal_send_probe sends` prints for `signals`. On Linux each
/// send succeeds and kills the child with its signal. A send of a signal in
/// `reserved` is refused: it returns EPERM and the child exits 0. Under ptrace,
/// whose reserved set is empty, each send succeeds and kills the child as on
/// Linux, SIGTRAP included: since Reverie a8e9d1d52b31 the ptrace backend
/// delivers a sender-coded SIGTRAP that reaches an ordinary signal-delivery
/// stop instead of dropping it (it dropped it before, and the child exited 0).
/// https://github.com/rrnewton/hermit/issues/4555 stays open for the
/// injection windows that can still drop one under `--chaos`; this probe's
/// plain runs, under `--max-timeslice=disabled`, do not meet them.
fn reserved_sends_expected(signals: &[(&str, i32)], reserved: &[i32]) -> String {
    let mut expected = String::new();
    for call in RESERVED_SEND_CALLS {
        for &(name, number) in signals {
            expected.push_str(&if reserved.contains(&number) {
                format!("{call} {name}: rc=-1 errno=EPERM child=exit 0\n")
            } else {
                format!("{call} {name}: rc=0 errno=0 child=signal {number}\n")
            });
        }
    }
    expected
}

/// What `reserved_signal_send_probe exited` prints, on Linux and on every
/// backend: a zombie child still takes each signal (0) and a reaped one is
/// gone (ESRCH), whatever the call. A target with no live thread is never a
/// reserved-signal refusal.
fn reserved_exited_expected() -> String {
    let mut expected = String::new();
    for (state, answer) in [("zombie", "rc=0 errno=0"), ("reaped", "rc=-1 errno=ESRCH")] {
        let mut sends = String::new();
        for call in RESERVED_SEND_CALLS {
            for (name, _) in RESERVED_SIGNALS {
                sends.push_str(&format!("{state} {call} {name}: {answer}\n"));
            }
        }
        // The zombie is reaped after its sends, the other child before.
        if state == "zombie" {
            expected.push_str(&sends);
            expected.push_str("zombie child=exit 7\n");
        } else {
            expected.push_str("reaped child=exit 7\n");
            expected.push_str(&sends);
        }
    }
    expected
}

/// What `reserved_signal_send_probe siginfo` prints, on Linux and on every
/// backend: each reserved signal sent with a siginfo Linux refuses before any
/// permission check gets that answer, never a reserved-signal refusal: EFAULT
/// for an unmapped siginfo, E2BIG for an unknown layout with a nonzero
/// expansion byte, and, for pidfd_send_signal, EINVAL when si_signo is not
/// the call's signal. The child is sent nothing and exits 0.
fn reserved_siginfo_expected() -> String {
    let mut expected = String::new();
    for (name, _) in RESERVED_SIGNALS {
        for (case, calls, answer) in [
            (
                "unmapped",
                &["rt_sigqueueinfo", "rt_tgsigqueueinfo", "pidfd_send_signal"][..],
                "EFAULT",
            ),
            (
                "expansion",
                &["rt_sigqueueinfo", "rt_tgsigqueueinfo", "pidfd_send_signal"][..],
                "E2BIG",
            ),
            ("mismatched", &["pidfd_send_signal"][..], "EINVAL"),
        ] {
            for call in calls {
                expected.push_str(&format!(
                    "siginfo {case} {call} {name}: rc=-1 errno={answer}\n"
                ));
            }
        }
    }
    expected.push_str("siginfo child=exit 0\n");
    expected
}

/// What `reserved_signal_send_probe tail` prints for `signals`. A siginfo 8
/// bytes below the top of the address space, and one of a layout Linux does not
/// know whose expansion lies on an unmapped page, are EFAULT everywhere: their
/// copy fails before any permission check. One of a layout Linux knows
/// (SI_QUEUE) with the same placement copies, since Linux never reads that
/// expansion: natively the send kills the child, and for a signal in `reserved`
/// it is the reserved-signal EPERM and the child exits 0.
fn reserved_tail_expected(signals: &[(&str, i32)], reserved: &[i32]) -> String {
    let mut expected = String::new();
    for case in ["top", "known", "unknown"] {
        for call in ["rt_sigqueueinfo", "rt_tgsigqueueinfo", "pidfd_send_signal"] {
            for &(name, number) in signals {
                let answer = match case {
                    "known" if reserved.contains(&number) => {
                        "rc=-1 errno=EPERM child=exit 0".to_string()
                    }
                    "known" => format!("rc=0 errno=0 child=signal {number}"),
                    _ => "rc=-1 errno=EFAULT child=exit 0".to_string(),
                };
                expected.push_str(&format!("tail {case} {call} {name}: {answer}\n"));
            }
        }
    }
    expected
}

/// What `reserved_signal_send_probe armings` prints. Each arming succeeds on
/// Linux and ptrace, and returns EPERM for a signal in `reserved`; the two
/// disarms succeed everywhere and leave no parent-death signal armed. Then the
/// answers Linux gives before it looks at the signal, which a refusal never
/// comes before: EBADF for F_SETSIG on a closed and on an O_PATH descriptor,
/// EINVAL for timer_create on an id with no clock and EOPNOTSUPP on a clock
/// without timers, that answer coming before the notification's, so it stands
/// with an invalid notification or a SIGEV_THREAD_ID thread outside the process
/// too. Under ptrace (`ptrace_ignores_timer_clocks`) the two plain timer_create
/// calls succeed instead and the two combined ones are the notification's
/// EINVAL: Detcore's virtual timers do not check the clock on any backend
/// (https://github.com/rrnewton/hermit/issues/4556), a deviation measured at
/// Hermit 1538d448 and unrelated to the reserved set, which ptrace does not
/// have; pinned here at its current value.
fn reserved_armings_expected(reserved: &[i32], ptrace_ignores_timer_clocks: bool) -> String {
    let mut expected = String::new();
    for (name, number) in RESERVED_SIGNALS {
        let answer = if reserved.contains(&number) {
            "rc=-1 errno=EPERM"
        } else {
            "rc=0 errno=0"
        };
        for (call, _) in RESERVED_ARMINGS {
            expected.push_str(&format!("{call} {name}: {answer}\n"));
        }
    }
    expected.push_str(
        "fcntl(F_SETSIG) 0: rc=0 errno=0\n\
         prctl(PR_SET_PDEATHSIG) 0: rc=0 errno=0\n\
         prctl(PR_GET_PDEATHSIG): rc=0 armed=0\n\
         fcntl(closed fd, F_SETSIG) SIGSEGV: rc=-1 errno=EBADF\n\
         fcntl(O_PATH fd, F_SETSIG) SIGSEGV: rc=-1 errno=EBADF\n",
    );
    if ptrace_ignores_timer_clocks {
        expected.push_str(
            "timer_create(clock 10, SIGEV_SIGNAL) SIGSEGV: rc=0 errno=0\n\
             timer_create(CLOCK_MONOTONIC_RAW, SIGEV_SIGNAL) SIGSEGV: rc=0 errno=0\n\
             timer_create(CLOCK_MONOTONIC_RAW, notify 99) SIGSEGV: rc=-1 errno=EINVAL\n\
             timer_create(CLOCK_MONOTONIC_RAW, SIGEV_THREAD_ID tid 1) SIGSEGV: rc=-1 errno=EINVAL\n",
        );
    } else {
        expected.push_str(
            "timer_create(clock 10, SIGEV_SIGNAL) SIGSEGV: rc=-1 errno=EINVAL\n\
             timer_create(CLOCK_MONOTONIC_RAW, SIGEV_SIGNAL) SIGSEGV: rc=-1 errno=EOPNOTSUPP\n\
             timer_create(CLOCK_MONOTONIC_RAW, notify 99) SIGSEGV: rc=-1 errno=EOPNOTSUPP\n\
             timer_create(CLOCK_MONOTONIC_RAW, SIGEV_THREAD_ID tid 1) SIGSEGV: rc=-1 errno=EOPNOTSUPP\n",
        );
    }
    expected
}

/// One run of `reserved_signal_send_probe` (`tests/c`) under `backend`, at log
/// level `info`, with `extra` run options.
fn run_reserved_signal_probe(backend: &str, extra: &[&str], mode: &str) -> Output {
    run_reserved_signal_probe_for(backend, extra, mode, &[])
}

/// [`run_reserved_signal_probe`] for the probe's `signals` only (names; all
/// three when empty).
fn run_reserved_signal_probe_for(
    backend: &str,
    extra: &[&str],
    mode: &str,
    signals: &[(&str, i32)],
) -> Output {
    let guest = c_guest(&RESERVED_SIGNAL_GUEST, "reserved_signal_send_probe");
    super::hermit_test::hermit_output(
        "hermit run",
        Command::new(hermit_binary())
            .args(["--log=info", "--backend", backend, "run"])
            .args([
                "--max-timeslice=disabled",
                "--strict",
                "--base-env=minimal",
                "--mount=type=tmpfs,target=/test",
                "--workdir=/test",
            ])
            .args(extra)
            .arg("--")
            .arg(guest)
            .arg(mode)
            .args(signals.iter().map(|(name, _)| *name))
            .stdin(Stdio::null()),
    )
}

/// Runs `mode` of `reserved_signal_send_probe` under `backend` twice: plainly,
/// which prints Detcore's WARNs on stderr (a --verify run keeps each run's log
/// for its comparison instead), and under `--verify --verify-strict`. Both
/// must print `expected` with no recorded determinism loss, and the verify run
/// must establish bitwise parity. Returns the plain run's stderr.
fn assert_reserved_probe_runs(backend: &str, mode: &str, expected: &str) -> String {
    assert_reserved_probe_runs_for(backend, &[], mode, &[], expected)
}

/// [`assert_reserved_probe_runs`] with `extra` run options, for the probe's
/// `signals` only (all three when empty).
fn assert_reserved_probe_runs_for(
    backend: &str,
    extra: &[&str],
    mode: &str,
    signals: &[(&str, i32)],
    expected: &str,
) -> String {
    let output = run_reserved_signal_probe_for(backend, extra, mode, signals);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "{backend} {mode}: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert_eq!(stdout, expected, "{backend} {mode}: {stderr}");
    assert!(
        !stderr.contains("determinism loss"),
        "{backend} {mode}: {stderr}"
    );

    let verify_options = [extra, &["--verify", "--verify-strict"]].concat();
    let verified = run_reserved_signal_probe_for(backend, &verify_options, mode, signals);
    let verified_stdout = String::from_utf8_lossy(&verified.stdout);
    let verified_stderr = String::from_utf8_lossy(&verified.stderr);
    assert!(
        verified.status.success(),
        "{backend} {mode} --verify: status={:?}\nstdout={verified_stdout}\nstderr={verified_stderr}",
        verified.status
    );
    assert_eq!(
        verified_stdout, expected,
        "{backend} {mode} --verify: {verified_stderr}"
    );
    assert!(
        verified_stderr.contains("Determinism verified")
            && verified_stderr.contains("bitwise parity established"),
        "{backend} {mode} --verify: {verified_stderr}"
    );
    assert!(
        !verified_stderr.contains("determinism loss"),
        "{backend} {mode} --verify: {verified_stderr}"
    );
    stderr
}

/// Runs `mode` of `reserved_signal_send_probe` for `signals` under `backend`,
/// whose sends of them each kill a child that dies unscheduled
/// ([`unscheduled_deaths_under`]): plainly, which must print `expected`
/// (Linux's answer) with no reserved-signal WARN and, since the run claims
/// determinism, end refused with exit 122 for that loss ("exited without
/// deregistering", https://github.com/rrnewton/hermit/issues/5459), and under
/// `--verify --verify-strict`, which must refuse the run for the recorded loss
/// and never report it verified. Returns the plain run's stderr.
fn assert_unscheduled_probe_deaths(
    backend: &str,
    mode: &str,
    signals: &[(&str, i32)],
    expected: &str,
) -> String {
    let output = run_reserved_signal_probe_for(backend, &[], mode, signals);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(
        output.status.code(),
        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        "{backend} {mode} {signals:?}: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    let loss = stderr
        .lines()
        .position(|line| {
            line.starts_with("determinism loss recorded: process ")
                && line.ends_with(" exited without deregistering; its exit was not scheduled")
        })
        .unwrap_or_else(|| panic!("{backend} {mode} {signals:?}: no loss line: {stderr}"));
    let class = stderr
        .lines()
        .position(|line| line == super::DETERMINISM_LOSS_REFUSAL_LINE)
        .unwrap_or_else(|| panic!("{backend} {mode} {signals:?}: no class line: {stderr}"));
    assert!(loss < class, "{backend} {mode} {signals:?}: {stderr}");
    assert_eq!(stdout, expected, "{backend} {mode} {signals:?}: {stderr}");
    assert!(
        !stderr.contains("HERMIT_RESERVED_SIGNAL"),
        "{backend} {mode} {signals:?}: {stderr}"
    );

    let verified =
        run_reserved_signal_probe_for(backend, &["--verify", "--verify-strict"], mode, signals);
    let verified_stderr = String::from_utf8_lossy(&verified.stderr);
    assert!(
        !verified.status.success(),
        "{backend} {mode} {signals:?} --verify: verification matched: {verified_stderr}"
    );
    assert!(
        verified_stderr.contains("run 1: determinism loss recorded: process ")
            && verified_stderr
                .contains(" exited without deregistering; its exit was not scheduled"),
        "{backend} {mode} {signals:?} --verify: {verified_stderr}"
    );
    assert!(
        !verified_stderr.contains("Determinism verified"),
        "{backend} {mode} {signals:?} --verify: {verified_stderr}"
    );
    assert_eq!(
        verified.status.code(),
        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        "{backend} {mode} {signals:?} --verify: {verified_stderr}"
    );
    assert!(
        verified_stderr
            .lines()
            .any(|line| line == super::DETERMINISM_LOSS_REFUSAL_LINE),
        "{backend} {mode} {signals:?} --verify: {verified_stderr}"
    );
    stderr
}

/// A5 step 3c slice 0a (design section 16.30,
/// <https://github.com/rrnewton/hermit/issues/4485>): the in-guest runtime keeps
/// SIGSYS, SIGSEGV (while it traps instructions, which a default run does)
/// and SIGTRAP (while LiteInst's guard router is installed, which is site
/// patching on: `liteinst`, not `in-guest-trap`, slice 0c) for itself
/// ([`reserved_under`]). A send of one to another live process
/// would run that process's runtime handler outside the schedule, so on both
/// in-guest backends Detcore refuses each with EPERM and a WARN naming the
/// call, the signal and the target, by every send call, and the child lives
/// on to its own exit. Arming one as a notification signal (`F_SETSIG`;
/// `timer_create` with `SIGEV_SIGNAL`, `SIGEV_THREAD` or `SIGEV_THREAD_ID`;
/// `PR_SET_PDEATHSIG`) is refused the same way, with a WARN per arming; a
/// disarm is not, and Linux's earlier answers (EBADF for the descriptor,
/// EINVAL or EOPNOTSUPP for the clock) come first. Both runs verify
/// bitwise. Under `in-guest-trap` a SIGTRAP from another process is
/// delivered and kills the child as on Linux, with no WARN, and the run is
/// then refused verification for that child's unscheduled death
/// ([`unscheduled_deaths_under`]), so its sends run apart from the refused
/// ones, which verify; arming SIGTRAP succeeds there and verifies. Each
/// backend's guest also reads its own SigCgt (`router` mode), which shows
/// SIGTRAP caught exactly where LiteInst installed its guard router: on
/// `liteinst`, not on `in-guest-trap`, ptrace or natively. The same guest
/// under ptrace, whose reserved set is empty, prints Linux's answers for its
/// sends, SIGTRAP from another process included (Reverie a8e9d1d52b31; see
/// `reserved_sends_expected`), keeps one named deviation from Linux for its
/// armings (see `reserved_armings_expected`), verifies bitwise, and Hermit
/// warns of nothing.
/// The loader route cannot run here (it needs a private musl runtime that no
/// validation node builds); its set is empty whatever its input, pinned by
/// `a_poisoned_reserved_signal_set_never_survives_preparation`.
#[test]
fn liteinst_in_guest_reserved_signal_sends_and_armings_are_refused() {
    let _guard = hermit_run_guard();
    // Linux's own answers on this host: every send kills the child with its
    // signal, so a signal a backend does not keep must print the same.
    let guest = c_guest(&RESERVED_SIGNAL_GUEST, "reserved_signal_send_probe");
    let native = Command::new(guest)
        .arg("sends")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the guest natively");
    assert!(native.status.success(), "{native:?}");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        reserved_sends_expected(&RESERVED_SIGNALS, &[]),
        "native"
    );
    let native = Command::new(guest)
        .arg("router")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the guest natively");
    assert!(native.status.success(), "{native:?}");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        "sigtrap caught: no\n",
        "native"
    );
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        // The runtime's real router state, read from inside the image: the
        // kernel's SigCgt has SIGTRAP only where LiteInst installed its guard
        // router (site patching on). A Reverie that installed it with
        // patching off again would show here (slice 0c).
        let caught = if reserved_under(backend).contains(&libc::SIGTRAP) {
            "yes"
        } else {
            "no"
        };
        assert_reserved_probe_runs(backend, "router", &format!("sigtrap caught: {caught}\n"));

        let reserved = reserved_under(backend);
        let unscheduled = unscheduled_deaths_under(backend);
        let refused = !reserved.is_empty();
        let ptrace = backend == "ptrace";
        let verifiable = signals_where(|number| !unscheduled.contains(&number));
        // All three, as the probe's default, where none dies unscheduled.
        let selected: &[(&str, i32)] = if unscheduled.is_empty() {
            &[]
        } else {
            &verifiable
        };
        let stderr = assert_reserved_probe_runs_for(
            backend,
            &[],
            "sends",
            selected,
            &reserved_sends_expected(&verifiable, reserved),
        );
        if refused {
            assert_eq!(
                stderr
                    .matches("HERMIT_RESERVED_SIGNAL_SEND_REFUSED ")
                    .count(),
                RESERVED_SEND_CALLS.len() * reserved.len(),
                "{backend}: {stderr}"
            );
            for (name, number) in RESERVED_SIGNALS {
                for call in RESERVED_SEND_CALLS {
                    let warning = format!(
                        "HERMIT_RESERVED_SIGNAL_SEND_REFUSED signum={number} ({name}) \
                         call={call} sender="
                    );
                    assert_eq!(
                        stderr.matches(&warning).count(),
                        usize::from(reserved.contains(&number)),
                        "{backend}: {warning}\n{stderr}"
                    );
                }
            }
        } else {
            assert!(
                !stderr.contains("HERMIT_RESERVED_SIGNAL"),
                "{backend}: {stderr}"
            );
        }
        if !unscheduled.is_empty() {
            let delivered = signals_where(|number| unscheduled.contains(&number));
            assert_unscheduled_probe_deaths(
                backend,
                "sends",
                &delivered,
                &reserved_sends_expected(&delivered, &[]),
            );
        }

        let stderr = assert_reserved_probe_runs(
            backend,
            "armings",
            &reserved_armings_expected(reserved, ptrace),
        );
        if refused {
            // One WARN per refused arming, none for a disarm, for a call
            // Linux answers first, or for a signal the backend does not keep.
            assert_eq!(
                stderr
                    .matches("HERMIT_RESERVED_SIGNAL_ARMING_REFUSED ")
                    .count(),
                RESERVED_ARMINGS.len() * reserved.len(),
                "{backend}: {stderr}"
            );
            for (name, number) in RESERVED_SIGNALS {
                for warned in ["fcntl(F_SETSIG)", "timer_create", "prctl(PR_SET_PDEATHSIG)"] {
                    let warning = format!(
                        "HERMIT_RESERVED_SIGNAL_ARMING_REFUSED signum={number} ({name}) \
                         call={warned} caller="
                    );
                    let times = if reserved.contains(&number) {
                        RESERVED_ARMINGS
                            .iter()
                            .filter(|(_, call)| *call == warned)
                            .count()
                    } else {
                        0
                    };
                    assert_eq!(
                        stderr.matches(&warning).count(),
                        times,
                        "{backend}: {warning}\n{stderr}"
                    );
                }
            }
        } else {
            assert!(
                !stderr.contains("HERMIT_RESERVED_SIGNAL"),
                "{backend}: {stderr}"
            );
        }
    }
}

/// A known difference, named in A5 step 3c slice 0c and failing closed: on
/// `--backend=liteinst` Hermit leaves `REVERIE_LITEINST_SITE_PATCHING` to the
/// guest's environment, so a guest that sets it to 0 runs images with no
/// guard router (SigCgt shows SIGTRAP not caught), while Hermit still
/// reserves SIGTRAP for the run. A SIGTRAP another process sends is then
/// refused with EPERM and a WARN where Linux would deliver it: an
/// over-refusal, never a missed reservation. Following each image's router
/// state needs target-image-scoped reservation, deferred to 3c.1's
/// published per-process state. Both runs verify bitwise.
#[test]
fn liteinst_in_guest_patching_off_by_environment_still_reserves_sigtrap() {
    let _guard = hermit_run_guard();
    let patching_off = ["--env", "REVERIE_LITEINST_SITE_PATCHING=0"];
    assert_reserved_probe_runs_for(
        "liteinst",
        &patching_off,
        "router",
        &[],
        "sigtrap caught: no\n",
    );
    let trap = signals_where(|number| number == libc::SIGTRAP);
    let stderr = assert_reserved_probe_runs_for(
        "liteinst",
        &patching_off,
        "sends",
        &trap,
        &reserved_sends_expected(&trap, &[libc::SIGTRAP]),
    );
    assert_eq!(
        stderr
            .matches("HERMIT_RESERVED_SIGNAL_SEND_REFUSED signum=5 (SIGTRAP) ")
            .count(),
        RESERVED_SEND_CALLS.len(),
        "{stderr}"
    );
}

/// A reserved signal sent to a process with no live thread is never refused:
/// to a zombie child every send call succeeds (0) and to a reaped child each
/// is ESRCH, as on Linux (`check_kill_permission` runs only once a task is
/// found, and a zombie still has one), on both in-guest backends and on
/// ptrace. The same guest runs natively first, so the expectation is
/// Linux's own answer on this host, not a constant only Hermit agrees with.
#[test]
fn liteinst_in_guest_reserved_sends_to_exited_targets_keep_linuxs_answers() {
    let _guard = hermit_run_guard();
    let expected = reserved_exited_expected();
    let guest = c_guest(&RESERVED_SIGNAL_GUEST, "reserved_signal_send_probe");
    let native = Command::new(guest)
        .arg("exited")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the guest natively");
    assert!(native.status.success(), "{native:?}");
    assert_eq!(String::from_utf8_lossy(&native.stdout), expected, "native");
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        let stderr = assert_reserved_probe_runs(backend, "exited", &expected);
        assert!(
            !stderr.contains("HERMIT_RESERVED_SIGNAL"),
            "{backend}: {stderr}"
        );
    }
}

/// A reserved signal sent with a siginfo that Linux refuses before any
/// permission check keeps Linux's answer, without a reserved-signal WARN, on
/// both in-guest backends and on ptrace: the copy of the siginfo from the
/// caller's memory (EFAULT for an unmapped one, E2BIG for an unknown layout
/// with a nonzero expansion byte) for `rt_sigqueueinfo`,
/// `rt_tgsigqueueinfo` and `pidfd_send_signal`, and pidfd's check that
/// si_signo is the call's signal (EINVAL). The copy follows Linux's order and
/// bounds (`tail`): a siginfo 8 bytes below the top of the address space is
/// EFAULT, and so is an unknown layout whose expansion is unmapped, while a
/// known layout with an unmapped expansion copies and reaches the
/// reserved-signal refusal on the in-guest backends (Linux's send
/// natively). Under ptrace, whose reserved set is empty, the top-of-space
/// sends are EFAULT (Detcore's siginfo read never runs past the end of the
/// address space; it panicked there before), and the first known-layout send
/// with an unmapped expansion stops the run by name, as it did before this
/// slice: ptrace's `rt_sigqueueinfo` decides from all 128 bytes, which it
/// cannot read (https://github.com/rrnewton/hermit/issues/4034). The guest
/// runs natively first, so the expectations are Linux's own answers on this
/// host.
#[test]
fn liteinst_in_guest_reserved_sends_keep_linuxs_siginfo_answers() {
    let _guard = hermit_run_guard();
    let expected = reserved_siginfo_expected();
    let guest = c_guest(&RESERVED_SIGNAL_GUEST, "reserved_signal_send_probe");
    let native = Command::new(guest)
        .arg("siginfo")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the guest natively");
    assert!(native.status.success(), "{native:?}");
    assert_eq!(String::from_utf8_lossy(&native.stdout), expected, "native");
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        let stderr = assert_reserved_probe_runs(backend, "siginfo", &expected);
        assert!(
            !stderr.contains("HERMIT_RESERVED_SIGNAL"),
            "{backend}: {stderr}"
        );
    }

    let native = Command::new(guest)
        .arg("tail")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the guest natively");
    assert!(native.status.success(), "{native:?}");
    let native_tail = reserved_tail_expected(&RESERVED_SIGNALS, &[]);
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        native_tail,
        "native"
    );
    for backend in ["liteinst", "in-guest-trap"] {
        let reserved = reserved_under(backend);
        let unscheduled = unscheduled_deaths_under(backend);
        let verifiable = signals_where(|number| !unscheduled.contains(&number));
        let selected: &[(&str, i32)] = if unscheduled.is_empty() {
            &[]
        } else {
            &verifiable
        };
        let stderr = assert_reserved_probe_runs_for(
            backend,
            &[],
            "tail",
            selected,
            &reserved_tail_expected(&verifiable, reserved),
        );
        // A WARN for each known-layout send it refuses, and none for a copy
        // that fails first or for a signal the backend does not keep.
        assert_eq!(
            stderr
                .matches("HERMIT_RESERVED_SIGNAL_SEND_REFUSED ")
                .count(),
            3 * reserved.len(),
            "{backend}: {stderr}"
        );
        if !unscheduled.is_empty() {
            // A known-layout send of a signal the backend does not keep is
            // delivered and kills the child, as natively.
            let delivered = signals_where(|number| unscheduled.contains(&number));
            assert_unscheduled_probe_deaths(
                backend,
                "tail",
                &delivered,
                &reserved_tail_expected(&delivered, &[]),
            );
        }
    }
    let output = run_reserved_signal_probe("ptrace", &[], "tail");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let top: String = native_tail
        .lines()
        .take_while(|line| line.starts_with("tail top "))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(top.lines().count(), 3 * RESERVED_SIGNALS.len());
    assert_eq!(
        output.status.code(),
        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        "ptrace tail: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert_eq!(stdout, top, "ptrace tail: {stderr}");
    assert!(
        stderr.contains("rt_sigqueueinfo with a siginfo_t at ")
            && stderr.contains("Hermit cannot read all 128 bytes of it to decide the call"),
        "ptrace tail: {stderr}"
    );
    assert!(!stderr.contains("panicked"), "ptrace tail: {stderr}");
    assert!(
        !stderr.contains("HERMIT_RESERVED_SIGNAL"),
        "ptrace tail: {stderr}"
    );
}

/// A reserved signal sent to a process group, by `kill(0)`, `kill(-pgrp)`,
/// `kill(-1)` or `pidfd_send_signal` with `PIDFD_SIGNAL_PROCESS_GROUP`, stays
/// refused by name exactly as before A5 step 3c slice 0a, on both in-guest
/// backends and on ptrace: Detcore models process-group membership but does not
/// yet deliver a group send to each member
/// (<https://github.com/facebookexperimental/hermit/issues/429>,
/// <https://github.com/rrnewton/hermit/issues/4108>), so a fail-closed run stops
/// with the policy-refusal status at the call. The reserved-signal EPERM is
/// not put in front of that stopping refusal, which would weaken it. These
/// modes run only under Hermit, never natively.
#[test]
fn liteinst_in_guest_reserved_group_sends_stay_refused_by_name() {
    let _guard = hermit_run_guard();
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        for (mode, refusal) in [
            (
                "group-kill0",
                "signal 31 to its own process group by kill is not supported",
            ),
            ("group-killpgid", "signal 31 to process group "),
            (
                "group-killall",
                "signal 31 to every process it may signal by kill is not supported",
            ),
            (
                "group-pidfd",
                "signal 31 by pidfd_send_signal with PIDFD_SIGNAL_PROCESS_GROUP is not supported",
            ),
        ] {
            let output = run_reserved_signal_probe(backend, &[], mode);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
                "{backend} {mode}: status={:?}\nstdout={stdout}\nstderr={stderr}",
                output.status
            );
            assert_eq!(stdout, "own group: yes\n", "{backend} {mode}: {stderr}");
            assert!(stderr.contains(refusal), "{backend} {mode}: {stderr}");
            assert!(
                !stderr.contains("HERMIT_RESERVED_SIGNAL"),
                "{backend} {mode}: {stderr}"
            );
        }
    }
}

/// The operations `host_timed_producer_probe fcntl` (`tests/c`) makes that
/// complete a host-timed signal producer, each of which both in-guest backends
/// refuse with EPERM and a WARN (A5 step 3c slice 0b, D28), with the call the
/// WARN names. Every other line of the probe prints Linux's answer on every
/// backend, among them every owner-setting form naming an owner that does
/// not exist (ESRCH), which completes nothing.
const PRODUCER_REFUSALS: [(&str, &str); 19] = [
    ("F_SETOWN(pid) on a socket", "fcntl(F_SETOWN)"),
    (
        "F_SETOWN_EX(F_OWNER_PID, pid) on a socket",
        "fcntl(F_SETOWN_EX)",
    ),
    (
        "F_SETOWN_EX(F_OWNER_TID, tid) on a socket",
        "fcntl(F_SETOWN_EX)",
    ),
    (
        "F_SETOWN_EX(F_OWNER_PGRP, pgrp) on a socket",
        "fcntl(F_SETOWN_EX)",
    ),
    ("ioctl(FIOSETOWN, pid) on a socket", "ioctl(FIOSETOWN)"),
    ("ioctl(SIOCSPGRP, pid) on a socket", "ioctl(SIOCSPGRP)"),
    ("F_SETOWN(-pgrp) on a socket", "fcntl(F_SETOWN)"),
    (
        "F_SETOWN(-child leading no group) on an O_ASYNC pipe",
        "fcntl(F_SETOWN)",
    ),
    ("F_SETOWN(pid) on an O_ASYNC pipe", "fcntl(F_SETOWN)"),
    (
        "F_SETOWN_EX(F_OWNER_PID, pid) on an O_ASYNC pipe",
        "fcntl(F_SETOWN_EX)",
    ),
    ("F_SETFL(O_ASYNC) on an owned pipe", "fcntl(F_SETFL)"),
    ("ioctl(FIOASYNC, 1) on an owned pipe", "ioctl(FIOASYNC)"),
    (
        "F_SETFL(O_ASYNC) through a duplicate of an owned pipe",
        "fcntl(F_SETFL)",
    ),
    (
        "F_SETOWN(pid) through a duplicate of an O_ASYNC pipe",
        "fcntl(F_SETOWN)",
    ),
    (
        "F_SETFL(O_ASYNC) in a fork child on its parent's owned pipe",
        "fcntl(F_SETFL)",
    ),
    (
        "F_SETOWN(own pid) in a fork child on its parent's O_ASYNC pipe",
        "fcntl(F_SETOWN)",
    ),
    ("F_SETLEASE(F_RDLCK) on a file", "fcntl(F_SETLEASE)"),
    ("F_SETLEASE(F_WRLCK) on a file", "fcntl(F_SETLEASE)"),
    ("F_NOTIFY(DN_MODIFY) on a directory", "fcntl(F_NOTIFY)"),
];

/// The parent-death signals `host_timed_producer_probe pdeathsig-arm` arms
/// that both in-guest backends refuse at arming (D28a): ones Detcore cannot
/// hold (SIGSTOP, SIGALRM, realtime signals). SIGUSR1, SIGUSR2 and 0 are held,
/// SIGKILL keeps the kernel's path and 65 is the kernel's EINVAL.
const PDEATHSIG_REFUSALS: [i32; 4] = [libc::SIGSTOP, libc::SIGALRM, 34, 64];

/// Runs `host_timed_producer_probe` natively in `mode`, from a fresh
/// directory, and returns what it prints: Linux's answers on this host.
fn native_producer_probe(mode: &str) -> String {
    let guest = c_guest(&HOST_TIMED_PRODUCER_GUEST, "host_timed_producer_probe");
    let cwd = process_build_root("host-timed-producer-native").join(mode);
    fs::create_dir_all(&cwd).expect("failed to create the native working directory");
    let native = Command::new(guest)
        .arg(mode)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the guest natively");
    assert!(native.status.success(), "native {mode}: {native:?}");
    String::from_utf8(native.stdout).expect("the probe prints ASCII")
}

/// One run of `host_timed_producer_probe` (`tests/c`) under `backend`, at log
/// level `info`, with `extra` run options and `setup` applied to the Hermit
/// command (its `pre_exec`, for what the launch inherits).
fn run_producer_probe(
    backend: &str,
    extra: &[&str],
    mode: &str,
    setup: impl FnOnce(&mut Command),
) -> Output {
    let guest = c_guest(&HOST_TIMED_PRODUCER_GUEST, "host_timed_producer_probe");
    let mut command = Command::new(hermit_binary());
    command
        .args(["--log=info", "--backend", backend, "run"])
        .args([
            "--max-timeslice=disabled",
            "--strict",
            "--base-env=minimal",
            "--mount=type=tmpfs,target=/test",
            "--workdir=/test",
        ])
        .args(extra)
        .arg("--")
        .arg(guest)
        .arg(mode)
        .stdin(Stdio::null());
    setup(&mut command);
    super::hermit_test::hermit_output("hermit run", &mut command)
}

/// Runs `mode` of `host_timed_producer_probe` under `backend` plainly, which
/// prints Detcore's WARNs on stderr, and under `--verify --verify-strict`.
/// Both must succeed, print `expected` and record no determinism loss, and
/// the verify run must establish bitwise parity. Returns the plain run's
/// stderr.
fn assert_producer_probe_runs(backend: &str, mode: &str, expected: &str) -> String {
    let output = run_producer_probe(backend, &[], mode, |_| {});
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "{backend} {mode}: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert_eq!(stdout, expected, "{backend} {mode}: {stderr}");
    assert!(
        !stderr.contains("determinism loss"),
        "{backend} {mode}: {stderr}"
    );
    let verified = run_producer_probe(backend, &["--verify", "--verify-strict"], mode, |_| {});
    let verified_stdout = String::from_utf8_lossy(&verified.stdout);
    let verified_stderr = String::from_utf8_lossy(&verified.stderr);
    assert!(
        verified.status.success(),
        "{backend} {mode} --verify: status={:?}\nstdout={verified_stdout}\nstderr={verified_stderr}",
        verified.status
    );
    assert_eq!(
        verified_stdout, expected,
        "{backend} {mode} --verify: {verified_stderr}"
    );
    assert!(
        verified_stderr.contains("Determinism verified")
            && verified_stderr.contains("bitwise parity established"),
        "{backend} {mode} --verify: {verified_stderr}"
    );
    stderr
}

/// `native` with each line whose operation is in `refused` answered
/// `rc=-1 errno=EPERM`, and each line in `after` answered with its given
/// result instead (the consequence of an earlier refusal).
fn with_refusals(native: &str, refused: &[&str], after: &[(&str, &str)]) -> String {
    native
        .lines()
        .map(|line| {
            let (what, answer) = line.split_once(": ").unwrap_or((line, ""));
            let answer = if refused.contains(&what) {
                "rc=-1 errno=EPERM"
            } else if let Some((_, result)) = after.iter().find(|(name, _)| *name == what) {
                result
            } else {
                answer
            };
            format!("{what}: {answer}\n")
        })
        .collect()
}

/// A5 step 3c slice 0b, D28 (design sections 16.30 and 18.16.5,
/// <https://github.com/rrnewton/hermit/issues/4485>): both in-guest backends
/// refuse, with EPERM and a WARN naming the call and the descriptor, exactly
/// the operations of the F_SETOWN family that complete a host-timed signal
/// producer: an owner for a socket (by F_SETOWN, every F_SETOWN_EX type,
/// FIOSETOWN, SIOCSPGRP; a process-group owner too) or for an O_ASYNC pipe,
/// O_ASYNC for an owned pipe (F_SETFL, FIOASYNC), whether the owner and
/// O_ASYNC go through one descriptor, a duplicate, or a fork child sharing
/// the description, in either order, a read or write lease, and a directory
/// notification. An owner-setting form naming an owner that does not exist
/// (every form, on a socket and on an O_ASYNC pipe) completes nothing and
/// keeps Linux's ESRCH; F_NOTIFY(DN_MULTISHOT) alone, or with only a bit that
/// names no event, makes no event and keeps Linux's answer. A process-group
/// owner is refused when the group exists or when a live task holds its
/// number as its pid (Linux sets it, and that task could form the group later
/// by setpgid or setsid, which Detcore admits); one whose number only a
/// session or an exited, unreaped child (a zombie) still holds can never be
/// signalled and keeps Linux's answer, and so does group 1 where pid 1 leads
/// no group in the guest's PID namespace.
/// Every other operation of the probe keeps Linux's answer: F_SETSIG alone, an
/// owner for a plain pipe (read back), O_ASYNC with no owner, every disarm,
/// FIOSETOWN and SIOCSPGRP on a pipe (ENOTTY), and the descriptor answers
/// Linux gives before it arms anything (EBADF for a closed or O_PATH
/// descriptor, ENOTDIR for F_NOTIFY on a file, EINVAL for a lease on a pipe).
/// The two lease disarms that follow a refused lease find no lease (EAGAIN).
/// The same guest under ptrace prints exactly what it prints natively and
/// Hermit warns of nothing. Every run verifies bitwise.
#[test]
fn liteinst_in_guest_host_timed_producer_completions_are_refused() {
    let _guard = hermit_run_guard();
    let native = native_producer_probe("fcntl");
    let refused: Vec<&str> = PRODUCER_REFUSALS.iter().map(|(what, _)| *what).collect();
    for (what, _) in PRODUCER_REFUSALS {
        assert!(
            native.contains(&format!("{what}: rc=0 errno=0\n")),
            "native: {what}\n{native}"
        );
    }
    let in_guest = with_refusals(
        &native,
        &refused,
        &[
            ("F_SETLEASE(F_UNLCK) on a file", "rc=-1 errno=EAGAIN"),
            ("F_SETLEASE(F_UNLCK) after it", "rc=-1 errno=EAGAIN"),
        ],
    );
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        if backend == "ptrace" {
            let stderr = assert_producer_probe_runs(backend, "fcntl", &native);
            assert!(
                !stderr.contains("HERMIT_HOST_TIMED_PRODUCER_REFUSED"),
                "{backend}: {stderr}"
            );
            continue;
        }
        let stderr = assert_producer_probe_runs(backend, "fcntl", &in_guest);
        assert_eq!(
            stderr
                .matches("HERMIT_HOST_TIMED_PRODUCER_REFUSED ")
                .count(),
            PRODUCER_REFUSALS.len(),
            "{backend}: {stderr}"
        );
        for call in [
            "fcntl(F_SETOWN)",
            "fcntl(F_SETOWN_EX)",
            "ioctl(FIOSETOWN)",
            "ioctl(SIOCSPGRP)",
            "fcntl(F_SETFL)",
            "ioctl(FIOASYNC)",
            "fcntl(F_SETLEASE)",
            "fcntl(F_NOTIFY)",
        ] {
            let times = PRODUCER_REFUSALS
                .iter()
                .filter(|(_, named)| *named == call)
                .count();
            let warning = format!("HERMIT_HOST_TIMED_PRODUCER_REFUSED call={call} fd=");
            assert_eq!(
                stderr.matches(&warning).count(),
                times,
                "{backend}: {warning}\n{stderr}"
            );
        }
    }
}

/// D28a: on both in-guest backends Detcore holds a parent-death signal it can
/// send itself, as on ptrace: SIGUSR1 and SIGUSR2 read back, 0 disarms, and
/// SIGKILL keeps the kernel's path (read back too). A signal Detcore cannot
/// hold (SIGSTOP, SIGALRM, realtime 34 and 64) is refused with EPERM and a
/// WARN naming it, and nothing is armed; 65 is the kernel's EINVAL. The same
/// guest under ptrace prints what it prints natively. Every run verifies
/// bitwise.
#[test]
fn liteinst_in_guest_parent_death_signals_are_held_or_refused_at_arming() {
    let _guard = hermit_run_guard();
    let native = native_producer_probe("pdeathsig-arm");
    // Each refused value's line, and the read-back after it, which finds 0.
    let mut in_guest = String::new();
    let mut refused_before = false;
    for line in native.lines() {
        let refused = PDEATHSIG_REFUSALS
            .iter()
            .any(|signal| line.starts_with(&format!("PR_SET_PDEATHSIG({signal}): ")));
        if refused {
            in_guest.push_str(&line.replace("rc=0 errno=0", "rc=-1 errno=EPERM"));
        } else if refused_before {
            assert!(line.starts_with("PR_GET_PDEATHSIG: "), "{line}");
            in_guest.push_str("PR_GET_PDEATHSIG: rc=0 armed=0");
        } else {
            in_guest.push_str(line);
        }
        in_guest.push('\n');
        refused_before = refused;
    }
    assert_ne!(in_guest, native);
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        if backend == "ptrace" {
            let stderr = assert_producer_probe_runs(backend, "pdeathsig-arm", &native);
            assert!(
                !stderr.contains("HERMIT_HOST_TIMED_PRODUCER_REFUSED"),
                "{backend}: {stderr}"
            );
            continue;
        }
        let stderr = assert_producer_probe_runs(backend, "pdeathsig-arm", &in_guest);
        assert_eq!(
            stderr
                .matches("HERMIT_HOST_TIMED_PRODUCER_REFUSED ")
                .count(),
            PDEATHSIG_REFUSALS.len(),
            "{backend}: {stderr}"
        );
        for signal in PDEATHSIG_REFUSALS {
            let warning = format!(
                "HERMIT_HOST_TIMED_PRODUCER_REFUSED call=prctl(PR_SET_PDEATHSIG) signum={signal} "
            );
            assert_eq!(
                stderr.matches(&warning).count(),
                1,
                "{backend}: {warning}\n{stderr}"
            );
        }
    }
}

/// D28a: a child holding SIGUSR1 as its parent-death signal while its parent
/// exits. On Linux, and under ptrace, where Detcore sends the signal at the
/// parent's Exit grant, the child dies with it and the run ends with the
/// parent's status. On both in-guest backends Detcore holds the signal but
/// cannot send it yet, so the run ends with the named stopping refusal
/// `pdeathsig-would-fire` (the policy-refusal status) at that grant, naming
/// the thread, the signal and the child. A SIGKILL parent-death signal is
/// unchanged (`liteinst_in_guest_unscheduled_deaths_complete_and_refuse_verification`).
#[test]
fn liteinst_in_guest_a_held_parent_death_signal_that_would_fire_ends_the_run_by_name() {
    let _guard = hermit_run_guard();
    let native = native_producer_probe("pdeathsig-fire");
    assert_eq!(native, "child armed; parent exits\n");
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        let output = run_producer_probe(backend, &[], "pdeathsig-fire", |_| {});
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stdout, native, "{backend}: {stderr}");
        if backend == "ptrace" {
            assert!(
                output.status.success(),
                "{backend}: status={:?}\n{stderr}",
                output.status
            );
            assert!(
                !stderr.contains("pdeathsig-would-fire"),
                "{backend}: {stderr}"
            );
            continue;
        }
        assert_eq!(
            output.status.code(),
            Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
            "{backend}: status={:?}\n{stderr}",
            output.status
        );
        assert!(
            stderr.contains(
                "hermit refused to continue the run (pdeathsig-would-fire): thread 3 left at its \
                 Exit grant, which fires the parent-death signal 10 (SIGUSR1) that process 5 \
                 armed"
            ),
            "{backend}: {stderr}"
        );
        // D25: the stopping refusal logs the launch's RLIMIT_CPU line before it
        // exits, as every exit path does.
        assert!(
            stderr.contains(
                "HERMIT_IN_GUEST_RLIMIT_CPU: the guest's physical RLIMIT_CPU was soft unlimited \
                 hard unlimited"
            ),
            "{backend}: {stderr}"
        );
    }
}

/// A change to the CPU-time limit is EPERM under Hermit on every backend (the
/// limit Detcore reports is virtual and unlimited); on both in-guest backends
/// each refusal now also prints a WARN naming the call (`setrlimit`, and
/// `prlimit64`, which the C library's `setrlimit` uses). A read and a no-op
/// change succeed. ptrace prints the same lines with no WARN. Every run
/// verifies bitwise.
#[test]
fn liteinst_in_guest_cpu_limit_changes_are_refused_with_a_warning() {
    let _guard = hermit_run_guard();
    let expected = "setrlimit(RLIMIT_CPU, 10/10): rc=-1 errno=EPERM\n\
        SYS_setrlimit(RLIMIT_CPU, 8/10): rc=-1 errno=EPERM\n\
        prlimit64(0, RLIMIT_CPU, 5/10): rc=-1 errno=EPERM\n\
        getrlimit(RLIMIT_CPU): rc=0 errno=0\n\
        setrlimit(RLIMIT_CPU, unchanged): rc=0 errno=0\n";
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        let stderr = assert_producer_probe_runs(backend, "rlimit-cpu", expected);
        let (setrlimit, prlimit) = if backend == "ptrace" { (0, 0) } else { (1, 2) };
        assert_eq!(
            stderr
                .matches("HERMIT_HOST_TIMED_PRODUCER_REFUSED call=setrlimit(RLIMIT_CPU) ")
                .count(),
            setrlimit,
            "{backend}: {stderr}"
        );
        assert_eq!(
            stderr
                .matches("HERMIT_HOST_TIMED_PRODUCER_REFUSED call=prlimit64(RLIMIT_CPU) ")
                .count(),
            prlimit,
            "{backend}: {stderr}"
        );
    }
}

/// Sets this process's `RLIMIT_CPU` to `soft`/`hard`, in a `pre_exec`.
fn set_cpu_limit(command: &mut Command, soft: libc::rlim_t, hard: libc::rlim_t) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setrlimit is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            let limit = libc::rlimit {
                rlim_cur: soft,
                rlim_max: hard,
            };
            if libc::setrlimit(libc::RLIMIT_CPU, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    };
}

/// D25: a launcher with a 1 s soft `RLIMIT_CPU` under an unlimited hard one,
/// and a guest that burns about 3 s of CPU (`cpu-burn`). Natively the kernel
/// ends it with SIGXCPU at 1 s. On both in-guest backends Hermit sets the
/// guest's physical limit to unlimited (the value Detcore reports) as the
/// guest starts, so it burns to the end and exits 0; Hermit logs the old and
/// the new value at INFO, and logs the unchanged value on a launch with no
/// limit. ptrace leaves the physical limit alone, as before: the kernel ends
/// the guest with SIGXCPU as natively, and Hermit logs nothing about it. A
/// finite hard limit, which Hermit cannot raise from its container, refuses
/// an in-guest run by name before launch; ptrace runs it.
#[test]
fn liteinst_in_guest_launch_raises_a_soft_cpu_limit_and_refuses_a_hard_one() {
    let _guard = hermit_run_guard();
    let guest = c_guest(&HOST_TIMED_PRODUCER_GUEST, "host_timed_producer_probe");
    let mut native = Command::new(guest);
    native.arg("cpu-burn").stdin(Stdio::null());
    set_cpu_limit(&mut native, 1, libc::RLIM_INFINITY);
    let native = native.output().expect("failed to run the guest natively");
    assert_eq!(
        native.status.signal(),
        Some(libc::SIGXCPU),
        "native: {native:?}"
    );
    let raised = "HERMIT_IN_GUEST_RLIMIT_CPU: the guest's physical RLIMIT_CPU was soft 1s hard \
                  unlimited; Hermit sets it to soft unlimited hard unlimited as the guest starts";
    let unchanged = "HERMIT_IN_GUEST_RLIMIT_CPU: the guest's physical RLIMIT_CPU was soft \
                     unlimited hard unlimited, the value Detcore reports; the guest starts with \
                     it unchanged";
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        let in_guest = backend != "ptrace";
        let output = run_producer_probe(backend, &[], "cpu-burn", |command| {
            set_cpu_limit(command, 1, libc::RLIM_INFINITY)
        });
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if in_guest {
            assert!(
                output.status.success(),
                "{backend} soft: status={:?}\n{stderr}",
                output.status
            );
            assert_eq!(stdout, "burned\n", "{backend} soft: {stderr}");
        } else {
            assert_eq!(
                output.status.signal(),
                Some(libc::SIGXCPU),
                "{backend} soft: status={:?}\n{stderr}",
                output.status
            );
            assert_eq!(stdout, "", "{backend} soft: {stderr}");
        }
        assert_eq!(
            stderr.matches(raised).count(),
            usize::from(in_guest),
            "{backend} soft: {stderr}"
        );
        assert!(!stderr.contains(unchanged), "{backend} soft: {stderr}");

        let output = run_producer_probe(backend, &[], "noop", |_| {});
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{backend} unlimited: status={:?}\n{stderr}",
            output.status
        );
        assert_eq!(
            stderr.matches(unchanged).count(),
            usize::from(in_guest),
            "{backend} unlimited: {stderr}"
        );

        let output = run_producer_probe(backend, &[], "noop", |command| {
            set_cpu_limit(command, 3600, 3600)
        });
        let stderr = String::from_utf8_lossy(&output.stderr);
        if backend == "ptrace" {
            assert!(
                output.status.success(),
                "{backend} hard: status={:?}\n{stderr}",
                output.status
            );
            assert!(!stderr.contains("RLIMIT_CPU"), "{backend} hard: {stderr}");
            continue;
        }
        assert_eq!(
            output.status.code(),
            Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
            "{backend} hard: status={:?}\n{stderr}",
            output.status
        );
        assert!(
            stderr.contains(&format!("--backend={backend} (in-guest LiteInst"))
                && stderr.contains(
                    "refuses this run: the guest would inherit a finite physical RLIMIT_CPU \
                     (soft 3600s, hard 3600s)"
                ),
            "{backend} hard: {stderr}"
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "", "{backend}");
    }
}

/// How `liteinst_in_guest_launch_refuses_an_inherited_signal_producer` hands
/// the launch its standard input. Hermit's command line closes every other
/// descriptor it inherits on entry (`retire_inherited_descriptors`), so its
/// standard descriptors are the only ones a guest can inherit through it.
#[derive(Clone, Copy, Debug)]
enum InheritedProducer {
    /// A pipe's read end with O_ASYNC, owned by the launch's own process
    /// group.
    AsyncGroupOwner,
    /// The same, owned by the launch's own process, which the guest's PID
    /// namespace cannot see and which is no guest process.
    AsyncProcessOwner,
    /// A file holding a read lease.
    Lease,
    /// One end of a socket pair, owned by the launch's own process group.
    SocketGroupOwner,
}

/// Gives the Hermit `command` a standard input set up as `producer` (in a
/// `pre_exec`, after the command's own redirections, for the Hermit process
/// alone); `file` is the lease's.
fn inherit_producer(command: &mut Command, producer: InheritedProducer, file: &Path) {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    let path = std::ffi::CString::new(file.as_os_str().as_bytes()).unwrap();
    // SAFETY: pipe, open, dup2, close, setpgid, getpid and fcntl are
    // async-signal-safe; `path` was built before the fork.
    unsafe {
        command.pre_exec(move || {
            let check = |rc: libc::c_int| {
                if rc < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(rc)
                }
            };
            match producer {
                InheritedProducer::Lease => {
                    let fd = check(libc::open(path.as_ptr(), libc::O_RDONLY))?;
                    check(libc::dup2(fd, 0))?;
                    libc::close(fd);
                    check(libc::fcntl(0, libc::F_SETLEASE, libc::F_RDLCK))?;
                }
                InheritedProducer::SocketGroupOwner => {
                    let mut fds = [0; 2];
                    check(libc::socketpair(
                        libc::AF_UNIX,
                        libc::SOCK_STREAM,
                        0,
                        fds.as_mut_ptr(),
                    ))?;
                    check(libc::dup2(fds[0], 0))?;
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                    check(libc::setpgid(0, 0))?;
                    check(libc::fcntl(0, libc::F_SETOWN, -libc::getpid()))?;
                }
                InheritedProducer::AsyncGroupOwner | InheritedProducer::AsyncProcessOwner => {
                    let mut fds = [0; 2];
                    check(libc::pipe(fds.as_mut_ptr()))?;
                    check(libc::dup2(fds[0], 0))?;
                    // The write end goes first, before O_ASYNC is set, so no
                    // SIGIO is ever sent for this pipe.
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                    let owner = if matches!(producer, InheritedProducer::AsyncGroupOwner) {
                        check(libc::setpgid(0, 0))?;
                        -libc::getpid()
                    } else {
                        libc::getpid()
                    };
                    check(libc::fcntl(0, libc::F_SETOWN, owner))?;
                    let flags = check(libc::fcntl(0, libc::F_GETFL))?;
                    check(libc::fcntl(0, libc::F_SETFL, flags | libc::O_ASYNC))?;
                }
            }
            Ok(())
        })
    };
}

/// D25: an inherited descriptor that is already a host-timed signal producer
/// refuses an in-guest launch by name before the guest runs, naming the
/// descriptor (standard input here, the one a plain run passes on): one with
/// O_ASYNC and an owner process group, one holding a lease, and a socket
/// with an owner process group. Hermit checks the standard descriptors in
/// the guest's own process, after the spawner has put them in place. One with O_ASYNC whose owner is the launching process itself is
/// admitted: that process is outside the guest's PID namespace (it reads back
/// as no owner there) and is no guest process, so its SIGIO can never reach
/// the guest. ptrace is unchanged and runs all three.
#[test]
fn liteinst_in_guest_launch_refuses_an_inherited_signal_producer() {
    let _guard = hermit_run_guard();
    let directory = process_build_root("host-timed-producer-inherited");
    fs::create_dir_all(&directory).expect("failed to create the lease directory");
    let file = directory.join("leased");
    fs::write(&file, b"leased\n").expect("failed to create the leased file");
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        for (producer, refusal) in [
            (
                InheritedProducer::AsyncGroupOwner,
                Some("it has O_ASYNC and an owner"),
            ),
            (InheritedProducer::Lease, Some("it holds a lease")),
            (
                InheritedProducer::SocketGroupOwner,
                Some("it is a socket with an owner"),
            ),
            (InheritedProducer::AsyncProcessOwner, None),
        ] {
            let output = run_producer_probe(backend, &[], "noop", |command| {
                inherit_producer(command, producer, &file)
            });
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            match refusal {
                Some(refusal) if backend != "ptrace" => {
                    assert_eq!(
                        output.status.code(),
                        Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
                        "{backend} {producer:?}: status={:?}\n{stderr}",
                        output.status
                    );
                    assert!(
                        stderr.contains(
                            "refuses this run: the guest would inherit descriptor 0, which is \
                             already a signal producer: "
                        ) && stderr.contains(refusal),
                        "{backend} {producer:?}: {stderr}"
                    );
                    assert_eq!(stdout, "", "{backend} {producer:?}");
                }
                _ => {
                    assert!(
                        output.status.success(),
                        "{backend} {producer:?}: status={:?}\n{stderr}",
                        output.status
                    );
                    assert_eq!(stdout, "ran\n", "{backend} {producer:?}: {stderr}");
                    assert!(
                        !stderr.contains("signal producer"),
                        "{backend} {producer:?}: {stderr}"
                    );
                }
            }
        }
    }
}

/// How `liteinst_in_guest_library_launch_refuses_a_configured_producer`
/// hands the guest its producer, a close-on-exec pipe of the caller's with
/// O_ASYNC and an owner (this test's process).
#[derive(Clone, Copy, Debug)]
enum LibraryProducer {
    /// As the command's standard input, which the spawner puts on
    /// descriptor 0.
    Stdin,
    /// Kept on its own descriptor, above 2, by a `pre_exec` callback of the
    /// caller's that clears its close-on-exec.
    ClearedCloseOnExec,
    /// A directory descriptor (descriptor 50) on which a `pre_exec` callback
    /// of the caller's arms a directory notification (`F_NOTIFY`), which sets
    /// an owner without O_ASYNC and cannot be read back.
    DirectoryNotification,
}

/// D25 through the public library: a caller of `hermit::run_with_backend`
/// gives the guest a producer that nothing in the caller's descriptor table
/// shows as inherited: a close-on-exec pipe with O_ASYNC and an owner, as
/// the command's standard input, or kept on its own descriptor by a
/// `pre_exec` callback that clears its close-on-exec; or a directory on which
/// a `pre_exec` callback arms a directory notification, which sets an owner
/// without O_ASYNC and cannot be read back, so any inherited owner fails
/// closed. Only the check of the
/// guest's own descriptor table, made after the spawner puts the configured
/// streams in place and after the caller's callbacks, can see it. Both
/// in-guest backends refuse the launch by name, naming the descriptor, before
/// the guest runs.
#[test]
fn liteinst_in_guest_library_launch_refuses_a_configured_producer() {
    use std::os::fd::AsRawFd;
    use std::os::fd::OwnedFd;
    let _guard = hermit_run_guard();
    let guest = c_guest(&HOST_TIMED_PRODUCER_GUEST, "host_timed_producer_probe").to_owned();
    for backend in [hermit::Backend::Liteinst, hermit::Backend::InGuestTrap] {
        for producer in [
            LibraryProducer::Stdin,
            LibraryProducer::ClearedCloseOnExec,
            LibraryProducer::DirectoryNotification,
        ] {
            let guest = guest.clone();
            // A real run needs more stack than a test thread has in a debug
            // build; the command is not `Send`, so it is built on that thread.
            let (result, fd) = std::thread::Builder::new()
                .stack_size(64 << 20)
                .spawn(move || {
                    let (read, write): (OwnedFd, OwnedFd) =
                        nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).unwrap();
                    // The write end goes first, before O_ASYNC is set, so no
                    // SIGIO is ever sent for this pipe.
                    drop(write);
                    let fd = read.as_raw_fd();
                    // SAFETY: plain fcntl calls on a descriptor this test owns.
                    unsafe {
                        assert_eq!(libc::fcntl(fd, libc::F_SETOWN, libc::getpid()), 0);
                        let flags = libc::fcntl(fd, libc::F_GETFL);
                        assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_ASYNC), 0);
                    }
                    let mut command = reverie::process::Command::new(&guest);
                    command.arg("noop").stdout(reverie::process::Stdio::null());
                    let named = match producer {
                        LibraryProducer::Stdin => {
                            command.stdin(std::fs::File::from(read));
                            None
                        }
                        LibraryProducer::ClearedCloseOnExec => {
                            command.stdin(reverie::process::Stdio::null());
                            // SAFETY: fcntl is async-signal-safe.
                            unsafe {
                                command.pre_exec(move || {
                                    reverie::Errno::result(libc::fcntl(fd, libc::F_SETFD, 0))
                                        .map(drop)
                                });
                            }
                            Some(read)
                        }
                        LibraryProducer::DirectoryNotification => {
                            command.stdin(reverie::process::Stdio::null());
                            // SAFETY: open, dup2, close and fcntl are
                            // async-signal-safe.
                            unsafe {
                                command.pre_exec(move || {
                                    let directory = reverie::Errno::result(libc::open(
                                        c"/".as_ptr(),
                                        libc::O_RDONLY | libc::O_DIRECTORY,
                                    ))?;
                                    reverie::Errno::result(libc::dup2(directory, 50))?;
                                    libc::close(directory);
                                    // DN_MODIFY | DN_MULTISHOT (Linux's
                                    // include/uapi/linux/fcntl.h; the pinned
                                    // libc lacks them).
                                    reverie::Errno::result(libc::fcntl(
                                        50,
                                        libc::F_NOTIFY,
                                        0x2 | libc::c_int::MIN,
                                    ))
                                    .map(drop)
                                });
                            }
                            Some(read)
                        }
                    };
                    let config = hermit::DetConfig {
                        max_timeslice: None,
                        ..Default::default()
                    };
                    let result = hermit::run_with_backend(command, config, false, &None, backend)
                        .map_err(|error| format!("{error:#}"));
                    drop(named);
                    (result, fd)
                })
                .unwrap()
                .join()
                .unwrap();
            let (descriptor, what) = match producer {
                LibraryProducer::Stdin => (0, "it has O_ASYNC and an owner"),
                LibraryProducer::ClearedCloseOnExec => (fd, "it has O_ASYNC and an owner"),
                LibraryProducer::DirectoryNotification => {
                    (50, "it has an owner, which a directory")
                }
            };
            let error = result.expect_err("the launch must be refused");
            assert!(
                error.contains(&format!(
                    "--backend={} (in-guest LiteInst",
                    backend.as_str()
                )) && error.contains(&format!(
                    "refuses this run: the guest would inherit descriptor {descriptor}, which \
                         is already a signal producer: {what}"
                )),
                "{backend:?} {producer:?}: {error}"
            );
        }
    }
}

/// A `tracing` writer that keeps what Hermit logs in memory, for a library
/// launch run on the test's own thread.
#[derive(Clone, Default)]
struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// D25 through the public library: Hermit's own check of what the guest
/// inherits runs after a library caller's `pre_exec` callbacks, so it sees
/// the limits they set. A callback that lowers the guest's `RLIMIT_CPU` soft
/// limit to 1 s (the hard limit unlimited) does not reach the guest: on both
/// in-guest backends the `cpu-burn` guest, about 3 s of CPU, runs to the end
/// (natively it dies with SIGXCPU at 1 s), and the INFO line gives the
/// lowered value the check found. A callback that lowers `RLIMIT_NOFILE`
/// below the open descriptors makes the descriptor table unlistable
/// (`/proc/self/fd` cannot be opened, EMFILE): the launch is refused by name
/// rather than inherited unchecked.
#[test]
fn liteinst_in_guest_library_launch_checks_what_a_caller_callback_leaves() {
    let _guard = hermit_run_guard();
    let guest = c_guest(&HOST_TIMED_PRODUCER_GUEST, "host_timed_producer_probe").to_owned();
    for backend in [hermit::Backend::Liteinst, hermit::Backend::InGuestTrap] {
        for (mode, resource, soft) in [
            ("cpu-burn", libc::RLIMIT_CPU, 1),
            ("noop", libc::RLIMIT_NOFILE, 3),
        ] {
            let guest = guest.clone();
            let log = CapturedLog::default();
            let writer = log.clone();
            let (result, stdout) = std::thread::Builder::new()
                .stack_size(64 << 20)
                .spawn(move || {
                    let subscriber = tracing_subscriber::fmt()
                        .with_writer(move || writer.clone())
                        .with_max_level(tracing::Level::INFO)
                        .finish();
                    let output = std::env::temp_dir().join(format!(
                        "hermit-library-limit-{}-{}-{mode}",
                        std::process::id(),
                        backend.as_str()
                    ));
                    let stdout = std::fs::File::create(&output).unwrap();
                    let mut command = reverie::process::Command::new(&guest);
                    command
                        .arg(mode)
                        .stdin(reverie::process::Stdio::null())
                        .stdout(stdout);
                    // SAFETY: setrlimit is async-signal-safe.
                    unsafe {
                        command.pre_exec(move || {
                            let mut limit: libc::rlimit = std::mem::zeroed();
                            reverie::Errno::result(libc::getrlimit(resource, &mut limit))?;
                            limit.rlim_cur = soft;
                            reverie::Errno::result(libc::setrlimit(resource, &limit)).map(drop)
                        });
                    }
                    let config = hermit::DetConfig {
                        max_timeslice: None,
                        ..Default::default()
                    };
                    let result = tracing::subscriber::with_default(subscriber, || {
                        hermit::run_with_backend(command, config, false, &None, backend)
                            .map_err(|error| format!("{error:#}"))
                    });
                    let stdout = std::fs::read_to_string(&output).unwrap_or_default();
                    let _ = std::fs::remove_file(&output);
                    (result, stdout)
                })
                .unwrap()
                .join()
                .unwrap();
            let log = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
            if resource == libc::RLIMIT_CPU {
                let status = result.unwrap_or_else(|error| panic!("{backend:?} {mode}: {error}"));
                assert_eq!(
                    status,
                    reverie::process::ExitStatus::Exited(0),
                    "{backend:?} {mode}: {log}"
                );
                assert_eq!(stdout, "burned\n", "{backend:?} {mode}: {log}");
                assert!(
                    log.contains(
                        "HERMIT_IN_GUEST_RLIMIT_CPU: the guest's physical RLIMIT_CPU was soft 1s \
                         hard unlimited; Hermit sets it to soft unlimited hard unlimited"
                    ),
                    "{backend:?} {mode}: {log}"
                );
            } else {
                let error = result.expect_err("the launch must be refused");
                assert!(
                    error.contains(&format!(
                        "--backend={} (in-guest LiteInst",
                        backend.as_str()
                    )) && error.contains(
                        "refuses this run: the guest's descriptor table could not be listed \
                             from /proc/self/fd (EMFILE"
                    ),
                    "{backend:?} {mode}: {error}"
                );
            }
        }
    }
}

/// D28a at an unscheduled parent death: a vfork child arms SIGUSR1 as its
/// parent-death signal and kills its parent with SIGKILL, a death the parent
/// makes no system call for. On Linux, and under ptrace, the child dies with
/// SIGUSR1 and the root reaps the parent (killed by signal 9). On both
/// in-guest backends that death is already a named determinism loss reported
/// at a moment host timing decides; the held signal would fire there, and the
/// run still ends with the named stopping refusal `pdeathsig-would-fire`,
/// which says it was an unscheduled death: it fails closed rather than going
/// on without the signal.
#[test]
fn liteinst_in_guest_a_held_parent_death_signal_at_an_unscheduled_death_ends_the_run_by_name() {
    let _guard = hermit_run_guard();
    let native = native_producer_probe("pdeathsig-unscheduled");
    assert_eq!(native, "parent ended by signal 9\n");
    for backend in ["liteinst", "in-guest-trap", "ptrace"] {
        let output = run_producer_probe(backend, &[], "pdeathsig-unscheduled", |_| {});
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if backend == "ptrace" {
            assert!(
                output.status.success(),
                "{backend}: status={:?}\n{stderr}",
                output.status
            );
            assert_eq!(stdout, native, "{backend}: {stderr}");
            assert!(
                !stderr.contains("pdeathsig-would-fire"),
                "{backend}: {stderr}"
            );
            continue;
        }
        assert_eq!(
            output.status.code(),
            Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
            "{backend}: status={:?}\nstdout={stdout}\n{stderr}",
            output.status
        );
        assert!(
            stderr.contains("hermit refused to continue the run (pdeathsig-would-fire): thread ")
                && stderr.contains(
                    " left at an unscheduled death (no Exit grant, already a named determinism \
                     loss), which fires the parent-death signal 10 (SIGUSR1)"
                ),
            "{backend}: {stderr}"
        );
    }
}

/// Processes that die at a moment the host chooses, without an exit system
/// call of their own: a child killed by PR_SET_PDEATHSIG while its parent
/// exits, and a vfork parent killed by its child while the grandparent goes
/// on. In-guest LiteInst cannot schedule such a death, so it retires the
/// process when its exit completes and records a determinism loss (the C3.5
/// design's consumption case). Each run completes with the program's output,
/// never a hang. A plain run, which claims determinism, is refused with exit
/// 122 and the loss named; verification refuses to compare it, never a match,
/// and exits the same way.
#[test]
fn liteinst_in_guest_unscheduled_deaths_complete_and_refuse_verification() {
    let _guard = hermit_run_guard();
    let guest = c_guest(&UNSCHEDULED_EXIT_GUEST, "unscheduled_exit_probe");
    for (mode, expected) in [
        (
            "pdeathsig",
            "parent exits with its child armed\npdeathsig parent-status=0 armed-child-gone=1\n",
        ),
        (
            "vfork-parent-killed",
            "vfork-parent-killed parent-signal=9 surviving-work-done=1\n",
        ),
    ] {
        let output = super::hermit_test::hermit_output(
            "hermit run",
            liteinst_command("info")
                .arg("--")
                .arg(guest)
                .arg(mode)
                .stdin(Stdio::null()),
        );
        let output = assert_liteinst_in_guest_loss_refusal(
            output,
            IN_GUEST_SELECTED,
            " exited without deregistering; its exit was not scheduled",
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "{mode}");

        let output = super::hermit_test::hermit_output(
            "hermit run",
            liteinst_command("info")
                .args(["--verify", "--verify-strict", "--"])
                .arg(guest)
                .arg(mode)
                .stdin(Stdio::null()),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{mode}: verification matched: {stderr}"
        );
        assert!(
            stderr.contains("run 1: determinism loss recorded: process ")
                && stderr.contains(" exited without deregistering; its exit was not scheduled"),
            "{mode}: {stderr}"
        );
        assert!(!stderr.contains("Determinism verified"), "{mode}: {stderr}");
        assert_eq!(
            output.status.code(),
            Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
            "{mode}: {stderr}"
        );
        assert!(
            stderr
                .lines()
                .any(|line| line == super::DETERMINISM_LOSS_REFUSAL_LINE),
            "{mode}: {stderr}"
        );
    }
}

/// The run of https://github.com/rrnewton/hermit/issues/5459: a parent sends
/// SIGKILL to its child. An in-guest backend cannot retire that death at the
/// kill turn, so it records a determinism loss. A plain run claims
/// determinism with or without `--strict`, so each is refused with exit 122
/// after the guest's output (which is kept), naming the loss; before, both
/// exited 0 and said nothing. On ptrace, which retires the kill at its turn,
/// the same runs and `--verify` stay 0 with no loss line (the control).
#[test]
fn a_cross_guest_sigkill_is_a_named_refusal_on_the_in_guest_routes() {
    let _guard = hermit_run_guard();
    let guest = c_guest(&UNSCHEDULED_EXIT_GUEST, "unscheduled_exit_probe");
    let expected = "kill rc=0 signaled=1 sig=9\n";
    for (backend, selected) in [
        ("liteinst", IN_GUEST_SELECTED),
        ("in-guest-trap", IN_GUEST_TRAP_SELECTED),
    ] {
        for strict in [true, false] {
            // `liteinst_command`'s arguments, on `backend`, with or without
            // its `--strict`.
            let mut command = Command::new(hermit_binary());
            super::hermit_test::pin_canonical_epoch(&mut command);
            command.args(liteinst_command("off").get_args().filter_map(|argument| {
                let argument = argument.to_str().expect("UTF-8 argument");
                match argument {
                    "liteinst" => Some(backend),
                    "--strict" if !strict => None,
                    argument => Some(argument),
                }
            }));
            let output = super::hermit_test::hermit_output(
                "hermit run",
                command
                    .arg("--")
                    .arg(guest)
                    .arg("sigkill-child")
                    .stdin(Stdio::null()),
            );
            let output = assert_liteinst_in_guest_loss_refusal(
                output,
                selected,
                " exited without deregistering; its exit was not scheduled",
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                expected,
                "{backend} strict={strict}"
            );
        }
    }
    for verify in [false, true] {
        // The default log level: `--verify` refuses `--log=off`.
        let mut command = Command::new(hermit_binary());
        command.args(["run", "--strict", "--base-env=minimal"]);
        super::hermit_test::pin_canonical_epoch(&mut command);
        if verify {
            command.args(["--verify", "--verify-strict"]);
        }
        let output = super::hermit_test::hermit_output(
            "hermit run",
            command
                .arg("--")
                .arg(guest)
                .arg("sigkill-child")
                .stdin(Stdio::null()),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "ptrace verify={verify}: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "ptrace verify={verify}: {stderr}"
        );
        assert!(
            !stderr.contains("determinism loss recorded"),
            "ptrace verify={verify}: {stderr}"
        );
    }
}

/// Under `--max-log-bytes`, Hermit writes its in-guest selection line
/// ([`IN_GUEST_SELECTED`]) before the guest starts, so before the cap or the
/// guest's exit can end the run. With stderr a full pipe nobody reads, the run
/// must still end within the bound of
/// `max_log_bytes_exits_promptly_when_stderr_is_a_full_pipe_nobody_reads`.
/// In-guest LiteInst refuses `--timeout`, so the run has none.
#[test]
fn liteinst_in_guest_max_log_bytes_exits_promptly_when_stderr_is_a_full_pipe() {
    super::CappedRun {
        build: |args| {
            let mut command = Command::new(hermit_binary());
            command.args(args);
            command
        },
        global: &["--backend", "liteinst"],
        run_options: &[
            "--max-timeslice=disabled",
            "--strict",
            "--base-env=minimal",
            "--mount=type=tmpfs,target=/test",
            "--workdir=/test",
        ],
        timeout: false,
        guest: &["/bin/true"],
        exit_code: 0,
        prints: Some(IN_GUEST_SELECTED),
        ..super::CappedRun::default()
    }
    .assert_exits_promptly_with_full_unread_stderr(|_| {});
}

/// Two descriptors aliasing one open file description (after dup) still
/// share it in a forked child. In-guest LiteInst serializes the parent's
/// Detcore state into the child, and before interning by OpenFileId the
/// child's aliases came back as two copies: both read the same random bytes.
/// The child's two reads must continue one stream, exactly as under ptrace.
#[test]
fn liteinst_in_guest_dup_aliases_share_one_cursor_after_fork() {
    let _guard = hermit_run_guard();
    let guest = c_guest(&DUP_ALIAS_GUEST, "dup_alias_after_fork");
    let mut outputs = Vec::new();
    for backend in ["ptrace", "liteinst"] {
        let mut command = Command::new(hermit_binary());
        command.args(["--log=info", "--backend", backend, "run"]);
        if backend == "liteinst" {
            command.arg("--max-timeslice=disabled");
        }
        let output = super::hermit_test::hermit_output(
            "hermit run",
            command
                .arg(format!("--epoch={VIRTUAL_TIME_EPOCH}"))
                .args(["--strict", "--"])
                .arg(guest)
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{backend}: {output:?}");
        assert!(
            stdout.contains("aliases continue one stream=1"),
            "{backend}: {stdout}"
        );
        outputs.push(stdout);
    }
    assert_eq!(
        outputs[0], outputs[1],
        "in-guest LiteInst differs from ptrace"
    );
}

/// close_range(3, ~0U, 0) closes a bound socket, and Detcore must account
/// for it like a close: the socket's port is released, so binding a new
/// socket explicitly to that port succeeds. Which port a later port-0 bind
/// would get says nothing here, since the allocator advances past each
/// assignment as Linux's ephemeral search moves on; the explicit bind is
/// the release check that still discriminates. Under in-guest LiteInst
/// the range also covers the runtime's coordinator connection, and the
/// runtime once answered such a call itself, before Detcore saw it: the
/// call must still reach Detcore. Both backends must print the same
/// output.
#[test]
fn liteinst_in_guest_close_range_releases_ports_like_ptrace() {
    let _guard = hermit_run_guard();
    let guest = c_guest(&CLOSE_RANGE_PORT_GUEST, "close_range_releases_port");
    let mut outputs = Vec::new();
    for backend in ["ptrace", "liteinst"] {
        let mut command = Command::new(hermit_binary());
        command.args(["--log=info", "--backend", backend, "run"]);
        if backend == "liteinst" {
            command.arg("--max-timeslice=disabled");
        }
        let output = super::hermit_test::hermit_output(
            "hermit run",
            command
                .arg(format!("--epoch={VIRTUAL_TIME_EPOCH}"))
                .args(["--strict", "--"])
                .arg(guest)
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{backend}: {output:?}");
        assert_eq!(stdout, "port released=1\n", "{backend}: {output:?}");
        outputs.push(stdout);
    }
    assert_eq!(
        outputs[0], outputs[1],
        "in-guest LiteInst differs from ptrace"
    );
}

/// A complete actual-attempt snapshot makes a self-overwriting iovec's
/// received bytes observable. Verify must compare their exact digest, retain
/// the kernel's return, and never hash restored metadata over the payload.
/// Genuine unreadability remains covered by unchanged observer unit tests.
#[test]
fn verify_digest_records_an_unobservable_recvmsg_and_keeps_the_kernel_result() {
    let _guard = hermit_run_guard();
    let guest = c_guest(&IOV_OVERWRITTEN_GUEST, "recvmsg_iov_overwritten_by_payload");
    let logs = tempfile::tempdir().expect("failed to create the verify-log directory");
    for (mode, overwritten) in [("plain", false), ("overwritten", true)] {
        let log_dir = logs.path().join(mode);
        fs::create_dir(&log_dir).expect("failed to create a verify-log directory");
        let output = super::hermit_test::hermit_output(
            "hermit run",
            Command::new(hermit_binary())
                .args([
                    "--log",
                    "info",
                    "--backend",
                    "ptrace",
                    "run",
                    "--strict",
                    "--verify",
                ])
                .arg(format!("--epoch={VIRTUAL_TIME_EPOCH}"))
                .arg("--keep-logs")
                .arg("--verify-log-dir")
                .arg(&log_dir)
                .arg("--")
                .arg(guest)
                .arg(mode)
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{mode}: {output:?}");
        assert!(stderr.contains("Determinism verified"), "{mode}: {stderr}");
        let buffer = stdout
            .split_whitespace()
            .find_map(|field| field.strip_prefix("buffer="))
            .unwrap_or_else(|| panic!("{mode}: {stdout}"));
        let destination = stdout
            .split_whitespace()
            .find_map(|field| field.strip_prefix("destination="))
            .unwrap_or_else(|| panic!("{mode}: {stdout}"));
        let sent = stdout
            .split_whitespace()
            .find_map(|field| field.strip_prefix("sent="))
            .unwrap_or_else(|| panic!("{mode}: {stdout}"));
        assert_eq!(
            sent.len(),
            32,
            "independent sent payload is exactly 16 bytes"
        );
        assert!(sent.is_ascii(), "{mode}: {stdout}");
        let payload: Vec<u8> = (0..16)
            .map(|index| u8::from_str_radix(&sent[index * 2..index * 2 + 2], 16).unwrap())
            .collect();
        assert_eq!(destination == buffer, !overwritten, "{mode}: {stdout}");
        let expected_stdout = format!(
            "buffer={buffer} received=16 overwritten={}\ndestination={destination} sent={sent}\n",
            u8::from(overwritten)
        );
        assert_eq!(stdout, expected_stdout, "{mode}");
        let expected_digest = detcore::Digest::new(&payload).to_string();
        let hashed = format!("recvmsg in fd=4 {destination}+16->{expected_digest}");
        let golden: Vec<PathBuf> = fs::read_dir(&log_dir)
            .expect("failed to read the retained verify logs")
            .map(|entry| entry.expect("failed to read a retained log").path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("run1_log_"))
            })
            .collect();
        assert_eq!(golden.len(), 1, "{mode}: {golden:?}");
        let log = fs::read_to_string(&golden[0]).expect("failed to read the retained log");
        let digests: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("[iobuf]") && line.contains("recvmsg in"))
            .collect();
        assert_eq!(digests.len(), 1, "{mode}: {digests:?}");
        let (message, metadata) = digests[0]
            .rsplit_once(" DETLOG_RECORD=")
            .unwrap_or_else(|| panic!("{mode}: missing structured record: {digests:?}"));
        let metadata: serde_json::Value = serde_json::from_str(metadata).unwrap_or_else(|error| {
            panic!("{mode}: invalid structured record: {error}: {digests:?}")
        });
        assert_eq!(
            metadata,
            serde_json::json!({"schema": 1, "event": {"kind": "other"}}),
            "{mode}: {digests:?}"
        );
        let (_, record) = message
            .split_once("DETLOG [iobuf][dtid ")
            .unwrap_or_else(|| panic!("{mode}: invalid iobuf record: {digests:?}"));
        let (dtid, payload) = record
            .split_once("] ")
            .unwrap_or_else(|| panic!("{mode}: invalid thread prefix: {digests:?}"));
        assert!(dtid.parse::<u64>().is_ok(), "{mode}: {digests:?}");
        assert_eq!(
            payload, hashed,
            "{mode}: expected exact payload digest: {digests:?}"
        );
        assert!(
            !stderr.contains("unobservable after the call"),
            "{mode}: {stderr}"
        );
        assert!(!digests[0].contains("unobserved"), "{mode}: {digests:?}");
    }
}

static USER_ADDRESS_ERRNO_GUEST: OnceLock<PathBuf> = OnceLock::new();

/// The guest for
/// `liteinst_in_guest_user_address_limit_queries_keep_the_guest_errno`. Its
/// probes all go through one raw `read` instruction (`raw_read`, written in
/// assembly so the compiler cannot copy it), which sets no `errno`, so any
/// change to `errno` across a probe was made by whoever served it. The
/// function has unwind information (`.cfi_startproc`) and room after the
/// instruction, which LiteInst needs before it patches a site. The guest asks
/// the in-guest LiteInst runtime, when it is loaded, how often that
/// instruction's installed hook was entered.
const USER_ADDRESS_ERRNO_GUEST_SOURCE: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <unistd.h>

long raw_read(long fd, void *buf, unsigned long count);
/* SYS_read is 0; the five-byte mov puts the syscall at raw_read + 5. */
#define READ_SITE_OFFSET 5
__asm__(".text\n"
        ".p2align 4\n"
        ".globl raw_read\n"
        ".type raw_read, @function\n"
        "raw_read:\n"
        "\t.cfi_startproc\n"
        "\tmovl $0, %eax\n"
        "\tsyscall\n"
        "\tnop\n\tnop\n\tnop\n\tnop\n\tnop\n\tnop\n\tnop\n\tnop\n"
        "\tret\n"
        "\t.cfi_endproc\n"
        ".size raw_read, .-raw_read\n");

typedef uint64_t (*hook_count_fn)(uint64_t);

int main(void) {
    hook_count_fn hook_count =
        (hook_count_fn)dlsym(RTLD_DEFAULT, "reverie_liteinst_site_hook_count");
    const unsigned char *site_bytes = (const unsigned char *)raw_read + READ_SITE_OFFSET;
    uint64_t site = (uint64_t)(uintptr_t)site_bytes;
    if (site_bytes[0] != 0x0f || site_bytes[1] != 0x05) {
        printf("raw_read + %d is not a syscall instruction\n", READ_SITE_OFFSET);
        return 1;
    }
    uint64_t hooks[4] = {0, 0, 0, 0};
    char byte = 0;
    int rng = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
    if (rng < 0) {
        perror("open /dev/urandom");
        return 1;
    }
    if (hook_count) hooks[0] = hook_count(site);
    /* An invalid descriptor: Detcore does not ask for the user address
       limit, and the instruction becomes a patched site. */
    long warm = raw_read(-1, &byte, 1);
    if (hook_count) hooks[1] = hook_count(site);
    /* A zero-length random-device read: Detcore checks the buffer against
       the user address limit, which this process has not measured yet. */
    errno = 4242;
    long cold = raw_read(rng, &byte, 0);
    int cold_errno = errno;
    if (hook_count) hooks[2] = hook_count(site);
    /* The same read of a buffer beyond the limit, now cached: EFAULT. */
    errno = 4243;
    long cached = raw_read(rng, (void *)UINTPTR_MAX, 0);
    int cached_errno = errno;
    if (hook_count) hooks[3] = hook_count(site);
    printf("warm=%ld\n", warm);
    printf("cold=%ld errno=%d\n", cold, cold_errno);
    printf("cached=%ld errno=%d\n", cached, cached_errno);
    if (hook_count) {
        printf("hook entries per probe: warm=%lu cold=%lu cached=%lu\n",
               (unsigned long)(hooks[1] - hooks[0]), (unsigned long)(hooks[2] - hooks[1]),
               (unsigned long)(hooks[3] - hooks[2]));
    } else {
        printf("hook entries per probe: no in-guest runtime\n");
    }
    return 0;
}
"#;

fn user_address_errno_guest() -> &'static Path {
    USER_ADDRESS_ERRNO_GUEST.get_or_init(|| {
        let build_root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("liteinst-advanced");
        fs::create_dir_all(&build_root).expect("failed to create LiteInst guest directory");
        let source = build_root.join("user_address_errno.c");
        fs::write(&source, USER_ADDRESS_ERRNO_GUEST_SOURCE)
            .expect("failed to write the user-address errno guest");
        let guest = build_root.join("user_address_errno");
        let output = Command::new("cc")
            .args(["-O2", "-g", "-Wall", "-Wextra", "-Werror"])
            .arg(&source)
            .arg("-o")
            .arg(&guest)
            .arg("-ldl")
            .output()
            .expect("failed to run cc");
        assert!(
            output.status.success(),
            "{} compilation failed:\nstdout:\n{}\nstderr:\n{}",
            source.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        guest
    })
}

/// In-guest LiteInst runs Detcore on the guest's own thread, so the guest and
/// Detcore share one C `errno`. Detcore asks the backend for the user address
/// limit (`Guest::user_address_limit`) before it checks a random-device read's
/// buffer; on this backend the answer is measured in the guest process with
/// failing `process_vm_readv` range checks, which set `errno` to `EFAULT`.
/// The query must leave the guest's `errno` as it found it, also when Detcore
/// is entered through a patched site's installed hook, which, unlike the
/// SIGSYS fallback, does not restore `errno` itself.
///
/// One raw `read` instruction serves every probe: an invalid descriptor first
/// (no query; the instruction becomes a patched site), then a zero-length
/// random-device read (the first query, which measures), then the same read
/// of a buffer at the top of the address space (the cached answer, EFAULT).
/// Before each probe the guest sets a sentinel `errno` that no system call
/// sets. Linux, ptrace and in-guest LiteInst must print the same results with
/// the sentinel kept, and LiteInst must have entered the instruction's
/// installed hook once per probe.
#[test]
fn liteinst_in_guest_user_address_limit_queries_keep_the_guest_errno() {
    const PROBES: &str = "warm=-9\ncold=0 errno=4242\ncached=-14 errno=4243\n";
    let guest = user_address_errno_guest();
    let native = Command::new(guest)
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the user-address errno guest natively");
    assert!(native.status.success(), "native: {native:?}");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        format!("{PROBES}hook entries per probe: no in-guest runtime\n"),
        "native: {native:?}"
    );
    let _guard = hermit_run_guard();
    for (backend, hooks) in [
        ("ptrace", "no in-guest runtime"),
        ("liteinst", "warm=1 cold=1 cached=1"),
    ] {
        let mut command = Command::new(hermit_binary());
        command.args(["--log=off", "--backend", backend, "run"]);
        if backend == "liteinst" {
            command.arg("--max-timeslice=disabled");
        }
        let output = super::hermit_test::hermit_output(
            "hermit run",
            command
                .args(["--strict", "--"])
                .arg(guest)
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{backend}: {output:?}");
        assert_eq!(
            stdout,
            format!("{PROBES}hook entries per probe: {hooks}\n"),
            "{backend}: {output:?}"
        );
        if backend == "liteinst" {
            assert_in_guest_selected(&String::from_utf8_lossy(&output.stderr));
        }
    }
}

/// Full Linux siginfo survives both standard-signal coalescing orders.
#[test]
fn sigalrm_first_pending_metadata_matches_native_linux() {
    use detcore::Digest;
    use hermit::canonical_verdict::VerificationReport;

    use super::kvm_cancellation::bounded_command_with_timeout;
    use super::kvm_cancellation::bounded_read;

    let _guard = hermit_run_guard();
    let guest = sigalrm_fixture("sigalrm_first_copy");
    let mut failures = Vec::new();
    for (mode, expired, code, errno, value) in [
        ("guest-first", 1, -1, 73, 0x13579bdf),
        ("timer-first", 1, 128, 0, 0),
        ("guest-only", 0, -1, 73, 0x13579bdf),
        ("self-si-user", 0, 0, 73, 0x13579bdf),
    ] {
        // Attempt all four mandatory modes, retain every panic as failure,
        // and fail the body if any mode fails; catch_unwind is not a skip.
        let result = std::panic::catch_unwind(|| {
            let expected = format!(
                "mode={mode} hits=1 pending_before=1 pending_after=0 expired={expired} \
                 signo=14 code={code} errno={errno} value={value} pid_ok=1 uid_ok=1 raw128=1\n"
            );
            let directory = process_build_root(&format!("sigalrm-first-copy-native-{mode}"));
            let mut native = Command::new(&guest);
            native.arg(mode).stdin(Stdio::null());
            let status =
                bounded_command_with_timeout(&mut native, &directory, Duration::from_secs(57));
            let stdout = bounded_read(&directory.join("stdout"), 1024 * 1024);
            let stderr = bounded_read(&directory.join("stderr"), 16 * 1024 * 1024);
            assert_eq!(status.code(), Some(0), "native/{mode}: {stderr:?}");
            assert_eq!(stdout, expected.as_bytes(), "native/{mode}");
            assert!(stderr.is_empty(), "native/{mode}: {stderr:?}");

            // Existing helper keeps strict, verify-strict, nonempty INFO,
            // exact guest outputs, current typed schema, and the 57s cap.
            let verified = strict_sigalrm_fixture_run(&guest, "ptrace", Some("1"), "0", mode);
            let retained = process_build_root(&format!("sigalrm-fixture-ptrace-{mode}"));
            let report = VerificationReport::from_current_json_slice(&bounded_read(
                &retained.join("verify.json"),
                16 * 1024 * 1024,
            ))
            .expect("complete current first-copy verification report");
            // The helper already requires these; spell them out to prevent
            // accidental reuse of a looser output-only helper at integration.
            report
                .require_canonical_match()
                .expect("nonempty canonical INFO match");
            report
                .require_exact_output_match()
                .expect("exact guest output match");
            let outputs = report.compared_outputs.expect("compared guest outputs");
            for operand in [&outputs.left, &outputs.right] {
                assert_eq!(operand.exit_code, status.code(), "ptrace/{mode}");
                assert!(operand.signal.is_none(), "ptrace/{mode}");
                assert_eq!(operand.stdout_bytes, stdout.len() as u64, "ptrace/{mode}");
                assert_eq!(
                    operand.stdout_sha256,
                    Digest::new(&stdout).to_string(),
                    "ptrace/{mode}"
                );
                assert_eq!(operand.stderr_bytes, 0, "ptrace/{mode}");
                assert_eq!(
                    operand.stderr_sha256,
                    Digest::new(&stderr).to_string(),
                    "ptrace/{mode}"
                );
            }
            assert_eq!(verified, expected.as_bytes(), "ptrace/{mode}");
            assert_eq!(verified, stdout, "ptrace/{mode} versus native");
        });
        if result.is_err() {
            failures.push(mode);
        }
    }
    assert!(
        failures.is_empty(),
        "first-copy metadata modes failed: {failures:?}"
    );
}
