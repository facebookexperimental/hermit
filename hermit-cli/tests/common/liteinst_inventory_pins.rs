/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The gitless LiteInst Reverie inventory at this pin:
//! `bf9e5ba11002636c3fd9e799436a464e930543f1`
//!
//! It's every path the artifact crate's producer declares for the
//! standalone image over a gitless Reverie tree, as a count and as
//! the SHA-256 of the sorted paths, one per line with one trailing
//! newline. `fb-only/check-pinned-reverie-crates.py --write-record`
//! generates it by compiling that producer from the pinned tree.
//! Don't edit it by hand; a pin move regenerates it in the same change
//! as the pin record.

pub(crate) const GITLESS_REVERIE_INVENTORY_COUNT: usize = 1512;
pub(crate) const GITLESS_REVERIE_INVENTORY_SHA256: &str =
    "fa495da795aa3828e7e4fe3a75876b89e5c44793db68167b2993fa7f378ab263";
