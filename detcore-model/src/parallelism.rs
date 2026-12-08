/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Models for deterministic process computation between ordered effects.
//!
//! These types separate frozen wave membership, admission evidence and execution
//! leases. They do not enable concurrent guest execution by themselves. A runtime
//! must supply stopped-task facts and exact endpoints, and preserve the legacy
//! scheduler when the profile is disabled.

pub mod admission;
pub mod closed_wave;
pub mod run_protocol;
