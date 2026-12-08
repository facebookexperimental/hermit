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
//! **Ids are kept in the container's user namespace.** The table holds
//! every id as the user namespace of Hermit's container names it (the
//! namespace the run's first process and the tool live in), which plays the
//! part of Linux's kernel ids (`kuid_t`, `kgid_t`) for everything Detcore
//! keeps. A caller in a user namespace a guest made names ids, and is shown
//! them, through that namespace's maps, as Linux does on every entry and exit
//! (kernel/user_namespace.c): `chown_common` maps the requested ids with
//! `make_kuid` and refuses an id its namespace does not map with `EINVAL`
//! (fs/open.c); `chown_ok` and `chgrp_ok` let a caller with `CAP_CHOWN` in its
//! namespace change only a file whose owner and group that namespace maps
//! (`capable_wrt_inode_uidgid`, kernel/capability.c, and fs/attr.c); and
//! `stat` shows each id through the reader's namespace (`from_kuid_munged`),
//! an id it does not map as the overflow id ([`OVERFLOW_ID`]). The container's
//! own namespace is the identity: its callers keep the virtual root's answers
//! they had before (any id, and permission over every file).
//!
//! This module is the table's rule, pure and separately testable: what entry
//! a `chown`-family request leaves, given the file's entry (if any) and the
//! owner the kernel presents for it; how a guest-made user namespace's maps
//! translate ids ([`IdMap`]); and what Linux answers a `chown`-family call
//! from such a namespace ([`namespace_chown`]).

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

/// A file's owner and group in the container's namespace's ids, as far as
/// the caller can know them: each id, or `None` for an id the kernel showed
/// the caller as the overflow id because the caller's user namespace does
/// not map it (only a caller in a user namespace a guest made has such ids;
/// for the container's namespace both are always known).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KnownOwner {
    /// The owner, if the caller's namespace maps it.
    pub uid: Option<u32>,
    /// The group, if the caller's namespace maps it.
    pub gid: Option<u32>,
}

impl KnownOwner {
    /// Both ids known.
    pub fn known(owner: FileOwner) -> Self {
        Self {
            uid: Some(owner.uid),
            gid: Some(owner.gid),
        }
    }

    /// The owner, when both ids are known.
    pub fn owner(&self) -> Option<FileOwner> {
        Some(FileOwner {
            uid: self.uid?,
            gid: self.gid?,
        })
    }
}

impl std::fmt::Display for KnownOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = |id: Option<u32>| id.map_or_else(|| "unmapped".to_owned(), |id| id.to_string());
        write!(f, "{}:{}", id(self.uid), id(self.gid))
    }
}

/// The id Linux shows for an id the reader's user namespace does not map:
/// `overflowuid` and `overflowgid`, 65534 unless the administrator changes
/// them (`DEFAULT_OVERFLOWUID`, include/linux/highuid.h), which is also what
/// Detcore presents as `/proc/sys/kernel/overflowuid` and `overflowgid`
/// (`machine::KernelLimits`).
pub const OVERFLOW_ID: u32 = 65534;

/// One extent of an id map: `count` ids from `first` inside the namespace
/// are the ids from `lower_first` in the container's namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IdExtent {
    /// The first id inside the namespace.
    pub first: u32,
    /// The id in the container's namespace that `first` maps to.
    pub lower_first: u32,
    /// How many ids the extent maps (at least 1).
    pub count: u32,
}

/// One id map (`uid_map` or `gid_map`) of a user namespace a guest made,
/// composed down to the container's namespace: `make_kuid` and
/// `from_kuid`'s map (`map_id_down`, `map_id_up`, kernel/user_namespace.c).
/// A map nothing has written yet maps no id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IdMap {
    extents: Vec<IdExtent>,
}

/// Why a map's text cannot be read as a map into the container's namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdMapError(pub String);

impl IdMap {
    /// The map a `uid_map` or `gid_map` file shows a reader in the container's
    /// namespace: one `first lower_first count` line per extent, the lower
    /// ids already composed down to the reader's namespace (`uid_m_show`
    /// prints `from_kuid(seq_user_ns, ...)`, kernel/user_namespace.c). An
    /// outer id the reader's namespace does not map prints as `(u32)-1`,
    /// which no map can name, so it is an error, as is any line that is not
    /// three ids or an extent that wraps.
    pub fn parse(text: &[u8]) -> Result<Self, IdMapError> {
        let text = std::str::from_utf8(text)
            .map_err(|_| IdMapError("the map is not UTF-8 text".to_owned()))?;
        let mut extents = Vec::new();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [first, lower_first, count] = fields.as_slice() else {
                return Err(IdMapError(format!("the line {line:?} is not three ids")));
            };
            let id = |field: &str| {
                field
                    .parse::<u32>()
                    .map_err(|_| IdMapError(format!("{field:?} in {line:?} is not an id")))
            };
            let extent = IdExtent {
                first: id(first)?,
                lower_first: id(lower_first)?,
                count: id(count)?,
            };
            if extent.lower_first == u32::MAX {
                return Err(IdMapError(format!(
                    "the line {line:?} maps to an id the container's namespace does not map"
                )));
            }
            let end = |start: u32| u64::from(start) + u64::from(extent.count);
            if extent.count == 0
                || end(extent.first) > u64::from(u32::MAX)
                || end(extent.lower_first) > u64::from(u32::MAX)
            {
                return Err(IdMapError(format!(
                    "the line {line:?} is not an extent Linux keeps"
                )));
            }
            extents.push(extent);
        }
        Ok(Self { extents })
    }

    /// The container id that `inner`, an id inside the namespace, maps to
    /// (`make_kuid`), or `None` where the map does not map it.
    pub fn down(&self, inner: u32) -> Option<u32> {
        self.extents.iter().find_map(|e| {
            let offset = inner.checked_sub(e.first)?;
            (offset < e.count).then(|| e.lower_first + offset)
        })
    }

    /// The id inside the namespace that the container id `outer` shows as
    /// (`from_kuid`), or `None` where the map does not map it.
    pub fn up(&self, outer: u32) -> Option<u32> {
        self.extents.iter().find_map(|e| {
            let offset = outer.checked_sub(e.lower_first)?;
            (offset < e.count).then(|| e.first + offset)
        })
    }

    /// [`Self::up`], with an id the map does not map shown as the overflow id
    /// (`from_kuid_munged`).
    pub fn up_munged(&self, outer: u32) -> u32 {
        self.up(outer).unwrap_or(OVERFLOW_ID)
    }

    /// Whether `inner` is an id inside the namespace that the map maps.
    pub fn maps_inner(&self, inner: u32) -> bool {
        self.down(inner).is_some()
    }

    /// Whether nothing has written the map yet, so that it maps no id.
    pub fn is_empty(&self) -> bool {
        self.extents.is_empty()
    }

    /// Some id inside the namespace that the map does not map, other than
    /// `(u32)-1` (which a `chown` reads as "unchanged"), or `None` where it
    /// maps every one.
    pub fn unmapped_inner(&self) -> Option<u32> {
        (0..u32::MAX).rev().find(|id| !self.maps_inner(*id))
    }

    /// The container id that the kernel's answer `shown`, given to a reader
    /// inside the namespace, stands for. The kernel shows an id the
    /// namespace maps as the id inside it, and any other as the overflow id
    /// (`from_kuid_munged`): `Ok(Some(id))` for an id the map maps, and
    /// `Ok(None)` for an id it does not. `Err` where the map maps the
    /// overflow id itself and the kernel showed it, which cannot tell the
    /// two apart.
    pub fn kernel_id(&self, shown: u32) -> Result<Option<u32>, IdMapError> {
        match self.down(shown) {
            Some(_) if shown == OVERFLOW_ID => Err(IdMapError(format!(
                "the namespace maps the overflow id {OVERFLOW_ID} itself, so the kernel's \
                 {OVERFLOW_ID} cannot tell a mapped id from an unmapped one"
            ))),
            mapped => Ok(mapped),
        }
    }
}

/// Both maps of a user namespace a guest made.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NamespaceIdMaps {
    /// Its `uid_map`.
    pub uid: IdMap,
    /// Its `gid_map`.
    pub gid: IdMap,
}

impl NamespaceIdMaps {
    /// The owner a reader inside the namespace is shown for a file whose
    /// owner is `owner` in the container's namespace (`from_kuid_munged`,
    /// `from_kgid_munged`, as `cp_new_stat` and `cp_statx` fill `st_uid` and
    /// `st_gid`).
    pub fn shown(&self, owner: FileOwner) -> FileOwner {
        FileOwner {
            uid: self.uid.up_munged(owner.uid),
            gid: self.gid.up_munged(owner.gid),
        }
    }

    /// The ids a `chown`-family call from inside the namespace names, in the
    /// container's namespace (`make_kuid`, `make_kgid` in `chown_common`), or
    /// `None` where it names an id the namespace does not map, which Linux
    /// refuses with `EINVAL`.
    pub fn request_down(&self, request: OwnerRequest) -> Option<OwnerRequest> {
        Some(OwnerRequest {
            uid: match request.uid {
                Some(uid) => Some(self.uid.down(uid)?),
                None => None,
            },
            gid: match request.gid {
                Some(gid) => Some(self.gid.down(gid)?),
                None => None,
            },
        })
    }

    /// The owner, in the container's namespace's ids, that the kernel's
    /// answer `shown` gives a reader inside the namespace for a file Detcore's
    /// table has no entry for ([`IdMap::kernel_id`]).
    pub fn kernel_owner(&self, shown: FileOwner) -> Result<KnownOwner, IdMapError> {
        Ok(KnownOwner {
            uid: self.uid.kernel_id(shown.uid)?,
            gid: self.gid.kernel_id(shown.gid)?,
        })
    }

    /// Whether the namespace maps both ids of `owner`, the condition
    /// `privileged_wrt_inode_uidgid` puts on a capability of the namespace
    /// (kernel/capability.c).
    pub fn maps_owner(&self, owner: KnownOwner) -> bool {
        owner.uid.is_some_and(|uid| self.uid.up(uid).is_some())
            && owner.gid.is_some_and(|gid| self.gid.up(gid).is_some())
    }
}

/// Linux's answer to a `chown`-family call from inside a user namespace a
/// guest made, once its ids are mapped ([`namespace_chown`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamespaceChown {
    /// `setattr_prepare` lets it through.
    Allowed,
    /// `chown_ok` or `chgrp_ok` refuses it: `EPERM`.
    Denied,
    /// The answer turns on whether the caller owns a file whose owner its
    /// namespace does not map, which neither the kernel's answer nor
    /// Detcore's table can tell (a named refusal, with the reason).
    Undecidable(&'static str),
}

/// The caller of a `chown`-family call from inside a user namespace a guest
/// made, as `chown_ok` and `chgrp_ok` see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NamespaceCaller<'a> {
    /// Its namespace's maps.
    pub maps: &'a NamespaceIdMaps,
    /// Its filesystem user and group ids, in the container's namespace.
    pub fsuid: u32,
    pub fsgid: u32,
    /// Whether it has `CAP_CHOWN` in its effective set. Linux counts it only
    /// over a file whose owner and group its namespace maps.
    pub cap_chown: bool,
}

/// Whether `setattr_prepare` (fs/attr.c) lets a caller in a guest-made user
/// namespace give a file whose owner is `current` the ids `request` names,
/// both in the container's namespace's ids (the request already mapped,
/// [`NamespaceIdMaps::request_down`]). The checks Linux makes, in its order:
///
/// - a new owner (`ATTR_UID`): `chown_ok` allows a caller that owns the file
///   and names its own owner again, and a caller with `CAP_CHOWN` over the
///   file (`capable_wrt_inode_uidgid`: the capability, and the file's owner
///   and group both mapped in the caller's namespace);
/// - a new group (`ATTR_GID`): `chgrp_ok` allows a caller that owns the file
///   and names the file's group or one of its own groups (`in_group_p`), and
///   one with `CAP_CHOWN` over the file.
///
/// The third clause of each (a file whose owner is no valid id at all, with
/// `CAP_CHOWN` over its superblock's namespace) never applies: every owner
/// Detcore keeps or the kernel shows is a valid id. The caller's groups are
/// its filesystem group: Hermit's container maps no other group of the
/// invoking user, and a guest-made namespace maps only ids its parent maps.
/// A call naming neither id is not checked.
pub fn namespace_chown(
    caller: &NamespaceCaller<'_>,
    current: KnownOwner,
    request: OwnerRequest,
) -> NamespaceChown {
    let capable = caller.cap_chown && caller.maps.maps_owner(current);
    // Whether the caller owns the file: decidable when the owner is known,
    // or when it is not but the caller's own id is mapped (an id the
    // namespace maps is never one it does not).
    let owns = match current.uid {
        Some(uid) => Some(uid == caller.fsuid),
        None if caller.maps.uid.up(caller.fsuid).is_some() => Some(false),
        None => None,
    };
    if let Some(uid) = request.uid {
        // A mapped new owner equals an unmapped current one never.
        let owner_names_itself = current.uid == Some(uid) && uid == caller.fsuid;
        if !owner_names_itself && !capable {
            return NamespaceChown::Denied;
        }
    }
    if let Some(gid) = request.gid
        && !capable
    {
        let names_a_group_of_its_own = current.gid == Some(gid) || gid == caller.fsgid;
        if !names_a_group_of_its_own {
            return NamespaceChown::Denied;
        }
        match owns {
            Some(true) => {}
            Some(false) => return NamespaceChown::Denied,
            None => {
                return NamespaceChown::Undecidable(
                    "a group change in a user namespace that maps neither the caller's own \
                     user id nor the file's owner: whether the caller owns the file decides \
                     it, and nothing the caller can be shown tells",
                );
            }
        }
    }
    NamespaceChown::Allowed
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
/// number, and its owner before and after, in the container's namespace's
/// ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerChange {
    /// The file, by Detcore's deterministic inode number, or `None` for a
    /// file nothing has numbered yet: a change never numbers a file, and the
    /// entry waits for its first numbering (`InodePool::change_owner`).
    pub inode: Option<DetInode>,
    /// Its owner before the call, as far as the caller knew it.
    pub before: KnownOwner,
    /// Its owner after the call.
    pub after: FileOwner,
}

/// The entry a file has after `request`, given its entry `entry` and the
/// owner `kernel` that the kernel presents for it, or `None` when the file
/// needs no entry. Every id is in the container's namespace's ids.
///
/// The file's current owner is its entry, or the kernel's owner without one;
/// `request` replaces the ids it names. A file without an entry that the
/// request leaves at the kernel's owner needs none, so a run whose ownership
/// changes all name the owner a file already shows (a `chown(path, 0, 0)` of
/// a file the guest created, `cp -p` or `tar` as root of root-owned input)
/// stores nothing and behaves as it did before the table existed. A file
/// with an entry keeps one, even when the request names the kernel's owner
/// again: the table records what the guest set.
///
/// A request that leaves an id unchanged which the caller's namespace does
/// not map (`kernel` has no such id, and no entry gives it) changes nothing:
/// Linux lets such a call through only when it names the file's own owner
/// again ([`namespace_chown`]), so the file needs no entry it did not have.
pub fn entry_after(
    entry: Option<FileOwner>,
    kernel: KnownOwner,
    request: OwnerRequest,
) -> Option<FileOwner> {
    let current = entry.map_or(kernel, KnownOwner::known);
    let after = KnownOwner {
        uid: request.uid.or(current.uid),
        gid: request.gid.or(current.gid),
    }
    .owner()?;
    if entry.is_none() && kernel.owner() == Some(after) {
        None
    } else {
        Some(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT_OWNER: FileOwner = FileOwner { uid: 0, gid: 0 };
    const ROOT: KnownOwner = KnownOwner {
        uid: Some(0),
        gid: Some(0),
    };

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
                KnownOwner::known(owner(65534, 65534)),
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
            Some(ROOT_OWNER)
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

    /// `unshare -r`'s maps as a reader in the container's namespace reads
    /// them: the namespace's 0 is the container's 0, one id each.
    fn root_maps() -> NamespaceIdMaps {
        NamespaceIdMaps {
            uid: IdMap::parse(b"         0          0          1\n").unwrap(),
            gid: IdMap::parse(b"         0          0          1\n").unwrap(),
        }
    }

    /// A namespace whose 5 is the container's 0 (`unshare --map-user=5
    /// --map-group=5`).
    fn five_maps() -> NamespaceIdMaps {
        NamespaceIdMaps {
            uid: IdMap::parse(b"5 0 1\n").unwrap(),
            gid: IdMap::parse(b"5 0 1\n").unwrap(),
        }
    }

    #[test]
    fn a_map_translates_ids_both_ways_as_map_id_down_and_up_do() {
        let map = IdMap::parse(b"0 100000 65536\n70000 0 1\n").unwrap();
        assert_eq!(map.down(0), Some(100000));
        assert_eq!(map.down(65535), Some(165535));
        assert_eq!(map.down(65536), None);
        assert_eq!(map.down(70000), Some(0));
        assert_eq!(map.up(100001), Some(1));
        assert_eq!(map.up(0), Some(70000));
        assert_eq!(map.up(42), None);
        assert_eq!(map.up_munged(42), OVERFLOW_ID);
        // A map nothing wrote yet maps nothing.
        let empty = IdMap::parse(b"").unwrap();
        assert_eq!(empty.down(0), None);
        assert_eq!(empty.up_munged(0), OVERFLOW_ID);
        assert_eq!(empty.unmapped_inner(), Some(u32::MAX - 1));
        assert_eq!(
            IdMap::parse(b"4294967294 0 1").unwrap().unmapped_inner(),
            Some(u32::MAX - 2)
        );
    }

    #[test]
    fn a_map_that_does_not_reach_the_container_is_an_error() {
        // `from_kuid` of an id the reader's namespace does not map prints
        // (u32)-1.
        assert!(IdMap::parse(b"0 4294967295 1\n").is_err());
        assert!(IdMap::parse(b"0 0\n").is_err());
        assert!(IdMap::parse(b"0 0 0\n").is_err());
        assert!(IdMap::parse(b"4294967295 0 2\n").is_err());
        assert!(IdMap::parse(b"x 0 1\n").is_err());
    }

    #[test]
    fn requested_ids_are_mapped_down_and_an_unmapped_one_is_einval() {
        // unshare --user with no map: every named id is unmapped.
        let none = NamespaceIdMaps::default();
        assert_eq!(none.request_down(OwnerRequest::from_call(5, 5)), None);
        assert_eq!(
            none.request_down(OwnerRequest::from_call(u32::MAX, 0)),
            None
        );
        // -1, -1 names nothing to map.
        assert_eq!(
            none.request_down(OwnerRequest::from_call(u32::MAX, u32::MAX)),
            Some(OwnerRequest::from_call(u32::MAX, u32::MAX))
        );
        let five = five_maps();
        assert_eq!(
            five.request_down(OwnerRequest::from_call(5, u32::MAX)),
            Some(OwnerRequest {
                uid: Some(0),
                gid: None
            })
        );
        assert_eq!(five.request_down(OwnerRequest::from_call(0, 5)), None);
    }

    #[test]
    fn a_reader_sees_ids_through_its_namespace_and_the_overflow_id_for_the_rest() {
        let five = five_maps();
        assert_eq!(five.shown(ROOT_OWNER), owner(5, 5));
        assert_eq!(five.shown(owner(42, 0)), owner(OVERFLOW_ID, 5));
        assert_eq!(
            NamespaceIdMaps::default().shown(ROOT_OWNER),
            owner(OVERFLOW_ID, OVERFLOW_ID)
        );
    }

    #[test]
    fn the_kernels_answer_is_read_back_into_container_ids() {
        let five = five_maps();
        assert_eq!(
            five.kernel_owner(owner(5, 65534)),
            Ok(KnownOwner {
                uid: Some(0),
                gid: None
            })
        );
        // A namespace that maps the overflow id itself cannot tell.
        let overflow = NamespaceIdMaps {
            uid: IdMap::parse(b"65534 0 1").unwrap(),
            gid: IdMap::parse(b"0 0 1").unwrap(),
        };
        assert!(overflow.kernel_owner(owner(65534, 0)).is_err());
        assert_eq!(
            overflow.kernel_owner(owner(7, 0)),
            Ok(KnownOwner {
                uid: None,
                gid: Some(0)
            })
        );
    }

    fn caller(maps: &NamespaceIdMaps, cap_chown: bool) -> NamespaceCaller<'_> {
        NamespaceCaller {
            maps,
            fsuid: 0,
            fsgid: 0,
            cap_chown,
        }
    }

    #[test]
    fn capable_wrt_inode_uidgid_needs_the_owner_mapped() {
        let maps = root_maps();
        let request = OwnerRequest {
            uid: Some(0),
            gid: Some(0),
        };
        // A file Detcore's table gives 42:42, unmapped in the namespace: no
        // capability of the namespace reaches it.
        let foreign = KnownOwner::known(owner(42, 42));
        assert_eq!(
            namespace_chown(&caller(&maps, true), foreign, request),
            NamespaceChown::Denied
        );
        // Mapped owner and group: CAP_CHOWN in the namespace suffices.
        assert_eq!(
            namespace_chown(&caller(&maps, true), ROOT, request),
            NamespaceChown::Allowed
        );
        // The owner alone may name its own ids again without it.
        assert_eq!(
            namespace_chown(&caller(&maps, false), ROOT, request),
            NamespaceChown::Allowed
        );
        // Half mapped (the group is the kernel's unmapped one): not capable.
        let half = KnownOwner {
            uid: Some(0),
            gid: None,
        };
        assert_eq!(
            namespace_chown(
                &caller(&maps, true),
                half,
                OwnerRequest {
                    uid: Some(0),
                    gid: None
                }
            ),
            NamespaceChown::Allowed,
            "chown_ok: the owner names itself"
        );
        assert_eq!(
            namespace_chown(&caller(&maps, true), half, request),
            NamespaceChown::Allowed,
            "chgrp_ok: the owner names its own group"
        );
        // An owner the namespace does not map, with a group change to the
        // caller's own group: Denied when the caller's own id is mapped.
        let unmapped = KnownOwner {
            uid: None,
            gid: Some(0),
        };
        assert_eq!(
            namespace_chown(
                &caller(&maps, true),
                unmapped,
                OwnerRequest {
                    uid: None,
                    gid: Some(0)
                }
            ),
            NamespaceChown::Denied
        );
        // Nothing named, nothing checked.
        assert_eq!(
            namespace_chown(
                &caller(&maps, false),
                foreign,
                OwnerRequest::from_call(u32::MAX, u32::MAX)
            ),
            NamespaceChown::Allowed
        );
    }

    #[test]
    fn whether_the_caller_owns_an_unmapped_file_is_undecidable_only_without_its_own_id() {
        // Only a group map: the caller's own user id is unmapped too.
        let maps = NamespaceIdMaps {
            uid: IdMap::default(),
            gid: IdMap::parse(b"0 0 1").unwrap(),
        };
        let unmapped = KnownOwner {
            uid: None,
            gid: Some(0),
        };
        let chgrp = OwnerRequest {
            uid: None,
            gid: Some(0),
        };
        assert!(matches!(
            namespace_chown(&caller(&maps, true), unmapped, chgrp),
            NamespaceChown::Undecidable(_)
        ));
        // A group neither its own nor the file's: Denied whoever owns it.
        let other = KnownOwner {
            uid: None,
            gid: None,
        };
        assert_eq!(
            namespace_chown(
                &caller(&maps, true),
                other,
                OwnerRequest {
                    uid: None,
                    gid: Some(3)
                }
            ),
            NamespaceChown::Denied
        );
    }

    #[test]
    fn an_unchanged_id_the_caller_cannot_know_stores_nothing() {
        let kernel = KnownOwner {
            uid: Some(0),
            gid: None,
        };
        assert_eq!(
            entry_after(
                None,
                kernel,
                OwnerRequest {
                    uid: Some(0),
                    gid: None
                }
            ),
            None
        );
        // Both named: the whole owner is known, and stored.
        assert_eq!(
            entry_after(
                None,
                kernel,
                OwnerRequest {
                    uid: Some(0),
                    gid: Some(0)
                }
            ),
            Some(ROOT_OWNER)
        );
    }
}
