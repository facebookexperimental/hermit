/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Runtime-only authority for ordered permission queries on installed private
//! tmpfs roots. Serialized mount tables and caller-supplied paths are not proof.
//! The launcher retains the actual installation objects. Detcore supplies fresh
//! observations from the stopped querying task, then issues the original Linux
//! query under the same exclusive effect custody.

use std::fmt;
use std::sync::Arc;

/// A kernel object observed through a live descriptor, never a virtual inode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct DirectoryObject {
    pub device: u64,
    pub inode: u64,
    pub mount_id: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

/// Fresh context of the stopped querying task. All fields come from real
/// injected Linux observations; deterministic task IDs never stand in for IDs.
/// The IDs/groups are consistency checks, not a complete credential seal:
/// capabilities and fsuid/fsgid still follow the original kernel query.
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct DirectoryObservation {
    pub namespace_device: u64,
    pub namespace_inode: u64,
    pub root: DirectoryObject,
    pub target: DirectoryObject,
    pub ids: [u32; 4],
    pub groups: Vec<u32>,
}

/// Implemented by the trusted launcher's retained installation objects. This
/// interface does not authorize native execution: the caller must also retain
/// the complete task census and exclusive ordered-effect custody through the
/// original syscall's actual return. It grants no content or alias authority.
/// Shared observations must remain safe across a caught panic, as Config does.
pub trait PrivateDirectoryAuthority: Send + Sync + std::panic::RefUnwindSafe {
    /// Whether this exact spelling is an installed root candidate. This cheap
    /// lookup performs no kernel operation and cannot establish authority.
    fn contains(&self, path: &[u8]) -> bool;

    /// Recheck the retained objects, current lookup and the actual stopped task
    /// observations. Return a stable refusal name; never a guessed Linux errno.
    fn validate(&self, path: &[u8], observed: &DirectoryObservation) -> Result<(), &'static str>;
}

/// In-process only: omitted from Config serialization, recordings and backend
/// legacy JSON. A new container must obtain new retained installation proofs.
#[derive(Clone, Default)]
pub struct PrivateDirectoryRoots(pub Option<Arc<dyn PrivateDirectoryAuthority>>);

impl fmt::Debug for PrivateDirectoryRoots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Raw mount/namespace/fd identities must not leak into the INFO config.
        f.debug_struct("PrivateDirectoryRoots")
            .field("present", &self.0.is_some())
            .finish()
    }
}
