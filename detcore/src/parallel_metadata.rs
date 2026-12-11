/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Ordered metadata observations, not content or alias authority. All probes,
//! the original syscall and its raw-result check remain in exclusive effect
//! custody. A pinned kernel object prevents inode reuse through that interval.
//! External namespace/content stability is still Hermit's filesystem premise.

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
use reverie::syscalls::SyscallArgs;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::parallel_files::DescriptorBinding;
use crate::parallel_files::LeaseOwner;
pub(crate) use crate::parallel_owned::MetadataQuery as Query;
use crate::record_or_replay::RecordOrReplay;
use crate::stat::DetStat;
use crate::types::OpenFileId;
use crate::types::RawInode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shape {
    pub(crate) dirfd: i32,
    pub(crate) path_address: Option<usize>,
    pub(crate) flags: u32,
}

pub(crate) fn is_query(number: Sysno) -> bool {
    #[cfg(target_arch = "x86_64")]
    if matches!(number, Sysno::stat | Sysno::lstat) {
        return true;
    }
    matches!(number, Sysno::fstat | Sysno::newfstatat | Sysno::statx)
}

pub(crate) fn raw_args(a: [usize; 6]) -> SyscallArgs {
    SyscallArgs {
        arg0: a[0],
        arg1: a[1],
        arg2: a[2],
        arg3: a[3],
        arg4: a[4],
        arg5: a[5],
    }
}

pub(crate) fn parts(call: Syscall) -> (u64, [usize; 6]) {
    let (number, a) = call.into_parts();
    (
        number as u64,
        [a.arg0, a.arg1, a.arg2, a.arg3, a.arg4, a.arg5],
    )
}

fn shape(call: Syscall) -> Result<Shape, &'static str> {
    let (number, a) = call.into_parts();
    let shape = match number {
        #[cfg(target_arch = "x86_64")]
        Sysno::stat | Sysno::lstat => Shape {
            dirfd: libc::AT_FDCWD,
            path_address: Some(a.arg0),
            flags: if number == Sysno::lstat {
                libc::AT_SYMLINK_NOFOLLOW as u32
            } else {
                0
            },
        },
        Sysno::fstat => Shape {
            dirfd: a.arg0 as i32,
            path_address: None,
            flags: libc::AT_EMPTY_PATH as u32,
        },
        Sysno::newfstatat => Shape {
            dirfd: a.arg0 as i32,
            path_address: Some(a.arg1),
            flags: a.arg3 as u32,
        },
        Sysno::statx => {
            // Known mask fields handled by the existing statx canonicalizer.
            // Other masks, including future ABI extensions, refuse by name.
            if a.arg3 as u32 & !0x5fff != 0 {
                return Err("statx-mask-unsupported");
            }
            Shape {
                dirfd: a.arg0 as i32,
                path_address: Some(a.arg1),
                flags: a.arg2 as u32,
            }
        }
        _ => return Err("syscall-shape-unsupported"),
    };
    let allowed = (libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT | libc::AT_EMPTY_PATH) as u32
        | if number == Sysno::statx { 0x6000 } else { 0 };
    if shape.flags & !allowed != 0 || shape.flags & 0x6000 == 0x6000 {
        return Err("flags-unsupported");
    }
    Ok(shape)
}

fn error(reason: &str) -> Error {
    anyhow::anyhow!("logical-owned-file-metadata-{reason}").into()
}

fn contextual(
    call: Syscall,
    path: Option<&[u8]>,
    fd: Option<(i32, OpenFileId)>,
    reason: impl std::fmt::Display,
) -> Error {
    let (number, a) = call.into_parts();
    error(&format!(
        "{reason}: syscall={number} args={a:?} path={} fd={fd:?}",
        path.map(|p| format!("{:?}", std::ffi::OsStr::from_bytes(p)))
            .unwrap_or_else(|| "<unreadable-or-unsupported>".to_owned())
    ))
}

use std::os::unix::ffi::OsStrExt;

/// A private, non-Clone one-use capability. No dispatch boolean or public
/// constructor can replace the kernel pin and the scheduler's acknowledgement.
pub(crate) enum Prepared {
    Object(Grant),
    Failure(crate::parallel_missing_metadata::Grant),
}

pub(crate) struct Grant {
    query: Query,
    pin: i32,
    observed: bool,
    directory: Option<Box<crate::parallel_permission::RetainedDirectory>>,
}

pub(crate) fn require_regular(stat: DetStat) -> Result<RawInode, &'static str> {
    if stat.mode & libc::S_IFMT != libc::S_IFREG {
        Err("object-not-regular")
    } else {
        Ok(stat.raw_inode())
    }
}

/// These are shape checks only. The stat handlers must mint and consume the
/// object grant before calling their original native/canonicalization path.
pub(crate) fn check_shape(call: Syscall) -> Result<(), Error> {
    shape(call)
        .map(|_| ())
        .map_err(|reason| contextual(call, None, None, reason))
}

/// Retain a real kernel description. Path probes use a copied pathname and
/// reject symlinks, magic links and unknown lookups. Scratch is unmapped BEFORE
/// the original syscall, so an invalid guest output pointer cannot become valid.
pub(crate) async fn pin<G, T>(guest: &mut G, shape: Shape, path: &[u8]) -> Result<i32, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    pin_attempt(guest, shape, path)
        .await?
        .map_err(|e| error(&format!("lookup-unproven-{e}")))
}

/// Keep only the kernel lookup errno typed; transport and scratch errors cannot
/// be mistaken for absence. Metadata callers still use the strict pin wrapper.
pub(crate) async fn pin_attempt<G, T>(
    guest: &mut G,
    shape: Shape,
    path: &[u8],
) -> Result<Result<i32, Errno>, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if shape.path_address.is_none() || path.is_empty() {
        if shape.flags & libc::AT_EMPTY_PATH as u32 == 0 || shape.dirfd == libc::AT_FDCWD {
            return Err(error("empty-lookup-unsupported"));
        }
        return guest
            .inject(Syscall::from_raw(
                Sysno::fcntl,
                raw_args([
                    shape.dirfd as usize,
                    libc::F_DUPFD_CLOEXEC as usize,
                    0,
                    0,
                    0,
                    0,
                ]),
            ))
            .await
            .map(|fd| Ok(fd as i32))
            .map_err(|e| error(&format!("fd-pin-unavailable-{e}")));
    }
    if path.len() >= 4096 {
        return Err(error("path-too-long"));
    }
    let page = guest
        .inject(
            Mmap::new()
                .with_len(8192)
                .with_prot(ProtFlags::PROT_READ | ProtFlags::PROT_WRITE)
                .with_flags(MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS)
                .with_fd(-1),
        )
        .await
        .map_err(|e| error(&format!("scratch-{e}")))? as usize;
    let result: Result<Result<i32, Errno>, Error> = async {
        let address = AddrMut::<u8>::from_raw(page).ok_or_else(|| error("scratch-address"))?;
        let mut name = path.to_vec();
        name.push(0);
        guest.memory().write_exact(address, &name)?;
        let how =
            AddrMut::<[u64; 3]>::from_raw(page + 4096).ok_or_else(|| error("scratch-address"))?;
        guest.memory().write_value(
            how,
            &[
                (libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW) as u64,
                0,
                0x02 | 0x04, // RESOLVE_NO_MAGICLINKS | RESOLVE_NO_SYMLINKS.
            ],
        )?;
        Ok(guest
            .inject(Syscall::from_raw(
                Sysno::openat2,
                raw_args([shape.dirfd as usize, page, page + 4096, 24, 0, 0]),
            ))
            .await
            .map(|fd| fd as i32))
    }
    .await;
    let cleanup = guest
        .inject(Munmap::new().with_addr(Addr::from_raw(page)).with_len(8192))
        .await;
    match (result, cleanup) {
        (Ok(result), Ok(_)) => Ok(result),
        (Ok(result), Err(e)) => {
            if let Ok(fd) = result {
                let _ = guest.inject(Close::new().with_fd(fd)).await;
            }
            Err(error(&format!("scratch-cleanup-{e}")))
        }
        (Err(e), _) => Err(e),
    }
}

pub(crate) async fn prepare<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    call: Syscall,
) -> Result<Option<Prepared>, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if !guest.config().parallel_owned_files() {
        return Ok(None);
    }
    let (outstanding, _, _) = crate::tool_global::owned_file_status(guest, None).await?;
    let (number, operands) = call.into_parts();
    let candidate_fd = match number {
        Sysno::fstat | Sysno::newfstatat | Sysno::statx => operands.arg0 as i32,
        _ => libc::AT_FDCWD,
    };
    let directory_fd = guest
        .thread_state()
        .parallel_directory_descriptors
        .contains_key(&candidate_fd);
    if !outstanding && !directory_fd {
        return Ok(None);
    }
    let shape = shape(call).map_err(|reason| contextual(call, None, None, reason))?;
    crate::parallel_directories::require_plain(guest.config(), T::stream_role())?;
    if !guest.config().virtualize_metadata {
        return Err(contextual(
            call,
            None,
            None,
            "virtualized-metadata-required",
        ));
    }
    let path = match shape.path_address {
        None => Vec::new(),
        Some(address) => crate::syscalls::pathname::read_bytes(guest, address)
            .map_err(|e| contextual(call, None, None, format!("path-unreadable-{e}")))?,
    };
    let owner = LeaseOwner::from_thread_state(guest.thread_state())?;
    // Status proves exclusive custody, not completed native work plus Ready.
    // Authenticate readiness before even the retained dirfd-base proof reads.
    if outstanding && shape.path_address.is_some() && !path.is_empty() {
        crate::tool_global::owned_file_metadata_capture(guest, owner).await?;
    }
    if directory_fd {
        crate::parallel_directories::check(tool, guest, shape.dirfd).await?;
    } else {
        crate::parallel_directories::check_lookup_base(tool, guest, shape.dirfd, &path).await?;
    }
    let state = guest.thread_state();
    let fd_slot = if shape.path_address.is_none() || path.is_empty() {
        Some((
            shape.dirfd,
            state
                .tracked_open_file_id(shape.dirfd)
                .ok_or_else(|| contextual(call, Some(&path), None, "fd-untracked"))?,
        ))
    } else {
        None
    };
    let base = if fd_slot.is_some() {
        None
    } else {
        Some(
            crate::parallel_access::lookup_base(state, &path, shape.dirfd)
                .ok_or_else(|| contextual(call, Some(&path), fd_slot, "lookup-base-unproven"))?,
        )
    };
    let descriptor =
        fd_slot.and_then(|(fd, _)| DescriptorBinding::from_thread_state(state, fd).ok());
    let lookup = pin_attempt(guest, shape, &path)
        .await
        .map_err(|e| contextual(call, Some(&path), fd_slot, e))?;
    let fd = match lookup {
        Ok(fd) => fd,
        Err(errno)
            if outstanding
                && !path.is_empty()
                && base.is_some()
                && crate::parallel_owned::MetadataLookupFailure::from_errno(errno).is_some() =>
        {
            let expected = crate::parallel_owned::MetadataLookupFailure::from_errno(errno).unwrap();
            return crate::parallel_missing_metadata::prepare(
                tool,
                guest,
                call,
                crate::parallel_missing_metadata::Capture {
                    owner,
                    shape,
                    path: path.clone(),
                    base: base.unwrap(),
                    expected,
                },
            )
            .await
            .map(|grant| Some(Prepared::Failure(grant)))
            .map_err(|e| contextual(call, Some(&path), fd_slot, e));
        }
        Err(errno) => {
            let reason =
                if outstanding && errno == Errno::EMFILE && !path.is_empty() && base.is_some() {
                    crate::parallel_missing_metadata::pin_error("selected-prefix", errno)
                } else {
                    error(&format!("lookup-unproven-{errno}"))
                };
            return Err(contextual(call, Some(&path), fd_slot, reason));
        }
    };
    let mut directory = None;
    let prepared: Result<Query, Error> = async {
        let stat = DetStat::from(
            tool.inject_fstat(guest, fd)
                .await
                .map_err(|e| error(&format!("probe-stat-{e}")))?,
        );
        let inode = if stat.mode & libc::S_IFMT == libc::S_IFDIR {
            if fd_slot.is_some() && !directory_fd {
                return Err(error("directory-descriptor-unproven"));
            }
            directory = Some(Box::new(
                crate::parallel_permission::RetainedDirectory::capture(
                    tool, guest, shape, &path, fd, stat,
                )
                .await?,
            ));
            stat.raw_inode()
        } else {
            require_regular(stat).map_err(error)?
        };
        let filesystem = crate::parallel_inputs::filesystem(guest, fd).await?;
        if !crate::parallel_inputs::ordinary_filesystem(filesystem) {
            return Err(error(&format!("backing-unproven-{filesystem:#x}")));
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
        crate::tool_global::owned_file_metadata(guest, query.clone()).await?;
        Ok(query)
    }
    .await;
    match prepared {
        Ok(query) => Ok(Some(Prepared::Object(Grant {
            query,
            pin: fd,
            observed: false,
            directory,
        }))),
        Err(e) => {
            let ancestors = match directory {
                Some(directory) => directory.close(guest).await,
                None => Ok(()),
            };
            let cleanup = guest.inject(Close::new().with_fd(fd)).await;
            Err(contextual(
                call,
                Some(&path),
                fd_slot,
                format!("{e}; pin-cleanup={cleanup:?}; ancestor-cleanup={ancestors:?}"),
            ))
        }
    }
}

pub(crate) fn current<G, T>(guest: &G, query: &Query) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let state = guest.thread_state();
    if LeaseOwner::from_thread_state(state)? != query.owner
        || query
            .fd_slot
            .is_some_and(|(fd, id)| state.tracked_open_file_id(fd) != Some(id))
        || query.descriptor.is_some_and(|binding| {
            DescriptorBinding::from_thread_state(state, binding.slot.fd).ok() != Some(binding)
        })
    {
        return Err(error("owner-or-fd-generation-changed"));
    }
    Ok(())
}

impl Grant {
    fn accept(&mut self, call: Syscall, stat: DetStat) -> Result<(), Error> {
        if self.observed || parts(call) != (self.query.number, self.query.args) {
            return Err(error("grant-reused-or-wrong-call"));
        }
        if let Some(directory) = &self.directory {
            directory.check_result(stat)?;
        } else if require_regular(stat).map_err(error)? != self.query.inode {
            return Err(error("object-replaced"));
        }
        self.observed = true;
        Ok(())
    }
}

/// Raw kernel identity is checked before existing stat canonicalization writes
/// a guest-visible answer. No metadata value is synthesized by this grant.
pub(crate) async fn observe<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    grant: Option<&mut Grant>,
    call: Syscall,
    stat: DetStat,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let Some(grant) = grant else {
        return Ok(());
    };
    let result: Result<(), Error> = async {
        current(guest, &grant.query)?;
        if let Some(directory) = &grant.directory {
            directory.validate(tool, guest).await?;
            crate::tool_global::owned_file_metadata(guest, grant.query.clone()).await?;
            return grant.accept(call, stat);
        }
        let retained = DetStat::from(tool.inject_fstat(guest, grant.pin).await?);
        if require_regular(retained).map_err(error)? != grant.query.inode {
            return Err(error("retained-object-changed"));
        }
        let lookup = pin(guest, shape(call).map_err(error)?, &grant.query.path).await?;
        let actual = tool.inject_fstat(guest, lookup).await;
        let cleanup = guest.inject(Close::new().with_fd(lookup)).await;
        let actual = DetStat::from(actual?);
        cleanup.map_err(|e| error(&format!("recheck-close-{e}")))?;
        if require_regular(actual).map_err(error)? != grant.query.inode {
            return Err(error("lookup-replaced"));
        }
        crate::tool_global::owned_file_metadata(guest, grant.query.clone()).await?;
        grant.accept(call, stat)
    }
    .await;
    result.map_err(|e| contextual(call, Some(&grant.query.path), grant.query.fd_slot, e))
}

/// Consumes the grant exactly once, including native errors. The task cannot
/// resume on any failed proof, incomplete successful handler, or cleanup error.
pub(crate) async fn finish<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    grant: Option<Grant>,
    result: Result<i64, Error>,
) -> Result<i64, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let Some(grant) = grant else {
        return result;
    };
    // Errors also consume and revalidate the exact proof before publication.
    let validation = if let Some(directory) = &grant.directory {
        directory.validate(tool, guest).await
    } else {
        Ok(())
    };
    let ancestors = match grant.directory {
        Some(directory) => directory.close(guest).await,
        None => Ok(()),
    };
    let cleanup = guest.inject(Close::new().with_fd(grant.pin)).await;
    if let Err(e) = cleanup {
        return Err(error(&format!("pin-cleanup-{e}; original={result:?}")));
    }
    validation.map_err(|e| error(&format!("directory-final-proof-{e}")))?;
    ancestors?;
    if result.is_ok() && !grant.observed {
        return Err(error("successful-handler-without-native-result"));
    }
    result
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use super::*;
    use crate::parallel_files::OwnedFileRegistry;
    use crate::parallel_files::tests::metadata_proof;
    use crate::types::DetPid;

    fn call(number: Sysno, args: [usize; 6]) -> Syscall {
        Syscall::from_raw(number, raw_args(args))
    }

    fn query(binding: DescriptorBinding) -> Query {
        let (number, args) = parts(call(
            Sysno::fstat,
            [binding.slot.fd as usize, 0x8000, 0, 0, 0, 0],
        ));
        Query {
            owner: binding.owner,
            number,
            args,
            path: Vec::new(),
            base: None,
            descriptor: Some(binding),
            fd_slot: Some((binding.slot.fd, binding.open_file)),
            inode: binding.inode,
        }
    }

    fn actual(file: &std::fs::File) -> DetStat {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: live fd and writable complete stat object.
        assert_eq!(
            unsafe { libc::fstat(file.as_raw_fd(), stat.as_mut_ptr()) },
            0
        );
        DetStat::from(unsafe { stat.assume_init() })
    }

    #[test]
    fn metadata_all_stat_shapes_and_flags_are_classified() {
        for number in [Sysno::fstat, Sysno::newfstatat, Sysno::statx] {
            assert!(is_query(number));
            assert!(shape(call(number, [3, 0x9000, 0, 0, 0, 0])).is_ok());
        }
        #[cfg(target_arch = "x86_64")]
        for number in [Sysno::stat, Sysno::lstat] {
            assert!(is_query(number));
            assert!(shape(call(number, [0x9000, 0x8000, 0, 0, 0, 0])).is_ok());
        }
        for bits in 0..8 {
            let flags = if bits & 1 != 0 {
                libc::AT_SYMLINK_NOFOLLOW
            } else {
                0
            } | if bits & 2 != 0 {
                libc::AT_EMPTY_PATH
            } else {
                0
            } | if bits & 4 != 0 {
                libc::AT_NO_AUTOMOUNT
            } else {
                0
            };
            assert!(
                shape(call(
                    Sysno::newfstatat,
                    [3, 0x9000, 0x8000, flags as usize, 0, 0]
                ))
                .is_ok()
            );
            for sync in [0, 0x2000, 0x4000] {
                for mask in [0, 0x7ff, 0xfff, 0x17ff, 0x47ff] {
                    assert!(
                        shape(call(
                            Sysno::statx,
                            [3, 0x9000, (flags | sync) as usize, mask, 0x8000, 0]
                        ))
                        .is_ok()
                    );
                }
            }
        }
        for (number, args, expected) in [
            (
                Sysno::newfstatat,
                [3, 0x9000, 0x8000, 1, 0, 0],
                "flags-unsupported",
            ),
            (
                Sysno::statx,
                [3, 0x9000, 0x6000, 0x7ff, 0x8000, 0],
                "flags-unsupported",
            ),
            (
                Sysno::statx,
                [3, 0x9000, 0, 0x80000000, 0x8000, 0],
                "statx-mask-unsupported",
            ),
            (Sysno::readlink, [0; 6], "syscall-shape-unsupported"),
        ] {
            assert_eq!(
                shape(call(number, args)).err(),
                Some(expected),
                "unknown metadata shape must refuse"
            );
        }
    }

    #[test]
    fn metadata_creator_pending_alias_and_retirement_fences() {
        let proof = metadata_proof(5, 1, RawInode::new(8, 100));
        let binding = proof.binding();
        let mut registry = OwnedFileRegistry::default();
        registry.mint(proof, DetPid::from_raw(3)).unwrap();
        let q = query(binding);
        assert_eq!(registry.metadata(&q), Ok(()));
        let mut alias = q.clone();
        alias.descriptor = None;
        assert_eq!(
            registry.metadata(&alias).err().as_deref(),
            Some("logical-owned-file-metadata-ungranted-alias"),
            "metadata alias needs the original binding"
        );
        let ticket = registry.begin_write(binding, 1).unwrap();
        assert_eq!(
            registry.metadata(&q).err().as_deref(),
            Some("logical-owned-file-metadata-owner-not-settled-open"),
            "pending write cannot authorize metadata"
        );
        registry.complete_write(ticket, binding, 1).unwrap();
        // This registry fact is insufficient until the runtime's Ready check.
        assert_eq!(registry.metadata(&q), Ok(()));
        registry.close(binding).unwrap();
        assert_eq!(
            registry.metadata(&q).err().as_deref(),
            Some("logical-owned-file-metadata-owner-not-settled-open"),
            "closed descriptor is not a grant"
        );
        registry.exit(binding.owner).unwrap();
        assert_eq!(
            registry.metadata(&q).err().as_deref(),
            Some("logical-owned-file-metadata-owner-not-settled-open"),
            "retired owner is not a grant"
        );
    }

    #[test]
    fn metadata_real_hardlink_and_unjoined_lease_are_not_disjoint() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        let alias = dir.path().join("alias");
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&original)
            .unwrap();
        let identity = actual(&file).raw_inode();
        std::fs::hard_link(&original, &alias).unwrap();
        let alias_file = std::fs::File::open(&alias).unwrap();
        assert_eq!(
            actual(&alias_file).raw_inode(),
            identity,
            "real hardlink fixture"
        );
        let proof = metadata_proof(5, 1, identity);
        let binding = proof.binding();
        let mut registry = OwnedFileRegistry::default();
        registry.mint(proof, DetPid::from_raw(3)).unwrap();
        let observer = metadata_proof(7, 2, identity).binding();
        let q = query(observer);
        for life in 0..3 {
            if life == 1 {
                registry.close(binding).unwrap();
            }
            if life == 2 {
                registry.exit(binding.owner).unwrap();
            }
            assert_eq!(
                registry.metadata(&q).err().as_deref(),
                Some("logical-owned-file-metadata-foreign-or-aliased-object"),
                "a real hardlink stays fenced through close and unjoined exit"
            );
        }
        let outside = dir.path().join("outside");
        let outside_file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(outside)
            .unwrap();
        let mut disjoint = q;
        disjoint.inode = actual(&outside_file).raw_inode();
        disjoint.descriptor = None;
        assert_ne!(
            disjoint.inode, identity,
            "retained original prevents inode reuse"
        );
        assert_eq!(
            registry.metadata(&disjoint),
            Ok(()),
            "ordinary disjoint metadata remains usable"
        );
    }

    #[test]
    fn metadata_real_replacement_is_refused_before_publication() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("object");
        let old = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap();
        let old_stat = actual(&old);
        let binding = metadata_proof(5, 1, old_stat.raw_inode()).binding();
        let q = query(binding);
        let original_call = call(Sysno::fstat, q.args);
        let mut positive = Grant {
            query: q.clone(),
            pin: old.as_raw_fd(),
            observed: false,
            directory: None,
        };
        positive.accept(original_call, old_stat).unwrap();
        std::fs::rename(&path, dir.path().join("retained")).unwrap();
        let replacement = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap();
        let replacement_stat = actual(&replacement);
        assert_ne!(
            old_stat.raw_inode(),
            replacement_stat.raw_inode(),
            "two actual live objects"
        );
        let mut grant = Grant {
            query: q,
            pin: old.as_raw_fd(),
            observed: false,
            directory: None,
        };
        assert_eq!(
            grant
                .accept(original_call, replacement_stat)
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("logical-owned-file-metadata-object-replaced"),
            "real replacement cannot consume the old metadata grant"
        );
        assert!(!grant.observed);
    }

    #[test]
    fn metadata_grant_is_one_use_and_binds_original_operands() {
        let file = tempfile::tempfile().unwrap();
        let stat = actual(&file);
        let q = query(metadata_proof(5, 1, stat.raw_inode()).binding());
        let original = call(Sysno::fstat, q.args);
        let mut grant = Grant {
            query: q,
            pin: file.as_raw_fd(),
            observed: false,
            directory: None,
        };
        let mut changed = grant.query.args;
        changed[1] += 8;
        assert_eq!(
            grant
                .accept(call(Sysno::fstat, changed), stat)
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("logical-owned-file-metadata-grant-reused-or-wrong-call")
        );
        grant.accept(original, stat).unwrap();
        assert_eq!(
            grant
                .accept(original, stat)
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("logical-owned-file-metadata-grant-reused-or-wrong-call"),
            "metadata grant is consumed once"
        );
    }

    #[test]
    fn metadata_real_bind_alias_is_not_disjoint() {
        const CASE: &str = "parallel_metadata::tests::metadata_real_bind_alias_is_not_disjoint";
        const CHILD: &str = "HERMIT_METADATA_BIND_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Namespace installation occurs before the child test harness
            // creates threads. No host mount or root privilege is used.
            let output = std::process::Command::new("/usr/bin/unshare")
                .args([
                    "--user",
                    "--map-root-user",
                    "--mount",
                    "--propagation",
                    "private",
                    "--",
                ])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", CASE, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated metadata bind control: {output:?}"
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        let alias = dir.path().join("alias");
        let original_file = std::fs::File::create_new(&original).unwrap();
        let _placeholder = std::fs::File::create_new(&alias).unwrap();
        let from = std::ffi::CString::new(original.as_os_str().as_bytes()).unwrap();
        let to = std::ffi::CString::new(alias.as_os_str().as_bytes()).unwrap();
        // SAFETY: live paths; this process is in its own user/mount namespace.
        assert_eq!(
            unsafe {
                libc::mount(
                    from.as_ptr(),
                    to.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND,
                    std::ptr::null(),
                )
            },
            0,
            "actual private test bind"
        );
        let other_file = std::fs::File::open(&alias).unwrap();
        let identity = actual(&original_file).raw_inode();
        assert_eq!(identity, actual(&other_file).raw_inode());
        let mount_id = |file: &std::fs::File| {
            let mut stat = std::mem::MaybeUninit::<libc::statx>::zeroed();
            assert_eq!(
                unsafe {
                    libc::statx(
                        file.as_raw_fd(),
                        c"".as_ptr(),
                        libc::AT_EMPTY_PATH,
                        libc::STATX_MNT_ID,
                        stat.as_mut_ptr(),
                    )
                },
                0
            );
            unsafe { stat.assume_init() }.stx_mnt_id
        };
        assert_ne!(
            mount_id(&original_file),
            mount_id(&other_file),
            "real different mounts"
        );
        let proof = metadata_proof(5, 1, identity);
        let mut registry = OwnedFileRegistry::default();
        registry.mint(proof, DetPid::from_raw(3)).unwrap();
        let observer = metadata_proof(7, 2, identity).binding();
        assert_eq!(
            registry.metadata(&query(observer)).err().as_deref(),
            Some("logical-owned-file-metadata-foreign-or-aliased-object"),
            "a real bind cannot hide a foreign lease"
        );
        let mut permission_query = query(observer);
        permission_query.number = Sysno::faccessat2 as u64;
        permission_query.args = [
            observer.slot.fd as usize,
            0x9000,
            1,
            libc::AT_EMPTY_PATH as usize,
            0,
            0,
        ];
        assert_eq!(
            registry.permission(&permission_query).err().as_deref(),
            Some("logical-owned-file-access-object-not-disjoint"),
            "permission observation cannot borrow a real bind alias"
        );
    }

    #[test]
    fn metadata_nonregular_objects_and_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::File::open(dir.path()).unwrap();
        assert_eq!(
            require_regular(actual(&directory)),
            Err("object-not-regular")
        );
        let path = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        assert_eq!(unsafe { libc::lstat(name.as_ptr(), stat.as_mut_ptr()) }, 0);
        assert_eq!(
            require_regular(DetStat::from(unsafe { stat.assume_init() })),
            Err("object-not-regular")
        );
        let binding = metadata_proof(5, 1, RawInode::new(8, 100)).binding();
        let diagnostic = contextual(
            call(Sysno::newfstatat, [3, 0x9000, 0x8000, 0x1000, 0, 0]),
            Some(b"/exact/file\nname"),
            Some((3, binding.open_file)),
            "ungranted",
        )
        .to_string();
        assert!(diagnostic.contains(r#"/exact/file\nname"#), "{diagnostic}");
        assert!(
            diagnostic.contains("fd=Some((3,") && diagnostic.contains("newfstatat"),
            "{diagnostic}"
        );
    }
}
