/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The calibration cache's code version, as a digest of the probe sources.
//!
//! A hand-bumped version number beside hand-updated hash pins cannot
//! enforce itself: updating only the pins passes while the version stays,
//! and new builds then reuse bindings the old calibration code measured.
//! So the version IS the digest: `cpu_profile_admission`'s pin test
//! recomputes it from the probe sources and refuses any other value, and
//! the only way to make that test pass after a probe change is to change
//! this constant - which changes every cache key and file name with it.
//! This file is deliberately outside the hashed set, so the fixpoint holds.

/// sha256 over the concatenated per-file sha256 hex digests of
/// `xstate_probe/mod.rs`, `xstate_probe/irq_counter.rs`,
/// `xstate_probe/asm.rs` and `host_qualification.rs`, in that order.
pub(crate) const CALIBRATION_CODE_DIGEST: &str =
    "583c03131bb3560d389d7425ac64eee4499618725908d1c5ee092e609ed2beb8";

/// The digest prefix used in the calibration cache file name.
pub(crate) fn calibration_code_digest_prefix() -> &'static str {
    &CALIBRATION_CODE_DIGEST[..16]
}
