/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A verify run across a host action between its two runs: the guests and the
//! FIFO-driven harness that name, or refuse to name, a host file changed
//! during one run (see `hermit::host_input_change`). Shared by the ptrace
//! tests in `verify_claim_names_its_limit.rs` and the SaBRe tests in
//! `sabre_examples.rs`.

#![allow(dead_code)]

#[path = "loader_cache.rs"]
mod loader_cache;

use std::path::Path;
use std::process::Command;

/// The guest: open `F`, wait for the host on `fifo`, print the line it sent,
/// open `F` again, and print the (virtual) inode number of `F`. A host
/// replacement of `F` between the opens is a new host inode, so it gets a new
/// virtual number in that run only, and the runs' outputs differ.
///
/// (This used to print `G`'s number, which differed only because one new host
/// inode renumbered every file Hermit met after it. Hermit no longer does
/// that: https://github.com/rrnewton/hermit/issues/2897.)
pub const HOST_INPUT_GUEST: &str = r#"
    cat "$1/F" > /dev/null || exit 3
    read line < "$1/fifo" || exit 3
    echo "$line"
    cat "$1/F" > /dev/null || exit 3
    stat -c %i "$1/F" || exit 3
"#;

/// [`HOST_INPUT_GUEST`] without a child process: the shell opens `F` itself
/// with a builtin's redirection (`: <`), stats it with the `[` builtin (as
/// `cat`'s `fstat` did, so that run 1 meets the original inode and gives it a
/// virtual number before the replacement), reads the FIFO and echoes with
/// builtins, and `exec`s the final `stat`, so it never forks.
///
/// For SaBRe, where a child's exit is still ordered by host timing. The
/// shell's wait for its child and the child's `SIGCHLD` reach the coordinator
/// in either order (docs/SABRE_COMPATIBILITY.md: child completion ordering
/// belongs to the SIGCHLD owner). On a GitHub-hosted runner, whose `/bin/sh` is
/// dash, the two runs of [`HOST_INPUT_GUEST`] committed them in different
/// orders at the first `cat`'s exit
/// (https://github.com/rrnewton/hermit/actions/runs/37666223480). That divergence is in the
/// coordinator's part of the log, ahead of every record the guest forwards, so
/// no host replacement after it could be reported. A guest with no child
/// gives the runs nothing to order but the opens.
pub const HOST_INPUT_GUEST_WITHOUT_CHILDREN: &str = r#"
    : < "$1/F" || exit 3
    [ -f "$1/F" ] || exit 3
    read line < "$1/fifo" || exit 3
    echo "$line"
    : < "$1/F" || exit 3
    exec stat -c %i "$1/F"
"#;

/// A guest that replaces `F` itself, in one run only: after the host's line
/// it moves `A` over `F` when the line is `moveA`, and otherwise moves `B` to
/// `H`, leaving `F` alone. Both are one `mv`, which opens no file named here,
/// so both runs make the same opens. Run 1 then finds a new host inode at its
/// second open of `F` where run 2 finds the one it found before, exactly as a
/// host replacement would show. But the runs diverged before that open: they
/// read different lines.
pub const SELF_REPLACING_GUEST: &str = r#"
    cat "$1/F" > /dev/null || exit 3
    read line < "$1/fifo" || exit 3
    echo "$line"
    if [ "$line" = moveA ]; then mv "$1/A" "$1/F"; else mv "$1/B" "$1/H"; fi || exit 3
    cat "$1/F" > /dev/null || exit 3
"#;

/// A guest that rebinds `F` itself with raw calls, in a directory that keeps
/// its state between the two runs: after the host's line, `python` opens `F`,
/// renames `A` onto it, opens it again and links `F` back to `A`. In run 1
/// the rename replaces `F` and the link succeeds, leaving both names on one
/// file. In run 2 the rename therefore succeeds without changing anything,
/// and the link fails with EEXIST. The two runs' logs agree through the
/// second open, and the opens' identities differ as a host replacement's
/// would, but the guest made the replacement.
pub fn rebinding_guest(python: &Path) -> String {
    format!(
        r#"
    read line < "$1/fifo" || exit 3
    '{}' -c 'import os, sys
d = sys.argv[1]
open(d + "/F").read()
os.rename(d + "/A", d + "/F")
open(d + "/F").read()
os.link(d + "/F", d + "/A")' "$1"
"#,
        python.display()
    )
}

/// [`rebinding_guest`]'s sequence with the rename issued past the tracer: a
/// forked child jumps to the untraced `syscall` of Reverie's private page
/// (0x7100_0000) with `rename(A, F)` in its registers. The kernel runs it
/// untraced, and the child then dies on the `ud2` that follows the stub
/// (SIGILL). Detcore never sees the rename, so the guest's rebinding of `F` is
/// absent from its records while the opens around it are not.
pub fn private_page_rebinding_guest(python: &Path) -> String {
    format!(
        r#"
    read line < "$1/fifo" || exit 3
    '{}' -c 'import ctypes, mmap, os, sys
d = sys.argv[1]
open(d + "/F").read()
pid = os.fork()
if pid == 0:
    # mov eax, 82 (rename); movabs r11, 0x71000000; jmp r11
    code = bytes([0xb8, 0x52, 0, 0, 0, 0x49, 0xbb, 0, 0, 0, 0x71, 0, 0, 0, 0, 0x41, 0xff, 0xe3])
    page = mmap.mmap(-1, mmap.PAGESIZE, prot=mmap.PROT_READ | mmap.PROT_WRITE | mmap.PROT_EXEC)
    page.write(code)
    stub = ctypes.CFUNCTYPE(ctypes.c_long, ctypes.c_char_p, ctypes.c_char_p)(
        ctypes.addressof(ctypes.c_char.from_buffer(page)))
    stub((d + "/A").encode(), (d + "/F").encode())
    os._exit(9)
_, status = os.waitpid(pid, 0)
print(status)
open(d + "/F").read()
os.link(d + "/F", d + "/A")' "$1"
"#,
        python.display()
    )
}

/// How [`private_page_rewriting_guest`] changes Reverie's private page so
/// that its untraced `syscall` is followed by a `ret` instead of the `ud2`.
#[derive(Clone, Copy, Debug)]
pub enum PrivatePageRewrite {
    /// `mprotect` the page writable and replace the `ud2` with `ret`.
    Mprotect,
    /// `mmap` a page of `syscall; ret` over it with MAP_FIXED.
    MapFixed,
    /// Replace the `ud2` with `ret` through `/proc/self/mem`, which writes
    /// through the page's protection.
    ProcSelfMem,
}

/// [`private_page_rebinding_guest`]'s sequence, with the page first changed
/// as `rewrite` says, so that the forked child calls into it, renames `A`
/// onto `F` untraced and returns without faulting, then exits 9; the parent
/// writes the child's wait status to its standard error, an open
/// descriptor, so no host input is recorded for it, and stops before its
/// second open of `F` unless the child exited 9. No SIGILL
/// occurs, so only the rewrite can tell Detcore the rename may have
/// happened.
pub fn private_page_rewriting_guest(python: &Path, rewrite: PrivatePageRewrite) -> String {
    let rewrite = match rewrite {
        PrivatePageRewrite::Mprotect => {
            "libc.mprotect.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int]
    assert libc.mprotect(0x71000000, 4096, 7) == 0, ctypes.get_errno()
    ctypes.memmove(0x71000002, b\"\\xc3\", 1)"
        }
        PrivatePageRewrite::MapFixed => {
            "libc.mmap.restype = ctypes.c_void_p
    libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
    # PROT_READ | PROT_WRITE | PROT_EXEC; MAP_PRIVATE | MAP_FIXED | MAP_ANONYMOUS
    assert libc.mmap(0x71000000, 4096, 7, 0x32, -1, 0) == 0x71000000, ctypes.get_errno()
    ctypes.memmove(0x71000000, b\"\\x0f\\x05\\xc3\", 3)"
        }
        PrivatePageRewrite::ProcSelfMem => {
            "with open(\"/proc/self/mem\", \"r+b\", buffering=0) as mem:
        mem.seek(0x71000002)
        mem.write(b\"\\xc3\")"
        }
    };
    format!(
        r#"
    read line < "$1/fifo" || exit 3
    '{}' -c 'import ctypes, mmap, os, sys
d = sys.argv[1]
open(d + "/F").read()
pid = os.fork()
if pid == 0:
    libc = ctypes.CDLL(None, use_errno=True)
    {rewrite}
    # mov eax, 82 (rename); movabs r11, 0x71000000; call r11; ret
    code = bytes([0xb8, 0x52, 0, 0, 0, 0x49, 0xbb, 0, 0, 0, 0x71, 0, 0, 0, 0, 0x41, 0xff, 0xd3, 0xc3])
    page = mmap.mmap(-1, mmap.PAGESIZE, prot=mmap.PROT_READ | mmap.PROT_WRITE | mmap.PROT_EXEC)
    page.write(code)
    stub = ctypes.CFUNCTYPE(ctypes.c_long, ctypes.c_char_p, ctypes.c_char_p)(
        ctypes.addressof(ctypes.c_char.from_buffer(page)))
    assert stub((d + "/A").encode(), (d + "/F").encode()) == 0
    os._exit(9)
_, status = os.waitpid(pid, 0)
print(status)
print("child wait status %d" % status, file=sys.stderr, flush=True)
assert status == 9 << 8, status
open(d + "/F").read()
os.link(d + "/F", d + "/A")' "$1"
"#,
        python.display()
    )
}

/// A guest that tries to rename onto `F` and fails: it opens `F`, waits for
/// the host's line, tries `rename(missing, F)` (ENOENT), opens `F` again and
/// prints the inode number of `F`, as [`HOST_INPUT_GUEST`] does. A failed
/// rename changes nothing, but
/// Hermit cannot tell, before the call runs, that it will fail, so `F` counts
/// as rebound and a host replacement of it is not named.
pub fn failed_rename_guest(python: &Path) -> String {
    format!(
        r#"
    '{}' -c 'import os, sys
d = sys.argv[1]
open(d + "/F").read()
open(d + "/fifo").readline()
try:
    os.rename(d + "/missing", d + "/F")
except FileNotFoundError:
    pass
open(d + "/F").read()
print(os.stat(d + "/F").st_ino)' "$1"
"#,
        python.display()
    )
}

/// The Python interpreter itself, not a launcher that might use CLONE_VFORK.
pub fn python_interpreter() -> std::path::PathBuf {
    let output = Command::new("python3")
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .expect("run python3");
    assert!(output.status.success(), "python3 failed: {output:?}");
    std::path::PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
}

/// At most this many trailing bytes of hermit's stderr go into a failure.
const STDERR_EXCERPT_BYTES: usize = 8192;

/// Snapshot the command's status and a bounded tail of its captured stderr.
fn hermit_state(child: &mut std::process::Child, stderr_path: &Path) -> String {
    let status = match child.try_wait() {
        Ok(Some(status)) => format!("hermit command exited: {status}"),
        Ok(None) => "hermit command is still running".to_owned(),
        Err(error) => format!("cannot poll hermit command: {error}"),
    };
    match stderr_tail(stderr_path) {
        Ok((tail, total)) => format!(
            "{status}\nhermit stderr (last {} of {total} bytes):\n{}",
            tail.len(),
            String::from_utf8_lossy(&tail)
        ),
        Err(error) => format!(
            "{status}\ncannot read hermit stderr {}: {error}",
            stderr_path.display()
        ),
    }
}

/// Read at most [`STDERR_EXCERPT_BYTES`] from the end of `path`, with its
/// length at the time of the metadata query.
fn stderr_tail(path: &Path) -> std::io::Result<(Vec<u8>, u64)> {
    use std::io::Read;
    use std::io::Seek;

    let mut file = std::fs::File::open(path)?;
    let total = file.metadata()?.len();
    file.seek(std::io::SeekFrom::Start(
        total.saturating_sub(STDERR_EXCERPT_BYTES as u64),
    ))?;
    let mut tail = Vec::with_capacity(STDERR_EXCERPT_BYTES);
    file.take(STDERR_EXCERPT_BYTES as u64)
        .read_to_end(&mut tail)?;
    Ok((tail, total))
}

/// The label a host-fact refusal of one of these verify runs is recorded
/// under.
const V3_SKIP_LABEL: &str = "verify run across a host action";

/// Start the Hermit `command` (a launch after `timeout`), with the bead its
/// host-fact x86-64-v3 refusal would name: decided before spawning, as the
/// shared hook's other funnel callers decide it, and `None` where the hook
/// cannot act for this launch.
fn spawn_hermit(command: &mut Command) -> (std::process::Child, Option<&'static str>) {
    let bead = if super::hermit_test::v3_skip_enabled_for(command) {
        super::hermit_test::v3_skip_bead(command)
    } else {
        None
    };
    let child = command.spawn().expect("failed to start hermit");
    (child, bead)
}

/// Where `child` has exited, hand its status and the stderr it wrote to
/// `stderr_path` to the shared hook for `bead`, which ends this test at a
/// host-fact x86-64-v3 refusal and otherwise returns. A refused run ends
/// before its guest starts, so the harness calls this while it waits on the
/// guest, rather than meet the refusal only at that wait's deadline.
fn classify_if_exited(child: &mut std::process::Child, stderr_path: &Path, bead: Option<&str>) {
    let Some(bead) = bead else {
        return;
    };
    let Ok(Some(status)) = child.try_wait() else {
        return;
    };
    let output = std::process::Output {
        status,
        stdout: Vec::new(),
        stderr: std::fs::read(stderr_path).unwrap_or_default(),
    };
    super::hermit_test::abort_on_host_fact_v3_refusal_with_bead(V3_SKIP_LABEL, bead, &output);
}

/// Open `fifo` for writing once a reader has it open, or panic at `deadline`.
/// A `child` that exits first is handed to [`classify_if_exited`] for `bead`.
fn open_fifo_writer(
    fifo: &Path,
    deadline: std::time::Instant,
    child: &mut std::process::Child,
    stderr_path: &Path,
    bead: Option<&str>,
) -> std::fs::File {
    use std::os::unix::fs::OpenOptionsExt;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(fifo)
        {
            Ok(file) => return file,
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                classify_if_exited(child, stderr_path, bead);
                assert!(
                    std::time::Instant::now() < deadline,
                    "the guest never opened {} for reading\n{}",
                    fifo.display(),
                    hermit_state(child, stderr_path)
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => panic!("cannot open {}: {error}", fifo.display()),
        }
    }
}

/// Run `guest` ([`HOST_INPUT_GUEST`] or [`SELF_REPLACING_GUEST`]) under
/// `hermit` with `global_args` (such as `--backend=sabre`) and `envs`, as
/// `run --strict --max-timeslice=disabled --verify --verify-strict`:
/// preemption is no part of what these cases check (the guest blocks on
/// the FIFO and on its child's exit), and a disabled timeslice keeps a
/// strict run off the retired-branch counter, so a worker whose counter
/// is inexact runs the case rather than refusing it. The host sends
/// `lines[0]` to run
/// 1 and `lines[1]` to run 2; before sending to run 1, it replaces `F` with
/// an identical copy when `replace_in_run1` is set. Returns the input
/// directory, stderr, and the typed report.
pub fn verify_across_host_action(
    hermit: &Path,
    global_args: &[&str],
    envs: &[(&str, &Path)],
    name: &str,
    guest: &str,
    replace_in_run1: bool,
    lines: [&str; 2],
) -> (
    std::path::PathBuf,
    String,
    hermit::canonical_verdict::VerificationReport,
) {
    verify_across_host_action_with(
        hermit,
        global_args,
        &["--strict", "--max-timeslice=disabled"],
        envs,
        name,
        guest,
        replace_in_run1,
        lines,
    )
}

/// [`verify_across_host_action`] with `run_args` in place of `--strict`, for
/// a run mode that `--strict` refuses (such as `--passthru-opt`).
#[allow(clippy::too_many_arguments)]
pub fn verify_across_host_action_with(
    hermit: &Path,
    global_args: &[&str],
    run_args: &[&str],
    envs: &[(&str, &Path)],
    name: &str,
    guest: &str,
    replace_in_run1: bool,
    lines: [&str; 2],
) -> (
    std::path::PathBuf,
    String,
    hermit::canonical_verdict::VerificationReport,
) {
    use std::io::Write;

    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create test directory");
    std::fs::write(root.join("F"), "input\n").expect("write F");
    std::fs::write(root.join("A"), "input\n").expect("write A");
    std::fs::write(root.join("B"), "input\n").expect("write B");
    let fifo = root.join("fifo");
    nix::unistd::mkfifo(
        &fifo,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .expect("mkfifo");
    let report_path = root.join("verify.json");
    let stderr_path = root.join("stderr");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr file");
    let mut command = Command::new("timeout");
    command
        .args(["--kill-after", "5s", "180s"])
        .arg(hermit)
        .args(global_args)
        .arg("run")
        .args(run_args)
        .arg(detcore_model::config::CANONICAL_TEST_EPOCH_ARG)
        .args(["--verify", "--verify-strict", "--verify-json"])
        .arg(&report_path)
        .args([
            "--base-env=minimal",
            // Private tmpfs workdir under /tmp, which Hermit stages and
            // creates: a tmpfs target outside /tmp must exist on the host,
            // and hosts without /test refused these runs.
            "--mount=type=tmpfs,target=/tmp/host-input-workdir",
            "--workdir=/tmp/host-input-workdir",
            "--",
            "/bin/sh",
            "-c",
            guest,
            "sh",
        ])
        .arg(&root)
        .envs(envs.iter().copied())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(stderr_file);
    let (mut child, bead) = spawn_hermit(&mut command);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(170);

    // Run 1: once its guest waits on the FIFO it has opened F once.
    let mut writer = open_fifo_writer(&fifo, deadline, &mut child, &stderr_path, bead);
    if replace_in_run1 {
        let copy = root.join("F.new");
        std::fs::copy(root.join("F"), &copy).expect("copy F");
        std::fs::rename(&copy, root.join("F")).expect("replace F");
    }
    writeln!(writer, "{}", lines[0]).expect("send run 1 its line");
    drop(writer);

    // Run 2 starts only after run 1 has finished with the FIFO.
    while !std::fs::read_to_string(&stderr_path)
        .unwrap_or_default()
        .contains("Run2")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "run 2 never started\n{}",
            hermit_state(&mut child, &stderr_path)
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut writer = open_fifo_writer(&fifo, deadline, &mut child, &stderr_path, bead);
    writeln!(writer, "{}", lines[1]).expect("send run 2 its line");
    drop(writer);

    let output = child.wait_with_output().expect("wait for hermit");
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert_eq!(
        output.status.code(),
        Some(hermit::HERMIT_VERIFICATION_DIVERGENCE_EXIT),
        "a divergence exits with HERMIT_VERIFICATION_DIVERGENCE_EXIT\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report = hermit::canonical_verdict::VerificationReport::from_current_json_slice(
        &std::fs::read(&report_path).expect("read verify json"),
    )
    .expect("parse verify json");
    (root, stderr, report)
}

/// [`verify_across_host_action`] across one or two verification attempts:
/// a pair whose divergence is named as a host-input change is rerun once
/// by `hermit run --verify` itself, so the harness may have to serve the
/// FIFO for a second pair. `attempts` gives, per attempt, whether to
/// replace `F` during its run 1 and the two lines to send. Returns the
/// input directory, stderr, the final typed report, and hermit's exit
/// code (unasserted: a clean retry verifies and propagates the guest
/// status, an exhausted one keeps the divergence exit).
pub fn verify_across_attempts(
    hermit: &Path,
    name: &str,
    guest: &str,
    attempts: &[(bool, [&str; 2])],
) -> (
    std::path::PathBuf,
    String,
    hermit::canonical_verdict::VerificationReport,
    Option<i32>,
) {
    use std::io::Write;

    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create test directory");
    std::fs::write(root.join("F"), "input\n").expect("write F");
    std::fs::write(root.join("A"), "input\n").expect("write A");
    std::fs::write(root.join("B"), "input\n").expect("write B");
    let fifo = root.join("fifo");
    nix::unistd::mkfifo(
        &fifo,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .expect("mkfifo");
    let report_path = root.join("verify.json");
    let stderr_path = root.join("stderr");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr file");
    let mut command = Command::new("timeout");
    command
        .args(["--kill-after", "5s", "300s"])
        .arg(hermit)
        .arg("run")
        .args(["--strict", detcore_model::config::CANONICAL_TEST_EPOCH_ARG])
        .args(["--verify", "--verify-strict", "--verify-json"])
        .arg(&report_path)
        .args([
            "--base-env=minimal",
            "--mount=type=tmpfs,target=/tmp/host-input-workdir",
            "--workdir=/tmp/host-input-workdir",
            "--",
            "/bin/sh",
            "-c",
            guest,
            "sh",
        ])
        .arg(&root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(stderr_file);
    let (mut child, bead) = spawn_hermit(&mut command);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(290);

    for (attempt, (replace_in_run1, lines)) in attempts.iter().enumerate() {
        // Synchronize to this attempt's Run 1 banner before opening the
        // FIFO writer. The previous attempt's run-2 guest can still hold
        // the FIFO open while hermit compares that pair; a nonblocking
        // writer would pair with that stale reader, its line would be
        // discarded when the old guest closes, and this attempt's run 1
        // would then wait forever for a writer that already came and went.
        while std::fs::read_to_string(&stderr_path)
            .unwrap_or_default()
            .matches("Run1")
            .count()
            <= attempt
        {
            classify_if_exited(&mut child, &stderr_path, bead);
            assert!(
                std::time::Instant::now() < deadline,
                "run 1 of attempt {} never started\n{}",
                attempt + 1,
                hermit_state(&mut child, &stderr_path)
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // Run 1 of this attempt: once its guest waits on the FIFO it has
        // opened F once.
        let mut writer = open_fifo_writer(&fifo, deadline, &mut child, &stderr_path, bead);
        if *replace_in_run1 {
            let copy = root.join("F.new");
            std::fs::copy(root.join("F"), &copy).expect("copy F");
            std::fs::rename(&copy, root.join("F")).expect("replace F");
        }
        writeln!(writer, "{}", lines[0]).expect("send run 1 its line");
        drop(writer);

        // Run 2 of this attempt starts only after run 1 finished the FIFO.
        while std::fs::read_to_string(&stderr_path)
            .unwrap_or_default()
            .matches("Run2")
            .count()
            <= attempt
        {
            assert!(
                std::time::Instant::now() < deadline,
                "run 2 of attempt {} never started\n{}",
                attempt + 1,
                hermit_state(&mut child, &stderr_path)
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut writer = open_fifo_writer(&fifo, deadline, &mut child, &stderr_path, bead);
        writeln!(writer, "{}", lines[1]).expect("send run 2 its line");
        drop(writer);
    }

    let output = child.wait_with_output().expect("wait for hermit");
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let report = hermit::canonical_verdict::VerificationReport::from_current_json_slice(
        &std::fs::read(&report_path).expect("read verify json"),
    )
    .expect("parse verify json");
    (root, stderr, report, output.status.code())
}

/// [`verify_across_host_action`]'s setup for a run that hermit ends during run
/// 1: run 1 gets `line`, and run 2 must never start. Returns hermit's exit
/// status, stderr, and the typed report; fails fast if run 2 starts.
pub fn verify_ended_in_run_1(
    hermit: &Path,
    name: &str,
    guest: &str,
    line: &str,
) -> (
    Option<i32>,
    String,
    hermit::canonical_verdict::VerificationReport,
) {
    use std::io::Write;

    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create test directory");
    std::fs::write(root.join("F"), "input\n").expect("write F");
    std::fs::write(root.join("A"), "input\n").expect("write A");
    std::fs::write(root.join("B"), "input\n").expect("write B");
    let fifo = root.join("fifo");
    nix::unistd::mkfifo(
        &fifo,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .expect("mkfifo");
    let report_path = root.join("verify.json");
    let stderr_path = root.join("stderr");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr file");
    let mut command = Command::new("timeout");
    command
        .args(["--kill-after", "5s", "180s"])
        .arg(hermit)
        .arg("run")
        .args(["--strict", detcore_model::config::CANONICAL_TEST_EPOCH_ARG])
        .args(["--verify", "--verify-strict", "--verify-json"])
        .arg(&report_path)
        .args([
            "--base-env=minimal",
            // Private tmpfs workdir under /tmp, which Hermit stages and
            // creates: a tmpfs target outside /tmp must exist on the host,
            // and hosts without /test refused these runs.
            "--mount=type=tmpfs,target=/tmp/host-input-workdir",
            "--workdir=/tmp/host-input-workdir",
            "--",
            "/bin/sh",
            "-c",
            guest,
            "sh",
        ])
        .arg(&root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr_file);
    let (mut child, bead) = spawn_hermit(&mut command);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(170);
    let mut writer = open_fifo_writer(&fifo, deadline, &mut child, &stderr_path, bead);
    writeln!(writer, "{line}").expect("send run 1 its line");
    drop(writer);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll hermit") {
            break status;
        }
        let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        if stderr.contains("Run2") {
            let _ = child.kill();
            let _ = child.wait();
            panic!("run 2 started after run 1 should have ended the run:\n{stderr}");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "hermit did not exit\n{}",
            hermit_state(&mut child, &stderr_path)
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let report = hermit::canonical_verdict::VerificationReport::from_current_json_slice(
        &std::fs::read(&report_path).expect("read verify json"),
    )
    .unwrap_or_else(|error| panic!("parse verify json: {error}\n{stderr}"));
    (status.code(), stderr, report)
}

/// The guest for [`verify_across_a_host_cache_rename`], run by a shell that
/// the dynamic loader starts with `--inhibit-cache`, so that loading the shell
/// never opens `/etc/ld.so.cache`. It waits for the host on `fifo`, then
/// prints two sizes: the host's file that Hermit froze the cache from, read
/// by its own path (`$1/etc/ld.so.cache`), and `/etc/ld.so.cache`. The first
/// shows that the host's rename came before the guest's reads; the guest's
/// first open of `/etc/ld.so.cache` comes after both.
pub const HOST_CACHE_RENAME_GUEST: &str = r#"
    read line < "$1/fifo" || exit 3
    wc -c < "$1/etc/ld.so.cache"
    wc -c < /etc/ld.so.cache
"#;

/// What [`verify_across_a_host_cache_rename`] saw.
pub struct HostCacheRename {
    pub stderr: String,
    pub stdout: String,
    pub report: hermit::canonical_verdict::VerificationReport,
    pub code: Option<i32>,
    /// The cache Hermit froze: `/etc/ld.so.cache` when the run started.
    pub frozen: Vec<u8>,
    /// The file the host renamed over it during run 1.
    pub replacement: Vec<u8>,
    /// `/etc/ld.so.cache` once hermit exited.
    pub after: Vec<u8>,
}

/// The frozen-cache divergence of facebookexperimental/hermit#500, end to end
/// under `--verify`. hermit runs [`HOST_CACHE_RENAME_GUEST`] as `run --strict
/// --verify --verify-strict` in a user and mount namespace whose `/etc` is
/// the test's own copy (`unshare -rm`, as `procfs_determinism.rs`'s
/// `guest_etc_survives_a_host_rename_of_ld_so_cache`), so the rename below
/// replaces the very file Hermit froze `/etc/ld.so.cache` from, never the
/// host's. That file is a loader cache the test builds with ldconfig
/// (`loader_cache.rs`), not a copy of the host's, which a host may not have.
/// While run 1's guest waits on the FIFO (after run 1's setup, and
/// before the guest first opens the path), the test renames a replacement
/// over that file, as ldconfig does. Run 2 gets its line with nothing
/// renamed. A pair rerun (which nothing here should name) gets its lines too,
/// so that it ends on the caller's assertions rather than on a guest waiting
/// for a line.
pub fn verify_across_a_host_cache_rename(hermit: &Path, name: &str) -> HostCacheRename {
    use std::io::Write;

    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    let etc = root.join("etc");
    std::fs::create_dir_all(&etc).expect("create the test's /etc");
    let frozen = loader_cache::build(&etc.join("ld.so.cache"))
        .unwrap_or_else(|reason| panic!("cannot build the test's loader cache: {reason}"));
    for file in ["group", "hosts"] {
        std::fs::copy(Path::new("/etc").join(file), etc.join(file))
            .unwrap_or_else(|error| panic!("copy /etc/{file}: {error}"));
    }
    let replacement = b"replaced by the host\n".to_vec();
    let new = root.join("ld.so.cache.new");
    std::fs::write(&new, &replacement).expect("write the replacement");
    let fifo = root.join("fifo");
    nix::unistd::mkfifo(
        &fifo,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .expect("mkfifo");
    let report_path = root.join("verify.json");
    let stderr_path = root.join("stderr");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr file");
    let mut command = Command::new("timeout");
    command
        .args(["--kill-after", "5s", "300s"])
        .args(["unshare", "-rm", "/bin/sh", "-c"])
        .arg(r#"mount --bind "$1/etc" /etc || exit 9; shift; exec "$@""#)
        .arg("sh")
        .arg(&root)
        .arg(hermit)
        .arg("run")
        .args(["--strict", detcore_model::config::CANONICAL_TEST_EPOCH_ARG])
        .args(["--verify", "--verify-strict", "--verify-json"])
        .arg(&report_path)
        .args([
            "--base-env=minimal",
            "--mount=type=tmpfs,target=/tmp/host-input-workdir",
            "--workdir=/tmp/host-input-workdir",
            "--",
            "/lib64/ld-linux-x86-64.so.2",
            "--inhibit-cache",
            "/bin/sh",
            "-c",
            HOST_CACHE_RENAME_GUEST,
            "sh",
        ])
        .arg(&root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(stderr_file);
    let (mut child, bead) = spawn_hermit(&mut command);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(290);

    'attempts: for attempt in 0..2 {
        // As in `verify_across_attempts`: this attempt's Run 1 banner first,
        // so that the writer never pairs with the previous pair's reader.
        while std::fs::read_to_string(&stderr_path)
            .unwrap_or_default()
            .matches("Run1")
            .count()
            <= attempt
        {
            classify_if_exited(&mut child, &stderr_path, bead);
            // A hermit that ended after the first pair did not rerun it.
            if attempt > 0 && child.try_wait().expect("poll hermit").is_some() {
                break 'attempts;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "run 1 of attempt {} never started\n{}",
                attempt + 1,
                hermit_state(&mut child, &stderr_path)
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut writer = open_fifo_writer(&fifo, deadline, &mut child, &stderr_path, bead);
        if attempt == 0 {
            std::fs::rename(&new, etc.join("ld.so.cache")).expect("replace the cache");
        }
        writeln!(writer, "go").expect("send run 1 its line");
        drop(writer);

        while std::fs::read_to_string(&stderr_path)
            .unwrap_or_default()
            .matches("Run2")
            .count()
            <= attempt
        {
            assert!(
                std::time::Instant::now() < deadline,
                "run 2 of attempt {} never started\n{}",
                attempt + 1,
                hermit_state(&mut child, &stderr_path)
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut writer = open_fifo_writer(&fifo, deadline, &mut child, &stderr_path, bead);
        writeln!(writer, "go").expect("send run 2 its line");
        drop(writer);
    }

    let output = child.wait_with_output().expect("wait for hermit");
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let report = hermit::canonical_verdict::VerificationReport::from_current_json_slice(
        &std::fs::read(&report_path)
            .unwrap_or_else(|error| panic!("read verify json: {error}\n{stderr}")),
    )
    .unwrap_or_else(|error| panic!("parse verify json: {error}\n{stderr}"));
    HostCacheRename {
        stderr,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        report,
        code: output.status.code(),
        frozen,
        replacement,
        after: std::fs::read(etc.join("ld.so.cache")).expect("read the test's cache"),
    }
}
