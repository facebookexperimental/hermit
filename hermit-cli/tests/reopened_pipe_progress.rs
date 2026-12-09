/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Regression test: reading a pipe that the guest REOPENED BY PATH must not
//! deadlock the scheduler, on ptrace. The scenarios and why they matter are in
//! `common/reopened_pipe.rs`; `cli.rs` runs them on KVM
//! (`run_kvm_reopened_pipe_*`).

#[path = "common/hermit_binary.rs"]
mod hermit_test;

#[path = "common/reopened_pipe.rs"]
mod reopened_pipe;

use reopened_pipe::DEV_FD_0;
use reopened_pipe::INHERITED_DESCRIPTOR;
use reopened_pipe::NO_METADATA_VIRTUALIZATION;
use reopened_pipe::PROC_SELF_FD;
use reopened_pipe::PROCESS_SUBSTITUTION;

/// `/dev/stdin`, a symbolic link to `/proc/self/fd/0`. ptrace only: KVM fails
/// to open it (ELOOP), so its KVM cases reopen the same pipe as `/dev/fd/0`.
const DEV_STDIN: &str = "{ /bin/sleep 0.2; echo hi; } | /bin/cat /dev/stdin";

/// Measured against hermit 3629a4ec954d (before the #1850 fix): the first three
/// scenarios in this file hang until `timeout` kills them; with the fix each
/// exits 0.
#[test]
fn cat_dev_stdin_reads_a_pipe_whose_writer_is_late() {
    reopened_pipe::run_bash("ptrace", &[], DEV_STDIN, "hi\n");
}

#[test]
fn cat_proc_self_fd_reads_a_pipe_whose_writer_is_late() {
    reopened_pipe::run_bash("ptrace", &[], PROC_SELF_FD, "hi\n");
}

#[test]
fn process_substitution_reads_a_pipe_whose_writer_is_late() {
    reopened_pipe::run_bash("ptrace", &[], PROCESS_SUBSTITUTION, "n=3\n");
}

#[test]
fn process_substitution_completes_under_strict() {
    reopened_pipe::run_bash("ptrace", &["--strict"], PROCESS_SUBSTITUTION, "n=3\n");
}

/// L2 on the ptrace backend.
#[test]
fn process_substitution_passes_strict_verify() {
    reopened_pipe::passes_strict_verify("ptrace", PROCESS_SUBSTITUTION, "n=3\n");
}

#[test]
fn cat_dev_fd_0_reads_a_pipe_whose_writer_is_late() {
    reopened_pipe::run_bash("ptrace", &[], DEV_FD_0, "hi\n");
}

/// L2 on the ptrace backend.
#[test]
fn cat_dev_fd_0_passes_strict_verify() {
    reopened_pipe::passes_strict_verify("ptrace", DEV_FD_0, "hi\n");
}

#[test]
fn inherited_descriptor_reopened_after_exec_reads_a_pipe_whose_writer_is_late() {
    reopened_pipe::run_bash("ptrace", &[], INHERITED_DESCRIPTOR, "hi\n");
}

/// With metadata virtualization off, Detcore keeps no `fstat` of the pipe's
/// ends, so it identifies the reopen by asking the guest for them. That is
/// ptrace's only way to identify a reopen in this setting.
#[test]
fn cat_dev_fd_0_reads_a_late_writer_without_metadata_virtualization() {
    reopened_pipe::run_bash("ptrace", NO_METADATA_VIRTUALIZATION, DEV_FD_0, "hi\n");
}

/// The same, with the end inherited across fork and exec, as rustc inherits
/// cargo's jobserver.
#[test]
fn inherited_descriptor_reads_a_late_writer_without_metadata_virtualization() {
    reopened_pipe::run_bash(
        "ptrace",
        NO_METADATA_VIRTUALIZATION,
        INHERITED_DESCRIPTOR,
        "hi\n",
    );
}

#[test]
fn cargo_builds_with_its_jobserver() {
    reopened_pipe::cargo_builds_with_its_jobserver("ptrace");
}

#[test]
fn reopened_host_pipe_keeps_the_deterministic_full_read() {
    reopened_pipe::reopened_host_pipe_keeps_the_deterministic_full_read("ptrace", "/dev/stdin");
}
