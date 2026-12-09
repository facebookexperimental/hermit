/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! `hermit-fetch` open-source binary root. A1a lands the package
//! skeleton; the CLI, source composition and program-call binding
//! land in A1b/A2 on `hermit_fetch_core::cli`.

fn main() {
    eprintln!(
        "hermit-fetch: A1a skeleton; the CLI lands in A1b. Run `hermit-fetch --help` once A1b lands."
    );
    std::process::exit(2);
}
