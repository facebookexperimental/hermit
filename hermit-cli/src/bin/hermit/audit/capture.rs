/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Capturing an audited run's writable view, in the container child.
//!
//! The capture runs after the last guest process has exited and before the
//! container child returns, while the guest's mounts (the overlay root,
//! `/tmp`, `/outbox`, each tmpfs `--mount`) still exist: they are gone once
//! the parent runs again. The child has the image as its root and sees uids and gids
//! through the container's user namespace, exactly as the guest did, so the
//! listing records them as the guest saw them. Kept files are copied out
//! through the object directory's descriptor, opened before the launch.

use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use super::listing;
use super::listing::DeviceNodeRefusal;
use super::listing::Walked;
use super::objects::ObjectDir;

/// Why the capture failed, in a form that crosses from the container child
/// to the parent (an error's type does not).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CaptureFailure {
    /// Whether this is a refusal (exit 122), such as a device node in the
    /// writable view, rather than a failure.
    pub(crate) refusal: bool,
    pub(crate) message: String,
}

/// Lists `roots` (guest paths), leaving out each of `pruned` (guest paths
/// below them) with everything under it, and keeps every regular file under
/// `outbox` in `objects`.
pub(crate) fn capture_writable_view(
    roots: &[PathBuf],
    pruned: &[PathBuf],
    outbox: &Path,
    objects: &ObjectDir,
) -> Result<Walked, CaptureFailure> {
    use std::os::unix::ffi::OsStrExt;
    let outbox = outbox.as_os_str().as_bytes();
    listing::walk(
        Path::new("/"),
        roots,
        &|path| {
            pruned
                .iter()
                .any(|prune| listing::is_under(path, prune.as_os_str().as_bytes()))
        },
        &|path| listing::is_under(path, outbox),
        &mut |file| objects.store(file),
    )
    .map_err(|error| CaptureFailure {
        refusal: error.downcast_ref::<DeviceNodeRefusal>().is_some(),
        message: format!("cannot capture the audited run's output: {error:#}"),
    })
}
