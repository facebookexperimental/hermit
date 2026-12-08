/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The owners Detcore keeps for the guest's files: fakeroot's idea, kept in
//! Detcore so that every backend shares it.
//!
//! Hermit's container maps exactly one id each way (guest 0 is the invoking
//! user), so a guest root's `chown` to any other owner cannot be stored on
//! the host filesystem. Detcore therefore keeps a per-run table from a file's
//! identity to the owner and group the guest gave it, and `stat` and `statx`
//! present the table's owner for a file that has an entry and the kernel's
//! answer for one that has none (`Detcore::determinize_stat`). The table
//! lives in the inode pool's per-file record (`tool_global::InodePool`), so
//! it is keyed by Detcore's deterministic inode number: hard links share an
//! entry, a file the guest unlinked keeps its entry for the descriptors that
//! still reach it, and a new file that the host gives a freed inode number is
//! a new number with no entry (`InodePool::retire`).
//!
//! This module is the table's rule, pure and separately testable: what entry
//! a `chown`-family request leaves, given the file's entry (if any) and the
//! owner the kernel presents for it.

use serde::Deserialize;
use serde::Serialize;

use crate::types::DetInode;

/// A file's owner and group, as the guest sees them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileOwner {
    /// The owner, `st_uid`.
    pub uid: u32,
    /// The group, `st_gid`.
    pub gid: u32,
}

impl std::fmt::Display for FileOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.uid, self.gid)
    }
}

/// The ids one `chown`-family call names. `None` is Linux's `(uid_t)-1` or
/// `(gid_t)-1`, which leaves that id unchanged (`chown_common`, fs/open.c
/// v7.1:760-763, tests the 32-bit value).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OwnerRequest {
    /// The new owner, if the call names one.
    pub uid: Option<u32>,
    /// The new group, if the call names one.
    pub gid: Option<u32>,
}

impl OwnerRequest {
    /// The request of a call with these raw `uid_t` and `gid_t` arguments.
    pub fn from_call(uid: u32, gid: u32) -> Self {
        const UNCHANGED: u32 = u32::MAX;
        Self {
            uid: (uid != UNCHANGED).then_some(uid),
            gid: (gid != UNCHANGED).then_some(gid),
        }
    }

    /// Whether the call names neither id (`chown(path, -1, -1)`), and so can
    /// change no entry, whatever the file.
    pub fn names_no_id(&self) -> bool {
        self.uid.is_none() && self.gid.is_none()
    }

    /// The owner a file whose owner is `current` has after this request.
    pub fn applied_to(&self, current: FileOwner) -> FileOwner {
        FileOwner {
            uid: self.uid.unwrap_or(current.uid),
            gid: self.gid.unwrap_or(current.gid),
        }
    }
}

/// One change to the table, which Detcore logs: the file's deterministic
/// number, and its owner before and after as the guest sees them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerChange {
    /// The file, by Detcore's deterministic inode number.
    pub inode: DetInode,
    /// Its owner before the call, as the guest saw it.
    pub before: FileOwner,
    /// Its owner after the call.
    pub after: FileOwner,
}

/// The entry a file has after `request`, given its entry `entry` and the
/// owner `kernel` that the kernel presents for it, or `None` when the file
/// needs no entry.
///
/// The file's current owner is its entry, or the kernel's owner without one;
/// `request` replaces the ids it names. A file without an entry that the
/// request leaves at the kernel's owner needs none, so a run whose ownership
/// changes all name the owner a file already shows (a `chown(path, 0, 0)` of
/// a file the guest created, `cp -p` or `tar` as root of root-owned input)
/// stores nothing and behaves as it did before the table existed. A file
/// with an entry keeps one, even when the request names the kernel's owner
/// again: the table records what the guest set.
pub fn entry_after(
    entry: Option<FileOwner>,
    kernel: FileOwner,
    request: OwnerRequest,
) -> Option<FileOwner> {
    let after = request.applied_to(entry.unwrap_or(kernel));
    if entry.is_none() && after == kernel {
        None
    } else {
        Some(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: FileOwner = FileOwner { uid: 0, gid: 0 };

    fn owner(uid: u32, gid: u32) -> FileOwner {
        FileOwner { uid, gid }
    }

    #[test]
    fn minus_one_leaves_an_id_unchanged() {
        let request = OwnerRequest::from_call(u32::MAX, 42);
        assert_eq!(
            request,
            OwnerRequest {
                uid: None,
                gid: Some(42)
            }
        );
        assert_eq!(request.applied_to(owner(1000, 7)), owner(1000, 42));
        assert!(OwnerRequest::from_call(u32::MAX, u32::MAX).names_no_id());
        assert!(!OwnerRequest::from_call(0, u32::MAX).names_no_id());
        // Only the 32-bit all-ones value means "unchanged": the largest
        // other id is an ordinary id.
        assert_eq!(
            OwnerRequest::from_call(u32::MAX - 1, 0).uid,
            Some(u32::MAX - 1)
        );
    }

    #[test]
    fn a_change_to_the_shown_owner_stores_nothing() {
        // chown(f, 0, 0) of a file the guest created, which reads 0:0.
        assert_eq!(entry_after(None, ROOT, OwnerRequest::from_call(0, 0)), None);
        // chown(f, -1, -1): nothing named, nothing stored.
        assert_eq!(
            entry_after(None, ROOT, OwnerRequest::from_call(u32::MAX, u32::MAX)),
            None
        );
        // A file the kernel shows as the overflow owner, chowned to that
        // owner.
        assert_eq!(
            entry_after(
                None,
                owner(65534, 65534),
                OwnerRequest::from_call(65534, u32::MAX)
            ),
            None
        );
    }

    #[test]
    fn a_change_to_another_owner_is_stored() {
        assert_eq!(
            entry_after(None, ROOT, OwnerRequest::from_call(42, 42)),
            Some(owner(42, 42))
        );
        // chown(f, 1000) after chown(f, 42:42) keeps the stored group.
        assert_eq!(
            entry_after(
                Some(owner(42, 42)),
                ROOT,
                OwnerRequest::from_call(1000, u32::MAX)
            ),
            Some(owner(1000, 42))
        );
        // A group-only change of a file without an entry keeps the
        // kernel's owner.
        assert_eq!(
            entry_after(None, ROOT, OwnerRequest::from_call(u32::MAX, 42)),
            Some(owner(0, 42))
        );
    }

    #[test]
    fn an_entry_stays_once_set() {
        // Back to the kernel's owner: the entry records it.
        assert_eq!(
            entry_after(Some(owner(42, 42)), ROOT, OwnerRequest::from_call(0, 0)),
            Some(ROOT)
        );
        // -1, -1 on a file with an entry keeps the entry as it is.
        assert_eq!(
            entry_after(
                Some(owner(42, 42)),
                ROOT,
                OwnerRequest::from_call(u32::MAX, u32::MAX)
            ),
            Some(owner(42, 42))
        );
    }
}
