/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Pinned-hash fetcher core for Hermit reproducible builds.
//!
//! A blob's identity is a fat hash: its size plus a set of digests
//! (always SHA-256). This crate holds the fat-hash types, the fetch
//! lockfile, the content-addressed store and the streaming
//! multi-hasher. Sources, orchestration and the CLI land on these
//! types; Meta-only sources compose at the binary root and never
//! enter this crate.

#![forbid(unsafe_code)]

pub mod error;
pub mod fathash;
pub mod hasher;
pub mod lockfile;
pub mod store;

pub use error::DigestParseError;
pub use error::FetchError;
pub use error::Result;
pub use fathash::Blake3Digest;
pub use fathash::CheckOutcome;
pub use fathash::CidV1;
pub use fathash::DigestSet;
pub use fathash::FatHash;
pub use fathash::Sha1Digest;
pub use fathash::Sha256Digest;
pub use fathash::Sha512Digest;
pub use hasher::ComputedDigests;
pub use hasher::MultiHasher;
pub use hasher::compute_all;
pub use lockfile::Entry;
pub use lockfile::Hints;
pub use lockfile::Lockfile;
pub use store::Store;
