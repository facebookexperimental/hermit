/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The gitless LiteInst Reverie inventory at this pin:
//! `47eaad44c3634497cc96b2e10bd1a274fcba66ed`
//!
//! It's every path the artifact crate's producer declares for the
//! standalone image over a gitless Reverie tree, as a count and as
//! the SHA-256 of the sorted paths, one per line with one trailing
//! newline. `fb-only/check-pinned-reverie-crates.py --write-record`
//! generates it by compiling that producer from the pinned tree.
//! Don't edit it by hand; a pin move regenerates it in the same change
//! as the pin record.

pub(crate) const GITLESS_REVERIE_INVENTORY_COUNT: usize = 1509;
pub(crate) const GITLESS_REVERIE_INVENTORY_SHA256: &str =
    "f257dfe472e6ec397227d8f7ef65216cd0e1bd4cf5ff05212dcd7f45a1ff9316";
