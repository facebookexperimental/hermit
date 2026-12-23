/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A skid-overshoot refusal is a run's class only when it is the run's only
//! failure (`refusal_precedence` and `classify_unwrapped` in hermit-cli's
//! library), checked on whole ptrace runs in which a skid-overshoot report and
//! another failure both occur, on each entry kind that finishes a run through
//! `SkidOvershoots::refuse`: a plain `hermit run`, an audited run (`--audit`,
//! which captures the guest's output), `hermit record start`, `hermit run
//! --verify` (whose errored run its verify finish, `finish_with_count`,
//! refuses) and `hermit record start --verify` (which records with captured
//! output). No replay is run: the hook would file its report in the recording
//! too, and a recording refused for its report is not kept, so no kept
//! recording replays with one.
//!
//! The guest is x86-64 code (inline `syscall` instructions with x86-64 syscall
//! numbers, an x86-64 CPU profile and image), so the target is compiled only
//! for x86_64.
//!
//! Whether a precise timer event is late is host timing, so these runs take
//! their report from Detcore's test-only hook, the cargo feature
//! `detcore/rcb-overshoot-test-hook` that this target requires: the guest names
//! its thread [`detcore::RCB_OVERSHOOT_TEST_MARKER`] with
//! `prctl(PR_SET_NAME, ...)`, and Detcore files one report in that call's
//! callback, at the same point of every run. The marker exists only with the
//! feature, so this target does not build without it. The hook is a Cargo
//! feature, not `cfg(test)`: it is compiled into any build that enables it,
//! an `--all-features` build or one that names the feature, and it is absent
//! from every shipped recipe, none of which enables it.
//!
//! Which failure decides the class:
//! - A determinism loss in a finished run whose caller refuses it, a plain or
//!   an audited run, and a deadlock under Hermit's model in a run whose entry
//!   reports it as the run's failure (a plain or an audited run, and `hermit
//!   run --verify` whose `--verify-allow` rejects it), are built by Hermit
//!   after the run, beside the skid refusal. They take their own class, where
//!   the skid refusal used to decide it, and the skid refusal stays on stderr
//!   as their context. Such a run is refused for its loss alike without a
//!   report, and names the loss's reasons once, above the refusal that says
//!   they are named above. A deadlock beside the refusal is not called a
//!   native hang or a hermit bug.
//! - A recording refuses no loss and keeps a deadlocked guest's recording,
//!   and `hermit run --verify` with an admitting `--verify-allow` compares a
//!   deadlocked run: each accepts that result. Beside a report an accepted
//!   loss or outcome is not judged, so the report is the run's only failure
//!   and decides its class (a retryable SkidOvershoot), and nothing of the run
//!   is kept or compared; without the report the same run is kept or
//!   compared. Host timing, which decides whether a precise timer event is
//!   late, thus changes only the number of retries, never what is accepted.
//!   An analyze or bisect trial accepts no outcome: it refuses every outcome
//!   with the outcome's own class, so beside a report a trial's outcome keeps
//!   its class, as an audited run's does. Its finish is checked by
//!   hermit-cli's unit tests, not here.
//! - A policy refusal from inside the run takes its own class on ptrace with
//!   or without the ranking: Detcore's refusal of a syscall in a plain run
//!   exits the run's process with the refusal's status before any skid report
//!   is read, and a refusal that ends the backend's run (a record run's
//!   refused syscall, Reverie's refusal of a syscall through its untraced
//!   stub) is classed by that failure first. Those runs pin that no entry
//!   kind lets a skid report mask a policy refusal.

#![cfg(target_arch = "x86_64")]

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::sync::OnceLock;

use detcore_model::HERMIT_GUEST_DEADLOCK_EXIT;
use detcore_model::HERMIT_MODEL_DEADLOCK_LINE;
use detcore_model::HERMIT_POLICY_REFUSAL_EXIT;

/// The guest. It names its thread `argv[1]` with `prctl(PR_SET_NAME, ...)`,
/// which files the hook's one report when `argv[1]` is the marker, writes
/// `marked`, and then does what `argv[2]` says ([`Then`]). It is freestanding
/// and static, so an audited run's image needs no C library.
const GUEST_SOURCE: &str = r#"
typedef unsigned long u64;
static long sys6(long n, long a, long b, long c, long d, long e, long f) {
    long ret;
    register long r10 __asm__("r10") = d;
    register long r8 __asm__("r8") = e;
    register long r9 __asm__("r9") = f;
    __asm__ volatile("syscall"
                     : "=a"(ret)
                     : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9)
                     : "rcx", "r11", "memory");
    return ret;
}
static long sys1(long n, long a) { return sys6(n, a, 0, 0, 0, 0, 0); }
static u64 length(const char *s) { u64 n = 0; while (s[n] != '\0') n++; return n; }
static void say(const char *s) { sys6(1, 1, (long)s, (long)length(s), 0, 0, 0); }
static int same(const char *a, const char *b) {
    while (*a != '\0' && *a == *b) { a++; b++; }
    return *a == *b;
}
static void leave(long status) { for (;;) sys1(231, status); }
static int never_woken;
void guest_main(long *stack) {
    long argc = stack[0];
    char **argv = (char **)(stack + 1);
    if (argc != 3) leave(64);
    /* prctl(PR_SET_NAME, argv[1]): the hook's mark when argv[1] is the marker. */
    if (sys6(157, 15, (long)argv[1], 0, 0, 0, 0) != 0) leave(65);
    say("marked\n");
    const char *mode = argv[2];
    if (same(mode, "alone")) leave(0);
    if (same(mode, "loss")) {
        /* clone(CLONE_NEWPID | SIGCHLD): the child is a new PID namespace's init. */
        long init = sys6(56, 0x20000000 | 17, 0, 0, 0, 0, 0);
        if (init < 0) leave(66);
        if (init == 0) {
            /* The init leaves a child waiting forever and exits. Linux kills
               the child when the namespace ends, at a moment the host chooses,
               which Detcore records as a determinism loss. */
            long child = sys1(57, 0);
            if (child < 0) leave(67);
            if (child == 0) for (;;) sys1(34, 0);
            leave(0);
        }
        int status = -1;
        if (sys6(61, init, (long)&status, 0, 0, 0, 0) != init || status != 0) leave(68);
        say("init exited 0\n");
        leave(0);
    }
    if (same(mode, "deadlock")) {
        /* FUTEX_WAIT on a word nobody wakes: a deadlock under Hermit's model. */
        for (;;) sys6(202, (long)&never_woken, 0, 0, 0, 0, 0);
    }
    if (same(mode, "refused-syscall")) {
        /* restart_syscall with no restart pending, which Detcore refuses
           under the fail-closed unsupported-syscall policy. */
        sys1(219, 0);
        leave(69);
    }
    if (same(mode, "untraced-stub")) {
        /* getpid through the untraced syscall of Reverie's private page at
           0x71000000: Reverie ends the run at the ud2 after it. */
        __asm__ volatile("mov $39, %%eax\n\tmovabs $0x71000000, %%r11\n\tjmp *%%r11"
                         ::: "rax", "r11", "memory");
    }
    leave(64);
}
__asm__(".globl _start\n"
        "_start:\n"
        " mov %rsp, %rdi\n"
        " and $-16, %rsp\n"
        " call guest_main\n"
        " hlt\n");
"#;

/// What the guest does after its mark (`argv[2]`).
#[derive(Clone, Copy, Debug)]
enum Then {
    /// Exit 0: the report is the run's only failure.
    Alone,
    /// Leave a PID namespace whose init exits beside a live child, which
    /// Detcore records as a determinism loss, then exit 0.
    Loss,
    /// Wait on a futex nobody wakes: a deadlock under Hermit's model.
    Deadlock,
    /// Call `restart_syscall` with no restart pending, which Detcore refuses.
    RefusedSyscall,
    /// Make a syscall through Reverie's untraced private-page stub, which
    /// Reverie refuses.
    UntracedStub,
}

impl Then {
    fn arg(self) -> &'static str {
        match self {
            Then::Alone => "alone",
            Then::Loss => "loss",
            Then::Deadlock => "deadlock",
            Then::RefusedSyscall => "refused-syscall",
            Then::UntracedStub => "untraced-stub",
        }
    }
}

/// How the run is started: each finishes the run at its own call of
/// `SkidOvershoots::refuse`.
#[derive(Clone, Copy, Debug)]
enum Entry {
    /// `hermit run`: `run_with_backend_timeout_claiming`.
    Plain,
    /// `hermit run --audit`: the output-capturing run,
    /// `run_with_output_backend_timeout_claiming`.
    Audited,
    /// `hermit record start`: `record_to_async`.
    Recorded,
    /// `hermit record start --verify`: the recording with captured output,
    /// `record_with_output_async`, whose log goes to a verification log, not
    /// to stderr.
    RecordedVerified,
}

static GUEST: OnceLock<PathBuf> = OnceLock::new();

fn guest() -> &'static Path {
    GUEST.get_or_init(|| {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("skid-refusal-ranking-guest")
            .join(std::process::id().to_string());
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("guest.c");
        std::fs::write(&source, GUEST_SOURCE).unwrap();
        let guest = root.join("guest");
        let output = Command::new("cc")
            .args([
                "-nostdlib",
                "-nodefaultlibs",
                "-ffreestanding",
                "-fno-builtin",
                "-fno-stack-protector",
                "-static",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-o",
            ])
            .arg(&guest)
            .arg(&source)
            .output()
            .expect("failed to run cc for the guest");
        assert!(
            output.status.success(),
            "guest compilation failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        guest
    })
}

fn sha256_hex(data: &[u8]) -> String {
    detcore::Digest::new(data).to_string()
}

fn write_blob(root: &Path, bytes: &[u8]) -> String {
    let hex = sha256_hex(bytes);
    let path = root.join("blobs").join("sha256").join(&hex);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    hex
}

/// An `oci-dir:` image at `root` holding the guest as `/bin/guest`, as the
/// audited run requires, and an empty `/test`. The empty directory matters
/// under validation, where `configure_guest_execution` points every run at
/// a fresh tmpfs there (`HERMIT_E2E_EMPTY_WORKDIR`): an audited run never
/// creates a mount target in the image's cached tree, so an image without
/// one is refused before the guest starts. The helper can't fix that from
/// its side, since exempting audited runs would drop the isolation the
/// mount exists to give, so an image a configured run audits carries the
/// directory itself.
fn write_image(root: &Path) {
    let guest = std::fs::read(guest()).unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    let mut add = |path: &str, kind: tar::EntryType, mode: u32, data: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_mtime(1_700_000_000);
        header.set_size(data.len() as u64);
        builder.append_data(&mut header, path, data).unwrap();
    };
    add("bin/", tar::EntryType::Directory, 0o755, b"");
    add("bin/guest", tar::EntryType::Regular, 0o755, &guest);
    add("test/", tar::EntryType::Directory, 0o755, b"");
    let layer = builder.into_inner().unwrap();
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("oci-layout"),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )
    .unwrap();
    let config = serde_json::to_vec(&serde_json::json!({
        "architecture": "amd64",
        "os": "linux",
        "config": {"Env": ["PATH=/bin"], "Cmd": ["/bin/guest"]},
        "rootfs": {"type": "layers", "diff_ids": [format!("sha256:{}", sha256_hex(&layer))]},
    }))
    .unwrap();
    let config_hex = write_blob(root, &config);
    let layer_hex = write_blob(root, &layer);
    let manifest = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": format!("sha256:{config_hex}"),
            "size": config.len(),
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": format!("sha256:{layer_hex}"),
            "size": layer.len(),
        }],
    }))
    .unwrap();
    let manifest_hex = write_blob(root, &manifest);
    let index = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": format!("sha256:{manifest_hex}"),
            "size": manifest.len(),
            "platform": {"architecture": "amd64", "os": "linux"},
        }],
    }))
    .unwrap();
    std::fs::write(root.join("index.json"), index).unwrap();
}

/// One run of the guest, marked with `name`, on `entry`, with Hermit options
/// `extra`, under an outer deadline, in `scratch`. Hermit is run directly,
/// once: `hermit_test::hermit_output` retries a skid refusal, which is what
/// these runs examine. It is the binary Cargo built for this target, with the
/// hook, never a `HERMIT_BIN` that may lack it.
fn run_in(scratch: &Path, entry: Entry, name: &str, then: Then, extra: &[&str]) -> Output {
    let mut command = Command::new("timeout");
    command
        .args(["--kill-after", "5s", "120s"])
        .arg(env!("CARGO_BIN_EXE_hermit"));
    match entry {
        Entry::Plain => {
            command.args(["run", "--strict"]);
            command.args(extra);
            command.arg("--").arg(guest());
        }
        Entry::Audited => {
            let image = scratch.join("image");
            write_image(&image);
            command
                .arg("run")
                .arg(format!("--image=oci-dir:{}", image.display()))
                .arg("--cpu-profile=x86-64-v2")
                .arg(format!("--audit={}", scratch.join("record").display()));
            command.args(extra);
            command.args(["--", "/bin/guest"]);
        }
        Entry::Recorded => {
            command
                .args(["record", "start"])
                .arg(format!("--data-dir={}", scratch.join("data").display()));
            command.args(extra);
            command.arg("--").arg(guest());
        }
        Entry::RecordedVerified => {
            command
                .args(["record", "start", "--verify"])
                .arg(format!("--data-dir={}", scratch.join("data").display()));
            command.args(extra);
            command.arg("--").arg(guest());
        }
    }
    command.args([name, then.arg()]);
    command
        .env("XDG_CACHE_HOME", scratch.join("cache"))
        .stdin(Stdio::null());
    hermit_test::configure_guest_execution(&mut command);
    command
        .output()
        .unwrap_or_else(|error| panic!("failed to run {command:?}: {error}"))
}

/// [`run_in`] a fresh scratch directory, the marker naming the thread.
fn run(entry: Entry, then: Then) -> Output {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    run_in(
        scratch.path(),
        entry,
        detcore::RCB_OVERSHOOT_TEST_MARKER,
        then,
        &[],
    )
}

/// The line prefixes of Hermit's one-line classifications (as
/// `common/skid_overshoot.rs` lists them).
const CLASS_PREFIXES: [&str; 7] = [
    "HERMIT_POLICY_REFUSAL",
    "HERMIT_INTERNAL_FAILURE",
    "HERMIT_SIGNAL_DEATH",
    "HERMIT_RUN_TIMEOUT",
    "HERMIT_LOG_CAP",
    "HERMIT_MODEL_DEADLOCK",
    "HERMIT_TASK_PANIC",
];

/// The text of the hook's report, as Detcore's `report_rcb_overshoot` writes
/// it for every skid-overshoot report.
const REPORT_TEXT: &str = "HERMIT_SKID_OVERSHOOT prehook: PMU RCB overshoot!";

/// The text by which a skid refusal counts the hook's one report.
const SKID_REFUSAL_TEXT: &str = "observed 1 HERMIT_SKID_OVERSHOOT report(s)";

/// The class line of a skid refusal, before its count.
const SKID_CLASS_PREFIX: &str =
    "HERMIT_POLICY_REFUSAL class=policy-refusal cause=skid-overshoot count=";

/// The class line of a determinism-loss refusal.
const LOSS_CLASS_LINE: &str = "HERMIT_POLICY_REFUSAL class=policy-refusal cause=determinism-loss";

/// The class line of a policy refusal.
const REFUSAL_CLASS_LINE: &str = "HERMIT_POLICY_REFUSAL class=policy-refusal";

/// The kernel's kill of the namespace child the init left
/// ([`Then::Loss`]), as Reverie logs a guest's death by a signal.
const NAMESPACE_KILL: [&str; 2] = ["guest terminated by signal", "signal=SIGKILL"];

/// The line that names [`Then::Loss`]'s determinism loss, before its details.
const NAMESPACE_LOSS_LINE: &str = "determinism loss recorded: PID namespace init";

/// The text by which a determinism-loss refusal counts [`Then::Loss`]'s one
/// loss; the refusal says the loss's reasons are named above it.
const LOSS_REFUSAL_TEXT: &str = "this run recorded 1 determinism loss reason(s)";

/// The deadlock report Detcore's scheduler prints.
const DEADLOCK_REPORT: &str = "Deadlock detected: thread(s) waiting on futex";

/// The advice a deadlock's text gives without a skid report, which beside
/// one it must not give: a late precise timer event moved a preemption
/// point, so the deadlock may be timing-made.
const HERMIT_BUG_ADVICE: &str = "report it as a hermit bug";

/// The deadlock's text beside a skid report, in place of that advice.
const SKID_DEADLOCK_TEXT: &str = "it is not evidence of a hermit bug";

/// The text that names an accepted deadlock a skid report left unjudged
/// (`hermit::UnjudgedOutcome`).
const UNJUDGED_DEADLOCK_TEXT: &str = "the run ended in a deadlock under Hermit's model, which is \
                                      not judged beside a late precise timer event";

/// The refused syscall, as Detcore's refusal names it.
const REFUSED_SYSCALL: &str = "unsupported syscall: restart_syscall";

/// Reverie's refusal of a syscall through its untraced stub.
const UNTRACED_STUB: &str = "untraced private-page stub";

fn describe(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The run's class lines, one per classification Hermit printed.
fn class_lines(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .map(str::trim_end)
        .filter(|line| CLASS_PREFIXES.iter().any(|prefix| line.starts_with(prefix)))
        .collect()
}

/// Checks, in this order, that the hook filed its one report in `output`'s
/// run; that the run's other failure happened, shown by a stderr line holding
/// every part of `failure`, which any classification prints; and that the run
/// ended with `status` and the one class line `class`.
fn assert_ranked(output: &Output, failure: &[&str], status: i32, class: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches(REPORT_TEXT).count(),
        1,
        "the hook's one report must be on stderr\n{}",
        describe(output)
    );
    assert!(
        stderr
            .lines()
            .any(|line| failure.iter().all(|part| line.contains(part))),
        "the run's other failure ({failure:?}) must be on stderr\n{}",
        describe(output)
    );
    assert_eq!(
        (output.status.code(), class_lines(&stderr)),
        (Some(status), vec![class]),
        "{}",
        describe(output)
    );
}

/// Checks that `output`'s run, which recorded [`Then::Loss`]'s one loss, was
/// refused for it: the refusal counts the loss and names the guest's status
/// 0, and the loss is named once, on a line above the refusal, which says
/// that its reasons are named above.
fn assert_refused_for_the_loss(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr.lines().collect();
    let refusal = lines
        .iter()
        .position(|line| line.contains(LOSS_REFUSAL_TEXT));
    assert!(
        refusal.is_some() && stderr.contains("the guest exited with status 0"),
        "the refusal must count the loss and name the guest's status\n{}",
        describe(output)
    );
    let named: Vec<usize> = (0..lines.len())
        .filter(|&at| lines[at].starts_with(NAMESPACE_LOSS_LINE))
        .collect();
    assert!(
        matches!((named.as_slice(), refusal), ([at], Some(refusal)) if *at < refusal),
        "the loss must be named once, above the refusal\n{}",
        describe(output)
    );
}

/// A finished run that claims determinism and recorded a loss is refused for
/// the loss, built from the guest's status, beneath the skid refusal: its
/// class is DeterminismLoss. Before the ranking the skid refusal took the
/// finished run first and its class was SkidOvershoot. Returns the run.
fn assert_loss_outranks_the_report(entry: Entry) -> Output {
    let output = run(entry, Then::Loss);
    assert_ranked(
        &output,
        &NAMESPACE_KILL,
        HERMIT_POLICY_REFUSAL_EXIT,
        LOSS_CLASS_LINE,
    );
    assert_refused_for_the_loss(&output);
    output
}

/// The same run without the report, its thread named other than the marker,
/// is refused for its loss alike: the same status, class line and refusal.
fn assert_loss_refused_alike_without_a_report(entry: Entry) {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let output = run_in(scratch.path(), entry, "not-the-marker", Then::Loss, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains(REPORT_TEXT)
            && stderr
                .lines()
                .any(|line| NAMESPACE_KILL.iter().all(|part| line.contains(part))),
        "the run must record its loss and file no report\n{}",
        describe(&output)
    );
    assert_eq!(
        (output.status.code(), class_lines(&stderr)),
        (Some(HERMIT_POLICY_REFUSAL_EXIT), vec![LOSS_CLASS_LINE]),
        "{}",
        describe(&output)
    );
    assert_refused_for_the_loss(&output);
}

/// Checks that a deadlock that outranks its skid report keeps the skid
/// refusal on stderr, as its context, and that its text names the late
/// precise timer event in place of sending the user to report a hermit bug.
/// Before this was checked, the parent dropped the refusal at the container
/// boundary and printed the deadlock's usual text.
fn assert_the_skid_refusal_is_the_deadlocks_context(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(SKID_REFUSAL_TEXT),
        "the skid refusal must stay on stderr beside the deadlock\n{}",
        describe(output)
    );
    assert!(
        stderr.contains(SKID_DEADLOCK_TEXT) && !stderr.contains(HERMIT_BUG_ADVICE),
        "beside a skid report the deadlock must not be called a hermit bug\n{}",
        describe(output)
    );
}

/// A deadlock under Hermit's model beside the report, in a run whose entry
/// reports the deadlock as the run's failure, keeps its own class (121,
/// `HERMIT_MODEL_DEADLOCK`), with the skid refusal as its context. Before the
/// ranking it was SkidOvershoot.
fn assert_deadlock_outranks_the_report(entry: Entry) {
    let output = run(entry, Then::Deadlock);
    assert_ranked(
        &output,
        &[DEADLOCK_REPORT],
        HERMIT_GUEST_DEADLOCK_EXIT,
        HERMIT_MODEL_DEADLOCK_LINE,
    );
    assert_the_skid_refusal_is_the_deadlocks_context(&output);
}

/// The recordings `hermit record start` committed to the data directory
/// `data`: every directory in it but the uncommitted recordings' `tmp`. A
/// data directory that does not exist holds none: a run can fail before it
/// creates one. Every other failure to list the directory, or to read an
/// entry or its type, is an error, so an inventory that could not be read
/// can never pass as an empty one.
fn recordings_in(data: &Path) -> Result<Vec<String>, String> {
    let entries = match std::fs::read_dir(data) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "the recording inventory {} is unreadable: {error}",
                data.display()
            ));
        }
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "an entry of the recording inventory {} is unreadable: {error}",
                data.display()
            )
        })?;
        let file_type = entry.file_type().map_err(|error| {
            format!(
                "the type of {} is unreadable: {error}",
                entry.path().display()
            )
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_dir() && name != "tmp" {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Checks that no recording was committed to `data` by the run whose output
/// is `output`, from an inventory that was actually read
/// ([`recordings_in`]).
fn assert_no_recording_kept(data: &Path, output: &Output) {
    let kept = recordings_in(data).unwrap_or_else(|error| panic!("{error}\n{}", describe(output)));
    assert_eq!(
        kept,
        Vec::<String>::new(),
        "no recording may be kept from a run with a skid report\n{}",
        describe(output)
    );
}

/// The required artifact at `file`, as its text and its parsed JSON. A file
/// that is missing or unreadable, or that is not JSON, is an error, never
/// comparison data: two runs that both omit an artifact must not compare
/// equal by their error strings.
fn required_artifact(file: &Path) -> Result<(String, serde_json::Value), String> {
    let text = std::fs::read_to_string(file).map_err(|error| {
        format!(
            "required artifact {} is unreadable: {error}",
            file.display()
        )
    })?;
    let value = serde_json::from_str(&text).map_err(|error| {
        format!(
            "required artifact {} is not valid JSON: {error}",
            file.display()
        )
    })?;
    Ok((text, value))
}

#[test]
fn a_plain_runs_determinism_loss_outranks_its_skid_report() {
    assert_loss_outranks_the_report(Entry::Plain);
}

#[test]
fn an_audited_runs_determinism_loss_outranks_its_skid_report() {
    // The refusal keeps the guest's captured output (marked, init exited 0).
    let output = assert_loss_outranks_the_report(Entry::Audited);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("the refused run captured 21 byte(s) of stdout and 0 of stderr"),
        "{}",
        describe(&output)
    );
}

/// Without a report, a plain and an audited run refuse the same loss in the
/// same class as with one, so whether a precise timer event was late, which
/// is host timing, never changes how the loss is judged.
#[test]
fn a_plain_or_audited_runs_determinism_loss_is_refused_alike_without_a_skid_report() {
    for entry in [Entry::Plain, Entry::Audited] {
        assert_loss_refused_alike_without_a_report(entry);
    }
}

/// A recording refuses no determinism loss, so a report beside its loss is its
/// only failure: the skid refusal is its class (cause=skid-overshoot), and a
/// retry judges the run afresh. Without the report the same recording is
/// kept, with the guest's status 0, so the report, which host timing decides,
/// never turns the accepted loss into a refusal that no retry can clear.
#[test]
fn a_recording_judges_its_determinism_loss_alike_with_or_without_a_skid_report() {
    let output = run(Entry::Recorded, Then::Loss);
    assert_ranked(
        &output,
        &NAMESPACE_KILL,
        HERMIT_POLICY_REFUSAL_EXIT,
        &format!("{SKID_CLASS_PREFIX}1"),
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains(LOSS_REFUSAL_TEXT),
        "a recording is not refused for its loss\n{}",
        describe(&output)
    );
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let kept = run_in(
        scratch.path(),
        Entry::Recorded,
        "not-the-marker",
        Then::Loss,
        &[],
    );
    let stderr = String::from_utf8_lossy(&kept.stderr);
    assert!(
        kept.status.success()
            && class_lines(&stderr).is_empty()
            && !stderr.contains(REPORT_TEXT)
            && stderr
                .lines()
                .any(|line| NAMESPACE_KILL.iter().all(|part| line.contains(part))),
        "without a report the recording of the same loss must be kept\n{}",
        describe(&kept)
    );
}

#[test]
fn a_plain_runs_deadlock_outranks_its_skid_report() {
    assert_deadlock_outranks_the_report(Entry::Plain);
}

#[test]
fn an_audited_runs_deadlock_outranks_its_skid_report() {
    assert_deadlock_outranks_the_report(Entry::Audited);
}

/// A recording keeps a deadlocked guest's recording, so it accepts the
/// outcome. Beside a skid report the outcome is not judged: the report is the
/// run's only failure, a retryable skid refusal (cause=skid-overshoot
/// count=1) that names the deadlock it left unjudged, and no recording is
/// kept. Before this was checked, the deadlock was the run's class (121),
/// and nothing kept the recording or retried the run.
#[test]
fn a_recordings_deadlock_beside_a_skid_report_is_not_judged_and_not_kept() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let output = run_in(
        scratch.path(),
        Entry::Recorded,
        detcore::RCB_OVERSHOOT_TEST_MARKER,
        Then::Deadlock,
        &[],
    );
    assert_ranked(
        &output,
        &[DEADLOCK_REPORT],
        HERMIT_POLICY_REFUSAL_EXIT,
        &format!("{SKID_CLASS_PREFIX}1"),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(SKID_REFUSAL_TEXT) && stderr.contains(UNJUDGED_DEADLOCK_TEXT),
        "the skid refusal must name the deadlock it left unjudged\n{}",
        describe(&output)
    );
    assert_no_recording_kept(&scratch.path().join("data"), &output);
}

/// Without the report the same recording is kept, with the deadlock's status
/// and class line (121, `HERMIT_MODEL_DEADLOCK`): the deadlock is accepted on
/// a run without a skid report, and only there.
#[test]
fn a_recordings_deadlock_without_a_skid_report_is_kept() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let output = run_in(
        scratch.path(),
        Entry::Recorded,
        "not-the-marker",
        Then::Deadlock,
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains(REPORT_TEXT) && stderr.contains(DEADLOCK_REPORT),
        "the run must deadlock and file no report\n{}",
        describe(&output)
    );
    assert_eq!(
        (output.status.code(), class_lines(&stderr)),
        (
            Some(HERMIT_GUEST_DEADLOCK_EXIT),
            vec![HERMIT_MODEL_DEADLOCK_LINE]
        ),
        "{}",
        describe(&output)
    );
    assert_eq!(
        recordings_in(&scratch.path().join("data"))
            .unwrap_or_else(|error| panic!("{error}\n{}", describe(&output)))
            .len(),
        1,
        "the deadlocked guest's recording must be kept\n{}",
        describe(&output)
    );
}

/// `hermit run --verify`'s first run, deadlocked beside the report, is refused
/// by the verify run's finish (`finish_with_count`), and the deadlock is the
/// run's class (121, `HERMIT_MODEL_DEADLOCK`), with the skid refusal as its
/// context on stderr and in the verify report's run_failed detail. Before
/// the ranking it was SkidOvershoot. A verify run logs to its verification
/// log, which `--print-verify-logs` echoes to stderr when the first run
/// fails, so the report and the deadlock are checked there.
#[test]
fn a_verified_runs_deadlock_outranks_its_skid_report() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let verdict = scratch.path().join("verify.json");
    let verdict_arg = format!("--verify-json={}", verdict.display());
    let output = run_in(
        scratch.path(),
        Entry::Plain,
        detcore::RCB_OVERSHOOT_TEST_MARKER,
        Then::Deadlock,
        &["--verify", "--print-verify-logs", verdict_arg.as_str()],
    );
    assert_ranked(
        &output,
        &[DEADLOCK_REPORT],
        HERMIT_GUEST_DEADLOCK_EXIT,
        HERMIT_MODEL_DEADLOCK_LINE,
    );
    assert_the_skid_refusal_is_the_deadlocks_context(&output);
    let (_, report) = required_artifact(&verdict)
        .unwrap_or_else(|error| panic!("{error}\n{}", describe(&output)));
    let reason = &report["no_result_reason"];
    assert!(
        reason["kind"] == "run_failed"
            && reason["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains(SKID_REFUSAL_TEXT)),
        "the verify report must record the failed run with the skid refusal: {report}\n{}",
        describe(&output)
    );
}

/// `hermit run --verify --verify-allow=failure` compares a run that ended in
/// a deadlock, so it accepts the outcome. Beside a skid report the outcome is
/// not judged: the report is the run's only failure, a retryable skid refusal
/// (cause=skid-overshoot count=1) that names the deadlock, the verify report
/// records the skid as its infrastructure error, and nothing is compared. At
/// first the deadlock was the run's class (121), and nothing retried it.
#[test]
fn a_verify_allowed_deadlock_beside_a_skid_report_is_not_judged_and_not_compared() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let verdict = scratch.path().join("verify.json");
    let verdict_arg = format!("--verify-json={}", verdict.display());
    let output = run_in(
        scratch.path(),
        Entry::Plain,
        detcore::RCB_OVERSHOOT_TEST_MARKER,
        Then::Deadlock,
        &["--verify", "--verify-allow=failure", verdict_arg.as_str()],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let skid_class = format!("{SKID_CLASS_PREFIX}1");
    assert_eq!(
        (output.status.code(), class_lines(&stderr)),
        (Some(HERMIT_POLICY_REFUSAL_EXIT), vec![skid_class.as_str()]),
        "{}",
        describe(&output)
    );
    assert!(
        stderr.contains(SKID_REFUSAL_TEXT) && stderr.contains(UNJUDGED_DEADLOCK_TEXT),
        "the skid refusal must name the deadlock it left unjudged\n{}",
        describe(&output)
    );
    let (_, report) = required_artifact(&verdict)
        .unwrap_or_else(|error| panic!("{error}\n{}", describe(&output)));
    assert_eq!(
        (
            &report["infrastructure_error"],
            report["comparison"].is_null()
        ),
        (
            &serde_json::json!({"kind": "skid_overshoot", "count": 1}),
            true
        ),
        "the skid must be the report's infrastructure error, with nothing compared: {report}\n{}",
        describe(&output)
    );
}

/// Without the report the same verification compares the deadlocked runs and
/// ends with the deadlock's status and class line (121), as before: the
/// deadlock is accepted on a run without a skid report, and only there.
#[test]
fn a_verify_allowed_deadlock_without_a_skid_report_is_compared() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let verdict = scratch.path().join("verify.json");
    let verdict_arg = format!("--verify-json={}", verdict.display());
    let output = run_in(
        scratch.path(),
        Entry::Plain,
        "not-the-marker",
        Then::Deadlock,
        &["--verify", "--verify-allow=failure", verdict_arg.as_str()],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        (output.status.code(), class_lines(&stderr)),
        (
            Some(HERMIT_GUEST_DEADLOCK_EXIT),
            vec![HERMIT_MODEL_DEADLOCK_LINE]
        ),
        "{}",
        describe(&output)
    );
    let (_, report) = required_artifact(&verdict)
        .unwrap_or_else(|error| panic!("{error}\n{}", describe(&output)));
    assert!(
        !report["comparison"].is_null() && report["infrastructure_error"].is_null(),
        "the deadlocked runs must be compared, with no infrastructure error: {report}\n{}",
        describe(&output)
    );
}

/// `hermit record start --verify` records with captured output
/// (`record_with_output_async`) and, like every recording, refuses no
/// determinism loss: a report beside the recording's loss is its only
/// failure, a lone skid refusal (cause=skid-overshoot count=1), never the
/// loss's refusal. The recording logs to a verification log, not to stderr,
/// so the report is checked by the refusal that counts it; the same guest's
/// loss is on stderr in the plain, audited and recorded runs above.
///
/// The leg's premise, that this run recorded the loss, is not read from the
/// run itself: `hermit record start --verify` keeps nothing of a refused
/// recording (its two verification logs are temporary files, removed when
/// the run ends, with no option to keep them; it writes no run summary; it
/// commits no recording). The premise rests on a run of this leg with a
/// mutant that made this entry claim determinism: it refused this run for
/// its loss, as the change's review evidence records. If a later change stops
/// this entry from recording the loss, this leg alone does not show it.
#[test]
fn a_verified_recording_refuses_no_determinism_loss_beside_its_skid_report() {
    let output = run(Entry::RecordedVerified, Then::Loss);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(SKID_REFUSAL_TEXT) && !stderr.contains(LOSS_REFUSAL_TEXT),
        "the report must refuse the recording, and its loss must not\n{}",
        describe(&output)
    );
    let skid_class = format!("{SKID_CLASS_PREFIX}1");
    assert_eq!(
        (output.status.code(), class_lines(&stderr)),
        (Some(HERMIT_POLICY_REFUSAL_EXIT), vec![skid_class.as_str()]),
        "{}",
        describe(&output)
    );
}

/// A plain run's refused syscall exits the run's process with the refusal's
/// status (`unrecoverable_shutdown`), so the report is never read: a policy
/// refusal, with or without the ranking.
#[test]
fn a_plain_runs_refused_syscall_is_a_policy_refusal_beside_its_skid_report() {
    assert_ranked(
        &run(Entry::Plain, Then::RefusedSyscall),
        &["unsupported syscall", "restart_syscall"],
        HERMIT_POLICY_REFUSAL_EXIT,
        REFUSAL_CLASS_LINE,
    );
}

/// A record run's refused syscall is a typed error that ends the backend's
/// run, which is classed by that failure: a policy refusal, with or without
/// the ranking.
#[test]
fn a_recordings_refused_syscall_is_a_policy_refusal_beside_its_skid_report() {
    assert_ranked(
        &run(Entry::Recorded, Then::RefusedSyscall),
        &[REFUSED_SYSCALL],
        HERMIT_POLICY_REFUSAL_EXIT,
        REFUSAL_CLASS_LINE,
    );
}

/// Reverie's refusal of a syscall through its untraced stub ends the
/// backend's run, which is classed by that failure on every entry kind: a
/// policy refusal, with or without the ranking.
#[test]
fn an_untraced_stub_syscall_is_a_policy_refusal_beside_its_skid_report() {
    for entry in [Entry::Plain, Entry::Audited, Entry::Recorded] {
        let output = run(entry, Then::UntracedStub);
        assert_ranked(
            &output,
            &[UNTRACED_STUB],
            HERMIT_POLICY_REFUSAL_EXIT,
            REFUSAL_CLASS_LINE,
        );
    }
}

/// `text` with what differs between two runs of one binary masked: the
/// wall-clock time that begins each of Hermit's log lines, and the run's own
/// paths, each `(path, name)` of `paths` replaced by its name.
fn masked(text: &str, paths: &[(&Path, &str)]) -> String {
    let mut out: String = text
        .split_inclusive('\n')
        .map(|line| {
            let token = line.split(' ').next().unwrap_or("");
            let is_time = token.len() >= 20
                && token.ends_with('Z')
                && token.as_bytes()[4] == b'-'
                && token.as_bytes()[10] == b'T'
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || b"-:.TZ".contains(&byte));
            if is_time {
                format!("<time>{}", &line[token.len()..])
            } else {
                line.to_owned()
            }
        })
        .collect();
    for (path, name) in paths {
        out = out.replace(&path.display().to_string(), name);
    }
    out
}

/// The run summary `summary`, already read as valid JSON
/// ([`required_artifact`]), without what differs between two runs of one
/// binary: its wall-clock duration (`realtime_elapsed`), and the identity of
/// the guest file each test process builds afresh (its inode and modification
/// time, and the host-input digest over them). Every other field is kept.
fn comparable_summary(mut summary: serde_json::Value) -> String {
    if let Some(summary) = summary.as_object_mut() {
        summary.remove("realtime_elapsed");
        if let Some(inputs) = summary
            .get_mut("host_inputs")
            .and_then(serde_json::Value::as_object_mut)
        {
            inputs.remove("digest");
            for file in inputs
                .get_mut("files")
                .and_then(serde_json::Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if let Some(file) = file.as_object_mut() {
                    for key in ["ino", "mtime_sec", "mtime_nsec"] {
                        file.remove(key);
                    }
                }
            }
        }
    }
    serde_json::to_string_pretty(&summary).unwrap()
}

/// Prints `content` for an outside byte comparison of two trees' runs, between
/// lines that name it and give its length.
fn print_for_comparison(name: &str, content: &str) {
    println!("E29A {name} BEGIN {} bytes", content.len());
    println!("{content}");
    println!("E29A {name} END");
}

/// A lone report, the run's only failure, is a skid refusal: exit 122 and the
/// skid class line, in a plain run and under `--verify`. The runs' status,
/// stdout, stderr, run summary and verify report are printed, with each log
/// line's time, the run's own paths and the summary's host-timed fields
/// ([`comparable_summary`]) masked, so that two trees' runs can be compared
/// byte for byte (design test E29 (a)).
#[test]
fn a_lone_skid_report_is_the_runs_class() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let guest_dir = guest().parent().unwrap().to_owned();
    let paths = [
        (guest_dir.as_path(), "<guest-dir>"),
        (scratch.path(), "<scratch>"),
    ];
    let summary = scratch.path().join("summary.json");
    let summary_arg = format!("--summary-json={}", summary.display());
    let plain = run_in(
        scratch.path(),
        Entry::Plain,
        detcore::RCB_OVERSHOOT_TEST_MARKER,
        Then::Alone,
        &[summary_arg.as_str()],
    );
    assert_ranked(
        &plain,
        &["observed 1 HERMIT_SKID_OVERSHOOT report(s)"],
        HERMIT_POLICY_REFUSAL_EXIT,
        &format!("{SKID_CLASS_PREFIX}1"),
    );
    assert_eq!(plain.stdout, b"marked\n", "{}", describe(&plain));
    let verdict = scratch.path().join("verify.json");
    let verdict_arg = format!("--verify-json={}", verdict.display());
    let verified = run_in(
        scratch.path(),
        Entry::Plain,
        detcore::RCB_OVERSHOOT_TEST_MARKER,
        Then::Alone,
        &["--verify", "--verify-strict", verdict_arg.as_str()],
    );
    let verified_stderr = String::from_utf8_lossy(&verified.stderr);
    assert_eq!(
        verified.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&verified)
    );
    let classes = class_lines(&verified_stderr);
    assert!(
        classes.len() == 1 && classes[0].starts_with(SKID_CLASS_PREFIX),
        "{}",
        describe(&verified)
    );
    for (name, output) in [("plain", &plain), ("verify", &verified)] {
        print_for_comparison(
            &format!("{name}-status"),
            &format!("{:?}", output.status.code()),
        );
        print_for_comparison(
            &format!("{name}-stdout"),
            &masked(&String::from_utf8_lossy(&output.stdout), &paths),
        );
        print_for_comparison(
            &format!("{name}-stderr"),
            &masked(&String::from_utf8_lossy(&output.stderr), &paths),
        );
    }
    // Both artifacts are required, as valid JSON, before any masking or
    // comparison: a missing or invalid one fails the leg.
    let (_, summary) =
        required_artifact(&summary).unwrap_or_else(|error| panic!("{error}\n{}", describe(&plain)));
    let (verdict, _) = required_artifact(&verdict)
        .unwrap_or_else(|error| panic!("{error}\n{}", describe(&verified)));
    print_for_comparison(
        "summary-json",
        &masked(&comparable_summary(summary), &paths),
    );
    print_for_comparison("verify-json", &masked(&verdict, &paths));
}

/// The E29 (a) comparison requires both artifacts, as valid JSON
/// ([`required_artifact`]): a file that is missing, as when neither compared
/// run wrote it, and a file that is not JSON each fail, so two runs that both
/// omit an artifact can never compare equal by their error strings. A valid
/// file is read as its text and its JSON.
#[test]
fn a_missing_or_invalid_comparison_artifact_fails() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let missing = scratch.path().join("summary.json");
    let error = required_artifact(&missing).expect_err("a missing artifact must fail");
    assert!(error.contains("is unreadable"), "{error}");
    let invalid = scratch.path().join("verify.json");
    std::fs::write(&invalid, "not JSON").unwrap();
    let error = required_artifact(&invalid).expect_err("an invalid artifact must fail");
    assert!(error.contains("is not valid JSON"), "{error}");
    let valid = scratch.path().join("valid.json");
    std::fs::write(&valid, r#"{"verified":false}"#).unwrap();
    assert_eq!(
        required_artifact(&valid).unwrap(),
        (
            r#"{"verified":false}"#.to_owned(),
            serde_json::json!({"verified": false})
        )
    );
}

/// The recording inventory behind the no-kept assertion ([`recordings_in`],
/// [`assert_no_recording_kept`]) fails when it cannot be read, so an
/// unreadable data directory can never pass as one that kept nothing: here a
/// data directory path that names a regular file, which `read_dir` refuses
/// with an error other than `NotFound`, whoever runs the test. A data
/// directory that does not exist holds no recording, and a readable one
/// lists its committed recordings, never `tmp`.
#[test]
fn an_unreadable_recording_inventory_fails() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let not_a_directory = scratch.path().join("data-is-a-file");
    std::fs::write(&not_a_directory, "").unwrap();
    let error = recordings_in(&not_a_directory).expect_err("an unreadable inventory must fail");
    assert!(error.contains("is unreadable"), "{error}");
    let output = Output {
        status: std::os::unix::process::ExitStatusExt::from_raw(0),
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    let refused = std::panic::catch_unwind(|| {
        assert_no_recording_kept(&not_a_directory, &output);
    })
    .expect_err("the no-kept assertion must fail on an unreadable inventory");
    let message = refused
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(message.contains("is unreadable"), "{message}");
    assert_eq!(
        recordings_in(&scratch.path().join("absent")),
        Ok(Vec::new())
    );
    let data = scratch.path().join("data");
    std::fs::create_dir_all(data.join("tmp")).unwrap();
    std::fs::create_dir_all(data.join("kept")).unwrap();
    std::fs::write(data.join("last"), "kept").unwrap();
    assert_eq!(recordings_in(&data), Ok(vec!["kept".to_owned()]));
}

/// A thread name other than the marker files no report, and the run passes.
#[test]
fn without_the_marker_no_report_is_filed() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let output = run_in(
        scratch.path(),
        Entry::Plain,
        "not-the-marker",
        Then::Alone,
        &[],
    );
    assert!(
        output.status.success() && output.stdout == b"marked\n",
        "{}",
        describe(&output)
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains(REPORT_TEXT),
        "{}",
        describe(&output)
    );
}
