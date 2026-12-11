/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */
//! Permission-relevant directory state, not entry churn or timestamps.
use std::collections::BTreeMap;

use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::MapFlags;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Mmap;
use reverie::syscalls::Munmap;
use reverie::syscalls::ProtFlags;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallArgs;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::record_or_replay::RecordOrReplay;
use crate::stat::DetStat;

fn error(reason: impl std::fmt::Display) -> Error {
    anyhow::anyhow!("logical-directory-permission-{reason}").into()
}

pub(crate) fn changed_field(before: DetStat, after: DetStat) -> Option<&'static str> {
    if before.raw_inode() != after.raw_inode() {
        Some("inode")
    } else if before.mode & libc::S_IFMT != libc::S_IFDIR
        || after.mode & libc::S_IFMT != libc::S_IFDIR
    {
        Some("type")
    } else if before.mode != after.mode {
        Some("mode")
    } else if before.uid != after.uid {
        Some("uid")
    } else if before.gid != after.gid {
        Some("gid")
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct MountState {
    pub(crate) superblock_readonly: bool,
    pub(crate) mount_readonly: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Attributes(BTreeMap<Vec<u8>, Vec<u8>>, u64, MountState);

#[cfg(test)]
impl Default for Attributes {
    fn default() -> Self {
        Self(BTreeMap::new(), 0, MountState::default())
    }
}

fn inode_attributes(stat: &libc::statx, mount: MountState) -> Result<u64, Error> {
    // Linux v7.1 fs/namei.c:599-608,628-637: a read-only SUPERBLOCK
    // returns EROFS for MAY_WRITE before the immutable test. Neither flag
    // affects read/search permission. This is not a mount-only exemption:
    // a read-only bind of a writable superblock still requires both bits.
    // erofs and squashfs use SB_RDONLY and may omit these attribute masks.
    // Keep reported bits even on SB_RDONLY: an external RO -> RW -> flag
    // change -> RO cycle between observations must retain R18's detection.
    const REQUIRED: u64 = 0x10 | 0x20; // STATX_ATTR_IMMUTABLE | STATX_ATTR_APPEND
    if stat.stx_attributes_mask & REQUIRED != REQUIRED {
        if mount.superblock_readonly {
            return Ok(0);
        }
        return Err(error("immutable-append-unreported"));
    }
    Ok(stat.stx_attributes & stat.stx_attributes_mask & REQUIRED)
}

impl Attributes {
    pub(crate) fn change(&self, after: &Self) -> Option<String> {
        if self.2.superblock_readonly != after.2.superblock_readonly {
            return Some("superblock-readonly".into());
        }
        if self.2.mount_readonly != after.2.mount_readonly {
            return Some("mount-readonly".into());
        }
        if (self.1 ^ after.1) & 0x10 != 0 {
            return Some("immutable".into());
        }
        if (self.1 ^ after.1) & 0x20 != 0 {
            return Some("append".into());
        }
        self.0
            .keys()
            .chain(after.0.keys())
            .find(|name| self.0.get(*name) != after.0.get(*name))
            .map(|name| format!("xattr:{:?}", String::from_utf8_lossy(name)))
    }
}

fn relevant_names(list: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    if !list.is_empty() && list.last() != Some(&0) {
        return Err(error("xattr-list-malformed"));
    }
    let mut names = Vec::new();
    if list.is_empty() {
        return Ok(names);
    }
    for name in list[..list.len() - 1].split(|byte| *byte == 0) {
        if name.is_empty() || name.len() > 255 {
            return Err(error("xattr-name-malformed"));
        }
        if name.starts_with(b"security.")
            || name == b"system.posix_acl_access"
            || name == b"system.posix_acl_default"
        {
            names.push(name.to_vec());
        }
    }
    names.sort();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(error("xattr-list-duplicate"));
    }
    if names.len() > 256 {
        return Err(error("xattr-snapshot-too-large"));
    }
    Ok(names)
}

/// Linux fs/xattr.c v7.1: vfs_listxattr (479-517) lists ACL names as well
/// as security xattrs. The exact name set and every listed value are retained.
/// A failed list/read is not absence. In particular, an autofs ancestor may
/// report an empty set, but EOPNOTSUPP/ENOSYS is never an empty-set shortcut.
///
/// getxattrat/listxattrat use a relative "." lookup from the held directory,
/// not an empty pathname: the empty-path fd branch filters out O_PATH fds
/// (838-868, 975-993). This needs the same search permission as the ancestry
/// walk. No read-open, path respelling or credentials change is introduced.
/// External namespace, LSM policy and credentials stability remain premises.
pub(crate) async fn read<G, T>(guest: &mut G, fd: i32) -> Result<Attributes, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    const MAX: usize = 65536;
    const LEN: usize = MAX + 4096;
    let page = guest
        .inject(
            Mmap::new()
                .with_len(LEN)
                .with_prot(ProtFlags::PROT_READ | ProtFlags::PROT_WRITE)
                .with_flags(MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS)
                .with_fd(-1),
        )
        .await
        .map_err(|e| error(format!("xattr-scratch-{e}")))? as usize;
    let result = async {
        let path = AddrMut::<u8>::from_raw(page).ok_or_else(|| error("xattr-scratch-address"))?;
        guest.memory().write_exact(path, b".\0")?;
        // fstat omits inode flags. Ask statx on this held O_PATH descriptor,
        // including ancestors: an unsupported mask is not evidence of clear
        // flags; only proved SB_RDONLY makes those flags immaterial. Linux v7.1 fs/namei.c:632-637 checks IMMUTABLE for MAY_WRITE.
        // APPEND is retained conservatively, although access() does not test it.
        guest.memory().write_exact(
            AddrMut::<u8>::from_raw(page + 16).ok_or_else(|| error("xattr-scratch-address"))?,
            b"\0",
        )?;
        guest
            .inject(Syscall::from_raw(
                Sysno::statx,
                SyscallArgs::new(
                    fd as usize,
                    page + 16,
                    libc::AT_EMPTY_PATH as usize,
                    0x47ff, // STATX_BASIC_STATS | STATX_MNT_ID_UNIQUE
                    page + 2048,
                    0,
                ),
            ))
            .await
            .map_err(|e| error(format!("inode-attributes-unproven-{e}")))?;
        let stat: libc::statx = guest.memory().read_value(
            Addr::<libc::statx>::from_raw(page + 2048)
                .ok_or_else(|| error("xattr-scratch-address"))?,
        )?;
        if stat.stx_mask & 0x4000 == 0 || stat.stx_mnt_id == 0 {
            return Err(error("mount-identity-unreported"));
        }
        let mount = crate::parallel_permission::mount_readonly(stat.stx_mnt_id)?;
        let flags = inode_attributes(&stat, mount)?;
        let count = guest
            .inject(Syscall::from_raw(
                Sysno::listxattrat,
                SyscallArgs::new(
                    fd as usize,
                    page,
                    libc::AT_SYMLINK_NOFOLLOW as usize,
                    page + 4096,
                    MAX,
                    0,
                ),
            ))
            .await
            .map_err(|e| error(format!("xattr-list-unproven-{e}")))?;
        let count = usize::try_from(count)
            .ok()
            .filter(|n| *n <= MAX)
            .ok_or_else(|| error("xattr-list-size"))?;
        let mut bytes = vec![0; count];
        guest.memory().read_exact(
            Addr::<u8>::from_raw(page + 4096).ok_or_else(|| error("xattr-scratch-address"))?,
            &mut bytes,
        )?;
        let names = relevant_names(&bytes)?;
        let mut values = BTreeMap::new();
        let mut total = 0_usize;
        for name in names {
            let mut terminated = name.clone();
            terminated.push(0);
            guest.memory().write_exact(
                AddrMut::<u8>::from_raw(page + 64).ok_or_else(|| error("xattr-scratch-address"))?,
                &terminated,
            )?;
            // xattr_args: u64 value, u32 size, u32 flags; flags remain zero.
            guest.memory().write_value(
                AddrMut::<[u64; 2]>::from_raw(page + 1024)
                    .ok_or_else(|| error("xattr-scratch-address"))?,
                &[(page + 4096) as u64, MAX as u64],
            )?;
            let count = guest
                .inject(Syscall::from_raw(
                    Sysno::getxattrat,
                    SyscallArgs::new(
                        fd as usize,
                        page,
                        libc::AT_SYMLINK_NOFOLLOW as usize,
                        page + 64,
                        page + 1024,
                        16,
                    ),
                ))
                .await
                .map_err(|e| {
                    error(format!(
                        "xattr-value-unproven-{e}: name={:?}",
                        String::from_utf8_lossy(&name)
                    ))
                })?;
            let count = usize::try_from(count)
                .ok()
                .filter(|n| *n <= MAX)
                .ok_or_else(|| error("xattr-value-size"))?;
            total += count;
            if total > 1024 * 1024 {
                return Err(error("xattr-snapshot-too-large"));
            }
            let mut value = vec![0; count];
            guest.memory().read_exact(
                Addr::<u8>::from_raw(page + 4096).ok_or_else(|| error("xattr-scratch-address"))?,
                &mut value,
            )?;
            values.insert(name, value);
        }
        Ok(Attributes(values, flags, mount))
    }
    .await;
    let cleanup = guest
        .inject(Munmap::new().with_addr(Addr::from_raw(page)).with_len(LEN))
        .await;
    match (result, cleanup) {
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(error(format!("xattr-scratch-cleanup-{e}"))),
        (Ok(value), Ok(_)) => Ok(value),
    }
}

pub(crate) fn check(
    before: DetStat,
    after: DetStat,
    attrs: &Attributes,
    observed: &Attributes,
) -> Result<(), Error> {
    if let Some(field) = changed_field(before, after) {
        return Err(error(format!("changed-field={field}")));
    }
    if let Some(field) = attrs.change(observed) {
        return Err(error(format!("changed-field={field}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use super::*;
    fn stat(file: &std::fs::File) -> DetStat {
        let mut raw = std::mem::MaybeUninit::<libc::stat>::zeroed();
        assert_eq!(
            unsafe { libc::fstat(file.as_raw_fd(), raw.as_mut_ptr()) },
            0
        );
        DetStat::from(unsafe { raw.assume_init() })
    }
    #[test]
    fn permission_xattrs_select_acls_and_every_security_name() {
        assert_eq!(relevant_names(b"user.ignored\0security.selinux\0system.posix_acl_access\0system.posix_acl_default\0").unwrap(),
            [b"security.selinux".to_vec(), b"system.posix_acl_access".to_vec(), b"system.posix_acl_default".to_vec()]);
        for bad in [
            &b"security.x"[..],
            &b"\0"[..],
            &b"security.x\0security.x\0"[..],
        ] {
            assert!(relevant_names(bad).is_err());
        }
    }
    #[test]
    fn permission_validator_rejects_field_and_xattr_changes_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let fd = std::fs::File::open(dir.path()).unwrap();
        let before = stat(&fd);
        let empty = Attributes::default();
        for field in ["inode", "type", "mode", "uid", "gid"] {
            let mut after = before;
            match field {
                "inode" => after.inode ^= 1,
                "type" => after.mode = libc::S_IFREG | 0o755,
                "mode" => after.mode ^= 0o100,
                "uid" => after.uid ^= 1,
                "gid" => after.gid ^= 1,
                _ => unreachable!(),
            }
            assert!(
                check(before, after, &empty, &empty)
                    .err()
                    .is_some_and(|e| e.to_string().contains(&format!("changed-field={field}"))),
                "ANCESTOR-VALIDATOR field={field}"
            );
        }
    }
    #[test]
    fn permission_validator_rejects_xattr_changes_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let fd = std::fs::File::open(dir.path()).unwrap();
        let before = stat(&fd);
        let empty = Attributes::default();
        for name in [
            b"system.posix_acl_access".as_slice(),
            b"system.posix_acl_default".as_slice(),
            b"security.selinux".as_slice(),
        ] {
            let a = Attributes(
                BTreeMap::from([(name.to_vec(), vec![1])]),
                0,
                MountState::default(),
            );
            let b = Attributes(
                BTreeMap::from([(name.to_vec(), vec![2])]),
                0,
                MountState::default(),
            );
            assert!(
                check(before, before, &a, &b)
                    .err()
                    .is_some_and(|e| e.to_string().contains("changed-field=xattr:")),
                "ANCESTOR-VALIDATOR xattr"
            );
            assert!(check(before, before, &empty, &a).is_err());
            assert!(check(before, before, &a, &empty).is_err());
        }
    }

    fn host_attributes(file: &std::fs::File) -> Attributes {
        let mut names = vec![0_u8; 65536];
        let n =
            unsafe { libc::flistxattr(file.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) };
        assert!(
            n >= 0,
            "xattr fixture list: {}",
            std::io::Error::last_os_error()
        );
        names.truncate(n as usize);
        let mut values = BTreeMap::new();
        for name in relevant_names(&names).unwrap() {
            let c = std::ffi::CString::new(name.clone()).unwrap();
            let mut value = vec![0_u8; 65536];
            let n = unsafe {
                libc::fgetxattr(
                    file.as_raw_fd(),
                    c.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            assert!(
                n >= 0,
                "xattr fixture read: {}",
                std::io::Error::last_os_error()
            );
            value.truncate(n as usize);
            values.insert(name, value);
        }
        Attributes(values, 0, MountState::default())
    }
    fn set_acl(file: &std::fs::File, named_permission: u16) {
        let mut value = 2_u32.to_le_bytes().to_vec();
        for (tag, permission, id) in [
            (1_u16, 7_u16, u32::MAX),
            (2, named_permission, unsafe { libc::geteuid() } + 1),
            (4, 5, u32::MAX),
            (16, 5, u32::MAX),
            (32, 5, u32::MAX),
        ] {
            value.extend(tag.to_le_bytes());
            value.extend(permission.to_le_bytes());
            value.extend(id.to_le_bytes());
        }
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    c"system.posix_acl_access".as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            },
            0,
            "ACL fixture installation: {}",
            std::io::Error::last_os_error()
        );
    }
    #[test]
    fn real_ancestor_acl_change_with_same_mode_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let fd = std::fs::File::open(dir.path()).unwrap();
        assert_eq!(unsafe { libc::fchmod(fd.as_raw_fd(), 0o755) }, 0);
        set_acl(&fd, 4);
        let before = stat(&fd);
        let attrs = host_attributes(&fd);
        set_acl(&fd, 0);
        let after = stat(&fd);
        let changed = host_attributes(&fd);
        assert_eq!(
            (before.mode, before.uid, before.gid),
            (after.mode, after.uid, after.gid)
        );
        assert!(
            check(before, after, &attrs, &changed)
                .err()
                .is_some_and(|e| e.to_string().contains("system.posix_acl_access")),
            "REAL-ANCESTOR-ACL must not collapse to unchanged mode bits"
        );
    }
    #[test]
    fn real_entry_churn_passes_full_permission_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let fd = std::fs::File::open(dir.path()).unwrap();
        let before = stat(&fd);
        let attrs = host_attributes(&fd);
        let _entry = std::fs::File::create_new(dir.path().join("unrelated")).unwrap();
        let after = stat(&fd);
        let observed = host_attributes(&fd);
        assert_ne!(before.ctime, after.ctime, "churn fixture must change ctime");
        assert!(
            check(before, after, &attrs, &observed).is_ok(),
            "FULL-SNAPSHOT-CHURN"
        );
        assert_eq!(unsafe { libc::fchmod(fd.as_raw_fd(), 0o500) }, 0);
        assert!(
            check(before, stat(&fd), &attrs, &host_attributes(&fd))
                .err()
                .is_some_and(|e| e.to_string().contains("changed-field=mode")),
            "REAL-ANCESTOR-CHMOD"
        );
    }
    #[test]
    fn mount_only_readonly_cannot_waive_inode_attribute_mask() {
        let stat: libc::statx = unsafe { std::mem::zeroed() };
        let mount = MountState {
            superblock_readonly: false,
            mount_readonly: true,
        };
        assert_eq!(
            inode_attributes(&stat, mount)
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("logical-directory-permission-immutable-append-unreported")
        );
    }
    #[test]
    fn directory_inode_attribute_mask_is_required_and_bits_are_compared() {
        let mut stat: libc::statx = unsafe { std::mem::zeroed() };
        for mask in [0, 0x10, 0x20] {
            stat.stx_attributes_mask = mask;
            assert_eq!(
                inode_attributes(&stat, MountState::default())
                    .err()
                    .map(|e| e.to_string())
                    .as_deref(),
                Some("logical-directory-permission-immutable-append-unreported")
            );
        }
        stat.stx_attributes_mask = 0x30;
        stat.stx_attributes = 0xffff;
        assert_eq!(
            inode_attributes(&stat, MountState::default()).unwrap(),
            0x30
        );
        let empty = Attributes::default();
        assert_eq!(
            empty
                .change(&Attributes(BTreeMap::new(), 0x10, MountState::default()))
                .as_deref(),
            Some("immutable")
        );
        assert_eq!(
            empty
                .change(&Attributes(BTreeMap::new(), 0x20, MountState::default()))
                .as_deref(),
            Some("append")
        );
    }
    #[test]
    fn readonly_full_mask_keeps_reported_inode_attributes() {
        let mut stat: libc::statx = unsafe { std::mem::zeroed() };
        stat.stx_attributes_mask = 0x30;
        let mount = MountState {
            superblock_readonly: true,
            mount_readonly: true,
        };
        for bits in [0, 0x10, 0x20, 0x30] {
            stat.stx_attributes = bits;
            assert_eq!(
                inode_attributes(&stat, mount).unwrap(),
                bits,
                "READONLY-COMPLETE-MASK-MUST-KEEP-REPORTED-FLAGS"
            );
        }
    }
}
