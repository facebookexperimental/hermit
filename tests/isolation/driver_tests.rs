/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Unit tests for the isolation matrix driver.
//!
//! `conformance.rs` runs the driver as a program, so nothing compiled the
//! driver's or the assertion path's `#[cfg(test)]` modules. This entry point
//! declares the driver once; the driver already path-includes
//! `backend_isolation.rs`, so one binary carries both files' tests.

#[path = "driver.rs"]
pub mod driver;

fn main() {}
