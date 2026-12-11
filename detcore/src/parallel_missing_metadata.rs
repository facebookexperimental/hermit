/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Failure-only metadata observations. Capture, recheck, original Linux return
//! and cleanup remain inside one selected exclusive effect, with all native
//! writers completed and Ready. A proof errno is never a guest answer.

use std::future::Future;

use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Errno;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::parallel_access::AccessBase;
use crate::parallel_files::LeaseOwner;
use crate::parallel_metadata::Query;
use crate::parallel_metadata::Shape;
use crate::parallel_metadata::current;
use crate::parallel_metadata::parts;
use crate::parallel_owned::MetadataFailureQuery;
use crate::parallel_owned::MetadataLookupFailure;
use crate::parallel_permission::RetainedMissingLookup;
use crate::record_or_replay::RecordOrReplay;

fn error(reason: impl std::fmt::Display) -> Error {
    anyhow::anyhow!("logical-metadata-failure-{reason}").into()
}

impl MetadataLookupFailure {
    pub(crate) fn from_errno(errno: Errno) -> Option<Self> {
        match errno {
            Errno::ENOENT => Some(Self::Missing),
            Errno::ENOTDIR => Some(Self::NotDirectory),
            _ => None,
        }
    }

    fn errno(self) -> Errno {
        match self {
            Self::Missing => Errno::ENOENT,
            Self::NotDirectory => Errno::ENOTDIR,
        }
    }
}

pub(crate) fn pin_error(stage: &str, errno: Errno) -> Error {
    if errno == Errno::EMFILE {
        error(format!("pin-capacity: stage={stage}"))
    } else {
        error(format!("pin-unproven: stage={stage} errno={errno}"))
    }
}

/// Validate this RPC's own metadata shape, never a forged permission query.
pub(crate) fn validate_query(query: &MetadataFailureQuery) -> Result<(), String> {
    let q = &query.lookup;
    #[cfg(target_arch = "x86_64")]
    let numbers = [Sysno::stat, Sysno::lstat, Sysno::newfstatat, Sysno::statx];
    #[cfg(not(target_arch = "x86_64"))]
    let numbers = [Sysno::newfstatat, Sysno::statx];
    let Some(number) = numbers.into_iter().find(|n| *n as u64 == q.number) else {
        return Err("logical-metadata-failure-wrong-purpose".into());
    };
    let call = Syscall::from_raw(number, crate::parallel_metadata::raw_args(q.args));
    crate::parallel_metadata::check_shape(call).map_err(|e| e.to_string())?;
    if q.path.is_empty()
        || q.base.is_none()
        || q.fd_slot.is_some()
        || q.descriptor.is_some()
        || query.prefix.is_empty()
    {
        return Err("logical-metadata-failure-lookup-unproven".into());
    }
    Ok(())
}

/// Non-Clone and handler-local: never stored in ThreadState, fd state or a
/// registry. Exec, close, Ready and guest code cannot run within its lifetime.
pub(crate) struct Grant {
    query: MetadataFailureQuery,
    shape: Shape,
    retained: Option<RetainedMissingLookup>,
    attempted: bool,
}

/// Caller context retained from before the first probe, not an authority.
pub(crate) struct Capture {
    pub(crate) owner: LeaseOwner,
    pub(crate) shape: Shape,
    pub(crate) path: Vec<u8>,
    pub(crate) base: AccessBase,
    pub(crate) expected: MetadataLookupFailure,
}

pub(crate) async fn prepare<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    call: Syscall,
    capture: Capture,
) -> Result<Grant, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    crate::parallel_directories::require_plain(guest.config(), T::stream_role())?;
    let Capture {
        owner,
        shape,
        path,
        base,
        expected,
    } = capture;
    if LeaseOwner::from_thread_state(guest.thread_state())? != owner {
        return Err(error("capture-owner-changed"));
    }
    crate::parallel_directories::require_private_table(guest.thread_state(), owner)?;
    let retained =
        RetainedMissingLookup::select(tool, guest, shape, &path, expected.errno()).await?;
    let (number, args) = parts(call);
    let query = MetadataFailureQuery {
        lookup: Query {
            owner,
            number,
            args,
            path,
            base: Some(base),
            descriptor: None,
            fd_slot: None,
            inode: retained.inode(),
        },
        prefix: retained.prefix().to_vec(),
        expected,
    };
    let mut grant = Grant {
        query,
        shape,
        retained: Some(retained),
        attempted: false,
    };
    let result: Result<(), Error> = async {
        current(guest, &grant.query.lookup)?;
        crate::tool_global::owned_file_metadata_failure(guest, grant.query.clone()).await?;
        grant
            .retained
            .as_mut()
            .unwrap()
            .capture_ancestry(tool, guest)
            .await?;
        grant.validate(tool, guest).await
    }
    .await;
    if let Err(reason) = result {
        let closed = grant.retained.take().unwrap().close(guest).await;
        return Err(error(format!("{reason}; preparation-cleanup={closed:?}")));
    }
    Ok(grant)
}

impl Grant {
    fn consume(&mut self, call: Syscall) -> Result<(), Error> {
        if self.attempted || parts(call) != (self.query.lookup.number, self.query.lookup.args) {
            return Err(error("reused-or-wrong-call"));
        }
        self.attempted = true;
        Ok(())
    }

    async fn validate<G, T>(&self, tool: &Detcore<T>, guest: &mut G) -> Result<(), Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        let query = &self.query.lookup;
        current(guest, query)?;
        crate::parallel_directories::require_private_table(guest.thread_state(), query.owner)?;
        let path = crate::syscalls::pathname::read_bytes(
            guest,
            self.shape
                .path_address
                .ok_or_else(|| error("path-missing"))?,
        )
        .map_err(|e| error(format!("path-unreadable-{e}")))?;
        if path != query.path
            || crate::parallel_access::lookup_base(guest.thread_state(), &path, self.shape.dirfd)
                != query.base
        {
            return Err(error("path-or-base-changed"));
        }
        // A dirfd base must still be its existing authenticated DirectoryProof.
        crate::parallel_directories::check_lookup_base(tool, guest, self.shape.dirfd, &path)
            .await?;
        self.retained
            .as_ref()
            .ok_or_else(|| error("already-cleaned"))?
            .validate(tool, guest)
            .await?;
        crate::tool_global::owned_file_metadata_failure(guest, self.query.clone()).await
    }

    pub(crate) async fn run<G, T>(
        self,
        tool: &Detcore<T>,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error>
    where
        G: Guest<Detcore<T>>,
        T: RecordOrReplay,
    {
        let path = self.query.lookup.path.clone();
        let mut turn = NativeTurn {
            grant: self,
            tool,
            guest,
            call,
        };
        // There is no callback supplied by the handler and no success handler,
        // canonicalizer, input installation or clock publication on this route.
        let result = ordered_failure(&mut turn).await;
        result.map_err(|e| match e {
            Error::Errno(_) => e, // only ordered_failure's exact original errno
            other => {
                use std::os::unix::ffi::OsStrExt;
                error(format!(
                    "{other}: syscall={} path={:?} fd={}",
                    call.number(),
                    std::ffi::OsStr::from_bytes(&path),
                    turn.grant.shape.dirfd
                ))
            }
        })
    }
}

// Private seam for testing the production sequence, not a public grant API.
// NativeTurn is its sole production implementation.
trait FailureTurn: Send {
    fn consume(&mut self) -> Result<(), Error>;
    fn expected(&self) -> Errno;
    fn validate(&mut self) -> impl Future<Output = Result<(), Error>> + Send;
    fn original(&mut self) -> impl Future<Output = Result<i64, Error>> + Send;
    fn cleanup(&mut self) -> impl Future<Output = Result<(), Error>> + Send;
}

async fn ordered_failure(turn: &mut impl FailureTurn) -> Result<i64, Error> {
    let result: Result<Result<i64, Error>, Error> = async {
        turn.consume()?;
        turn.validate().await?;
        let actual = turn.original().await;
        turn.validate().await?;
        if !matches!(&actual, Err(Error::Errno(errno)) if *errno == turn.expected()) {
            return Err(error("outcome-mismatch"));
        }
        Ok(actual)
    }
    .await;
    // Cleanup is unconditional, including on a failed precheck or result check.
    // An observer errno cannot escape as a native answer.
    turn.cleanup()
        .await
        .map_err(|e| error(format!("cleanup-{e}")))?;
    result.map_err(|e| error(format!("proof-{e}")))?
}

struct NativeTurn<'a, G, T> {
    grant: Grant,
    tool: &'a Detcore<T>,
    guest: &'a mut G,
    call: Syscall,
}

impl<G, T> FailureTurn for NativeTurn<'_, G, T>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    fn consume(&mut self) -> Result<(), Error> {
        self.grant.consume(self.call)
    }
    fn expected(&self) -> Errno {
        self.grant.query.expected.errno()
    }
    async fn validate(&mut self) -> Result<(), Error> {
        self.grant.validate(self.tool, self.guest).await
    }
    async fn original(&mut self) -> Result<i64, Error> {
        self.tool.passthrough(self.guest, self.call).await
    }
    async fn cleanup(&mut self) -> Result<(), Error> {
        self.grant
            .retained
            .take()
            .ok_or_else(|| error("duplicate-cleanup"))?
            .close(self.guest)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parallel_files::OwnedFileRegistry;
    use crate::parallel_files::tests::metadata_proof;
    use crate::types::DetPid;
    use crate::types::RawInode;

    struct Sequence {
        expected: Errno,
        actual: Option<Result<i64, Error>>,
        fail_check: Option<usize>,
        failure_label: &'static str,
        checks: usize,
        used: bool,
        events: Vec<&'static str>,
    }

    impl Sequence {
        fn new(actual: Result<i64, Error>) -> Self {
            Self {
                expected: Errno::ENOENT,
                actual: Some(actual),
                fail_check: None,
                failure_label: "planted-lookup-or-custody-change",
                checks: 0,
                used: false,
                events: Vec::new(),
            }
        }
    }

    impl FailureTurn for Sequence {
        fn consume(&mut self) -> Result<(), Error> {
            self.events.push("consume");
            if std::mem::replace(&mut self.used, true) {
                return Err(error("reused-or-wrong-call"));
            }
            Ok(())
        }
        fn expected(&self) -> Errno {
            self.expected
        }
        async fn validate(&mut self) -> Result<(), Error> {
            self.checks += 1;
            self.events
                .push(if self.checks == 1 { "before" } else { "after" });
            if self.fail_check == Some(self.checks) {
                Err(error(self.failure_label))
            } else {
                Ok(())
            }
        }
        async fn original(&mut self) -> Result<i64, Error> {
            self.events.push("original");
            self.actual.take().expect("only one native attempt")
        }
        async fn cleanup(&mut self) -> Result<(), Error> {
            self.events.push("cleanup");
            Ok(())
        }
    }

    #[test]
    fn missing_metadata_sequence_requires_both_rechecks_before_return() {
        futures::executor::block_on(async {
            for check in [1, 2] {
                let mut turn = Sequence::new(Err(Errno::ENOENT.into()));
                turn.fail_check = Some(check);
                let actual = ordered_failure(&mut turn).await;
                assert!(
                    matches!(&actual, Err(Error::Tool(_)))
                        && actual
                            .err()
                            .unwrap()
                            .to_string()
                            .contains("planted-lookup-or-custody-change"),
                    "MISSING-META-RECHECK-{check}"
                );
                assert_eq!(turn.events.last(), Some(&"cleanup"), "MISSING-META-CLEANUP");
                assert_eq!(
                    turn.events.contains(&"original"),
                    check == 2,
                    "MISSING-META-PRECHECK-BEFORE-EFFECT"
                );
            }
        });
    }

    #[test]
    fn missing_metadata_sequence_cancellation_is_not_a_native_answer() {
        futures::executor::block_on(async {
            for (check, label) in [
                (1, "cancelled-before-native"),
                (2, "cancelled-after-native"),
            ] {
                let mut turn = Sequence::new(Err(Errno::ENOENT.into()));
                turn.fail_check = Some(check);
                turn.failure_label = label;
                let result = ordered_failure(&mut turn).await;
                assert!(
                    matches!(&result, Err(Error::Tool(_)))
                        && result.err().unwrap().to_string().contains(label),
                    "MISSING-META-CANCELLED-{check}"
                );
                assert_eq!(
                    turn.events.last(),
                    Some(&"cleanup"),
                    "MISSING-META-CANCEL-CLEANUP"
                );
                assert_eq!(turn.events.contains(&"original"), check == 2);
            }
        });
    }

    #[test]
    fn missing_metadata_sequence_never_converts_failure_authority_to_success() {
        futures::executor::block_on(async {
            for actual in [Ok(0), Err(Errno::ENOTDIR.into()), Err(Errno::EACCES.into())] {
                let mut turn = Sequence::new(actual);
                let result = ordered_failure(&mut turn).await;
                assert!(
                    matches!(&result, Err(Error::Tool(_)))
                        && result
                            .err()
                            .unwrap()
                            .to_string()
                            .contains("outcome-mismatch"),
                    "MISSING-META-EXACT-NATIVE-FAILURE"
                );
                assert_eq!(
                    turn.events,
                    ["consume", "before", "original", "after", "cleanup"],
                    "MISSING-META-UNINTERRUPTED-SEQUENCE"
                );
            }
            for expected in [Errno::ENOENT, Errno::ENOTDIR] {
                let mut turn = Sequence::new(Err(expected.into()));
                turn.expected = expected;
                assert!(matches!(ordered_failure(&mut turn).await,
                    Err(Error::Errno(errno)) if errno == expected));
                assert_eq!(
                    turn.events,
                    ["consume", "before", "original", "after", "cleanup"],
                    "MISSING-META-UNINTERRUPTED-SEQUENCE"
                );
            }
        });
    }

    fn failure_query() -> MetadataFailureQuery {
        let binding = metadata_proof(5, 1, RawInode::new(8, 100)).binding();
        MetadataFailureQuery {
            lookup: Query {
                owner: binding.owner,
                number: Sysno::newfstatat as u64,
                args: [libc::AT_FDCWD as usize, 0x9000, 0x8000, 0, 0, 0],
                path: b"/ordinary/missing".to_vec(),
                base: Some(AccessBase::Absolute),
                descriptor: None,
                fd_slot: None,
                inode: RawInode::new(8, 200),
            },
            prefix: b"/ordinary".to_vec(),
            expected: MetadataLookupFailure::Missing,
        }
    }

    #[test]
    fn missing_metadata_rpc_never_accepts_success_fd_input_or_permission_shapes() {
        let valid = failure_query();
        assert!(validate_query(&valid).is_ok());
        for number in [Sysno::fstat, Sysno::access, Sysno::read, Sysno::openat] {
            let mut q = valid.clone();
            q.lookup.number = number as u64;
            assert!(validate_query(&q).is_err(), "MISSING-META-PURPOSE");
        }
        let mut q = valid.clone();
        q.lookup.path.clear();
        assert!(validate_query(&q).is_err(), "MISSING-META-EMPTY");
        q = valid.clone();
        q.lookup.base = None;
        assert!(validate_query(&q).is_err(), "MISSING-META-BASE");
        q = valid.clone();
        q.prefix.clear();
        assert!(validate_query(&q).is_err(), "MISSING-META-PREFIX");
        q = valid.clone();
        q.lookup.args[3] = 1;
        assert!(validate_query(&q).is_err(), "MISSING-META-FLAGS");
        assert_eq!(MetadataLookupFailure::from_errno(Errno::EACCES), None);
        assert_eq!(MetadataLookupFailure::from_errno(Errno::ELOOP), None);
    }

    #[test]
    fn missing_metadata_consumption_binds_original_call_and_is_one_use() {
        let q = failure_query();
        let call = Syscall::from_raw(
            Sysno::newfstatat,
            crate::parallel_metadata::raw_args(q.lookup.args),
        );
        let mut grant = Grant {
            query: q,
            shape: Shape {
                dirfd: libc::AT_FDCWD,
                path_address: Some(0x9000),
                flags: 0,
            },
            retained: None,
            attempted: false,
        };
        let wrong = Syscall::from_raw(
            Sysno::statx,
            crate::parallel_metadata::raw_args(grant.query.lookup.args),
        );
        assert!(grant.consume(wrong).is_err(), "MISSING-META-WRONG-CALL");
        assert!(grant.consume(call).is_ok());
        assert!(grant.consume(call).is_err(), "MISSING-META-ONE-USE");
    }

    #[test]
    fn missing_metadata_validator_binds_owner_path_and_original_fd_generation() {
        use reverie::Tool;

        use crate::record_or_replay::NoopTool;
        use crate::syscall_hot_path_tests::InjectGuest;
        use crate::types::DetTid;
        use crate::types::FilesId;
        futures::executor::block_on(async {
            for change in [
                "positive",
                "process",
                "mm",
                "files",
                "incarnation",
                "shared",
                "path",
                "base",
                "fd-reuse",
            ] {
                let relative = change == "fd-reuse";
                let path = std::ffi::CString::new(if relative {
                    "sub/missing"
                } else {
                    "/ordinary/missing"
                })
                .unwrap();
                let mut guest = InjectGuest::<NoopTool>::new(Ok(0));
                let proof = metadata_proof(4242, 1, RawInode::new(8, 100));
                let owner = proof.binding().owner;
                let state = guest.thread_state_mut();
                assert_eq!(state.dettid, owner.thread);
                state.detpid = Some(owner.process);
                state.parallel_owned_task = Some(owner.lifetime);
                let mut q = failure_query();
                q.lookup.owner = LeaseOwner::from_thread_state(state).unwrap();
                q.lookup.path = path.as_bytes().to_vec();
                q.lookup.args[1] = path.as_ptr() as usize;
                let fd = if relative { 7 } else { libc::AT_FDCWD };
                q.lookup.args[0] = fd as usize;
                if relative {
                    state
                        .add_fd(
                            fd,
                            reverie::syscalls::OFlag::O_RDONLY,
                            crate::fd::FdType::Regular,
                            None,
                        )
                        .unwrap();
                    q.lookup.base = crate::parallel_access::lookup_base(state, &q.lookup.path, fd);
                    let old = state.remove_fd(fd).unwrap();
                    state
                        .add_fd(
                            fd,
                            reverie::syscalls::OFlag::O_RDONLY,
                            crate::fd::FdType::Regular,
                            None,
                        )
                        .unwrap();
                    assert_ne!(state.tracked_open_file_id(fd), Some(old), "FD-REUSE-SETUP");
                }
                match change {
                    "process" => q.lookup.owner.process = DetTid::from_raw(99),
                    "mm" => q.lookup.owner.mm = q.lookup.owner.mm.for_exec(owner.thread),
                    "files" => q.lookup.owner.files = FilesId::initial(DetTid::from_raw(99)),
                    "incarnation" => {
                        let mut registrations = crate::parallel_files::TaskRegistrations::default();
                        registrations
                            .register(DetTid::from_raw(99), DetTid::from_raw(99))
                            .unwrap();
                        q.lookup.owner.lifetime =
                            registrations.register(owner.thread, owner.process).unwrap();
                    }
                    "shared" => state
                        .file_metadata
                        .lock()
                        .unwrap()
                        .join_holder(DetTid::from_raw(99)),
                    "path" => q.lookup.path.push(b'x'),
                    "base" => q.lookup.base = Some(AccessBase::Cwd),
                    _ => {}
                }
                let grant = Grant {
                    query: q,
                    shape: Shape {
                        dirfd: fd,
                        path_address: Some(path.as_ptr() as usize),
                        flags: 0,
                    },
                    retained: None,
                    attempted: false,
                };
                let tool = Detcore::new(reverie::Pid::from_raw(4242), &guest.config);
                let reason = grant
                    .validate(&tool, &mut guest)
                    .await
                    .err()
                    .map(|e| e.to_string());
                let expected = match change {
                    "positive" => "logical-metadata-failure-already-cleaned",
                    "shared" => "logical-directory-proof-fd-table-shared-or-unknown",
                    "path" | "base" | "fd-reuse" => "logical-metadata-failure-path-or-base-changed",
                    _ => "logical-owned-file-metadata-owner-or-fd-generation-changed",
                };
                assert_eq!(
                    reason.as_deref(),
                    Some(expected),
                    "MISSING-META-CONTEXT-{change}"
                );
                assert!(
                    guest.injected().is_empty(),
                    "MISSING-META-CONTEXT-BEFORE-PINS-{change}"
                );
            }
        });
    }

    #[test]
    fn missing_metadata_strict_registry_keeps_closed_and_exited_alias_fences() {
        let proof = metadata_proof(5, 1, RawInode::new(8, 100));
        let binding = proof.binding();
        let mut registry = OwnedFileRegistry::default();
        registry.mint(proof, DetPid::from_raw(3)).unwrap();
        let mut q = failure_query();
        assert!(
            registry.metadata_failure(&q).is_ok(),
            "MISSING-META-UNRELATED-LEASE"
        );
        q.lookup.inode = binding.inode;
        for retired in 0..3 {
            if retired == 1 {
                registry.close(binding).unwrap();
            }
            if retired == 2 {
                registry.exit(binding.owner).unwrap();
            }
            assert_eq!(
                registry.metadata_failure(&q).err().as_deref(),
                Some("logical-owned-file-access-object-not-disjoint"),
                "MISSING-META-STRICT-ALIAS-{retired}"
            );
        }
    }
}
