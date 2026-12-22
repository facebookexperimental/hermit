// Copyright (c) Meta Platforms, Inc. and affiliates.
// All rights reserved.
// Licensed under the BSD-style license in the LICENSE file.

//! The internal Buck matrix's standalone targets: the `tests/standalone`
//! scripts, the no-networking bind checks, `standalone_stacktrace_events` and
//! the `verify_replay` script, each run as its `buck_sh_test` runs it, with
//! Hermit as its first argument and in `HERMIT_BIN`.
//!
//! Each runs in a fresh directory that holds the two layouts the scripts name
//! relative to it: `hermetic_infra/hermit` (fbsource's path to this
//! repository, which `replay_trace.sh` searches) and `examples`. A fixed
//! `HERMIT_EPOCH` keeps the runs a script compares on one virtual clock, and
//! keeps Hermit from saving each run's inputs under `~/.cache/hermit`.
//!
//! `stacktrace_signal` is the one case this file does not run through its
//! script: the script captures Hermit's stderr to look for SIGQUIT in it,
//! so a Hermit policy refusal could reach the typed host-fact hook below
//! only if the script re-emitted Hermit's refusal status as its own, and
//! no shell test script may do that (a refusal status is Hermit's to
//! choose, and a script that can mint one can forge one). The Rust case
//! therefore launches Hermit with the script's exact arguments and hands
//! Hermit's own status and stderr to the hook. The script stays for
//! standalone use and for the internal Buck target that runs it directly,
//! where a refusal fails by name with Hermit's stderr shown.
//!
//! Not ported: `curl_client_only.sh` needs the network. `cat_proc_uptime.sh`
//! runs only as the internal Buck standalone target; it asserts that a
//! strict verified run renders `/proc/uptime` deterministically from virtual
//! time, strictly increasing across sleeps. The `strict_setitimer` and
//! `strict_timer_create` scripts are not standalone targets internally
//! either.

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;

/// The epoch every script's Hermit runs share.
const EPOCH: &str = "2026-01-01T00:00:00Z";

fn repository() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository")
}

/// The tests package's binary NAME, which a workspace build puts beside this
/// test's `hermit`.
fn workspace_binary(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_BIN_EXE_hermit")).with_file_name(name);
    assert!(
        path.is_file(),
        "{} is missing; build it with cargo build -p hermetic_infra_hermit_tests --bins",
        path.display()
    );
    path
}

/// `tests/c/simple/<name>.c`, compiled into DIRECTORY with EXTRA flags.
fn compile_c(name: &str, directory: &Path, extra: &[&str]) -> PathBuf {
    let source = repository()
        .join("tests/c/simple")
        .join(format!("{name}.c"));
    let binary = directory.join(name);
    let output = Command::new("cc")
        .args(["-O2", "-g"])
        .args(extra)
        .arg("-o")
        .arg(&binary)
        .arg(&source)
        .output()
        .unwrap_or_else(|error| panic!("cannot run cc for {}: {error}", source.display()));
    assert!(
        output.status.success(),
        "cc failed for {}:\n{}",
        source.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    binary
}

/// `name` found on this process's PATH, as `hermit_test` finds a guest named
/// without a directory.
fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

/// The guest a standalone program's Hermit runs run, whose declarations the
/// shared host-fact hook reads.
enum Guest<'a> {
    /// The program at this host path; `None` where none was found, so no
    /// guest declaration applies.
    Program(Option<&'a Path>),
    /// `MINIMAL_HELLO`: the `hello_nostdlib` binary built for each run.
    MinimalHello,
}

/// Run COMMAND as the internal target runs its program, in a fresh
/// directory with the layouts above, and return its output once the
/// shared host-fact hook has judged it. GUEST is what its Hermit runs
/// run. A typed skid-overshoot refusal is retried inside
/// `hermit_output_with`, exactly as it was when every case ran through
/// a script.
fn run_standalone_command(label: &str, guest: Guest<'_>, command: &mut Command) -> Output {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("failed to create the standalone test's directory");
    let work = directory.path().join("work");
    std::fs::create_dir_all(work.join("hermetic_infra")).unwrap();
    std::os::unix::fs::symlink(repository(), work.join("hermetic_infra/hermit")).unwrap();
    std::os::unix::fs::symlink(repository().join("examples"), work.join("examples")).unwrap();
    let minimal_hello = compile_c("hello_nostdlib", directory.path(), &["-nostdlib"]);
    command
        .current_dir(&work)
        .env("HERMIT_BIN", hermit_test::hermit_binary())
        .env("MINIMAL_HELLO", &minimal_hello)
        .env("HERMIT_EPOCH", EPOCH)
        .env("TMPDIR", directory.path());
    let (output, ()) = hermit_test::hermit_output_with(label, || {
        let output = command
            .output()
            .unwrap_or_else(|error| panic!("failed to run {label}: {error}"));
        (output, ())
    });
    // A program that stops at a Hermit run that refused it, with that
    // run's stderr in its own, hands the refusal to the shared hook
    // here, before its status is judged; the hook decides what
    // qualifies. Where the command is Hermit itself
    // (`stacktrace_signal`), the status and stderr are Hermit's own,
    // with nothing re-emitted in between.
    let guest = match guest {
        Guest::Program(program) => program,
        Guest::MinimalHello => Some(minimal_hello.as_path()),
    };
    hermit_test::abort_on_host_fact_v3_refusal_for(
        label,
        guest,
        true,
        output.status.code(),
        &String::from_utf8_lossy(&output.stderr),
    );
    output
}

/// Run PROGRAM with ARGS as the internal target does, and require it to
/// exit 0. GUEST is what its Hermit runs run.
fn run_standalone(label: &str, program: &Path, args: &[&Path], guest: Guest<'_>) {
    let output = run_standalone_command(label, guest, Command::new(program).args(args));
    assert!(
        output.status.success(),
        "{label} exited with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `tests/standalone/<name>.sh`, run with bash and Hermit as its argument.
fn run_script(name: &str) {
    let script = repository()
        .join("tests/standalone")
        .join(format!("{name}.sh"));
    // The program each script's Hermit runs run, as the script names it.
    // `minimal_hello_backtraces` runs MINIMAL_HELLO (below); a script named
    // nowhere here has no guest declaration for the hook to read.
    let program = match name {
        "env_var_passthru" => Some(PathBuf::from("/bin/env")),
        "replay_and_print_stacktraces" | "replay_chaos_trace" | "replay_trace" => on_path("bash"),
        // Named relative to the run's directory, whose `examples` is the
        // repository's.
        "validate_race_example_properties" => Some(repository().join("examples/race.sh")),
        _ => None,
    };
    let guest = if name == "minimal_hello_backtraces" {
        Guest::MinimalHello
    } else {
        Guest::Program(program.as_deref())
    };
    run_standalone(
        name,
        Path::new("bash"),
        &[script.as_path(), hermit_test::hermit_binary()],
        guest,
    );
}

macro_rules! standalone_scripts {
    ($($(#[ignore = $reason:literal])? $name:ident,)+) => {
        $(
            #[test]
            $(#[ignore = $reason])?
            fn $name() {
                run_script(stringify!($name));
            }
        )+
    };
}

standalone_scripts! {
    env_var_passthru,
    minimal_hello_backtraces,
    replay_and_print_stacktraces,
    replay_chaos_trace,
    replay_trace,
    #[ignore = "over budget: 26.0 CPU-s (killed at the cap; its runs go two at a time) against the 22 CPU-s per-test cap in the pinned root, 2026-10-15"]
    validate_race_example_properties,
}

/// The judgement `stacktrace_signal.sh` makes of one finished Hermit run,
/// on Hermit's own exit code and stderr. A policy refusal fails whatever
/// its stderr happens to mention, because the run the signal was meant to
/// interrupt never completed; the host-fact hook has already recorded the
/// counted skip and aborted where the refusal qualifies, and a typed
/// skid refusal has already spent its retries, so a refusal that reaches
/// this point is an ordinary failure. Every other outcome stands or falls
/// on the script's one check, SIGQUIT in the log: Hermit itself dies by
/// that signal on success, so this case cannot require an exit code.
fn stacktrace_signal_outcome(code: Option<i32>, stderr: &str) -> Result<(), &'static str> {
    if code == Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT) {
        return Err(
            "Hermit refused the run by policy, and the refusal does not qualify as a host fact",
        );
    }
    if stderr.contains("SIGQUIT") {
        Ok(())
    } else {
        Err("did not find SIGQUIT as expected in the log")
    }
}

/// `standalone__stacktrace_signal`, with Hermit launched from here rather
/// than through `tests/standalone/stacktrace_signal.sh` (see the module
/// docs). The arguments, working directory, environment and guest are the
/// script's, so the typed hook reads the same `/bin/date` declarations and
/// the same explicit-profile and environment rules it read before; the
/// only thing that changed is that the status and stderr it classifies
/// are Hermit's, not a shell's re-emission of them. Equivalent if we use
/// SIGABRT, SIGINT, etc.
#[test]
fn stacktrace_signal() {
    let output = run_standalone_command(
        "stacktrace_signal",
        Guest::Program(Some(Path::new("/bin/date"))),
        Command::new(hermit_test::hermit_binary()).args([
            "--log=info",
            "run",
            "-u",
            "--stacktrace-signal=SIGQUIT",
            "--stacktrace-event=10",
            "--record-preemptions",
            "/bin/date",
        ]),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    if let Err(reason) = stacktrace_signal_outcome(output.status.code(), &stderr) {
        panic!(
            "stacktrace_signal: {reason}\nstatus: {}\nstdout:\n{}\nstderr:\n{stderr}",
            output.status,
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

/// `test_no_networking_network_bind` and `_full`: a guest that binds a port
/// runs under Hermit's default networking without error.
fn run_no_networking(binary: &str) {
    let script = repository().join("tests/standalone/test_no_networking_network_bind.sh");
    let guest = workspace_binary(binary);
    run_standalone(
        binary,
        Path::new("bash"),
        &[
            script.as_path(),
            hermit_test::hermit_binary(),
            guest.as_path(),
        ],
        Guest::Program(Some(&guest)),
    );
}

#[test]
fn no_networking_network_bind() {
    run_no_networking("network_bind_rs");
}

/// The guest binds every port from 32768 to 65534, 32,767 listeners, each a
/// few syscalls through ptrace.
#[test]
#[ignore = "over budget: 14.5 CPU-s unloaded, killed at the 22 CPU-s per-test cap (exit 124 at 24.3 s) in the 838f2582 validation, 2026-10-15"]
fn no_networking_network_bind_full() {
    run_no_networking("network_bind_full_rs");
}

/// `test_standalone_stacktrace_events__<target>`: the
/// `standalone_stacktrace_events` program checks the stack traces Hermit
/// prints for scheduled events of TARGET.
fn run_stacktrace_events(label: &str, target: &Path) {
    let program = workspace_binary("standalone_stacktrace_events");
    run_standalone(
        label,
        &program,
        &[hermit_test::hermit_binary(), target],
        Guest::Program(Some(target)),
    );
}

#[test]
fn stacktrace_events_nanosleep_threads_nocrash() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let target = compile_c("nanosleep-threads-nocrash", directory.path(), &["-pthread"]);
    run_stacktrace_events("stacktrace_events nanosleep-threads-nocrash", &target);
}

#[test]
fn stacktrace_events_nanosleep_threads_simple() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let target = compile_c("nanosleep-threads-simple", directory.path(), &["-pthread"]);
    run_stacktrace_events("stacktrace_events nanosleep-threads-simple", &target);
}

#[test]
fn stacktrace_events_cas_sequence_easy() {
    let target = workspace_binary("chaos_cas_sequence_bin");
    run_stacktrace_events("stacktrace_events cas_sequence_easy", &target);
}

/// `verify_replay__nanosleep-threads-simple`: tests/util's script records a
/// chaotic run's preemptions, replays them, and requires identical output.
#[test]
fn verify_replay_nanosleep_threads_simple() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let target = compile_c("nanosleep-threads-simple", directory.path(), &["-pthread"]);
    let script = repository().join("tests/util/hermit_verify_trace_replay.sh");
    run_standalone(
        "verify_replay nanosleep-threads-simple",
        Path::new("bash"),
        &[script.as_path(), target.as_path()],
        Guest::Program(Some(&target)),
    );
}
