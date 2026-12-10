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
use reverie::syscalls::Errno;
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
    shape: Shape,
    pin: i32,
    before: DetStat,
    kind: Kind,
    attempted: bool,
}

/// Missing paths carry only a failure contract, never authority for a file.
enum Kind {
    Object,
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
fn parent_prefix(path: &[u8]) -> Option<Vec<u8>> {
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

async fn pin_missing_prefix<G, T>(
    guest: &mut G,
    shape: Shape,
    path: &[u8],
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
            Err(e) => return Err(error(format!("missing-prefix-lookup-unproven-{e}"))),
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
        if self.query.base.is_some()
            && crate::parallel_access::lookup_base(guest.thread_state(), &path, self.shape.dirfd)
                != self.query.base
        {
            return Err(error("grant-lookup-base-changed"));
        }
        let retained = DetStat::from(tool.inject_fstat(guest, self.pin).await?);
        if !stable(self.before, retained) {
            return Err(error("retained-object-or-permissions-changed"));
        }
        let lookup_path = match &self.kind {
            Kind::Object => &self.query.path,
            Kind::Missing { prefix, .. } => prefix,
        };
        let lookup = pin(guest, self.shape, lookup_path).await?;
        let observed = tool.inject_fstat(guest, lookup).await;
        let closed = guest.inject(Close::new().with_fd(lookup)).await;
        let observed = DetStat::from(observed?);
        closed.map_err(|e| error(format!("recheck-close-{e}")))?;
        if !stable(self.before, observed) {
            return Err(error("lookup-object-or-permissions-changed"));
        }
        match &self.kind {
            Kind::Object => {
                crate::tool_global::owned_file_permission(guest, self.query.clone()).await
            }
            Kind::Missing { expected, .. } => {
                match pin_attempt(guest, self.shape, &self.query.path).await? {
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
            if let Kind::Missing { expected, .. } = &self.kind {
                returned_failure(*expected, &actual)?;
            }
            Ok(actual)
        }
        .await;
        let cleanup = guest.inject(Close::new().with_fd(self.pin)).await;
        if let Err(e) = cleanup {
            return Err(error(format!("pin-cleanup-{e}; original={result:?}")));
        }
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
    let prepared = async {
        let before = DetStat::from(tool.inject_fstat(guest, fd).await?);
        let inode = match &kind {
            Kind::Object => require_regular(before).map_err(error)?,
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
            Kind::Object => crate::tool_global::owned_file_permission(guest, query.clone()).await?,
            Kind::Missing { .. } => {
                crate::tool_global::owned_file_permission_failure(guest, query.clone()).await?
            }
        }
        Ok(Grant {
            query,
            shape,
            pin: fd,
            before,
            kind,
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
            shape: shape(original).unwrap(),
            query: q,
            pin: file.as_raw_fd(),
            before: stat(&file),
            kind: Kind::Object,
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
