/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The gitless LiteInst Reverie inventory at this pin:
//! `9b70a8af29c417becd487165a58e395b3b72b3b9`
//!
//! It's every path the artifact crate's producer declares for the
//! standalone image over a gitless Reverie tree, as a count and as
//! the SHA-256 of the sorted paths, one per line with one trailing
//! newline. `fb-only/check-pinned-reverie-crates.py --write-record`
//! generates it by compiling that producer from the pinned tree.
//! Don't edit it by hand; a pin move regenerates it in the same change
//! as the pin record.

pub(crate) const GITLESS_REVERIE_INVENTORY_COUNT: usize = 1516;
pub(crate) const GITLESS_REVERIE_INVENTORY_SHA256: &str =
    "98a87d4bc22e1561ab9fe722f3c0657e8737892d6ba1d8160b9599f7c05344ed";
