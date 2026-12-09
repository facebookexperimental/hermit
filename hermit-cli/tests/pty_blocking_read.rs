/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;

/// A blocking read of a pseudoterminal slave with a complete line
/// already buffered returns it under Hermit, on ptrace (dh-s0wj1y):
/// the guest opens a pty pair, writes "x\n" to the master, sleeps
/// 50 ms, then reads the slave into a 16-byte buffer. Linux returns
/// the 2 buffered bytes at once. The slave was classified as a
/// regular file, so its read took the deterministic fill-the-buffer
/// loop, whose second read waited in the kernel holding the
/// scheduler turn and the run hung until --timeout. The nonblocking
/// form (no argument) is the control: it passed before the fix too.
/// The `vtime`, `vmin` and `vmin-timeout` forms pin the slave's
/// noncanonical VMIN/VTIME completion rules (dh-s0wj1y D1), which
/// the physical O_NONBLOCK the streaming route forces must not
/// erase: a timed read with no input returns 0, a VMIN=5 read waits
/// for the fifth byte, and with VTIME set it returns the 2 that
/// arrived. The guest exits nonzero unless its read returns the
/// count it prints, and every run below, verify included, requires
/// that print. KVM is not run here: its executor refuses the
/// guest's grantpt ioctl (ENOTTY), so the pair never forms there.
fn prepared(case: &str) -> (PathBuf, PathBuf) {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("pty-blocking-read-{case}-{}", std::process::id()));
    fs::create_dir_all(&build_root).expect("failed to create pty-blocking-read build directory");

    let guest = build_root.join("pty_blocking_read");
    let compile = Command::new("cc")
        .args(["-O1", "-std=c11", "-Wall", "-Wextra", "-Werror"])
        .arg(repository.join("tests/c/pty_blocking_read.c"))
        .arg("-o")
        .arg(&guest)
        .output()
        .unwrap_or_else(|error| panic!("failed to compile pty_blocking_read.c: {error}"));
    assert!(
        compile.status.success(),
        "failed to compile pty_blocking_read.c\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&compile.stdout),
        String::from_utf8_lossy(&compile.stderr),
    );

    (guest, build_root)
}

fn run_hermit(guest: &Path, label: &str, hermit_args: &[&str], form: &str) -> Output {
    let mut command = Command::new("timeout");
    command
        .args(["--kill-after", "5s", "60s"])
        .arg(hermit_test::hermit_binary())
        .args(hermit_args)
        .arg(guest)
        .arg(form);
    hermit_test::configure_guest_execution(&mut command);
    hermit_test::hermit_output(label, &mut command)
}

fn assert_native(case: &str, form: &str, expected: &str) {
    let (guest, _) = prepared(case);
    let mut command = Command::new("timeout");
    command
        .args(["--kill-after", "5s", "20s"])
        .arg(&guest)
        .arg(form);
    let native = command.output().expect("run the pty guest natively");
    assert!(
        native.status.success() && String::from_utf8_lossy(&native.stdout).contains(expected),
        "native {form:?}: {native:?}"
    );
}

fn assert_strict(case: &str, form: &str, expected: &str) {
    let (guest, _) = prepared(case);
    let output = run_hermit(
        &guest,
        &format!("pty {form} strict"),
        &[
            "--backend=ptrace",
            "run",
            "--strict",
            "--epoch=2026-01-01T00:00:00Z",
            "--base-env=minimal",
            "--timeout",
            "20",
            "--",
        ],
        form,
    );
    assert!(
        output.status.success(),
        "strict {form:?} run failed\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(expected),
        "strict {form:?} run omitted the read result:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn assert_verify(case: &str, form: &str, expected: &str) {
    let (guest, build_root) = prepared(case);
    let report = build_root.join(format!("verify-{form}.json"));
    let report_arg = report.to_str().expect("report path is UTF-8").to_owned();
    let verify = run_hermit(
        &guest,
        &format!("pty {form} verify"),
        &[
            "--backend=ptrace",
            "run",
            "--strict",
            "--verify",
            "--verify-strict",
            "--verify-json",
            &report_arg,
            "--epoch=2026-01-01T00:00:00Z",
            "--base-env=minimal",
            "--timeout",
            "20",
            "--",
        ],
        form,
    );
    assert!(
        verify.status.success(),
        "verify {form:?} run failed\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        verify.status,
        String::from_utf8_lossy(&verify.stdout),
        String::from_utf8_lossy(&verify.stderr),
    );
    assert!(
        String::from_utf8_lossy(&verify.stdout).contains(expected),
        "verify {form:?} run omitted the read result:\n{}",
        String::from_utf8_lossy(&verify.stdout)
    );
    let verdict: serde_json::Value =
        serde_json::from_slice(&fs::read(&report).expect("read the verification report"))
            .expect("parse the verification report");
    assert_eq!(verdict["bitwise_parity"], true, "ptrace {form}: {verdict}");
    let compared = &verdict["compared_log_messages"];
    assert!(
        compared["left"].as_u64().is_some_and(|count| count > 0)
            && compared["left"] == compared["right"],
        "ptrace {form} compared no INFO messages: {verdict}"
    );
}

#[test]
fn pty_blocking_read_native_blocking() {
    assert_native("native-blocking", "blocking", "slave read 2 bytes");
}

#[test]
fn pty_slave_blocking_read_returns_a_buffered_line() {
    assert_strict("strict-blocking", "blocking", "slave read 2 bytes");
}

#[test]
fn pty_blocking_read_verify_blocking() {
    assert_verify("verify-blocking", "blocking", "slave read 2 bytes");
}

#[test]
fn pty_blocking_read_native_nonblocking() {
    assert_native("native-nonblocking", "", "slave read 2 bytes");
}

#[test]
fn pty_blocking_read_strict_nonblocking() {
    assert_strict("strict-nonblocking", "", "slave read 2 bytes");
}

#[test]
fn pty_blocking_read_native_vtime() {
    assert_native("native-vtime", "vtime", "slave read 0 bytes");
}

#[test]
fn pty_blocking_read_strict_vtime() {
    assert_strict("strict-vtime", "vtime", "slave read 0 bytes");
}

#[test]
fn pty_blocking_read_verify_vtime() {
    assert_verify("verify-vtime", "vtime", "slave read 0 bytes");
}

#[test]
fn pty_blocking_read_native_vmin() {
    assert_native("native-vmin", "vmin", "slave read 5 bytes");
}

#[test]
fn pty_blocking_read_strict_vmin() {
    assert_strict("strict-vmin", "vmin", "slave read 5 bytes");
}

#[test]
fn pty_blocking_read_verify_vmin() {
    assert_verify("verify-vmin", "vmin", "slave read 5 bytes");
}

#[test]
fn pty_blocking_read_native_vmin_timeout() {
    assert_native("native-vmin_timeout", "vmin-timeout", "slave read 2 bytes");
}

#[test]
fn pty_blocking_read_strict_vmin_timeout() {
    assert_strict("strict-vmin_timeout", "vmin-timeout", "slave read 2 bytes");
}

#[test]
fn pty_blocking_read_native_preadv2_flags() {
    assert_native(
        "native-preadv2_flags",
        "preadv2-flags",
        "preadv2 rejected calls kept bytes",
    );
}

#[test]
fn pty_blocking_read_strict_preadv2_flags() {
    assert_strict(
        "strict-preadv2_flags",
        "preadv2-flags",
        "preadv2 rejected calls kept bytes",
    );
}

#[test]
fn pty_blocking_read_verify_preadv2_flags() {
    assert_verify(
        "verify-preadv2_flags",
        "preadv2-flags",
        "preadv2 rejected calls kept bytes",
    );
}

#[test]
fn pty_blocking_read_native_vmin_two_readers() {
    assert_native(
        "native-vmin_two_readers",
        "vmin-two-readers",
        "two readers took whole reads",
    );
}

#[test]
fn pty_blocking_read_strict_vmin_two_readers() {
    assert_strict(
        "strict-vmin_two_readers",
        "vmin-two-readers",
        "two readers took whole reads",
    );
}

#[test]
fn pty_blocking_read_verify_vmin_two_readers() {
    assert_verify(
        "verify-vmin_two_readers",
        "vmin-two-readers",
        "two readers took whole reads",
    );
}

#[test]
fn pty_blocking_read_native_preadv2_hipri() {
    assert_native(
        "native-preadv2_hipri",
        "preadv2-hipri",
        "hipri kept terminal completion",
    );
}

#[test]
fn pty_blocking_read_strict_preadv2_hipri() {
    assert_strict(
        "strict-preadv2_hipri",
        "preadv2-hipri",
        "hipri kept terminal completion",
    );
}

#[test]
fn pty_blocking_read_verify_preadv2_hipri() {
    assert_verify(
        "verify-preadv2_hipri",
        "preadv2-hipri",
        "hipri kept terminal completion",
    );
}

#[test]
fn pty_blocking_read_native_validate_first() {
    assert_native(
        "native-validate_first",
        "validate-first",
        "validation refused before waiting",
    );
}

#[test]
fn pty_blocking_read_strict_validate_first() {
    assert_strict(
        "strict-validate_first",
        "validate-first",
        "validation refused before waiting",
    );
}

#[test]
fn pty_blocking_read_verify_validate_first() {
    assert_verify(
        "verify-validate_first",
        "validate-first",
        "validation refused before waiting",
    );
}

#[test]
fn pty_blocking_read_native_vmin_signal() {
    assert_native(
        "native-vmin_signal",
        "vmin-signal",
        "signal returned queued part",
    );
}

#[test]
fn pty_blocking_read_strict_vmin_signal() {
    assert_strict(
        "strict-vmin_signal",
        "vmin-signal",
        "signal returned queued part",
    );
}

#[test]
fn pty_blocking_read_verify_vmin_signal() {
    assert_verify(
        "verify-vmin_signal",
        "vmin-signal",
        "signal returned queued part",
    );
}

#[test]
fn pty_blocking_read_native_vmin_two_readers_open() {
    assert_native(
        "native-vmin_two_readers_open",
        "vmin-two-readers-open",
        "two readers took whole reads",
    );
}

#[test]
fn pty_blocking_read_strict_vmin_two_readers_open() {
    assert_strict(
        "strict-vmin_two_readers_open",
        "vmin-two-readers-open",
        "two readers took whole reads",
    );
}

#[test]
fn pty_blocking_read_verify_vmin_two_readers_open() {
    assert_verify(
        "verify-vmin_two_readers_open",
        "vmin-two-readers-open",
        "two readers took whole reads",
    );
}

#[test]
fn pty_blocking_read_native_extproc_noncanon() {
    assert_native(
        "native-extproc_noncanon",
        "extproc-noncanon",
        "extproc noncanon kept minimum and timed rules",
    );
}

#[test]
fn pty_blocking_read_strict_extproc_noncanon() {
    assert_strict(
        "strict-extproc_noncanon",
        "extproc-noncanon",
        "extproc noncanon kept minimum and timed rules",
    );
}

#[test]
fn pty_blocking_read_verify_extproc_noncanon() {
    assert_verify(
        "verify-extproc_noncanon",
        "extproc-noncanon",
        "extproc noncanon kept minimum and timed rules",
    );
}

// Two master writes before a VMIN=1 read: the read returns every byte
// the completed writes delivered ("abcde"), never a prefix the kernel's
// flip-buffer worker happened to have moved. At n=5 an unfixed fill
// loop also returns 5; the "wide" form (n=16) is the one an unfixed
// slave read hangs on.
#[test]
fn pty_blocking_read_native_vmin1_two_writes() {
    assert_native(
        "native-vmin1_two_writes",
        "vmin1-two-writes",
        "slave read 5 bytes",
    );
}

#[test]
fn pty_blocking_read_strict_vmin1_two_writes() {
    assert_strict(
        "strict-vmin1_two_writes",
        "vmin1-two-writes",
        "slave read 5 bytes",
    );
}

#[test]
fn pty_blocking_read_verify_vmin1_two_writes() {
    assert_verify(
        "verify-vmin1_two_writes",
        "vmin1-two-writes",
        "slave read 5 bytes",
    );
}

#[test]
fn pty_blocking_read_native_vmin1_two_writes_wide() {
    assert_native(
        "native-vmin1_two_writes_wide",
        "vmin1-two-writes-wide",
        "slave read 5 bytes",
    );
}

#[test]
fn pty_blocking_read_strict_vmin1_two_writes_wide() {
    assert_strict(
        "strict-vmin1_two_writes_wide",
        "vmin1-two-writes-wide",
        "slave read 5 bytes",
    );
}

#[test]
fn pty_blocking_read_verify_vmin1_two_writes_wide() {
    assert_verify(
        "verify-vmin1_two_writes_wide",
        "vmin1-two-writes-wide",
        "slave read 5 bytes",
    );
}

// A canonical slave read already waiting when the last master closes
// gets EIO, as Linux's n_tty_read gives a blocked reader.
#[test]
fn pty_blocking_read_native_master_close() {
    assert_native(
        "native-master_close",
        "master-close",
        "slave read failed: Input/output error",
    );
}

#[test]
fn pty_blocking_read_strict_master_close() {
    assert_strict(
        "strict-master_close",
        "master-close",
        "slave read failed: Input/output error",
    );
}

#[test]
fn pty_blocking_read_verify_master_close() {
    assert_verify(
        "verify-master_close",
        "master-close",
        "slave read failed: Input/output error",
    );
}

/// The host's pty number reaches the guest (dh-bfvljp): the slave's
/// name is the host devpts index, so a run's output depends on which
/// host ptys are open. This pins the leak as it stands. Between two
/// strict runs the test holds host ptys until one has the index the
/// first run's guest got, so the second run cannot get it, and the two
/// names differ. When dh-bfvljp gives the guest a deterministic
/// numbering, this assertion must flip to require equal names.
#[test]
fn pty_slave_name_shows_the_host_pty_number() {
    fn guest_name(case: &str) -> String {
        let (guest, _) = prepared(case);
        let output = run_hermit(
            &guest,
            &format!("pty ptsname {case}"),
            &[
                "--backend=ptrace",
                "run",
                "--strict",
                "--epoch=2026-01-01T00:00:00Z",
                "--base-env=minimal",
                "--timeout",
                "20",
                "--",
            ],
            "ptsname",
        );
        assert!(output.status.success(), "ptsname run failed: {output:?}");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("pts name ").map(str::to_owned))
            .expect("the guest prints its slave's name")
    }
    let first = guest_name("ptsname-first");
    let index: u32 = first
        .strip_prefix("/dev/pts/")
        .and_then(|n| n.parse().ok())
        .expect("a /dev/pts/N name");
    let mut held = Vec::new();
    for _ in 0..256 {
        let ptmx = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/ptmx")
            .expect("open a host pty");
        let mut number: libc::c_uint = 0;
        // SAFETY: TIOCGPTN writes one unsigned int through the pointer.
        let rc = unsafe {
            libc::ioctl(
                std::os::fd::AsRawFd::as_raw_fd(&ptmx),
                libc::TIOCGPTN,
                &mut number,
            )
        };
        assert_eq!(rc, 0, "TIOCGPTN on a host pty");
        held.push(ptmx);
        if number == index {
            break;
        }
    }
    let second = guest_name("ptsname-second");
    drop(held);
    assert_ne!(
        first, second,
        "the guest saw the same pty name although the host index it got first is held: if \
         dh-bfvljp now numbers guest ptys deterministically, flip this test to require equality"
    );
}

// Version 2 of the S8 re-cut: forms for the paths the two seats found
// untested (A-F10, B-F2), each native, strict and, unless named otherwise,
// verify; and verify twins for vmin-timeout and the nonblocking form.

/// A master drains like a raw VMIN=1 read: every byte the slave's two writes
/// delivered, then EIO once every slave is closed (seat findings A-F10, B-F2).
#[test]
fn pty_blocking_read_native_master_read() {
    assert_native(
        "native-master_read",
        "master-read",
        "master read 5 bytes then EIO",
    );
}

#[test]
fn pty_blocking_read_strict_master_read() {
    assert_strict(
        "strict-master_read",
        "master-read",
        "master read 5 bytes then EIO",
    );
}

#[test]
fn pty_blocking_read_verify_master_read() {
    assert_verify(
        "verify-master_read",
        "master-read",
        "master read 5 bytes then EIO",
    );
}

/// NAMED GAP (bead dh-3j6qrz; seats A-F1, B-F1): a master read of what the slave's line
/// discipline produces (ECHO) is host-timed; this pins only a Linux-valid
/// result, a nonempty prefix of the echo, so it has no verify twin.
#[test]
fn pty_blocking_read_native_master_echo() {
    assert_native(
        "native-master_echo",
        "master-echo",
        "master echo read a prefix of the echo",
    );
}

#[test]
fn pty_blocking_read_strict_master_echo() {
    assert_strict(
        "strict-master_echo",
        "master-echo",
        "master echo read a prefix of the echo",
    );
}

/// A guest-nonblocking VMIN=5 read drains every byte two writes delivered,
/// then EAGAIN; beside a reader holding the terminal, EAGAIN at once.
#[test]
fn pty_blocking_read_native_nonblocking_noncanon() {
    assert_native(
        "native-nonblocking_noncanon",
        "nonblocking-noncanon",
        "nonblocking drained 5 then EAGAIN, and EAGAIN beside a reader",
    );
}

#[test]
fn pty_blocking_read_strict_nonblocking_noncanon() {
    assert_strict(
        "strict-nonblocking_noncanon",
        "nonblocking-noncanon",
        "nonblocking drained 5 then EAGAIN, and EAGAIN beside a reader",
    );
}

#[test]
fn pty_blocking_read_verify_nonblocking_noncanon() {
    assert_verify(
        "verify-nonblocking_noncanon",
        "nonblocking-noncanon",
        "nonblocking drained 5 then EAGAIN, and EAGAIN beside a reader",
    );
}

/// VMIN=0, VTIME=0: 0 with nothing queued, then every queued byte.
#[test]
fn pty_blocking_read_native_polling() {
    assert_native("native-polling", "polling", "polling read 0 then 3");
}

#[test]
fn pty_blocking_read_strict_polling() {
    assert_strict("strict-polling", "polling", "polling read 0 then 3");
}

#[test]
fn pty_blocking_read_verify_polling() {
    assert_verify("verify-polling", "polling", "polling read 0 then 3");
}

/// A signal ends a wait that took nothing: EINTR without SA_RESTART; with it
/// the read restarts and takes the byte written afterwards.
#[test]
fn pty_blocking_read_native_signal_nothing() {
    assert_native(
        "native-signal_nothing",
        "signal-nothing",
        "signal with nothing taken: EINTR, then restarted",
    );
}

#[test]
fn pty_blocking_read_strict_signal_nothing() {
    assert_strict(
        "strict-signal_nothing",
        "signal-nothing",
        "signal with nothing taken: EINTR, then restarted",
    );
}

#[test]
fn pty_blocking_read_verify_signal_nothing() {
    assert_verify(
        "verify-signal_nothing",
        "signal-nothing",
        "signal with nothing taken: EINTR, then restarted",
    );
}

/// ICANON|EXTPROC copies whatever is queued (4 bytes of two writes), a lone
/// VEOF is a zero-length read, and VEOF behind bytes is a byte (seat A-F2).
#[test]
fn pty_blocking_read_native_extproc_canon() {
    assert_native(
        "native-extproc_canon",
        "extproc-canon",
        "extproc canonical read 4, 0, 3",
    );
}

#[test]
fn pty_blocking_read_strict_extproc_canon() {
    assert_strict(
        "strict-extproc_canon",
        "extproc-canon",
        "extproc canonical read 4, 0, 3",
    );
}

#[test]
fn pty_blocking_read_verify_extproc_canon() {
    assert_verify(
        "verify-extproc_canon",
        "extproc-canon",
        "extproc canonical read 4, 0, 3",
    );
}

/// A packet-mode master returns one TIOCPKT_DATA header, then data, never a
/// header inside the data (seats A-F3, B-F5).
#[test]
fn pty_blocking_read_native_packet() {
    assert_native(
        "native-packet",
        "packet",
        "packet read a header then 4 bytes",
    );
}

#[test]
fn pty_blocking_read_strict_packet() {
    assert_strict(
        "strict-packet",
        "packet",
        "packet read a header then 4 bytes",
    );
}

#[test]
fn pty_blocking_read_verify_packet() {
    assert_verify(
        "verify-packet",
        "packet",
        "packet read a header then 4 bytes",
    );
}

/// VMIN above n_tty_read's 64-byte chunk returns exactly 64 (seat A-F5).
#[test]
fn pty_blocking_read_native_vmin_chunk() {
    assert_native("native-vmin_chunk", "vmin-chunk", "slave read 64 bytes");
}

#[test]
fn pty_blocking_read_strict_vmin_chunk() {
    assert_strict("strict-vmin_chunk", "vmin-chunk", "slave read 64 bytes");
}

#[test]
fn pty_blocking_read_verify_vmin_chunk() {
    assert_verify("verify-vmin_chunk", "vmin-chunk", "slave read 64 bytes");
}

#[test]
fn pty_blocking_read_verify_vmin_timeout() {
    assert_verify("verify-vmin_timeout", "vmin-timeout", "slave read 2 bytes");
}

#[test]
fn pty_blocking_read_verify_nonblocking() {
    assert_verify("verify-nonblocking", "", "slave read 2 bytes");
}

/// ICANON|EXTPROC with VEOF and its neighbours in separate writes reads the
/// all-moved result -- VEOF a byte among bytes, 0 only alone -- whatever the
/// kernel's worker had moved (seat A-N1).
#[test]
fn pty_blocking_read_native_extproc_veof_split() {
    assert_native(
        "native-extproc_veof_split",
        "extproc-veof-split",
        "extproc split writes read 5, 3, 2, then 0",
    );
}

#[test]
fn pty_blocking_read_strict_extproc_veof_split() {
    assert_strict(
        "strict-extproc_veof_split",
        "extproc-veof-split",
        "extproc split writes read 5, 3, 2, then 0",
    );
}

#[test]
fn pty_blocking_read_verify_extproc_veof_split() {
    assert_verify(
        "verify-extproc_veof_split",
        "extproc-veof-split",
        "extproc split writes read 5, 3, 2, then 0",
    );
}

/// A guest-nonblocking read beside a blocked holder with data queued gets
/// EAGAIN, for a VMIN=2 holder that has one byte and for a canonical holder
/// (seat A-N3).
#[test]
fn pty_blocking_read_native_lock_discriminating() {
    assert_native(
        "native-lock_discriminating",
        "lock-discriminating",
        "nonblocking reads beside holders got EAGAIN, raw and canonical",
    );
}

#[test]
fn pty_blocking_read_strict_lock_discriminating() {
    assert_strict(
        "strict-lock_discriminating",
        "lock-discriminating",
        "nonblocking reads beside holders got EAGAIN, raw and canonical",
    );
}

#[test]
fn pty_blocking_read_verify_lock_discriminating() {
    assert_verify(
        "verify-lock_discriminating",
        "lock-discriminating",
        "nonblocking reads beside holders got EAGAIN, raw and canonical",
    );
}
