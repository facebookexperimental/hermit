/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The runtime skip marker, shared by test crates through `#[path]`. Its
//! behaviour is that of `tests/cli.rs`'s `record_test_skip` and
//! `record_test_skip_to`, which keep their own copy.

use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

/// Record a runtime skip for `test`: the test started, found it could not
/// run, and returns normally. The marker line goes to stdout for humans and,
/// when the runner set `HERMIT_TEST_SKIP_FILE`, as one `write()` on an
/// `O_APPEND` descriptor to that sidecar, from which
/// `ci/nextest-test-results.rs` classifies the test's row as a skip (schema
/// 5) instead of a pass. The line stays under `PIPE_BUF` so parallel test
/// processes cannot interleave entries; a longer entry is a programming
/// error and panics rather than truncate.
pub fn record_test_skip(test: &str, reason: &str) {
    let sidecar = std::env::var_os("HERMIT_TEST_SKIP_FILE").map(PathBuf::from);
    record_test_skip_to(sidecar.as_deref(), test, reason);
}

/// [`record_test_skip`] with the sidecar named by `sidecar` instead of
/// `HERMIT_TEST_SKIP_FILE`.
pub fn record_test_skip_to(sidecar: Option<&Path>, test: &str, reason: &str) {
    println!("HERMIT-TEST-SKIP: {test}\t{reason}");
    let Some(path) = sidecar else {
        return;
    };
    let line = format!("HERMIT-TEST-SKIP: {test}\t{reason}\n");
    assert!(
        line.len() < 4096,
        "skip marker for {test} is {} bytes; keep the reason under one PIPE_BUF line",
        line.len()
    );
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .expect("HERMIT_TEST_SKIP_FILE must name the runner's writable skip sidecar");
    let written = file
        .write(line.as_bytes())
        .expect("writing a skip marker to HERMIT_TEST_SKIP_FILE failed");
    assert_eq!(
        written,
        line.len(),
        "a skip marker must land in one write() so parallel appends cannot interleave"
    );
}

/// The prefix of a typed host-capability skip marker:
/// `HERMIT-TEST-SKIP-HOST-FACT: <test>\t<bead>\t<fact>\t<reason>`.
/// Only [`record_typed_host_capability_skip_to`] writes one, and it
/// is called only from the harness's one minting path with a fact
/// the host-fact predicate itself returned, so a typed marker can
/// never be minted from a free string. That minting path runs
/// only through the run_node-gated abort today, and run_node.py
/// currently ignores this line; under nextest it does not run.
/// Some crates include this file only for the plain marker, so
/// the typed items are dead there.
#[allow(dead_code)]
pub const TYPED_HOST_FACT_PREFIX: &str = "HERMIT-TEST-SKIP-HOST-FACT: ";

/// Record a typed host-capability marker beside the plain marker:
/// same stdout-and-sidecar behaviour, same one-write PIPE_BUF rule.
/// `fact` is a `host_fact_v3::FACT_*` value the caller obtained from
/// `host_fact_v3::host_fact_fact` on the same refusal `reason`
/// answers; the results writer re-checks that pairing and refuses
/// the fold on any mismatch. The label it folds is not yet read
/// by any production census caller; see the prefix comment above.
/// [`record_typed_host_capability_skip_to`] with the sidecar from
/// `HERMIT_TEST_SKIP_FILE`, like [`record_test_skip`].
#[allow(dead_code)]
pub fn record_typed_host_capability_skip(test: &str, bead: &str, fact: &str, reason: &str) {
    let sidecar = std::env::var_os("HERMIT_TEST_SKIP_FILE").map(PathBuf::from);
    record_typed_host_capability_skip_to(sidecar.as_deref(), test, bead, fact, reason);
}

#[allow(dead_code)]
pub fn record_typed_host_capability_skip_to(
    sidecar: Option<&Path>,
    test: &str,
    bead: &str,
    fact: &str,
    reason: &str,
) {
    println!("{TYPED_HOST_FACT_PREFIX}{test}\t{bead}\t{fact}\t{reason}");
    let Some(path) = sidecar else {
        return;
    };
    let line = format!("{TYPED_HOST_FACT_PREFIX}{test}\t{bead}\t{fact}\t{reason}\n");
    assert!(
        line.len() < 4096,
        "typed skip marker for {test} is {} bytes; keep it under one PIPE_BUF line",
        line.len()
    );
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .expect("HERMIT_TEST_SKIP_FILE must name the runner's writable skip sidecar");
    let written = file
        .write(line.as_bytes())
        .expect("writing a typed skip marker to HERMIT_TEST_SKIP_FILE failed");
    assert_eq!(
        written,
        line.len(),
        "a typed skip marker must land in one write() so parallel appends cannot interleave"
    );
}
