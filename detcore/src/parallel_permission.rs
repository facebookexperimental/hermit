/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Ordered native permission observations on disjoint regular files and directories.
//! The original task executes the original Linux syscall. Its credentials are
//! retained by the uninterrupted exclusive callback, not reconstructed from uid:
//! only credential-neutral pin/stat/scratch operations occur here, no guest code,
//! signal handler or exec runs between them, and both RPCs authenticate custody.
//! This does not authenticate a changing external filesystem or security policy.

use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::Close;
use reverie::syscalls::Errno;
use reverie::syscalls::MapFlags;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Mmap;
use reverie::syscalls::Munmap;
use reverie::syscalls::ProtFlags;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::parallel_access::AccessCall;
use crate::parallel_directory_permissions as permissions;
use crate::parallel_files::DescriptorBinding;
use crate::parallel_files::LeaseOwner;
use crate::parallel_metadata::Shape;
use crate::parallel_metadata::current;
use crate::parallel_metadata::parts;
use crate::parallel_metadata::pin;
use crate::parallel_metadata::pin_attempt;
use crate::parallel_metadata::require_regular;
use crate::parallel_owned::MetadataQuery as Query;
use crate::record_or_replay::RecordOrReplay;
use crate::stat::DetStat;

fn error(reason: impl std::fmt::Display) -> Error {
    anyhow::anyhow!("logical-owned-file-access-{reason}").into()
}

fn shape(call: Syscall) -> Result<Shape, Error> {
    let (number, args) = call.into_parts();
    let access = AccessCall::parse(number, args).ok_or_else(|| error("grant-wrong-purpose"))?;
    if access.args_error().is_some() {
        return Err(error("grant-invalid-operands"));
    }
    Ok(Shape {
        dirfd: access.dirfd,
        path_address: Some(access.path_address),
        flags: access.flags,
    })
}

pub(crate) fn validate_query_shape(query: &Query) -> Result<(), String> {
    #[cfg(target_arch = "x86_64")]
    let numbers = [Sysno::access, Sysno::faccessat, Sysno::faccessat2];
    #[cfg(not(target_arch = "x86_64"))]
    let numbers = [Sysno::faccessat, Sysno::faccessat2];
    let Some(number) = numbers.into_iter().find(|n| *n as u64 == query.number) else {
        return Err("logical-owned-file-access-grant-wrong-purpose".into());
    };
    let a = query.args;
    shape(Syscall::from_raw(
        number,
        reverie::syscalls::SyscallArgs {
            arg0: a[0],
            arg1: a[1],
            arg2: a[2],
            arg3: a[3],
            arg4: a[4],
            arg5: a[5],
        },
    ))
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// Non-Clone, private construction, and consumed by the actual handler. A
/// candidate classification or the shared query payload is never this authority.
pub(crate) struct Grant {
    query: Query,
    retained: RetainedLookup,
    attempted: bool,
}

struct RetainedLookup {
    shape: Shape,
    path: Vec<u8>,
    pin: i32,
    before: DetStat,
    kind: Kind,
    attributes: Option<permissions::Attributes>,
    ancestors: Vec<PrefixAncestor>,
    mount_id: Option<u64>,
}

/// Shared directory lookup/ancestry proof. The caller owns and must keep the
/// selected pin open through validation; this value owns its ancestor pins.
/// It grants no syscall, descriptor, content or lease authority on its own.
pub(crate) struct RetainedDirectory {
    inner: RetainedLookup,
}

/// Missing paths carry only a failure contract, never authority for a file.
enum Kind {
    Object,
    Directory,
    Missing { prefix: Vec<u8>, expected: Errno },
}

fn absence(errno: Errno) -> bool {
    matches!(errno, Errno::ENOENT | Errno::ENOTDIR)
}

fn returned_failure(expected: Errno, actual: &Result<i64, Error>) -> Result<(), Error> {
    if absence(expected) && matches!(actual, Err(Error::Errno(e)) if *e == expected) {
        Ok(())
    } else {
        Err(error("failure-only-outcome-mismatch"))
    }
}

/// Normalize trailing separators before ascending a component. A trailing
/// slash requires a directory for the original Linux lookup, but the object
/// immediately before it still needs fencing (including regular files/FIFOs).
/// Apply this at every ascent so repeated separators cannot skip that object.
/// Keep dot/dot-dot textual: only openat2 may resolve them, with symlinks refused.
/// In particular, collapsing `missing/..` would change Linux lookup semantics.
pub(crate) fn parent_prefix(path: &[u8]) -> Option<Vec<u8>> {
    let end = path.iter().rposition(|byte| *byte != b'/')? + 1;
    if end != path.len() {
        return Some(path[..end].to_vec());
    }
    match path[..end].iter().rposition(|byte| *byte == b'/') {
        Some(0) => Some(vec![b'/']),
        Some(index) => Some(path[..index].to_vec()),
        None if path != b"." => Some(b".".to_vec()),
        None => None,
    }
}

#[derive(Clone, Copy)]
enum PinPurpose {
    Permission,
    MetadataFailure,
}

impl PinPurpose {
    async fn pin<G, T>(
        self,
        guest: &mut G,
        shape: Shape,
        path: &[u8],
        stage: &'static str,
    ) -> Result<i32, Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        match self {
            Self::Permission => pin(guest, shape, path).await,
            Self::MetadataFailure => pin_attempt(guest, shape, path)
                .await?
                .map_err(|errno| crate::parallel_missing_metadata::pin_error(stage, errno)),
        }
    }
}

async fn pin_missing_prefix<G, T>(
    guest: &mut G,
    shape: Shape,
    path: &[u8],
) -> Result<(i32, Vec<u8>), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    pin_missing_prefix_for(guest, shape, path, PinPurpose::Permission).await
}

async fn pin_missing_prefix_for<G, T>(
    guest: &mut G,
    shape: Shape,
    path: &[u8],
    purpose: PinPurpose,
) -> Result<(i32, Vec<u8>), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let mut prefix = parent_prefix(path).ok_or_else(|| error("missing-prefix-unproven"))?;
    loop {
        match pin_attempt(guest, shape, &prefix).await? {
            Ok(fd) => return Ok((fd, prefix)),
            Err(e) if absence(e) => {
                prefix = parent_prefix(&prefix).ok_or_else(|| error("missing-prefix-unproven"))?;
            }
            Err(e) => {
                return Err(match purpose {
                    PinPurpose::Permission => error(format!("missing-prefix-lookup-unproven-{e}")),
                    PinPurpose::MetadataFailure => {
                        crate::parallel_missing_metadata::pin_error("selected-prefix", e)
                    }
                });
            }
        }
    }
}

/// Every physical parent through the namespace root stays pinned. Relative
/// paths ascend from their retained base, and nested binds cannot stop the walk.
struct PrefixAncestor {
    lookup: Shape,
    path: Vec<u8>,
    pin: i32,
    before: DetStat,
    mount_id: u64,
    attributes: Option<permissions::Attributes>,
}

fn same_directory(before: DetStat, after: DetStat) -> bool {
    before.raw_inode() == after.raw_inode()
        && before.mode & libc::S_IFMT == libc::S_IFDIR
        && after.mode & libc::S_IFMT == libc::S_IFDIR
}

/// Read mount identity from the pinned kernel description, not path text or
/// stat.st_dev (which does not distinguish bind mounts). Held pins prevent ID
/// reuse. The scratch page is removed before the original permission syscall.
pub(crate) async fn mount_id<G, T>(guest: &mut G, fd: i32) -> Result<u64, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let page = guest
        .inject(
            Mmap::new()
                .with_len(4096)
                .with_prot(ProtFlags::PROT_READ | ProtFlags::PROT_WRITE)
                .with_flags(MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS)
                .with_fd(-1),
        )
        .await
        .map_err(|e| error(format!("mount-scratch-{e}")))? as usize;
    let result = async {
        let output = AddrMut::<libc::statx>::from_raw(page + 512)
            .ok_or_else(|| error("mount-scratch-address"))?;
        guest
            .inject(Syscall::from_raw(
                Sysno::statx,
                reverie::syscalls::SyscallArgs::new(
                    fd as usize,
                    page,
                    libc::AT_EMPTY_PATH as usize,
                    0x4000, // STATX_MNT_ID_UNIQUE, for statmount.
                    page + 512,
                    0,
                ),
            ))
            .await
            .map_err(|e| error(format!("mount-id-unproven-{e}")))?;
        let stat: libc::statx = guest.memory().read_value(output)?;
        if stat.stx_mask & 0x4000 == 0 {
            return Err(error("mount-id-unreported"));
        }
        Ok(stat.stx_mnt_id)
    }
    .await;
    let cleanup = guest
        .inject(Munmap::new().with_addr(Addr::from_raw(page)).with_len(4096))
        .await;
    cleanup.map_err(|e| error(format!("mount-scratch-cleanup-{e}")))?;
    result
}

/// Ask the kernel about the retained UNIQUE mount ID. Do not read a mountinfo
/// pathname: an operator bind could replace that file too. Linux 6.8+ statmount
/// and STATX_MNT_ID_UNIQUE are required; unsupported kernels refuse by name.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn mount_receipt(mount: u64, mask: u64) -> Result<[u8; 4096], Error> {
    #[repr(C)]
    struct Request {
        size: u32,
        spare: u32,
        mount: u64,
        mask: u64,
    }
    let request = Request {
        size: 24,
        spare: 0,
        mount,
        mask,
    };
    let mut buffer = [0_u8; 4096];
    // SAFETY: the 24-byte mnt_id_req and writable result buffer match
    // include/uapi/linux/mount.h. This reads only kernel mount metadata.
    let result = unsafe {
        libc::syscall(
            457 as libc::c_long, // __NR_statmount: x86-64 and asm-generic UAPI.
            &request,
            buffer.as_mut_ptr(),
            buffer.len(),
            0,
        )
    };
    if result != 0 {
        return Err(error(format!(
            "mount-type-unproven-{}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(buffer)
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn mount_receipt(_mount: u64, _mask: u64) -> Result<[u8; 4096], Error> {
    Err(error("mount-type-architecture-unsupported"))
}

fn mount_string(buffer: &[u8], field: usize) -> Result<String, Error> {
    // Callers first validate the fixed header and returned size.
    let size = u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) as usize;
    let relative = u32::from_ne_bytes(buffer[field..field + 4].try_into().unwrap());
    let offset = 512_usize
        .checked_add(relative as usize)
        .filter(|offset| *offset < size)
        .ok_or_else(|| error("mount-type-string-offset"))?;
    let tail = &buffer[offset..size];
    let end = tail
        .iter()
        .position(|b| *b == 0)
        .filter(|end| *end != 0)
        .ok_or_else(|| error("mount-type-string-unproven"))?;
    std::str::from_utf8(&tail[..end])
        .map(str::to_owned)
        .map_err(|_| error("mount-type-string-encoding"))
}

fn parse_mount_type(buffer: &[u8], expected: u64) -> Result<(u64, String), Error> {
    // statmount has a stable 512-byte fixed header, followed by strings.
    if buffer.len() < 512 {
        return Err(error("mount-type-short-header"));
    }
    let u32_at = |at| u32::from_ne_bytes(buffer[at..at + 4].try_into().unwrap());
    let u64_at = |at| u64::from_ne_bytes(buffer[at..at + 8].try_into().unwrap());
    let size = u32_at(0) as usize;
    if !(512..=buffer.len()).contains(&size) || u64_at(8) & 0x23 != 0x23 || u64_at(40) != expected {
        return Err(error("mount-type-receipt-mismatch"));
    }
    Ok((u64_at(24), mount_string(buffer, 36)?))
}

fn parse_mount_readonly(buffer: &[u8], expected: u64) -> Result<permissions::MountState, Error> {
    // Linux include/uapi/linux/mount.h: stable 512-byte statmount header.
    // fs/namespace.c:5296-5316 reports actual s_flags separately from mnt_attr.
    if buffer.len() < 512 {
        return Err(error("mount-readonly-short-header"));
    }
    let u32_at = |at| u32::from_ne_bytes(buffer[at..at + 4].try_into().unwrap());
    let u64_at = |at| u64::from_ne_bytes(buffer[at..at + 8].try_into().unwrap());
    if !(512..=buffer.len()).contains(&(u32_at(0) as usize))
        || u64_at(8) & 0x03 != 0x03
        || expected == 0
        || u64_at(40) != expected
    {
        return Err(error("mount-readonly-receipt-mismatch"));
    }
    Ok(permissions::MountState {
        superblock_readonly: u32_at(32) & 1 != 0, // SB_RDONLY
        mount_readonly: u64_at(64) & 1 != 0,      // MOUNT_ATTR_RDONLY
    })
}

pub(crate) fn mount_readonly(mount: u64) -> Result<permissions::MountState, Error> {
    parse_mount_readonly(&mount_receipt(mount, 0x03)?, mount)
}

fn retained_mount_type(mount: u64) -> Result<(u64, String), Error> {
    parse_mount_type(&mount_receipt(mount, 0x23)?, mount)
}

fn parse_whole_procfs_mount(buffer: &[u8], mount: u64) -> Result<(), Error> {
    let (magic, kind) = parse_mount_type(buffer, mount)?;
    let mask = u64::from_ne_bytes(buffer[8..16].try_into().unwrap());
    if mask & 0x08 == 0 {
        return Err(error("mount-procfs-root-unreported"));
    }
    // mnt_root is the string offset at byte 104 in struct statmount.
    if magic != 0x9fa0 || kind != "proc" || mount_string(buffer, 104)? != "/" {
        return Err(error("mount-procfs-root-not-whole-filesystem"));
    }
    Ok(())
}

/// The path renderer may anchor only at an actual whole procfs root. A procfs
/// subtree bound at /proc is not that root, even though its magic is procfs.
pub(crate) fn require_whole_procfs_mount(mount: u64) -> Result<(), Error> {
    parse_whole_procfs_mount(&mount_receipt(mount, 0x2b)?, mount)
}

fn ordinary_mount_type(magic: u64, kind: &str, ancestor: bool) -> bool {
    matches!(
        (magic, kind),
        (0xef53, "ext2" | "ext3" | "ext4")
            | (0x5846_5342, "xfs")
            | (0x9123_683e, "btrfs")
            | (0x0102_1994, "tmpfs")
            | (0x7371_7368, "squashfs")
            | (0xe0f5_e1e2, "erofs")
    ) || ancestor && magic == 0x0187 && kind == "autofs"
}

/// Only ancestry (never a selected object) may traverse authenticated autofs.
/// /home is commonly an autofs parent of ordinary mounts. Keep walking to the
/// root: stopping at autofs would hide an outer procfs/device boundary. This
/// grants no autofs operation. Unknown (magic, type) pairs always refuse.
async fn check_mount_backing<G, T>(
    guest: &mut G,
    fd: i32,
    mount: u64,
    ancestor: bool,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let filesystem = crate::parallel_inputs::filesystem(guest, fd).await?;
    if !(crate::parallel_inputs::ordinary_filesystem(filesystem)
        || ancestor && filesystem == 0x0187)
    {
        return Err(error(format!("backing-unproven-{filesystem:#x}")));
    }
    let (mount_magic, kind) = retained_mount_type(mount)?;
    if mount_magic != filesystem {
        return Err(error("mount-type-object-mismatch"));
    }
    if !ordinary_mount_type(filesystem, &kind, ancestor) {
        return Err(error(format!("backing-unproven-{kind}")));
    }
    Ok(())
}

// Ancestor ".." is always a pathname, even when the guest request was fstat(fd).
fn ancestor_shape(fd: i32) -> Shape {
    Shape {
        dirfd: fd,
        path_address: Some(1),
        flags: 0,
    }
}

async fn pin_ancestors<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    shape: Shape,
    prefix: &[u8],
    selected: (i32, DetStat, u64),
    ancestors: &mut Vec<PrefixAncestor>,
    protect_permissions: bool,
    purpose: PinPurpose,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let (selected_fd, selected_stat, selected_mount) = selected;
    check_mount_backing(guest, selected_fd, selected_mount, false).await?;
    let directory = selected_stat.mode & libc::S_IFMT == libc::S_IFDIR;
    let mut lookup = if directory {
        ancestor_shape(selected_fd)
    } else {
        shape
    };
    let mut path = if directory {
        b"..".to_vec()
    } else {
        parent_prefix(prefix).ok_or_else(|| error("missing-ancestor-unproven"))?
    };
    let mut previous = directory.then_some((selected_stat.raw_inode(), selected_mount));
    loop {
        let fd = purpose.pin(guest, lookup, &path, "ancestor").await?;
        let checked = async {
            let before = DetStat::from(tool.inject_fstat(guest, fd).await?);
            if !same_directory(before, before) {
                return Err(error("missing-ancestor-not-directory"));
            }
            let parent_mount = mount_id(guest, fd).await?;
            check_mount_backing(guest, fd, parent_mount, true).await?;
            let attributes = if protect_permissions {
                Some(permissions::read(guest, fd).await?)
            } else {
                None
            };
            Ok((before, parent_mount, attributes))
        }
        .await;
        let (before, parent_mount, attributes) = match checked {
            Ok(proof) => proof,
            Err(e) => {
                let cleanup = guest.inject(Close::new().with_fd(fd)).await;
                return Err(error(format!("{e}; ancestor-pin-cleanup={cleanup:?}")));
            }
        };
        let identity = (before.raw_inode(), parent_mount);
        ancestors.push(PrefixAncestor {
            lookup,
            path,
            pin: fd,
            before,
            mount_id: parent_mount,
            attributes,
        });
        // `..` of the namespace root is the root itself. Include the mount ID:
        // equal inodes across a bind boundary are not a stopping condition.
        if previous == Some(identity) {
            break;
        }
        previous = Some(identity);
        lookup = ancestor_shape(fd);
        path = b"..".to_vec();
    }
    Ok(())
}

/// Try every close even if an earlier one fails; no proof fd is guest authority.
async fn close_ancestors<G, T>(guest: &mut G, ancestors: &[PrefixAncestor]) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let mut failure = None;
    for ancestor in ancestors {
        if let Err(e) = guest.inject(Close::new().with_fd(ancestor.pin)).await {
            failure.get_or_insert(e);
        }
    }
    failure.map_or(Ok(()), |e| Err(error(format!("ancestor-cleanup-{e}"))))
}

// Permission state excludes ctime: entry churn changes it without changing
// access. Directory grants additionally compare ACL and security xattrs below.
// Missing-path grants retain their existing identity-only contract.
#[cfg(test)]
fn directory_ancestor_stable(before: DetStat, after: DetStat) -> bool {
    permissions::changed_field(before, after).is_none()
}

impl Kind {
    fn check_ancestor(
        &self,
        ancestor: &PrefixAncestor,
        after: DetStat,
        mount: u64,
        attributes: Option<&permissions::Attributes>,
    ) -> Result<(), Error> {
        if mount != ancestor.mount_id {
            return Err(error("changed-field=mount-id"));
        }
        match self {
            Self::Directory => permissions::check(
                ancestor.before,
                after,
                ancestor
                    .attributes
                    .as_ref()
                    .ok_or_else(|| error("ancestor-permissions-missing"))?,
                attributes.ok_or_else(|| error("ancestor-permissions-missing"))?,
            ),
            Self::Object | Self::Missing { .. } => {
                if !same_directory(ancestor.before, after) {
                    return Err(error("changed-field=directory-identity"));
                }
                Ok(())
            }
        }
    }

    #[cfg(test)]
    fn ancestor_matches(&self, before: DetStat, after: DetStat) -> bool {
        match self {
            Self::Directory => directory_ancestor_stable(before, after),
            Self::Object | Self::Missing { .. } => same_directory(before, after),
        }
    }
}

fn stable(before: DetStat, after: DetStat) -> bool {
    before.raw_inode() == after.raw_inode()
        && before.mode == after.mode
        && before.uid == after.uid
        && before.gid == after.gid
        && before.ctime == after.ctime
}

impl RetainedLookup {
    async fn validate<G, T>(&self, tool: &Detcore<T>, guest: &mut G) -> Result<(), Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        self.validate_for(tool, guest, PinPurpose::Permission).await
    }

    async fn validate_for<G, T>(
        &self,
        tool: &Detcore<T>,
        guest: &mut G,
        purpose: PinPurpose,
    ) -> Result<(), Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        let retained = DetStat::from(tool.inject_fstat(guest, self.pin).await?);
        if let Some(attributes) = &self.attributes {
            permissions::check(
                self.before,
                retained,
                attributes,
                &permissions::read(guest, self.pin).await?,
            )
            .map_err(|e| error(format!("retained-object-or-permissions-changed: {e}")))?;
        } else if !stable(self.before, retained) {
            return Err(error("retained-object-or-permissions-changed"));
        }
        let lookup_path = match &self.kind {
            Kind::Object | Kind::Directory => &self.path,
            Kind::Missing { prefix, .. } => prefix,
        };
        if let Some(expected) = self.mount_id {
            if mount_id(guest, self.pin).await? != expected {
                return Err(error("retained-mount-changed"));
            }
        }
        let lookup = purpose
            .pin(guest, self.shape, lookup_path, "selected-recheck")
            .await?;
        let observed_mount = if self.mount_id.is_some() {
            mount_id(guest, lookup).await.map(Some)
        } else {
            Ok(None)
        };
        let observed = tool.inject_fstat(guest, lookup).await;
        let observed_attributes = if self.attributes.is_some() {
            permissions::read(guest, lookup).await.map(Some)
        } else {
            Ok(None)
        };
        let closed = guest.inject(Close::new().with_fd(lookup)).await;
        let observed = DetStat::from(observed?);
        closed.map_err(|e| error(format!("recheck-close-{e}")))?;
        if observed_mount? != self.mount_id {
            return Err(error("lookup-mount-changed"));
        }
        if let Some(attributes) = &self.attributes {
            permissions::check(
                self.before,
                observed,
                attributes,
                observed_attributes?
                    .as_ref()
                    .ok_or_else(|| error("lookup-permissions-missing"))?,
            )
            .map_err(|e| error(format!("lookup-object-or-permissions-changed: {e}")))?;
        } else if !stable(self.before, observed) {
            return Err(error("lookup-object-or-permissions-changed"));
        }
        for ancestor in &self.ancestors {
            let retained = DetStat::from(tool.inject_fstat(guest, ancestor.pin).await?);
            let attributes = if ancestor.attributes.is_some() {
                Some(permissions::read(guest, ancestor.pin).await?)
            } else {
                None
            };
            self.kind
                .check_ancestor(
                    ancestor,
                    retained,
                    mount_id(guest, ancestor.pin).await?,
                    attributes.as_ref(),
                )
                .map_err(|e| error(format!("retained-ancestor-changed: {e}")))?;
            let lookup = purpose
                .pin(guest, ancestor.lookup, &ancestor.path, "ancestor-recheck")
                .await?;
            let checked: Result<(), Error> = async {
                let observed = DetStat::from(tool.inject_fstat(guest, lookup).await?);
                check_mount_backing(guest, lookup, ancestor.mount_id, true).await?;
                let attributes = if ancestor.attributes.is_some() {
                    Some(permissions::read(guest, lookup).await?)
                } else {
                    None
                };
                self.kind
                    .check_ancestor(
                        ancestor,
                        observed,
                        mount_id(guest, lookup).await?,
                        attributes.as_ref(),
                    )
                    .map_err(|e| error(format!("lookup-ancestor-changed: {e}")))?;
                Ok(())
            }
            .await;
            let closed = guest.inject(Close::new().with_fd(lookup)).await;
            closed.map_err(|e| error(format!("ancestor-recheck-close-{e}")))?;
            checked?;
        }
        Ok(())
    }
}

/// The missing-lookup pinning, full mount ancestry and conservative identity
/// checks are shared with permission failures. This proof conveys no authority.
pub(crate) struct RetainedMissingLookup {
    inner: RetainedLookup,
}

impl RetainedMissingLookup {
    pub(crate) async fn select<G, T>(
        tool: &Detcore<T>,
        guest: &mut G,
        shape: Shape,
        path: &[u8],
        expected: Errno,
    ) -> Result<Self, Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        if !absence(expected) || path.is_empty() || shape.path_address.is_none() {
            return Err(error("failure-only-lookup-unproven"));
        }
        let (fd, prefix) =
            pin_missing_prefix_for(guest, shape, path, PinPurpose::MetadataFailure).await?;
        let selected = async {
            let before = DetStat::from(tool.inject_fstat(guest, fd).await?);
            if !matches!(before.mode & libc::S_IFMT, libc::S_IFDIR | libc::S_IFREG) {
                return Err(error("missing-prefix-type-unproven"));
            }
            let mount = mount_id(guest, fd).await?;
            Ok((before, mount))
        }
        .await;
        let (before, mount) = match selected {
            Ok(selected) => selected,
            Err(e) => {
                let closed = guest.inject(Close::new().with_fd(fd)).await;
                crate::parallel_directories::require_pins_closed(guest, &[fd]).await?;
                return Err(error(format!("{e}; selected-pin-cleanup={closed:?}")));
            }
        };
        Ok(Self {
            inner: RetainedLookup {
                shape,
                path: path.to_vec(),
                pin: fd,
                before,
                kind: Kind::Missing { prefix, expected },
                attributes: None,
                ancestors: Vec::new(),
                mount_id: Some(mount),
            },
        })
    }

    pub(crate) fn inode(&self) -> crate::types::RawInode {
        self.inner.before.raw_inode()
    }

    pub(crate) fn prefix(&self) -> &[u8] {
        match &self.inner.kind {
            Kind::Missing { prefix, .. } => prefix,
            _ => unreachable!("private missing constructor"),
        }
    }

    /// The strict registry fence runs before ancestry, preserving alias-refusal
    /// precedence. Any failure still leaves all acquired pins owned by this value.
    pub(crate) async fn capture_ancestry<G, T>(
        &mut self,
        tool: &Detcore<T>,
        guest: &mut G,
    ) -> Result<(), Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        if !self.inner.ancestors.is_empty() {
            return Err(error("missing-ancestry-already-captured"));
        }
        let prefix = self.prefix().to_vec();
        pin_ancestors(
            tool,
            guest,
            self.inner.shape,
            &prefix,
            (
                self.inner.pin,
                self.inner.before,
                self.inner.mount_id.unwrap(),
            ),
            &mut self.inner.ancestors,
            false,
            PinPurpose::MetadataFailure,
        )
        .await
    }

    pub(crate) async fn validate<G, T>(&self, tool: &Detcore<T>, guest: &mut G) -> Result<(), Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        if self.inner.ancestors.is_empty() {
            return Err(error("missing-ancestry-unproven"));
        }
        self.inner
            .validate_for(tool, guest, PinPurpose::MetadataFailure)
            .await?;
        let expected = match &self.inner.kind {
            Kind::Missing { expected, .. } => *expected,
            _ => unreachable!("private missing constructor"),
        };
        match pin_attempt(guest, self.inner.shape, &self.inner.path).await? {
            Err(actual) if actual == expected => Ok(()),
            Ok(fd) => {
                let closed = guest.inject(Close::new().with_fd(fd)).await;
                crate::parallel_directories::require_pins_closed(guest, &[fd]).await?;
                Err(error(format!(
                    "failure-only-lookup-changed; cleanup={closed:?}"
                )))
            }
            Err(other) => Err(error(format!("failure-only-lookup-changed-{other}"))),
        }
    }

    pub(crate) async fn close<G, T>(self, guest: &mut G) -> Result<(), Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        let pins: Vec<_> = std::iter::once(self.inner.pin)
            .chain(self.inner.ancestors.iter().map(|a| a.pin))
            .collect();
        let ancestors = close_ancestors(guest, &self.inner.ancestors).await;
        let selected = guest.inject(Close::new().with_fd(self.inner.pin)).await;
        // This production return guard also runs on every preparation failure.
        // Guest code cannot resume with an internal pin occupying a free slot.
        crate::parallel_directories::require_pins_closed(guest, &pins).await?;
        ancestors?;
        selected
            .map(|_| ())
            .map_err(|e| error(format!("missing-pin-cleanup-{e}")))
    }
}

impl RetainedDirectory {
    pub(crate) async fn capture<G, T>(
        tool: &Detcore<T>,
        guest: &mut G,
        shape: Shape,
        path: &[u8],
        pin: i32,
        before: DetStat,
    ) -> Result<Self, Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        if before.mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(error("directory-object-required"));
        }
        let mount = mount_id(guest, pin).await?;
        let mut ancestors = Vec::new();
        let result: Result<permissions::Attributes, Error> = async {
            pin_ancestors(
                tool,
                guest,
                shape,
                path,
                (pin, before, mount),
                &mut ancestors,
                true,
                PinPurpose::Permission,
            )
            .await?;
            permissions::read(guest, pin).await
        }
        .await;
        let attributes = match result {
            Ok(attributes) => attributes,
            Err(e) => {
                let closed = close_ancestors(guest, &ancestors).await;
                return Err(error(format!("{e}; directory-ancestor-cleanup={closed:?}")));
            }
        };
        Ok(Self {
            inner: RetainedLookup {
                shape,
                path: path.to_vec(),
                pin,
                before,
                kind: Kind::Directory,
                attributes: Some(attributes),
                ancestors,
                mount_id: Some(mount),
            },
        })
    }
    /// The first probe owns the guest's lowest free slot. Keep its object
    /// pinned while moving that pin out of the slot the original open needs.
    pub(crate) fn relocate_selected(&mut self, old: i32, new: i32) -> Result<(), Error> {
        if self.inner.pin != old
            || new <= old
            || self.inner.ancestors.iter().any(|a| a.pin == new)
            // Linux ignores dirfd for an absolute pathname. Empty and
            // relative paths still depend on that descriptor.
            || (!self.inner.path.starts_with(b"/") && self.inner.shape.dirfd == old)
        {
            return Err(error("directory-pin-relocation-invalid"));
        }
        self.inner.pin = new;
        for ancestor in &mut self.inner.ancestors {
            if ancestor.lookup.dirfd == old {
                ancestor.lookup.dirfd = new;
            }
        }
        Ok(())
    }
    pub(crate) fn proof_fds(&self) -> Vec<i32> {
        std::iter::once(self.inner.pin)
            .chain(self.inner.ancestors.iter().map(|a| a.pin))
            .collect()
    }
    pub(crate) fn identity(&self) -> (crate::types::RawInode, u64) {
        (
            self.inner.before.raw_inode(),
            self.inner.mount_id.expect("private directory constructor"),
        )
    }
    pub(crate) fn check_result(&self, actual: DetStat) -> Result<(), Error> {
        if let Some(field) = permissions::changed_field(self.inner.before, actual) {
            return Err(error(format!(
                "directory-native-result-changed-field={field}"
            )));
        }
        Ok(())
    }
    pub(crate) async fn validate<G, T>(&self, tool: &Detcore<T>, guest: &mut G) -> Result<(), Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        self.inner.validate(tool, guest).await
    }
    pub(crate) async fn close<G, T>(self, guest: &mut G) -> Result<(), Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        close_ancestors(guest, &self.inner.ancestors).await
    }
}

impl Grant {
    fn consume(&mut self, call: Syscall) -> Result<(), Error> {
        shape(call)?;
        if self.attempted || parts(call) != (self.query.number, self.query.args) {
            return Err(error("grant-reused-or-wrong-call"));
        }
        self.attempted = true;
        Ok(())
    }

    async fn validate<G, T>(&self, tool: &Detcore<T>, guest: &mut G) -> Result<(), Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        current(guest, &self.query)?;
        let path = crate::parallel_access::read_path(
            guest,
            self.retained
                .shape
                .path_address
                .ok_or_else(|| error("grant-path-missing"))?,
        )?;
        if path != self.query.path {
            return Err(error("grant-path-changed"));
        }
        if self.query.base.is_some()
            && crate::parallel_access::lookup_base(
                guest.thread_state(),
                &path,
                self.retained.shape.dirfd,
            ) != self.query.base
        {
            return Err(error("grant-lookup-base-changed"));
        }
        self.retained.validate(tool, guest).await?;
        match &self.retained.kind {
            Kind::Object | Kind::Directory => {
                crate::tool_global::owned_file_permission(guest, self.query.clone()).await
            }
            Kind::Missing { expected, .. } => {
                match pin_attempt(guest, self.retained.shape, &self.query.path).await? {
                    Err(actual) if actual == *expected => {}
                    Ok(fd) => {
                        let _ = guest.inject(Close::new().with_fd(fd)).await;
                        return Err(error("failure-only-lookup-changed"));
                    }
                    Err(_) => return Err(error("failure-only-lookup-changed")),
                }
                crate::tool_global::owned_file_permission_failure(guest, self.query.clone()).await
            }
        }
    }

    /// No callback is supplied by the caller. This closed sequence preserves the
    /// original task/credential context and never synthesizes a permission errno.
    pub(crate) async fn run<G, T>(
        mut self,
        tool: &Detcore<T>,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        let result: Result<Result<i64, Error>, Error> = async {
            self.validate(tool, guest).await?;
            self.consume(call)?;
            let actual = tool.passthrough(guest, call).await;
            // A successful return and a Linux errno both require the same
            // retained lookup, owner and completed-native/Ready evidence.
            self.validate(tool, guest).await?;
            if let Kind::Missing { expected, .. } = &self.retained.kind {
                returned_failure(*expected, &actual)?;
            }
            Ok(actual)
        }
        .await;
        let ancestors_cleanup = close_ancestors(guest, &self.retained.ancestors).await;
        let cleanup = guest.inject(Close::new().with_fd(self.retained.pin)).await;
        if let Err(e) = cleanup {
            return Err(error(format!("pin-cleanup-{e}; original={result:?}")));
        }
        ancestors_cleanup?;
        // Only the original syscall's result is a guest answer. A failed probe,
        // including a probe errno, stays a named Tool refusal.
        result.map_err(|e| {
            use std::os::unix::ffi::OsStrExt;
            error(format!(
                "{e}: syscall={} path={:?} fd={:?}",
                call.number(),
                std::ffi::OsStr::from_bytes(&self.query.path),
                self.query.fd_slot
            ))
        })?
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(parallel-hermit): ordered access/faccessat/faccessat2 proof.
pub(crate) async fn prepare<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    call: Syscall,
) -> Result<Grant, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if !guest.config().parallel_owned_files() {
        return Err(error("feature-disabled"));
    }
    prepare_inner(tool, guest, call).await.map_err(|e| {
        use std::os::unix::ffi::OsStrExt;
        let parsed = shape(call).ok();
        let path = parsed
            .and_then(|s| s.path_address)
            .and_then(|address| crate::parallel_access::read_path(guest, address).ok());
        error(format!(
            "{e}: syscall={} path={} fd={:?}",
            call.number(),
            path.as_deref()
                .map(|p| format!("{:?}", std::ffi::OsStr::from_bytes(p)))
                .unwrap_or_else(|| "<unreadable-or-unsupported>".to_owned()),
            parsed.map(|s| s.dirfd),
        ))
    })
}

async fn prepare_inner<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    call: Syscall,
) -> Result<Grant, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    crate::record_or_replay::require_private_directory_query(guest.config(), T::stream_role())
        .map_err(|reason| error(reason))?;
    let (outstanding, _, _) = crate::tool_global::owned_file_status(guest, None).await?;
    if !outstanding {
        return Err(error("grant-without-retained-work"));
    }
    let shape = shape(call)?;
    let path = crate::parallel_access::read_path(
        guest,
        shape
            .path_address
            .ok_or_else(|| error("grant-path-missing"))?,
    )?;
    crate::parallel_directories::check_lookup_base(tool, guest, shape.dirfd, &path).await?;
    let state = guest.thread_state();
    let owner = LeaseOwner::from_thread_state(state)?;
    let fd_slot = if path.is_empty() {
        Some((
            shape.dirfd,
            state
                .tracked_open_file_id(shape.dirfd)
                .ok_or_else(|| error("fd-untracked"))?,
        ))
    } else {
        None
    };
    let base = if fd_slot.is_some() {
        None
    } else {
        Some(
            crate::parallel_access::lookup_base(state, &path, shape.dirfd)
                .ok_or_else(|| error("lookup-base-unproven"))?,
        )
    };
    let descriptor =
        fd_slot.and_then(|(fd, _)| DescriptorBinding::from_thread_state(state, fd).ok());
    let lookup = pin_attempt(guest, shape, &path).await.map_err(|e| {
        use std::os::unix::ffi::OsStrExt;
        error(format!(
            "{e}: syscall={} path={:?} fd={}",
            call.number(),
            std::ffi::OsStr::from_bytes(&path),
            shape.dirfd
        ))
    })?;
    let (fd, kind) = match lookup {
        Ok(fd) => (fd, Kind::Object),
        Err(expected) if absence(expected) && !path.is_empty() && base.is_some() => {
            let (fd, prefix) = pin_missing_prefix(guest, shape, &path).await?;
            (fd, Kind::Missing { prefix, expected })
        }
        Err(e) => return Err(error(format!("lookup-unproven-{e}"))),
    };
    let mut ancestors = Vec::new();
    let prepared = async {
        let before = DetStat::from(tool.inject_fstat(guest, fd).await?);
        // Only the pinned object's actual type selects directory authority.
        // Regular inputs and directory observations carry separate authority.
        let kind = match kind {
            Kind::Object if before.mode & libc::S_IFMT == libc::S_IFDIR => Kind::Directory,
            other => other,
        };
        if matches!(kind, Kind::Directory) && path.is_empty() {
            crate::parallel_directories::check(tool, guest, shape.dirfd).await?;
        }
        let inode = match &kind {
            Kind::Object => require_regular(before).map_err(error)?,
            Kind::Directory => before.raw_inode(),
            Kind::Missing { .. } => {
                if !matches!(before.mode & libc::S_IFMT, libc::S_IFDIR | libc::S_IFREG) {
                    return Err(error("missing-prefix-type-unproven"));
                }
                before.raw_inode()
            }
        };
        let filesystem = crate::parallel_inputs::filesystem(guest, fd).await?;
        if !crate::parallel_inputs::ordinary_filesystem(filesystem) {
            return Err(error(format!("backing-unproven-{filesystem:#x}")));
        }
        let (number, args) = parts(call);
        let query = Query {
            owner,
            number,
            args,
            path: path.clone(),
            base,
            descriptor,
            fd_slot,
            inode,
        };
        current(guest, &query)?;
        match &kind {
            Kind::Object | Kind::Directory => {
                crate::tool_global::owned_file_permission(guest, query.clone()).await?
            }
            Kind::Missing { .. } => {
                crate::tool_global::owned_file_permission_failure(guest, query.clone()).await?
            }
        }
        let ancestry_path = match &kind {
            Kind::Directory => None,
            Kind::Missing { prefix, .. } => Some(prefix.as_slice()),
            Kind::Object => None,
        };
        let selected_mount = if let Some(ancestry_path) = ancestry_path {
            let selected = mount_id(guest, fd).await?;
            pin_ancestors(
                tool,
                guest,
                shape,
                ancestry_path,
                (fd, before, selected),
                &mut ancestors,
                matches!(kind, Kind::Directory),
                PinPurpose::Permission,
            )
            .await?;
            Some(selected)
        } else {
            None
        };
        let retained = if matches!(kind, Kind::Directory) {
            RetainedDirectory::capture(tool, guest, shape, &path, fd, before)
                .await?
                .inner
        } else {
            RetainedLookup {
                shape,
                path: path.clone(),
                pin: fd,
                before,
                kind,
                attributes: None,
                ancestors: std::mem::take(&mut ancestors),
                mount_id: selected_mount,
            }
        };
        Ok(Grant {
            query,
            retained,
            attempted: false,
        })
    }
    .await;
    match prepared {
        Ok(grant) => Ok(grant),
        Err(e) => {
            let ancestors_cleanup = close_ancestors(guest, &ancestors).await;
            let cleanup = guest.inject(Close::new().with_fd(fd)).await;
            use std::os::unix::ffi::OsStrExt;
            Err(error(format!(
                "{e}: path={:?} fd={fd_slot:?}; pin-cleanup={cleanup:?}; ancestor-cleanup={ancestors_cleanup:?}",
                std::ffi::OsStr::from_bytes(&path)
            )))
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use std::os::fd::AsRawFd;

    use reverie::syscalls::SyscallArgs;
    use reverie::syscalls::Sysno;

    use super::*;
    use crate::parallel_files::OwnedFileRegistry;
    use crate::parallel_files::tests::metadata_proof;
    use crate::types::DetPid;

    #[test]
    fn mount_type_requires_kernel_identity_mask_and_bounded_string() {
        let mut bytes = vec![0_u8; 521];
        bytes[0..4].copy_from_slice(&521_u32.to_ne_bytes());
        bytes[8..16].copy_from_slice(&0x23_u64.to_ne_bytes());
        bytes[24..32].copy_from_slice(&0x0102_1994_u64.to_ne_bytes());
        bytes[40..48].copy_from_slice(&77_u64.to_ne_bytes());
        bytes[512..].copy_from_slice(b"devtmpfs\0");
        assert_eq!(
            parse_mount_type(&bytes, 77).unwrap(),
            (0x0102_1994, "devtmpfs".into())
        );
        assert!(
            parse_mount_type(&bytes, 78).is_err(),
            "wrong retained mount"
        );
        assert!(
            parse_mount_type(&bytes[..512], 77).is_err(),
            "truncated receipt"
        );
        bytes[8..16].copy_from_slice(&0x03_u64.to_ne_bytes());
        assert!(
            parse_mount_type(&bytes, 77).is_err(),
            "missing filesystem-type mask"
        );
        bytes[8..16].copy_from_slice(&0x23_u64.to_ne_bytes());
        bytes[36..40].copy_from_slice(&9_u32.to_ne_bytes());
        assert!(
            parse_mount_type(&bytes, 77).is_err(),
            "offset past returned buffer"
        );
        bytes[36..40].copy_from_slice(&0_u32.to_ne_bytes());
        bytes[520] = b'x';
        assert!(parse_mount_type(&bytes, 77).is_err(), "unterminated type");
    }

    #[test]
    fn mount_readonly_requires_both_masks_and_retained_identity() {
        let mut bytes = [0_u8; 512];
        bytes[0..4].copy_from_slice(&512_u32.to_ne_bytes());
        bytes[8..16].copy_from_slice(&3_u64.to_ne_bytes());
        bytes[40..48].copy_from_slice(&77_u64.to_ne_bytes());
        for sb in [false, true] {
            for mount in [false, true] {
                bytes[32..36].copy_from_slice(&u32::from(sb).to_ne_bytes());
                bytes[64..72].copy_from_slice(&u64::from(mount).to_ne_bytes());
                let state = parse_mount_readonly(&bytes, 77).unwrap();
                assert_eq!(state.superblock_readonly, sb);
                assert_eq!(state.mount_readonly, mount);
            }
        }
        assert!(parse_mount_readonly(&bytes[..511], 77).is_err());
        assert!(parse_mount_readonly(&bytes, 78).is_err());
        assert!(parse_mount_readonly(&bytes, 0).is_err());
        for mask in [0_u64, 1, 2] {
            bytes[8..16].copy_from_slice(&mask.to_ne_bytes());
            assert!(parse_mount_readonly(&bytes, 77).is_err(), "mask={mask}");
        }
        bytes[8..16].copy_from_slice(&3_u64.to_ne_bytes());
        bytes[0..4].copy_from_slice(&513_u32.to_ne_bytes());
        assert!(parse_mount_readonly(&bytes, 77).is_err());
    }

    #[test]
    fn directory_relocation_consults_dirfd_only_for_relative_or_empty_path() {
        let (_dir, _file, before) = directory_stat_fixture();
        for path in [b"/ordinary".as_slice(), b"ordinary", b""] {
            let mut directory = RetainedDirectory {
                inner: RetainedLookup {
                    shape: Shape {
                        dirfd: 6,
                        path_address: Some(1),
                        flags: if path.is_empty() {
                            libc::AT_EMPTY_PATH as u32
                        } else {
                            0
                        },
                    },
                    path: path.to_vec(),
                    pin: 6,
                    before,
                    kind: Kind::Directory,
                    attributes: Some(permissions::Attributes::default()),
                    ancestors: vec![],
                    mount_id: Some(77),
                },
            };
            let result = directory.relocate_selected(6, 7);
            if path.starts_with(b"/") {
                assert!(result.is_ok(), "ABSOLUTE-DIRFD-IGNORED");
                assert_eq!(directory.proof_fds(), vec![7]);
            } else {
                assert_eq!(
                    result.err().map(|e| e.to_string()).as_deref(),
                    Some("logical-owned-file-access-directory-pin-relocation-invalid")
                );
                assert_eq!(directory.proof_fds(), vec![6]);
            }
        }
    }

    #[test]
    fn procfs_root_receipt_authenticates_the_whole_tree() {
        let mut bytes = vec![0_u8; 519];
        bytes[0..4].copy_from_slice(&519_u32.to_ne_bytes());
        bytes[8..16].copy_from_slice(&0x2b_u64.to_ne_bytes());
        bytes[24..32].copy_from_slice(&0x9fa0_u64.to_ne_bytes());
        bytes[40..48].copy_from_slice(&77_u64.to_ne_bytes());
        bytes[104..108].copy_from_slice(&5_u32.to_ne_bytes());
        bytes[512..].copy_from_slice(b"proc\0/\0");
        assert!(parse_whole_procfs_mount(&bytes, 77).is_ok());
        assert!(parse_whole_procfs_mount(&bytes, 78).is_err());
        bytes[517] = b'x';
        assert!(
            parse_whole_procfs_mount(&bytes, 77).is_err(),
            "a procfs subtree is not the procfs root"
        );
        bytes[517] = b'/';
        bytes[8..16].copy_from_slice(&0x23_u64.to_ne_bytes());
        assert!(
            parse_whole_procfs_mount(&bytes, 77).is_err(),
            "the kernel must report the mount root"
        );
    }

    #[test]
    fn autofs_is_admitted_only_as_an_authenticated_ancestor() {
        assert!(ordinary_mount_type(0x0187, "autofs", true));
        assert!(
            !ordinary_mount_type(0x0187, "autofs", false),
            "autofs must not be selected-object authority"
        );
        assert!(!ordinary_mount_type(0x0187, "tmpfs", true));
        assert!(!ordinary_mount_type(0x0102_1994, "autofs", true));
    }

    #[test]
    fn ordinary_mount_types_are_a_total_allowlist() {
        for ancestor in [false, true] {
            for (magic, kind) in [
                (0xef53, "ext2"),
                (0xef53, "ext3"),
                (0xef53, "ext4"),
                (0x5846_5342, "xfs"),
                (0x9123_683e, "btrfs"),
                (0x0102_1994, "tmpfs"),
                (0x7371_7368, "squashfs"),
                (0xe0f5_e1e2, "erofs"),
            ] {
                assert!(ordinary_mount_type(magic, kind, ancestor));
                assert!(
                    !ordinary_mount_type(magic, "future-filesystem", ancestor),
                    "a known magic does not grant an unknown filesystem type"
                );
            }
            assert!(!ordinary_mount_type(0x0102_1994, "devtmpfs", ancestor));
            assert!(!ordinary_mount_type(0x794c_7630, "overlay", ancestor));
            assert!(!ordinary_mount_type(0x9fa0, "proc", ancestor));
        }
    }

    fn call(number: Sysno, a: [usize; 6]) -> Syscall {
        Syscall::from_raw(
            number,
            SyscallArgs {
                arg0: a[0],
                arg1: a[1],
                arg2: a[2],
                arg3: a[3],
                arg4: a[4],
                arg5: a[5],
            },
        )
    }

    fn stat(file: &std::fs::File) -> DetStat {
        let mut result = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: a live fd and space for the complete stat.
        assert_eq!(
            unsafe { libc::fstat(file.as_raw_fd(), result.as_mut_ptr()) },
            0
        );
        DetStat::from(unsafe { result.assume_init() })
    }

    fn query(file: &std::fs::File) -> Query {
        let inode = stat(file).raw_inode();
        let binding = metadata_proof(7, 2, inode).binding();
        Query {
            owner: binding.owner,
            number: Sysno::faccessat2 as u64,
            args: [
                binding.slot.fd as usize,
                0x9000,
                1,
                libc::AT_EMPTY_PATH as usize,
                0,
                0,
            ],
            path: Vec::new(),
            base: None,
            descriptor: Some(binding),
            fd_slot: Some((binding.slot.fd, binding.open_file)),
            inode,
        }
    }

    #[test]
    fn permission_missing_prefix_preserves_lookup_components() {
        for (input, expected) in [
            (b"/a/b".as_slice(), b"/a".as_slice()),
            (b"a/b", b"a"),
            (b"a", b"."),
            (b"/a/missing/../b", b"/a/missing/.."),
            (b"/a/b///", b"/a/b"),
            (b"/missing", b"/"),
        ] {
            assert_eq!(parent_prefix(input).as_deref(), Some(expected));
        }
        assert_eq!(parent_prefix(b"/"), None);
        assert_eq!(parent_prefix(b"."), None);
        assert_eq!(parent_prefix(b""), None);
    }

    #[test]
    fn permission_prefix_candidates_never_skip_separator_adjacent_objects() {
        for (input, expected) in [
            (
                b"/O/./created/".as_slice(),
                vec![b"/O/./created".as_slice(), b"/O/.", b"/O", b"/"],
            ),
            (
                b"/O/./created//child",
                vec![
                    b"/O/./created/".as_slice(),
                    b"/O/./created",
                    b"/O/.",
                    b"/O",
                    b"/",
                ],
            ),
            (
                b"/O/created/./child",
                vec![b"/O/created/.".as_slice(), b"/O/created", b"/O", b"/"],
            ),
            (
                b"/O/missing/../child",
                vec![b"/O/missing/..".as_slice(), b"/O/missing", b"/O", b"/"],
            ),
        ] {
            let mut cursor = input.to_vec();
            let mut actual = Vec::new();
            while let Some(next) = parent_prefix(&cursor) {
                assert!(
                    next.len() < cursor.len(),
                    "each absolute-path ascent makes progress"
                );
                actual.push(next.clone());
                cursor = next;
            }
            assert_eq!(
                actual, expected,
                "the lookup walk must visit the non-directory prefix before its parent"
            );
        }
        for root in [b"/".as_slice(), b"//", b"///"] {
            assert_eq!(parent_prefix(root), None);
        }
    }

    #[test]
    fn permission_failure_only_real_errno_and_appearance_race() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent");
        let path = CString::new(absent.as_os_str().as_bytes()).unwrap();
        let native = || {
            let value = unsafe { libc::access(path.as_ptr(), libc::F_OK) };
            if value == 0 {
                Ok(0)
            } else {
                Err(Error::Errno(Errno::new(
                    std::io::Error::last_os_error().raw_os_error().unwrap(),
                )))
            }
        };
        let first = native();
        assert!(matches!(first, Err(Error::Errno(Errno::ENOENT))));
        assert!(returned_failure(Errno::ENOENT, &first).is_ok());
        std::fs::write(&absent, b"appeared").unwrap();
        assert!(native().is_ok());
        assert_eq!(
            returned_failure(Errno::ENOENT, &native())
                .unwrap_err()
                .to_string(),
            "logical-owned-file-access-failure-only-outcome-mismatch",
            "a real newly appeared object never receives a successful permission grant"
        );
        let child = CString::new(absent.join("child").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::access(child.as_ptr(), libc::F_OK) }, -1);
        let native_errno = Errno::new(std::io::Error::last_os_error().raw_os_error().unwrap());
        assert_eq!(native_errno, Errno::ENOTDIR);
        assert!(returned_failure(Errno::ENOTDIR, &Err(native_errno.into())).is_ok());
        for (expected, actual) in [
            (Errno::ENOENT, Errno::ENOTDIR),
            (Errno::ENOTDIR, Errno::ENOENT),
            (Errno::EACCES, Errno::EACCES),
            (Errno::ELOOP, Errno::ELOOP),
        ] {
            assert_eq!(
                returned_failure(expected, &Err(actual.into()))
                    .unwrap_err()
                    .to_string(),
                "logical-owned-file-access-failure-only-outcome-mismatch"
            );
        }
        assert!(returned_failure(Errno::ENOENT, &Err(error("transport"))).is_err());
    }

    #[test]
    fn permission_all_modes_flags_and_raw_faccessat_shape() {
        for mode in 0..8 {
            assert!(shape(call(Sysno::access, [0x9000, mode, 0, 0, 0, 0])).is_ok());
            assert!(shape(call(Sysno::faccessat, [3, 0x9000, mode, usize::MAX, 0, 0])).is_ok());
            for bits in 0..8 {
                let flags = (if bits & 1 != 0 { libc::AT_EACCESS } else { 0 })
                    | (if bits & 2 != 0 {
                        libc::AT_SYMLINK_NOFOLLOW
                    } else {
                        0
                    })
                    | (if bits & 4 != 0 {
                        libc::AT_EMPTY_PATH
                    } else {
                        0
                    });
                assert!(
                    shape(call(
                        Sysno::faccessat2,
                        [3, 0x9000, mode, flags as usize, 0, 0]
                    ))
                    .is_ok()
                );
            }
        }
        for number in [Sysno::access, Sysno::faccessat, Sysno::faccessat2] {
            let a = if number == Sysno::access {
                [0x9000, 8, 0, 0, 0, 0]
            } else {
                [3, 0x9000, 8, 0, 0, 0]
            };
            assert_eq!(
                shape(call(number, a))
                    .err()
                    .map(|e| e.to_string())
                    .as_deref(),
                Some("logical-owned-file-access-grant-invalid-operands"),
                "bad mode never mints a grant"
            );
        }
        assert_eq!(
            shape(call(Sysno::faccessat2, [3, 0x9000, 0, 0x40000000, 0, 0]))
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("logical-owned-file-access-grant-invalid-operands")
        );
        assert_eq!(
            shape(call(Sysno::newfstatat, [3, 0x9000, 0, 0, 0, 0]))
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("logical-owned-file-access-grant-wrong-purpose")
        );
    }

    #[test]
    fn permission_real_hardlink_is_fenced_through_unjoined_exit() {
        let dir = tempfile::tempdir().unwrap();
        let original = std::fs::File::create_new(dir.path().join("original")).unwrap();
        std::fs::hard_link(dir.path().join("original"), dir.path().join("alias")).unwrap();
        let alias = std::fs::File::open(dir.path().join("alias")).unwrap();
        assert_eq!(stat(&original).raw_inode(), stat(&alias).raw_inode());
        let proof = metadata_proof(5, 1, stat(&original).raw_inode());
        let binding = proof.binding();
        let mut registry = OwnedFileRegistry::default();
        registry.mint(proof, DetPid::from_raw(3)).unwrap();
        for life in 0..3 {
            if life == 1 {
                registry.close(binding).unwrap();
            }
            if life == 2 {
                registry.exit(binding.owner).unwrap();
            }
            assert_eq!(
                registry.permission(&query(&alias)).err().as_deref(),
                Some("logical-owned-file-access-object-not-disjoint"),
                "a real alias cannot become disjoint when a lease closes or exits"
            );
        }
        let disjoint = std::fs::File::create_new(dir.path().join("disjoint")).unwrap();
        assert_eq!(
            registry.permission(&query(&disjoint)),
            Ok(()),
            "real disjoint regular object"
        );
        let mut wrong = query(&disjoint);
        wrong.number = Sysno::newfstatat as u64;
        assert_eq!(
            registry.permission(&wrong).err().as_deref(),
            Some("logical-owned-file-access-grant-wrong-purpose"),
            "a metadata request cannot borrow permission authority"
        );
    }

    #[test]
    fn permission_grant_binds_operands_and_is_consumed_once() {
        let file = tempfile::tempfile().unwrap();
        let q = query(&file);
        let original = call(Sysno::faccessat2, q.args);
        let mut grant = Grant {
            retained: RetainedLookup {
                shape: shape(original).unwrap(),
                path: q.path.clone(),
                pin: file.as_raw_fd(),
                before: stat(&file),
                kind: Kind::Object,
                attributes: None,
                ancestors: Vec::new(),
                mount_id: None,
            },
            query: q,
            attempted: false,
        };
        let mut changed = grant.query.args;
        changed[2] = 2;
        assert_eq!(
            grant
                .consume(call(Sysno::faccessat2, changed))
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("logical-owned-file-access-grant-reused-or-wrong-call")
        );
        assert!(!grant.attempted);
        grant.consume(original).unwrap();
        assert_eq!(
            grant
                .consume(original)
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("logical-owned-file-access-grant-reused-or-wrong-call"),
            "second native execution must refuse"
        );
    }

    #[test]
    fn permission_ancestor_binds_directory_identity_not_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("parent");
        std::fs::create_dir(&path).unwrap();
        let held = std::fs::File::open(&path).unwrap();
        let before = stat(&held);
        assert!(same_directory(before, before));
        let child = std::fs::File::create_new(path.join("child")).unwrap();
        assert!(
            same_directory(before, stat(&held)),
            "unrelated directory contents do not change its backing proof"
        );
        assert!(!same_directory(stat(&child), stat(&child)));
        std::fs::rename(&path, dir.path().join("held")).unwrap();
        std::fs::create_dir(&path).unwrap();
        let replacement = std::fs::File::open(&path).unwrap();
        assert!(
            !same_directory(before, stat(&replacement)),
            "a real replacement directory cannot reuse a retained ancestor proof"
        );
    }

    #[test]
    fn permission_real_mode_change_and_replacement_break_the_proof() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        let retained = std::fs::File::create_new(&path).unwrap();
        let before = stat(&retained);
        assert!(stable(before, stat(&retained)), "unchanged object positive");
        assert_eq!(unsafe { libc::fchmod(retained.as_raw_fd(), 0o700) }, 0);
        assert!(
            !stable(before, stat(&retained)),
            "a real mode mutation must refuse"
        );
        std::fs::rename(&path, dir.path().join("held")).unwrap();
        let replacement = std::fs::File::create_new(&path).unwrap();
        assert_ne!(stat(&retained).raw_inode(), stat(&replacement).raw_inode());
        assert!(
            !stable(stat(&retained), stat(&replacement)),
            "a real replacement must refuse"
        );
    }

    fn directory_stat_fixture() -> (tempfile::TempDir, std::fs::File, DetStat) {
        let dir = tempfile::tempdir().unwrap();
        let held = std::fs::File::open(dir.path()).unwrap();
        let before = stat(&held);
        (dir, held, before)
    }

    #[test]
    fn directory_permission_ancestor_mode_must_match() {
        let (_dir, _held, before) = directory_stat_fixture();
        let mut after = before;
        after.mode ^= 0o100;
        assert!(
            !directory_ancestor_stable(before, after),
            "directory ancestor mode changes must invalidate the permission proof"
        );
    }

    #[test]
    fn directory_permission_ancestor_uid_must_match() {
        let (_dir, _held, before) = directory_stat_fixture();
        let mut after = before;
        after.uid ^= 1;
        assert!(
            !directory_ancestor_stable(before, after),
            "directory ancestor uid changes must invalidate the permission proof"
        );
    }

    #[test]
    fn directory_permission_ancestor_gid_must_match() {
        let (_dir, _held, before) = directory_stat_fixture();
        let mut after = before;
        after.gid ^= 1;
        assert!(
            !directory_ancestor_stable(before, after),
            "directory ancestor gid changes must invalidate the permission proof"
        );
    }

    #[test]
    fn directory_permission_ancestor_ctime_alone_is_not_authority() {
        let (_dir, _held, before) = directory_stat_fixture();
        let mut after = before;
        after.ctime.tv_nsec ^= 1;
        assert!(
            directory_ancestor_stable(before, after),
            "ctime is not permission state; ACL and security xattrs are checked separately"
        );
    }

    #[test]
    fn directory_permission_real_ancestor_chmod_is_rejected() {
        let (dir, ancestor, _) = directory_stat_fixture();
        let selected = dir.path().join("selected");
        std::fs::create_dir(&selected).unwrap();
        let before = stat(&ancestor);
        let selected = std::fs::File::open(selected).unwrap();
        let selected_before = stat(&selected);
        assert!(directory_ancestor_stable(before, before));
        assert_eq!(unsafe { libc::fchmod(ancestor.as_raw_fd(), 0o500) }, 0);
        assert!(
            stable(selected_before, stat(&selected)),
            "selected object unchanged"
        );
        assert!(
            !directory_ancestor_stable(before, stat(&ancestor)),
            "real ancestor chmod must invalidate the directory permission proof"
        );
    }

    #[test]
    fn directory_permission_real_replacement_and_unchanged_control() {
        let (dir, _ancestor, _) = directory_stat_fixture();
        let path = dir.path().join("selected");
        std::fs::create_dir(&path).unwrap();
        let held = std::fs::File::open(&path).unwrap();
        let before = stat(&held);
        assert!(directory_ancestor_stable(before, stat(&held)));
        std::fs::rename(&path, dir.path().join("retained")).unwrap();
        std::fs::create_dir(&path).unwrap();
        let replacement = std::fs::File::open(&path).unwrap();
        assert!(
            !directory_ancestor_stable(before, stat(&replacement)),
            "real directory replacement cannot reuse the permission proof"
        );
    }

    #[test]
    fn directory_permission_keeps_missing_prefix_contract_separate() {
        let (_dir, _held, before) = directory_stat_fixture();
        let mut after = before;
        after.mode ^= 0o100;
        let missing = Kind::Missing {
            prefix: b"/prefix".to_vec(),
            expected: Errno::ENOENT,
        };
        assert!(
            missing.ancestor_matches(before, after),
            "old missing-path contract unchanged"
        );
        assert!(
            !Kind::Directory.ancestor_matches(before, after),
            "directory variant checks permission metadata"
        );
    }

    #[test]
    fn directory_permission_ancestor_entry_churn_is_not_a_permission_change() {
        let (dir, held, before) = directory_stat_fixture();
        let _entry = std::fs::File::create_new(dir.path().join("unrelated-entry")).unwrap();
        let after = stat(&held);
        assert_ne!(before.ctime, after.ctime, "churn fixture must change ctime");
        assert_eq!(
            (before.mode, before.uid, before.gid),
            (after.mode, after.uid, after.gid)
        );
        assert!(
            directory_ancestor_stable(before, after),
            "DIRMETA-ANCESTOR-CHURN must preserve unchanged permission fields"
        );
    }
    #[test]
    fn directory_ancestor_validator_rejects_identity_only_mutant() {
        let (_dir, _held, before) = directory_stat_fixture();
        let attributes = permissions::Attributes::default();
        let ancestor = PrefixAncestor {
            lookup: ancestor_shape(7),
            path: b"..".to_vec(),
            pin: 8,
            before,
            mount_id: 71,
            attributes: Some(attributes.clone()),
        };
        assert!(
            Kind::Directory
                .check_ancestor(&ancestor, before, 71, Some(&attributes))
                .is_ok()
        );
        for (field, after) in [
            (
                "mode",
                DetStat {
                    mode: before.mode ^ 1,
                    ..before
                },
            ),
            (
                "uid",
                DetStat {
                    uid: before.uid.wrapping_add(1),
                    ..before
                },
            ),
            (
                "gid",
                DetStat {
                    gid: before.gid.wrapping_add(1),
                    ..before
                },
            ),
        ] {
            assert!(
                same_directory(before, after),
                "mutation leaves object identity alone"
            );
            assert!(
                Kind::Directory
                    .check_ancestor(&ancestor, after, 71, Some(&attributes))
                    .err()
                    .is_some_and(|e| e.to_string().contains(&format!("changed-field={field}"))),
                "ANCESTOR-PRODUCTION-VALIDATOR must reject identity-only comparison: {field}"
            );
        }
        assert!(
            Kind::Directory
                .check_ancestor(&ancestor, before, 72, Some(&attributes))
                .is_err()
        );
        assert!(
            Kind::Directory
                .check_ancestor(&ancestor, before, 71, None)
                .is_err()
        );
    }

    #[test]
    fn directory_fd_ancestry_is_a_path_lookup_not_a_duplicate_fd() {
        let lookup = ancestor_shape(7);
        assert_eq!(lookup.dirfd, 7);
        assert!(
            lookup.path_address.is_some(),
            "DIRFD-ANCESTRY must traverse .."
        );
        assert_eq!(lookup.flags, 0);
    }
}

// Native observer seam: the production RetainedLookup::validate, its actual
// injection sites and actual relookups run here. Only a statx attribute receipt
// is varied, since setting IMMUTABLE needs CAP_LINUX_IMMUTABLE.
#[cfg(test)]
mod directory_attribute_callsite_tests {
    use std::os::fd::AsRawFd;

    use reverie::GlobalRPC;
    use reverie::GlobalTool;
    use reverie::Pid;
    use reverie::Stack;
    use reverie::Tool;
    use reverie::syscalls::LocalMemory;
    use reverie::syscalls::SyscallInfo;

    use super::*;
    use crate::GlobalState;
    use crate::record_or_replay::NoopTool;
    use crate::syscall_hot_path_tests::InjectGuest;

    struct LocalScratch(Box<[u128; 256]>);
    struct LocalGuard {
        _bytes: Box<[u128; 256]>,
    }
    impl Drop for LocalGuard {
        fn drop(&mut self) {}
    }
    impl Stack for LocalScratch {
        type StackGuard = LocalGuard;
        fn size(&self) -> usize {
            0
        }
        fn capacity(&self) -> usize {
            4096
        }
        fn push<'a, V>(&mut self, _: V) -> Addr<'a, V> {
            panic!("unused push")
        }
        fn reserve<'a, V>(&mut self) -> AddrMut<'a, V> {
            assert!(std::mem::size_of::<V>() <= 4096);
            assert!(std::mem::align_of::<V>() <= 16);
            AddrMut::from_raw(self.0.as_mut_ptr() as usize).unwrap()
        }
        fn commit(self) -> Result<LocalGuard, Errno> {
            Ok(LocalGuard { _bytes: self.0 })
        }
    }

    struct NativeObserver {
        inner: InjectGuest<NoopTool>,
        armed: bool,
        attribute_reads: usize,
        change_on: usize,
        mask_override: Option<u64>,
        retain_on_close: Option<i32>,
        lookup_override: Option<(Vec<u8>, Errno)>,
        lookup_override_reads: usize,
    }
    #[reverie::tool]
    impl GlobalRPC<GlobalState> for NativeObserver {
        async fn send_rpc(
            &self,
            _: <GlobalState as GlobalTool>::Request,
        ) -> <GlobalState as GlobalTool>::Response {
            panic!("retained lookup must not issue an RPC")
        }
        fn config(&self) -> &crate::Config {
            &self.inner.config
        }
    }
    #[reverie::tool]
    impl Guest<Detcore> for NativeObserver {
        type Memory = LocalMemory;
        type Stack = LocalScratch;
        fn pid(&self) -> Pid {
            self.inner.pid()
        }
        fn tid(&self) -> Pid {
            self.inner.tid()
        }
        fn ppid(&self) -> Option<Pid> {
            None
        }
        fn memory(&self) -> LocalMemory {
            LocalMemory::new()
        }
        fn thread_state(&self) -> &crate::ThreadState<()> {
            self.inner.thread_state()
        }
        fn thread_state_mut(&mut self) -> &mut crate::ThreadState<()> {
            self.inner.thread_state_mut()
        }
        async fn regs(&mut self) -> libc::user_regs_struct {
            panic!("no registers")
        }
        async fn stack(&mut self) -> LocalScratch {
            LocalScratch(Box::new([0; 256]))
        }
        async fn daemonize(&mut self) {
            panic!("no daemon")
        }
        async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
            let (nr, a) = call.into_parts();
            assert!(
                matches!(
                    nr,
                    Sysno::mmap
                        | Sysno::munmap
                        | Sysno::openat2
                        | Sysno::close
                        | Sysno::fstat
                        | Sysno::statx
                        | Sysno::fstatfs
                        | Sysno::listxattrat
                        | Sysno::getxattrat
                        | Sysno::fcntl
                ),
                "unexpected injection {nr}"
            );
            if nr == Sysno::close && self.retain_on_close == Some(a.arg0 as i32) {
                return Ok(0); // test-only observer fault; the test closes it itself
            }
            if nr == Sysno::openat2 {
                if let Some((path, errno)) = &self.lookup_override {
                    // pin_attempt owns this live NUL-terminated scratch path.
                    let queried =
                        unsafe { std::ffi::CStr::from_ptr(a.arg1 as *const libc::c_char) };
                    if queried.to_bytes() == path.as_slice() {
                        self.lookup_override_reads += 1;
                        return Err(*errno);
                    }
                }
            }
            // All pointers belong to LocalMemory, and the allowlist excludes
            // namespace, credential, file-content and inode-attribute mutation.
            let result = unsafe {
                libc::syscall(
                    nr as libc::c_long,
                    a.arg0,
                    a.arg1,
                    a.arg2,
                    a.arg3,
                    a.arg4,
                    a.arg5,
                )
            };
            if result == -1 {
                return Err(Errno::new(unsafe { *libc::__errno_location() }));
            }
            if nr == Sysno::statx && a.arg3 & 0x7ff != 0 {
                if let Some(mask) = self.mask_override {
                    let stat = unsafe { &mut *(a.arg4 as *mut libc::statx) };
                    stat.stx_attributes_mask = mask;
                }
            }
            if self.armed && nr == Sysno::statx && a.arg3 & 0x7ff != 0 {
                self.attribute_reads += 1;
                if self.attribute_reads == self.change_on {
                    let stat = unsafe { &mut *(a.arg4 as *mut libc::statx) };
                    assert_eq!(
                        stat.stx_attributes_mask & 0x30,
                        0x30,
                        "fixture filesystem must report immutable and append"
                    );
                    stat.stx_attributes ^= 0x10;
                }
            }
            Ok(result as i64)
        }
        async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
            panic!("no tail injection")
        }
        fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("no timer")
        }
        fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("no timer")
        }
        fn read_clock(&mut self) -> Result<u64, Error> {
            panic!("no clock")
        }
    }

    fn missing_observer() -> NativeObserver {
        NativeObserver {
            inner: InjectGuest::new(Ok(0)),
            armed: false,
            attribute_reads: 0,
            change_on: 0,
            mask_override: None,
            retain_on_close: None,
            lookup_override: None,
            lookup_override_reads: 0,
        }
    }

    /// These observers inject real close/fcntl calls. Other libtest workers
    /// share the host fd table and can reuse a pin between close and the final
    /// EBADF assertion. Keep that production assertion in a private process.
    fn in_private_fd_process(name: &str) -> bool {
        const CHILD: &str = "HERMIT_MISSING_METADATA_PRIVATE_FD_TEST";
        if std::env::var(CHILD).ok().as_deref() == Some(name) {
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(CHILD, name)
            .output()
            .unwrap();
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        assert!(
            output.status.success(),
            "private-fd test child failed: {name}"
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;"),
            "private-fd child must execute exactly its named test: {name}"
        );
        false
    }

    #[test]
    fn missing_metadata_final_errno_recheck_callsite() {
        if !in_private_fd_process(concat!(
            "parallel_permission::directory_attribute_callsite_tests::",
            "missing_metadata_final_errno_recheck_callsite"
        )) {
            return;
        }
        use std::os::unix::ffi::OsStrExt;
        futures::executor::block_on(async {
            for expected in [Errno::ENOENT, Errno::ENOTDIR] {
                let dir = tempfile::tempdir().unwrap();
                let path = if expected == Errno::ENOENT {
                    dir.path().join("missing")
                } else {
                    let prefix = dir.path().join("regular");
                    std::fs::write(&prefix, b"regular prefix").unwrap();
                    prefix.join("child")
                };
                let path = path.as_os_str().as_bytes();
                let shape = Shape {
                    dirfd: libc::AT_FDCWD,
                    path_address: Some(1),
                    flags: 0,
                };
                let mut guest = missing_observer();
                let tool = Detcore::new(Pid::from_raw(1), &guest.inner.config);
                let mut retained =
                    RetainedMissingLookup::select(&tool, &mut guest, shape, path, expected)
                        .await
                        .unwrap();
                retained.capture_ancestry(&tool, &mut guest).await.unwrap();
                assert!(
                    retained.validate(&tool, &mut guest).await.is_ok(),
                    "MISSING-META-FINAL-ERRNO-POSITIVE-{expected}"
                );
                // An observer seam changes only the final full-path errno.
                // All retained kernel objects and their attributes stay real
                // and unchanged. This is not the runtime appearance control.
                let changed = if expected == Errno::ENOENT {
                    Errno::ENOTDIR
                } else {
                    Errno::ENOENT
                };
                guest.lookup_override = Some((path.to_vec(), changed));
                let reason = retained
                    .validate(&tool, &mut guest)
                    .await
                    .err()
                    .map(|error| error.to_string());
                let cleanup = retained.close(&mut guest).await;
                let wanted =
                    format!("logical-owned-file-access-failure-only-lookup-changed-{changed}");
                assert_eq!(
                    (reason.as_deref(), guest.lookup_override_reads),
                    (Some(wanted.as_str()), 1),
                    "MISSING-META-FINAL-ERRNO-RECHECK-{expected}"
                );
                assert!(
                    cleanup.is_ok(),
                    "MISSING-META-FINAL-ERRNO-CLEANUP-{cleanup:?}"
                );
            }
        });
    }

    #[test]
    fn missing_metadata_real_prefix_replacement_and_appearance_callsite() {
        if !in_private_fd_process(concat!(
            "parallel_permission::directory_attribute_callsite_tests::",
            "missing_metadata_real_prefix_replacement_and_appearance_callsite"
        )) {
            return;
        }
        use std::os::unix::ffi::OsStrExt;
        futures::executor::block_on(async {
            for replace in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let prefix = dir.path().join("selected");
                std::fs::create_dir(&prefix).unwrap();
                let absent = prefix.join("missing");
                let path = absent.as_os_str().as_bytes();
                let shape = Shape {
                    dirfd: libc::AT_FDCWD,
                    path_address: Some(1),
                    flags: 0,
                };
                let mut guest = missing_observer();
                let tool = Detcore::new(Pid::from_raw(1), &guest.inner.config);
                let mut retained =
                    RetainedMissingLookup::select(&tool, &mut guest, shape, path, Errno::ENOENT)
                        .await
                        .unwrap();
                retained.capture_ancestry(&tool, &mut guest).await.unwrap();
                assert!(
                    retained.validate(&tool, &mut guest).await.is_ok(),
                    "MISSING-META-NATIVE-PROOF-POSITIVE"
                );
                if replace {
                    std::fs::rename(&prefix, dir.path().join("old")).unwrap();
                    std::fs::create_dir(&prefix).unwrap();
                } else {
                    std::fs::write(&absent, b"appeared").unwrap();
                }
                let result = retained.validate(&tool, &mut guest).await;
                let cleanup = retained.close(&mut guest).await;
                assert!(
                    matches!(result, Err(Error::Tool(_))),
                    "MISSING-META-REAL-REPLACEMENT-{replace}"
                );
                assert!(cleanup.is_ok(), "MISSING-META-REAL-CLEANUP-{cleanup:?}");
            }
        });
    }

    #[test]
    fn missing_metadata_return_guard_checks_real_occupied_pin() {
        if !in_private_fd_process(concat!(
            "parallel_permission::directory_attribute_callsite_tests::",
            "missing_metadata_return_guard_checks_real_occupied_pin"
        )) {
            return;
        }
        use std::os::unix::ffi::OsStrExt;
        futures::executor::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let absent = dir.path().join("missing");
            let shape = Shape {
                dirfd: libc::AT_FDCWD,
                path_address: Some(1),
                flags: 0,
            };
            let mut guest = missing_observer();
            let tool = Detcore::new(Pid::from_raw(1), &guest.inner.config);
            let retained = RetainedMissingLookup::select(
                &tool,
                &mut guest,
                shape,
                absent.as_os_str().as_bytes(),
                Errno::ENOENT,
            )
            .await
            .unwrap();
            let pin = retained.inner.pin;
            guest.retain_on_close = Some(pin);
            let result = retained.close(&mut guest).await;
            assert_eq!(unsafe { libc::close(pin) }, 0);
            assert!(
                matches!(&result, Err(Error::Tool(_)))
                    && result
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("proof-fd-still-open"),
                "MISSING-META-RETURN-GUARD"
            );
        });
    }

    fn missing_capacity(free: i32, test: &str) {
        const FLAG: &str = "HERMIT_MISSING_METADATA_CAPACITY_CHILD";
        if std::env::var_os(FLAG).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture", "--test-threads=1"])
                .env(FLAG, "1")
                .status()
                .unwrap();
            assert!(status.success(), "MISSING-META-CAPACITY-CHILD-{free}");
            return;
        }
        futures::executor::block_on(async {
            use std::os::unix::ffi::OsStrExt;
            let dir = tempfile::tempdir().unwrap();
            let prefix = dir.path().join("selected");
            std::fs::create_dir(&prefix).unwrap();
            let name =
                std::ffi::CString::new(prefix.join("missing").as_os_str().as_bytes()).unwrap();
            let probe = std::ffi::CString::new(prefix.as_os_str().as_bytes()).unwrap();
            let first = unsafe { libc::open(probe.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            assert!(first >= 0);
            assert_eq!(unsafe { libc::close(first) }, 0);
            let mut guest = missing_observer();
            let tool = Detcore::new(Pid::from_raw(1), &guest.inner.config);
            let mut old: libc::rlimit = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut old) }, 0);
            let limit = libc::rlimit {
                rlim_cur: (first + free) as libc::rlim_t,
                rlim_max: old.rlim_max,
            };
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            let native = unsafe { libc::fstatat(libc::AT_FDCWD, name.as_ptr(), &mut stat, 0) };
            let native_errno = unsafe { *libc::__errno_location() };
            let shape = Shape {
                dirfd: libc::AT_FDCWD,
                path_address: Some(1),
                flags: 0,
            };
            let selected = RetainedMissingLookup::select(
                &tool,
                &mut guest,
                shape,
                name.as_bytes(),
                Errno::ENOENT,
            )
            .await;
            let (result, cleanup) = match selected {
                Ok(mut retained) => {
                    let result = retained.capture_ancestry(&tool, &mut guest).await;
                    (result, retained.close(&mut guest).await)
                }
                Err(e) => (Err(e), Ok(())),
            };
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &old) }, 0);
            let next = unsafe { libc::open(probe.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            if next >= 0 {
                assert_eq!(unsafe { libc::close(next) }, 0);
            }
            assert_eq!(
                (native, native_errno),
                (-1, libc::ENOENT),
                "MISSING-META-CAPACITY-NATIVE-ORACLE"
            );
            let stage = if free == 0 {
                "selected-prefix"
            } else {
                "ancestor"
            };
            assert!(
                matches!(&result, Err(Error::Tool(_)))
                    && result.err().unwrap().to_string().contains(&format!(
                        "logical-metadata-failure-pin-capacity: stage={stage}"
                    )),
                "MISSING-META-CAPACITY-NOT-EMFILE-{free}"
            );
            assert!(cleanup.is_ok(), "MISSING-META-CAPACITY-CLEANUP-{cleanup:?}");
            assert_eq!(next, first, "MISSING-META-CAPACITY-FD-TUPLE");
        });
    }

    #[test]
    fn missing_metadata_capacity_zero_free_slots_callsite() {
        missing_capacity(
            0,
            "parallel_permission::directory_attribute_callsite_tests::missing_metadata_capacity_zero_free_slots_callsite",
        );
    }

    #[test]
    fn missing_metadata_capacity_one_free_slot_callsite() {
        missing_capacity(
            1,
            "parallel_permission::directory_attribute_callsite_tests::missing_metadata_capacity_one_free_slot_callsite",
        );
    }

    fn immutable_at_observer_site(site: usize) {
        futures::executor::block_on(async {
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::OpenOptionsExt;
            let dir = tempfile::tempdir().unwrap();
            let selected = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open(dir.path())
                .unwrap();
            let parent = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open(dir.path())
                .unwrap();
            let mut guest = NativeObserver {
                inner: InjectGuest::new(Ok(0)),
                armed: false,
                attribute_reads: 0,
                change_on: site,
                mask_override: None,
                retain_on_close: None,
                lookup_override: None,
                lookup_override_reads: 0,
            };
            let tool = <Detcore as Tool>::new(guest.pid(), guest.config());
            let before = DetStat::from(
                tool.inject_fstat(&mut guest, selected.as_raw_fd())
                    .await
                    .unwrap(),
            );
            let attrs = permissions::read(&mut guest, selected.as_raw_fd())
                .await
                .unwrap();
            let mount = mount_id(&mut guest, selected.as_raw_fd()).await.unwrap();
            let shape = Shape {
                dirfd: libc::AT_FDCWD,
                path_address: Some(1),
                flags: 0,
            };
            let path = dir.path().as_os_str().as_bytes().to_vec();
            let proof = RetainedLookup {
                shape,
                path: path.clone(),
                pin: selected.as_raw_fd(),
                before,
                kind: Kind::Directory,
                attributes: Some(attrs.clone()),
                mount_id: Some(mount),
                ancestors: vec![PrefixAncestor {
                    lookup: shape,
                    path,
                    pin: parent.as_raw_fd(),
                    before,
                    mount_id: mount,
                    attributes: Some(attrs),
                }],
            };
            assert!(
                proof.validate(&tool, &mut guest).await.is_ok(),
                "unchanged production proof must validate before mutation"
            );
            guest.armed = true;
            guest.attribute_reads = 0;
            let failure = proof
                .validate(&tool, &mut guest)
                .await
                .err()
                .map(|e| e.to_string());
            assert!(
                failure
                    .as_deref()
                    .is_some_and(|s| s.contains("changed-field=immutable")),
                "DIRECTORY-IMMUTABLE-PRODUCTION-CALLSITE-{site}: {failure:?}"
            );
        });
    }

    #[test]
    fn directory_immutable_retained_selected_callsite() {
        immutable_at_observer_site(1);
    }
    #[test]
    fn directory_immutable_relookup_selected_callsite() {
        immutable_at_observer_site(2);
    }
    #[test]
    fn directory_immutable_retained_ancestor_callsite() {
        immutable_at_observer_site(3);
    }
    #[test]
    fn directory_immutable_relookup_ancestor_callsite() {
        immutable_at_observer_site(4);
    }
    #[test]
    fn directory_pin_capacity_real_one_free_slot() {
        const FLAG: &str = "HERMIT_DIRECTORY_PIN_CAPACITY_CHILD";
        const TEST: &str = "parallel_permission::directory_attribute_callsite_tests::directory_pin_capacity_real_one_free_slot";
        if std::env::var_os(FLAG).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                .env(FLAG, "1")
                .status()
                .unwrap();
            assert!(status.success(), "REAL-PROOF-CAPACITY child");
            return;
        }
        futures::executor::block_on(async {
            use std::os::unix::ffi::OsStrExt;
            let dir = tempfile::tempdir().unwrap();
            let path = std::ffi::CString::new(dir.path().as_os_str().as_bytes()).unwrap();
            let fd = unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            assert!(fd >= 0);
            assert_eq!(unsafe { libc::close(fd) }, 0);
            let mut old: libc::rlimit = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut old) }, 0);
            let limit = libc::rlimit {
                rlim_cur: (fd + 1) as libc::rlim_t,
                rlim_max: old.rlim_max,
            };
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
            // With exactly one slot free, the original Linux directory open
            // succeeds. A retained O_PATH proof occupies that same last slot.
            let native = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
            assert_eq!(native, fd);
            assert_eq!(unsafe { libc::close(native) }, 0);
            let pin = unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            assert_eq!(pin, fd);
            let mut guest = NativeObserver {
                inner: InjectGuest::new(Ok(0)),
                armed: false,
                attribute_reads: 0,
                change_on: 0,
                mask_override: None,
                retain_on_close: None,
                lookup_override: None,
                lookup_override_reads: 0,
            };
            let result = crate::parallel_directories::duplicate_proof_pin(&mut guest, pin).await;
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &old) }, 0);
            assert_eq!(unsafe { libc::close(pin) }, 0);
            let failure = result.err();
            assert!(
                matches!(failure, Some(Error::Tool(_))),
                "REAL-PROOF-CAPACITY must refuse by name, never leak EMFILE: {failure:?}"
            );
            assert!(
                failure
                    .unwrap()
                    .to_string()
                    .contains("proof-slot-duplicate")
            );
        });
    }
    fn readonly_mount_reader_case(mode: u8, test: &str) {
        const CHILD: &str = "HERMIT_DIRECTORY_READONLY_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new("/usr/bin/unshare")
                .args(["--user", "--map-root-user", "--mount"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", test, "--test-threads=1", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            print!("{}", String::from_utf8_lossy(&output.stdout));
            eprint!("{}", String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success(), "READONLY-NAMESPACE-CHILD-{mode}");
            return;
        }
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = std::ffi::CString::new(dir.path().as_os_str().as_bytes()).unwrap();
        // This process was created in fresh user and mount namespaces above.
        // Private propagation prevents changes from escaping that namespace.
        assert_eq!(
            unsafe {
                libc::mount(
                    std::ptr::null(),
                    c"/".as_ptr(),
                    std::ptr::null(),
                    libc::MS_PRIVATE | libc::MS_REC,
                    std::ptr::null(),
                )
            },
            0,
            "private mount propagation setup"
        );
        assert_eq!(
            unsafe {
                libc::mount(
                    c"tmpfs".as_ptr(),
                    target.as_ptr(),
                    c"tmpfs".as_ptr(),
                    libc::MS_NODEV | libc::MS_NOSUID,
                    std::ptr::null(),
                )
            },
            0,
            "fresh private tmpfs setup"
        );
        struct MountCleanup(std::ffi::CString);
        impl Drop for MountCleanup {
            fn drop(&mut self) {
                // The target is the fresh private tmpfs, never a host mount.
                let _ = unsafe { libc::umount2(self.0.as_ptr(), libc::MNT_DETACH) };
            }
        }
        let _mount = MountCleanup(target.clone());
        if mode == 3 {
            assert_eq!(
                unsafe {
                    libc::mount(
                        target.as_ptr(),
                        target.as_ptr(),
                        std::ptr::null(),
                        libc::MS_BIND,
                        std::ptr::null(),
                    )
                },
                0,
                "private bind setup"
            );
        }
        let pin = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(dir.path())
            .unwrap();
        let remount = || {
            let flags =
                libc::MS_REMOUNT | libc::MS_RDONLY | if mode == 3 { libc::MS_BIND } else { 0 };
            assert_eq!(
                unsafe {
                    libc::mount(
                        std::ptr::null(),
                        target.as_ptr(),
                        std::ptr::null(),
                        flags,
                        std::ptr::null(),
                    )
                },
                0,
                "private readonly remount setup"
            );
            assert_eq!(unsafe { libc::access(target.as_ptr(), libc::W_OK) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EROFS)
            );
        };
        futures::executor::block_on(async {
            let mut guest = NativeObserver {
                inner: InjectGuest::new(Ok(0)),
                armed: false,
                attribute_reads: 0,
                change_on: 0,
                mask_override: None,
                retain_on_close: None,
                lookup_override: None,
                lookup_override_reads: 0,
            };
            let tool = <Detcore as Tool>::new(guest.pid(), guest.config());
            let mount = mount_id(&mut guest, pin.as_raw_fd()).await.unwrap();
            if mode == 4 {
                remount();
                let before_stat = DetStat::from(
                    tool.inject_fstat(&mut guest, pin.as_raw_fd())
                        .await
                        .unwrap(),
                );
                guest.armed = true;
                guest.attribute_reads = 0;
                guest.change_on = 2;
                let before = permissions::read(&mut guest, pin.as_raw_fd())
                    .await
                    .unwrap();
                // Exercise a real RO -> RW -> RO cycle. Changing IMMUTABLE
                // needs CAP_LINUX_IMMUTABLE, unavailable in this namespace:
                // NativeObserver changes that reported bit at the second read.
                assert_eq!(
                    unsafe {
                        libc::mount(
                            std::ptr::null(),
                            target.as_ptr(),
                            std::ptr::null(),
                            libc::MS_REMOUNT,
                            std::ptr::null(),
                        )
                    },
                    0,
                    "private writable remount setup"
                );
                remount();
                let after_stat = DetStat::from(
                    tool.inject_fstat(&mut guest, pin.as_raw_fd())
                        .await
                        .unwrap(),
                );
                let after = permissions::read(&mut guest, pin.as_raw_fd())
                    .await
                    .unwrap();
                let failure = permissions::check(before_stat, after_stat, &before, &after)
                    .err()
                    .map(|e| e.to_string());
                assert_eq!(
                    failure.as_deref(),
                    Some("logical-directory-permission-changed-field=immutable"),
                    "DIRECTORY-READONLY-FULL-MASK-CHANGE"
                );
                return;
            }
            if mode < 2 {
                remount();
                let receipt = mount_receipt(mount, 0x03).unwrap();
                assert_eq!(
                    u64::from_ne_bytes(receipt[8..16].try_into().unwrap()) & 3,
                    3
                );
                assert_ne!(
                    u32::from_ne_bytes(receipt[32..36].try_into().unwrap()) & 1,
                    0,
                    "fixture must have a readonly SUPERBLOCK"
                );
                guest.mask_override = Some(if mode == 0 { 0 } else { 0x10 });
                let error = permissions::read(&mut guest, pin.as_raw_fd())
                    .await
                    .err()
                    .map(|e| e.to_string());
                assert!(
                    error.is_none(),
                    "READONLY-SUPERBLOCK-MISSING-MASK-{mode}: {error:?}"
                );
            } else {
                let before_stat = DetStat::from(
                    tool.inject_fstat(&mut guest, pin.as_raw_fd())
                        .await
                        .unwrap(),
                );
                let before = permissions::read(&mut guest, pin.as_raw_fd())
                    .await
                    .unwrap();
                remount();
                let receipt = mount_receipt(mount, 0x03).unwrap();
                let sb_ro = u32::from_ne_bytes(receipt[32..36].try_into().unwrap()) & 1 != 0;
                let mount_ro = u64::from_ne_bytes(receipt[64..72].try_into().unwrap()) & 1 != 0;
                assert_eq!(
                    sb_ro,
                    mode == 2,
                    "distinguish superblock from bind readonly"
                );
                assert!(mount_ro);
                let after_stat = DetStat::from(
                    tool.inject_fstat(&mut guest, pin.as_raw_fd())
                        .await
                        .unwrap(),
                );
                let after = permissions::read(&mut guest, pin.as_raw_fd())
                    .await
                    .unwrap();
                let error = permissions::check(before_stat, after_stat, &before, &after)
                    .err()
                    .map(|e| e.to_string());
                let expected = if mode == 2 {
                    "changed-field=superblock-readonly"
                } else {
                    "changed-field=mount-readonly"
                };
                assert!(
                    error.as_deref().is_some_and(|s| s.contains(expected)),
                    "DIRECTORY-READONLY-REMOUNT-{mode}: {error:?}"
                );
            }
        });
    }
    #[test]
    fn directory_readonly_superblock_squashfs_mask() {
        readonly_mount_reader_case(
            0,
            "parallel_permission::directory_attribute_callsite_tests::directory_readonly_superblock_squashfs_mask",
        );
    }
    #[test]
    fn directory_readonly_superblock_erofs_mask() {
        readonly_mount_reader_case(
            1,
            "parallel_permission::directory_attribute_callsite_tests::directory_readonly_superblock_erofs_mask",
        );
    }
    #[test]
    fn directory_readonly_superblock_remount() {
        readonly_mount_reader_case(
            2,
            "parallel_permission::directory_attribute_callsite_tests::directory_readonly_superblock_remount",
        );
    }
    #[test]
    fn directory_readonly_bind_remount() {
        readonly_mount_reader_case(
            3,
            "parallel_permission::directory_attribute_callsite_tests::directory_readonly_bind_remount",
        );
    }
    #[test]
    fn directory_readonly_full_mask_preserves_attribute_change() {
        readonly_mount_reader_case(
            4,
            "parallel_permission::directory_attribute_callsite_tests::directory_readonly_full_mask_preserves_attribute_change",
        );
    }
}
