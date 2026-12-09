/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Ordered native permission observations on disjoint regular objects.
//! The original task executes the original Linux syscall. Its credentials are
//! retained by the uninterrupted exclusive callback, not reconstructed from uid:
//! only credential-neutral pin/stat/scratch operations occur here, no guest code,
//! signal handler or exec runs between them, and both RPCs authenticate custody.
//! This does not authenticate a changing external filesystem or security policy.

use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Close;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::parallel_access::AccessCall;
use crate::parallel_files::DescriptorBinding;
use crate::parallel_files::LeaseOwner;
use crate::parallel_metadata::Shape;
use crate::parallel_metadata::current;
use crate::parallel_metadata::parts;
use crate::parallel_metadata::pin;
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
    shape: Shape,
    pin: i32,
    before: DetStat,
    attempted: bool,
}

fn stable(before: DetStat, after: DetStat) -> bool {
    before.raw_inode() == after.raw_inode()
        && before.mode == after.mode
        && before.uid == after.uid
        && before.gid == after.gid
        && before.ctime == after.ctime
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
            self.shape
                .path_address
                .ok_or_else(|| error("grant-path-missing"))?,
        )?;
        if path != self.query.path {
            return Err(error("grant-path-changed"));
        }
        let retained = DetStat::from(tool.inject_fstat(guest, self.pin).await?);
        if !stable(self.before, retained) {
            return Err(error("retained-object-or-permissions-changed"));
        }
        let lookup = pin(guest, self.shape, &self.query.path).await?;
        let observed = tool.inject_fstat(guest, lookup).await;
        let closed = guest.inject(Close::new().with_fd(lookup)).await;
        let observed = DetStat::from(observed?);
        closed.map_err(|e| error(format!("recheck-close-{e}")))?;
        if !stable(self.before, observed) {
            return Err(error("lookup-object-or-permissions-changed"));
        }
        crate::tool_global::owned_file_permission(guest, self.query.clone()).await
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
        let result = async {
            self.validate(tool, guest).await?;
            self.consume(call)?;
            let actual = tool.passthrough(guest, call).await;
            // A successful return and a Linux errno both require the same
            // retained lookup, owner and completed-native/Ready evidence.
            self.validate(tool, guest).await?;
            actual
        }
        .await;
        let cleanup = guest.inject(Close::new().with_fd(self.pin)).await;
        if let Err(e) = cleanup {
            return Err(error(format!("pin-cleanup-{e}; original={result:?}")));
        }
        result.map_err(|e| {
            use std::os::unix::ffi::OsStrExt;
            error(format!(
                "{e}: syscall={} path={:?} fd={:?}",
                call.number(),
                std::ffi::OsStr::from_bytes(&self.query.path),
                self.query.fd_slot
            ))
        })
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
    let fd = pin(guest, shape, &path).await.map_err(|e| {
        use std::os::unix::ffi::OsStrExt;
        error(format!(
            "{e}: syscall={} path={:?} fd={}",
            call.number(),
            std::ffi::OsStr::from_bytes(&path),
            shape.dirfd
        ))
    })?;
    let prepared = async {
        let before = DetStat::from(tool.inject_fstat(guest, fd).await?);
        let inode = require_regular(before).map_err(error)?;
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
        crate::tool_global::owned_file_permission(guest, query.clone()).await?;
        Ok(Grant {
            query,
            shape,
            pin: fd,
            before,
            attempted: false,
        })
    }
    .await;
    match prepared {
        Ok(grant) => Ok(grant),
        Err(e) => {
            let cleanup = guest.inject(Close::new().with_fd(fd)).await;
            use std::os::unix::ffi::OsStrExt;
            Err(error(format!(
                "{e}: path={:?} fd={fd_slot:?}; pin-cleanup={cleanup:?}",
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
            shape: shape(original).unwrap(),
            query: q,
            pin: file.as_raw_fd(),
            before: stat(&file),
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
}
