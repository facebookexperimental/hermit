/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Typed fetcher errors. Every message names the failed condition and
//! the remedy; the CLI maps each variant to one exit code and one
//! machine-readable class token.

use std::io;
use std::path::Path;

use thiserror::Error;

/// Process exit for a policy refusal: examined and refused.
pub const EXIT_REFUSAL: i32 = 122;
/// Process exit for an operational failure.
pub const EXIT_FAILURE: i32 = 1;
/// Process exit for a usage error.
pub const EXIT_USAGE: i32 = 2;

/// A digest string that does not parse.
#[derive(Debug, Error)]
#[error("invalid {algorithm} digest: {detail}")]
pub struct DigestParseError {
    pub algorithm: &'static str,
    pub detail: String,
}

impl DigestParseError {
    pub fn new(algorithm: &'static str, detail: impl Into<String>) -> Self {
        DigestParseError {
            algorithm,
            detail: detail.into(),
        }
    }
}

/// Fetcher failures that callers branch on.
#[derive(Debug, Error)]
pub enum FetchError {
    #[error(
        "{path} is not a valid fetch lockfile: {detail}. Fix the entry or remove it, then run `hermit-fetch verify`."
    )]
    LockfileInvalid { path: String, detail: String },
    #[error(
        "no lockfile entry matches {selector}. Pin it with `hermit-fetch publish` in a recorded online build, or check the selector."
    )]
    UnknownEntry { selector: String },
    #[error(
        "entry {entry} is not in any precache dir ({searched}), and --offline refuses the network. Run the recorded online build, or publish the blob first."
    )]
    OfflineMiss { entry: String, searched: String },
    #[error(
        "{algorithm} digest mismatch: expected {expected}, got {actual}. The bytes were discarded; re-publish the blob or fix the lockfile entry."
    )]
    DigestMismatch {
        algorithm: &'static str,
        expected: String,
        actual: String,
    },
    #[error(
        "size mismatch: expected {expected} bytes, got {actual}. The stream was truncated or the source served the wrong object; the bytes were discarded."
    )]
    SizeMismatch { expected: u64, actual: u64 },
    #[error(
        "object {digest} is missing from the store. Publish it, or restore the precache from the recorded build."
    )]
    ObjectMissing { digest: String },
    #[error(
        "cannot publish {name}: the lockfile already holds that name with a different fat hash. Publish under a new name; entries are never overwritten with different bytes."
    )]
    PublishConflict { name: String },
    #[error("{detail}")]
    Usage { detail: String },
    #[error("store error at {path}: {source}")]
    Store {
        path: String,
        #[source]
        source: io::Error,
    },
}

impl FetchError {
    pub fn lockfile(path: &Path, detail: impl Into<String>) -> Self {
        FetchError::LockfileInvalid {
            path: path.display().to_string(),
            detail: detail.into(),
        }
    }

    pub fn store(path: &Path, source: io::Error) -> Self {
        FetchError::Store {
            path: path.display().to_string(),
            source,
        }
    }

    /// Stable machine-readable class token for refusal lines.
    pub fn class(&self) -> &'static str {
        match self {
            FetchError::LockfileInvalid { .. } => "lockfile-invalid",
            FetchError::UnknownEntry { .. } => "unknown-entry",
            FetchError::OfflineMiss { .. } => "offline-miss",
            FetchError::DigestMismatch { .. } => "digest-mismatch",
            FetchError::SizeMismatch { .. } => "size-mismatch",
            FetchError::ObjectMissing { .. } => "store-mismatch",
            FetchError::PublishConflict { .. } => "publish-conflict",
            FetchError::Usage { .. } => "usage",
            FetchError::Store { .. } => "io",
        }
    }

    /// The process exit code this error maps to.
    pub fn exit_code(&self) -> i32 {
        match self {
            FetchError::Usage { .. } => EXIT_USAGE,
            FetchError::Store { .. } => EXIT_FAILURE,
            _ => EXIT_REFUSAL,
        }
    }
}

pub type Result<T, E = FetchError> = std::result::Result<T, E>;
