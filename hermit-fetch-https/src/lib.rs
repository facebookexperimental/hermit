/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! HTTPS transport plugin for the pinned-hash fetcher. The URL-hint,
//! IPFS-gateway and OCI-registry sources land here in A2 over the
//! pinned ureq/rustls stack; A1a lands the package skeleton so the
//! workspace lockfile names are stable.

#![forbid(unsafe_code)]

/// Transport crate name, for composition diagnostics.
pub const TRANSPORT: &str = "ureq";
