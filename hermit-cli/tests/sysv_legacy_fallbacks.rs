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

/// A raw call Hermit does not serve falls back deterministically: ENOSYS
/// under verification, on the backend that refuses it. `ustat` on ptrace,
/// strictly, as before. System V semaphores and shared memory on KVM, whose
/// guest tasks are no host tasks, so Detcore refuses them by name there, and
/// with `--allow-unsupported-syscalls` (which `--strict` does not take) the
/// guest gets ENOSYS. On ptrace those calls are served in the run's own IPC
/// namespace (db7de967, e7ea9681), and their answers as Linux gives them are
/// tested at L2 in cli.rs (`sysv_semaphores_answer_as_linux`,
/// `sysv_shared_memory_answers_as_linux`).
#[test]
fn sysv_and_legacy_filesystem_features_fall_back_deterministically() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("sysv-legacy-fallbacks-{}", std::process::id()));
    fs::create_dir_all(&build_root).expect("failed to create guest build directory");

    let strictly_on_ptrace = [
        "--backend=ptrace",
        "run",
        "--strict",
        "--verify",
        "--panic-on-unsupported-syscalls",
    ];
    let allowed_on_kvm = [
        "--backend=kvm",
        "run",
        "--verify",
        "--allow-unsupported-syscalls",
        "--epoch=2026-01-01T00:00:00Z",
    ];
    let mut cases = vec![(
        "ustat",
        repository.join("tests/c/ustat_enosys.c"),
        &strictly_on_ptrace[..],
    )];
    if Path::new("/dev/kvm").exists() {
        cases.push((
            "sysv_sem",
            repository.join("tests/c/sysv_sem_enosys.c"),
            &allowed_on_kvm[..],
        ));
        cases.push((
            "sysv_shm",
            repository.join("tests/c/sysv_shm_enosys.c"),
            &allowed_on_kvm[..],
        ));
    } else {
        assert!(
            std::env::var_os("HERMIT_REQUIRE_KVM").is_none(),
            "HERMIT_REQUIRE_KVM is set, but this host has no /dev/kvm, so the System V \
             fallbacks cannot run on KVM"
        );
        eprintln!("no /dev/kvm on this host: the System V fallbacks on KVM are skipped");
    }

    for (syscall, source, hermit_args) in cases {
        let guest = build_root.join(format!("{syscall}_enosys"));
        let mut compile = Command::new("cc");
        compile
            .args(["-O2", "-std=c11", "-Wall", "-Wextra", "-Werror"])
            .arg(source)
            .arg("-o")
            .arg(&guest);
        command_output(compile, &format!("{syscall} guest compilation"));

        let mut verify = Command::new("timeout");
        verify
            .args(["--kill-after", "5s", "90s"])
            .arg(env!("CARGO_BIN_EXE_hermit"))
            .arg("--log=info")
            .args(hermit_args)
            .args(["--base-env=minimal", "--"])
            .arg(&guest);
        let output = command_output(verify, &format!("{syscall} strict verification"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("Determinism verified") || stderr.contains("Determinism verified"),
            "{syscall} omitted Hermit's determinism marker\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}
