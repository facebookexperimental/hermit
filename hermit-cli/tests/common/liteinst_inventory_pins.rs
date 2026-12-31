/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The gitless LiteInst Reverie inventory at this pin:
//! `be34da882c48bb38e789db750568863220070d4d`
//!
//! It's every path the artifact crate's producer declares for the
//! standalone image over a gitless Reverie tree, as a count and as
//! the SHA-256 of the sorted paths, one per line with one trailing
//! newline. `fb-only/check-pinned-reverie-crates.py --write-record`
//! generates it by compiling that producer from the pinned tree.
//! Don't edit it by hand; a pin move regenerates it in the same change
//! as the pin record.

pub(crate) const GITLESS_REVERIE_INVENTORY_COUNT: usize = 1513;
pub(crate) const GITLESS_REVERIE_INVENTORY_SHA256: &str =
    "0c0c68f1ab27f44d600849a86dbcc018f73a7834515b52238dd67c422f5a54c4";
