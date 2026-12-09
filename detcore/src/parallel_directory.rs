/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */
//! Fresh kernel observations for a private-directory query. These probes do not
//! answer access(): the accounted handler executes the original query once.

use detcore_model::private_directory::DirectoryObject;
use detcore_model::private_directory::DirectoryObservation;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::Close;
use reverie::syscalls::MapFlags;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Mmap;
use reverie::syscalls::Munmap;
use reverie::syscalls::ProtFlags;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallArgs;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::parallel_files::LeaseOwner;
use crate::record_or_replay::RecordOrReplay;

fn refusal(reason: &str) -> Error {
    anyhow::anyhow!("logical-private-directory-{reason}").into()
}
fn args(a: [usize; 6]) -> SyscallArgs {
    SyscallArgs {
        arg0: a[0],
        arg1: a[1],
        arg2: a[2],
        arg3: a[3],
        arg4: a[4],
        arg5: a[5],
    }
}

async fn open<G, T>(guest: &mut G, page: usize, path: &[u8], namespace: bool) -> Result<i32, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if path.len() > 4095 || path.contains(&0) {
        return Err(refusal("lookup-path"));
    }
    let mut bytes = path.to_vec();
    bytes.push(0);
    guest.memory().write_exact(
        AddrMut::<u8>::from_raw(page + 2048).ok_or_else(|| refusal("scratch-address"))?,
        &bytes,
    )?;
    let result = if namespace {
        guest
            .inject(Syscall::from_raw(
                Sysno::openat,
                args([
                    libc::AT_FDCWD as usize,
                    page + 2048,
                    (libc::O_RDONLY | libc::O_CLOEXEC) as usize,
                    0,
                    0,
                    0,
                ]),
            ))
            .await
    } else {
        guest.memory().write_value(
            AddrMut::<[u64; 3]>::from_raw(page + 64).ok_or_else(|| refusal("scratch-address"))?,
            &[
                (libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64,
                0,
                0x02 | 0x04,
            ],
        )?;
        guest
            .inject(Syscall::from_raw(
                Sysno::openat2,
                args([libc::AT_FDCWD as usize, page + 2048, page + 64, 24, 0, 0]),
            ))
            .await
    }
    .map_err(|_| refusal("lookup-unproved"))?;
    i32::try_from(result).map_err(|_| refusal("descriptor-range"))
}

async fn object<G, T>(guest: &mut G, page: usize, fd: i32) -> Result<DirectoryObject, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let required = libc::STATX_TYPE
        | libc::STATX_MODE
        | libc::STATX_UID
        | libc::STATX_GID
        | libc::STATX_INO
        | 0x1000;
    // page[0] stays zero throughout: the mmap is zero-filled and probes use
    // nonoverlapping offsets. Thus this is the original fd's empty-path statx.
    guest
        .inject(Syscall::from_raw(
            Sysno::statx,
            args([
                fd as usize,
                page,
                (libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW) as usize,
                required as usize,
                page + 512,
                0,
            ]),
        ))
        .await
        .map_err(|_| refusal("object-statx"))?;
    let value: libc::statx = guest
        .memory()
        .read_value(Addr::from_raw(page + 512).ok_or_else(|| refusal("scratch-address"))?)?;
    if value.stx_mask & required != required {
        return Err(refusal("object-statx-incomplete"));
    }
    Ok(DirectoryObject {
        device: libc::makedev(value.stx_dev_major, value.stx_dev_minor),
        inode: value.stx_ino,
        mount_id: value.stx_mnt_id,
        mode: u32::from(value.stx_mode),
        uid: value.stx_uid,
        gid: value.stx_gid,
    })
}

/// Returns false only for a noncandidate, never authority for a fallback. A
/// candidate with stale proof fails by name. Every await retains the existing
/// ordered effect; ordinary pending tasks are settled by that scheduler path.
pub(crate) async fn validate<G, T>(guest: &mut G, path: &[u8]) -> Result<bool, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let Some(authority) = guest.config().private_directory_roots.0.clone() else {
        return Ok(false);
    };
    if !authority.contains(path) {
        return Ok(false);
    }
    if path.first() != Some(&b'/') {
        return Err(refusal("lookup-base-unproved"));
    }
    let owner = LeaseOwner::from_thread_state(guest.thread_state())?;
    // This RPC checks exclusive effect custody before returning its separate
    // sole-task boolean. Peers may exist, held; we do not require sole-task mode.
    let _sole = crate::tool_global::logical_effect_check(guest).await?;
    let page = guest
        .inject(
            Mmap::new()
                .with_len(8192)
                .with_prot(ProtFlags::PROT_READ | ProtFlags::PROT_WRITE)
                .with_flags(MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS)
                .with_fd(-1),
        )
        .await
        .map_err(|_| refusal("scratch"))?;
    let page = usize::try_from(page)
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| refusal("scratch-address"))?;
    let mut descriptors = Vec::new();
    let result: Result<(), Error> = async {
        let ns = open(guest, page, b"/proc/self/ns/mnt", true).await?;
        descriptors.push(ns);
        guest
            .inject(Syscall::from_raw(
                Sysno::fstat,
                args([ns as usize, page + 512, 0, 0, 0, 0]),
            ))
            .await
            .map_err(|_| refusal("namespace-stat"))?;
        let namespace: libc::stat = guest
            .memory()
            .read_value(Addr::from_raw(page + 512).ok_or_else(|| refusal("scratch-address"))?)?;
        let root = open(guest, page, b"/", false).await?;
        descriptors.push(root);
        let root = object(guest, page, root).await?;
        let target = open(guest, page, path, false).await?;
        descriptors.push(target);
        let target = object(guest, page, target).await?;
        let ids = crate::parallel_access::kernel_ids(guest).await?;
        let count = guest
            .inject(Syscall::from_raw(Sysno::getgroups, args([0; 6])))
            .await
            .map_err(|_| refusal("credential-groups"))?;
        if !(0..=256).contains(&count) {
            return Err(refusal("credential-group-capacity"));
        }
        let count = count as usize;
        let result = guest
            .inject(Syscall::from_raw(
                Sysno::getgroups,
                args([count, page + 1024, 0, 0, 0, 0]),
            ))
            .await
            .map_err(|_| refusal("credential-groups"))?;
        if result != count as i64 {
            return Err(refusal("credential-groups-changed"));
        }
        let mut groups = Vec::with_capacity(count);
        for index in 0..count {
            groups.push(
                guest.memory().read_value(
                    Addr::<u32>::from_raw(page + 1024 + index * 4)
                        .ok_or_else(|| refusal("scratch-address"))?,
                )?,
            );
        }
        if LeaseOwner::from_thread_state(guest.thread_state())? != owner {
            return Err(refusal("owner-changed"));
        }
        authority
            .validate(
                path,
                &DirectoryObservation {
                    namespace_device: namespace.st_dev,
                    namespace_inode: namespace.st_ino,
                    root,
                    target,
                    ids,
                    groups,
                },
            )
            .map_err(refusal)?;
        let _sole = crate::tool_global::logical_effect_check(guest).await?;
        Ok(())
    }
    .await;
    let mut cleanup_failed = false;
    for fd in descriptors {
        cleanup_failed |= guest.inject(Close::new().with_fd(fd)).await.is_err();
    }
    cleanup_failed |= guest
        .inject(
            Munmap::new()
                .with_addr(Addr::<libc::c_void>::from_raw(page))
                .with_len(8192),
        )
        .await
        .is_err();
    result?;
    if cleanup_failed {
        return Err(refusal("scratch-cleanup"));
    }
    if LeaseOwner::from_thread_state(guest.thread_state())? != owner {
        return Err(refusal("owner-changed"));
    }
    Ok(true)
}
