/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The gitless LiteInst Reverie inventory at this pin:
//! `40e7a6a186830dcc4085812edcc58420c69c72c6`
//!
//! It's every path the artifact crate's producer declares for the
//! standalone image over a gitless Reverie tree, as a count and as
//! the SHA-256 of the sorted paths, one per line with one trailing
//! newline. `fb-only/check-pinned-reverie-crates.py --write-record`
//! generates it by compiling that producer from the pinned tree.
//! Don't edit it by hand; a pin move regenerates it in the same change
//! as the pin record.

pub(crate) const GITLESS_REVERIE_INVENTORY_COUNT: usize = 1511;
pub(crate) const GITLESS_REVERIE_INVENTORY_SHA256: &str =
    "4d255b582a66a4d3bf8cb850aa82a336157b98dc2ea0fb1778712aeb209b3e01";
