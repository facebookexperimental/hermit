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
use std::process::Command;
use std::process::Output;

fn command_output(mut command: Command, label: &str) -> Output {
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "{label} failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

#[test]
fn network_namespace_cookie_verifies_for_distinct_socket_programs() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("netns-cookie-determinism-{}", std::process::id()));
    fs::create_dir_all(&build_root).expect("failed to create guest build directory");

    for name in ["tcp4", "udp4", "tcp6"] {
        let source = repository.join(format!("tests/c/netns_cookie_{name}.c"));
        let guest = build_root.join(format!("netns_cookie_{name}"));
        let mut compile = Command::new("cc");
        compile
            .args(["-O2", "-std=c11", "-Wall", "-Wextra", "-Werror"])
            .arg(source)
            .arg("-o")
            .arg(&guest);
        command_output(compile, &format!("{name} guest compilation"));

        let mut verify = Command::new("timeout");
        verify
            .args(["--kill-after", "5s", "90s"])
            .arg(env!("CARGO_BIN_EXE_hermit"))
            .args([
                "--backend=ptrace",
                "--log=DEBUG",
                "run",
                "--strict",
                "--verify",
                "--base-env=minimal",
                "--",
            ])
            .arg(&guest);
        let output = command_output(verify, &format!("{name} strict verification"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("Determinism verified") || stderr.contains("Determinism verified"),
            "{name} omitted Hermit's determinism marker\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-X2): network namespaces a guest makes.
/// What a guest sees of the network namespaces it makes, on ptrace, at L2:
/// `unshare(CLONE_NEWNET)` from the namespace the run starts in (`two`), a
/// non-leader thread's own unshare beside its leader (`threads`), sockets
/// passed by `SCM_RIGHTS` between processes in different namespaces
/// (`scm`), and `clone(CLONE_NEWUSER | CLONE_NEWNET)` (`clone`). The guest
/// labels every identity in first-seen order, so its report is the same text
/// natively and under Hermit; each `.expected` file is the report a native
/// run as root of a fresh user and network namespace (`unshare -Urn`)
/// printed. Each run must also be canonical bitwise parity with nonzero
/// compared INFO-message counts.
#[test]
fn guest_made_network_namespaces_match_linux_at_l2() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let fixtures = repository.join("hermit-cli/tests/fixtures");
    let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("network-namespaces-{}", std::process::id()));
    fs::create_dir_all(&build_root).expect("failed to create guest build directory");
    let guest = build_root.join("network_namespaces");
    let mut compile = Command::new("cc");
    compile
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-pthread"])
        .arg(fixtures.join("network_namespaces.c"))
        .arg("-o")
        .arg(&guest);
    command_output(compile, "network namespace guest compilation");

    for mode in ["two", "threads", "scm", "clone"] {
        let expected =
            fs::read_to_string(fixtures.join(format!("network_namespaces.{mode}.expected")))
                .expect("expected report is readable");
        let report_path = build_root.join(format!("{mode}.verify.json"));
        let mut verify = Command::new("timeout");
        verify
            .args(["--kill-after", "5s", "120s"])
            .arg(env!("CARGO_BIN_EXE_hermit"))
            .args([
                "--backend=ptrace",
                "run",
                "--strict",
                detcore_model::config::CANONICAL_TEST_EPOCH_ARG,
                "--verify",
                "--verify-strict",
            ])
            .arg(format!("--verify-json={}", report_path.display()))
            .args(["--base-env=minimal", "--"])
            .arg(&guest)
            .arg(mode)
            .stdin(std::process::Stdio::null());
        let output = command_output(verify, &format!("{mode} strict verification"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            stdout,
            expected,
            "{mode}: the guest's report differs from Linux's\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(
            &fs::read(&report_path).expect("verification report is readable"),
        )
        .expect("verification report is valid JSON");
        assert!(
            report["verdict"] == "matched"
                && report["bitwise_parity"] == true
                && report["comparison"]["strictness"] == "canonical"
                && report["compared_log_messages"]["left"]
                    .as_u64()
                    .is_some_and(|count| count > 0)
                && report["compared_log_messages"]["right"]
                    .as_u64()
                    .is_some_and(|count| count > 0),
            "{mode}: not canonical bitwise parity with compared INFO messages: {report}"
        );
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-X2): link creation refused by name.
/// Creating a network link in a network namespace the guest made, a dummy
/// link or a veth pair (`ip link add`, one RTM_NEWLINK with NLM_F_CREATE and
/// a kind), or a dummy link whose request is the second datagram of a
/// sendmmsg batch behind a dump request, is refused by name: the kernel would give the link a random
/// hardware address, and IPv6 link-local addresses derived from it, which
/// Hermit does not determinize. Under the default fail-closed policy the run
/// stops with the named reason (exit 122, a policy refusal); with
/// `--allow-unsupported-syscalls` the guest's request fails with EOPNOTSUPP
/// and it runs on.
#[test]
fn creating_a_network_link_is_refused_by_name() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("network-link-refusal-{}", std::process::id()));
    fs::create_dir_all(&build_root).expect("failed to create guest build directory");
    let guest = build_root.join("network_namespaces");
    let mut compile = Command::new("cc");
    compile
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-pthread"])
        .arg(repository.join("hermit-cli/tests/fixtures/network_namespaces.c"))
        .arg("-o")
        .arg(&guest);
    command_output(compile, "network namespace guest compilation");

    for (kind, named) in [("dummy", "dummy"), ("veth", "veth"), ("batch", "dummy")] {
        let mut strict = Command::new("timeout");
        strict
            .args(["--kill-after", "5s", "120s"])
            .arg(env!("CARGO_BIN_EXE_hermit"))
            .args([
                "--backend=ptrace",
                "run",
                "--strict",
                detcore_model::config::CANONICAL_TEST_EPOCH_ARG,
                "--base-env=minimal",
                "--",
            ])
            .arg(&guest)
            .args(["linkadd", kind])
            .stdin(std::process::Stdio::null());
        let rendered = format!("{strict:?}");
        let output = hermit_test::hermit_output(&rendered, &mut strict);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(122),
            "{kind}: a link creation must stop a fail-closed run as a policy refusal\n\
             stdout:\n{}\nstderr:\n{stderr}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            stderr.contains(&format!(
                "creating a network link (kind {named}) is not supported"
            )),
            "{kind}: the refusal does not name the operation\nstderr:\n{stderr}"
        );

        let mut allowed = Command::new("timeout");
        allowed
            .args(["--kill-after", "5s", "120s"])
            .arg(env!("CARGO_BIN_EXE_hermit"))
            .args([
                "--backend=ptrace",
                "run",
                "--allow-unsupported-syscalls",
                "--base-env=minimal",
                "--",
            ])
            .arg(&guest)
            .args(["linkadd", kind])
            .stdin(std::process::Stdio::null());
        let output = command_output(allowed, &format!("{kind} with unsupported calls allowed"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(&format!("linkadd {kind}: EOPNOTSUPP")),
            "{kind}: the guest did not receive EOPNOTSUPP\nstdout:\n{stdout}"
        );
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-X2): TUN/TAP devices refused by name.
/// Creating a TUN or a TAP device (`TUNSETIFF` on `/dev/net/tun`) in a
/// network namespace the guest made is refused by name: the kernel gives a
/// TAP device a random hardware address, and a TUN device, which has none, a
/// random IPv6 link-local interface identifier (both measured natively: two
/// runs differ). Under the default fail-closed policy the run stops with the
/// named reason (exit 122); with `--allow-unsupported-syscalls` the guest's
/// ioctl fails with EOPNOTSUPP and it runs on.
#[test]
fn creating_a_tun_or_tap_device_is_refused_by_name() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("tun-device-refusal-{}", std::process::id()));
    fs::create_dir_all(&build_root).expect("failed to create guest build directory");
    let guest = build_root.join("network_namespaces");
    let mut compile = Command::new("cc");
    compile
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-pthread"])
        .arg(repository.join("hermit-cli/tests/fixtures/network_namespaces.c"))
        .arg("-o")
        .arg(&guest);
    command_output(compile, "network namespace guest compilation");

    for (kind, named) in [("tun", "a TUN device"), ("tap", "a TAP device")] {
        let mut strict = Command::new("timeout");
        strict
            .args(["--kill-after", "5s", "120s"])
            .arg(env!("CARGO_BIN_EXE_hermit"))
            .args([
                "--backend=ptrace",
                "run",
                "--strict",
                detcore_model::config::CANONICAL_TEST_EPOCH_ARG,
                "--base-env=minimal",
                "--",
            ])
            .arg(&guest)
            .args(["tundev", kind])
            .stdin(std::process::Stdio::null());
        let rendered = format!("{strict:?}");
        let output = hermit_test::hermit_output(&rendered, &mut strict);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(122),
            "{kind}: TUNSETIFF must stop a fail-closed run as a policy refusal\n\
             stdout:\n{}\nstderr:\n{stderr}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            stderr.contains(&format!("ioctl(TUNSETIFF)"))
                && stderr.contains(&format!("creating or attaching {named}")),
            "{kind}: the refusal does not name the operation\nstderr:\n{stderr}"
        );

        let mut allowed = Command::new("timeout");
        allowed
            .args(["--kill-after", "5s", "120s"])
            .arg(env!("CARGO_BIN_EXE_hermit"))
            .args([
                "--backend=ptrace",
                "run",
                "--allow-unsupported-syscalls",
                "--base-env=minimal",
                "--",
            ])
            .arg(&guest)
            .args(["tundev", kind])
            .stdin(std::process::Stdio::null());
        let output = command_output(allowed, &format!("{kind} with unsupported calls allowed"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(&format!("tundev {kind}: EOPNOTSUPP")),
            "{kind}: the guest did not receive EOPNOTSUPP\nstdout:\n{stdout}"
        );
    }
}
