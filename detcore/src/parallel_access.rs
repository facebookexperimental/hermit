/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Permission queries for authenticated fresh objects. A witness records Linux's
//! complete permission answers while the creator holds exclusive custody. It is
//! not an input/read lease. The closed profile excludes credential, namespace,
//! cwd/root, ACL and mode changes; external namespace/permission stability is
//! the same admission assumption as ordinary Hermit filesystem access.
//!
//! Linux v6.12 fs/open.c:467-552: validate mode/flags before lookup, choose real
//! versus effective credentials, check noexec, inode permissions and readonly
//! mount state. Mode bits alone cannot reproduce those checks. We retain the
//! actual creation mode and resulting fstat mode (including umask/default ACL),
//! actual creator IDs, and every mode's kernel result, without inferring one
//! combined mode from the results for individual bits.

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
use reverie::syscalls::Openat;
use reverie::syscalls::ProtFlags;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallArgs;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;
use serde::Deserialize;
use serde::Serialize;

use crate::Detcore;
use crate::ThreadState;
use crate::parallel_files::DescriptorBinding;
use crate::parallel_files::LeaseOwner;
use crate::record_or_replay::RecordOrReplay;
use crate::types::OpenFileId;

const KNOWN_FLAGS: u32 =
    (libc::AT_EACCESS | libc::AT_SYMLINK_NOFOLLOW | libc::AT_EMPTY_PATH) as u32;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct AccessCall {
    pub(crate) dirfd: i32,
    pub(crate) path_address: usize,
    pub(crate) mode: u32,
    pub(crate) flags: u32,
}

pub(crate) fn is_query(number: Sysno) -> bool {
    legacy_access(number) || matches!(number, Sysno::faccessat | Sysno::faccessat2)
}

fn legacy_access(number: Sysno) -> bool {
    #[cfg(target_arch = "x86_64")]
    if number == Sysno::access {
        return true;
    }
    let _ = number;
    false
}

impl AccessCall {
    pub(crate) fn parse(number: Sysno, args: SyscallArgs) -> Option<Self> {
        match number {
            #[cfg(target_arch = "x86_64")]
            Sysno::access => Some(Self {
                dirfd: libc::AT_FDCWD,
                path_address: args.arg0,
                mode: args.arg1 as u32,
                flags: 0,
            }),
            Sysno::faccessat | Sysno::faccessat2 => Some(Self {
                dirfd: args.arg0 as i32,
                path_address: args.arg1,
                mode: args.arg2 as u32,
                // The raw three-argument faccessat has no flags parameter.
                flags: if number == Sysno::faccessat2 {
                    args.arg3 as u32
                } else {
                    0
                },
            }),
            _ => None,
        }
    }

    pub(crate) fn args_error(self) -> Option<i32> {
        (self.mode & !7 != 0 || self.flags & !KNOWN_FLAGS != 0).then_some(libc::EINVAL)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum AccessBase {
    Absolute,
    // The authenticated owner cannot chdir/chroot/unshare/exec while its lease
    // exists. This is a retained lookup context, not lexical normalization.
    Cwd,
    Directory(OpenFileId),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct Query {
    pub(crate) owner: LeaseOwner,
    pub(crate) call: AccessCall,
    pub(crate) path: Vec<u8>,
    pub(crate) base: Option<AccessBase>,
    pub(crate) descriptor: Option<DescriptorBinding>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum Decision {
    /// Zero is success; a positive value is the exact Linux errno.
    Answer(i32),
    /// Not authority: the old profile must still permit its native path.
    CurrentPath,
    /// Retained private-root proof; original query runs on the serial path.
    OrderedDirectory,
    Refuse(String),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct PermissionWitness {
    path: Vec<u8>,
    base: AccessBase,
    creator_ids: [u32; 4],
    requested_mode: u32,
    effective_mode: u32,
    owner_ids: [u32; 2],
    filesystem: u64,
    // Path real/effective; empty-fd real/effective. Each mode is probed itself.
    outcomes: [[i32; 8]; 4],
}

fn refusal(reason: &str) -> Error {
    anyhow::anyhow!("logical-owned-file-access-{reason}").into()
}

pub(crate) fn lookup_base<T>(
    state: &ThreadState<T>,
    path: &[u8],
    dirfd: i32,
) -> Option<AccessBase> {
    if path.starts_with(b"/") {
        Some(AccessBase::Absolute)
    } else if dirfd == libc::AT_FDCWD {
        Some(AccessBase::Cwd)
    } else {
        state.tracked_open_file_id(dirfd).map(AccessBase::Directory)
    }
}

pub(crate) fn read_path<G, T>(guest: &G, address: usize) -> Result<Vec<u8>, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    crate::syscalls::pathname::read_bytes(guest, address)
}

impl PermissionWitness {
    pub(crate) fn metadata_lookup(&self, path: &[u8], base: Option<&AccessBase>) -> bool {
        !path.is_empty() && path == self.path && base == Some(&self.base)
    }

    /// Registry checks owner incarnation and life first. Empty-path authority
    /// additionally requires the exact still-open descriptor binding.
    pub(crate) fn answer(&self, query: &Query, live_descriptor: bool) -> Option<Decision> {
        if let Some(errno) = query.call.args_error() {
            return Some(Decision::Answer(errno));
        }
        let effective = usize::from(query.call.flags & libc::AT_EACCESS as u32 != 0);
        let row = if query.path.is_empty() {
            if query.call.flags & libc::AT_EMPTY_PATH as u32 == 0 {
                return Some(Decision::Answer(libc::ENOENT));
            }
            if !live_descriptor {
                return None;
            }
            2 + effective
        } else {
            if query.base.as_ref() != Some(&self.base) {
                return None;
            }
            if query.path != self.path {
                // A proved regular object cannot be an intermediate directory.
                // A successful F_OK witness also proves ancestor traversal for
                // these credentials; otherwise do not guess error precedence.
                if self.outcomes[effective][0] == 0
                    && query.path.starts_with(&self.path)
                    && query.path.get(self.path.len()) == Some(&b'/')
                {
                    return Some(Decision::Answer(libc::ENOTDIR));
                }
                return None;
            }
            effective
        };
        // Successful O_EXCL creation proves the final object is not a symlink.
        // NOFOLLOW is equivalent for this unchanged exact lookup. EMPTY_PATH
        // has no lookup effect on a nonempty pathname.
        Some(Decision::Answer(
            self.outcomes[row][query.call.mode as usize],
        ))
    }
}

pub(crate) async fn kernel_ids<G, T>(guest: &mut G) -> Result<[u32; 4], Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let mut ids = [0; 4];
    for (i, number) in [Sysno::getuid, Sysno::geteuid, Sysno::getgid, Sysno::getegid]
        .into_iter()
        .enumerate()
    {
        let value = guest
            .inject(Syscall::from_raw(number, raw_args([0; 6])))
            .await
            .map_err(|_| refusal("credential-probe"))?;
        ids[i] = u32::try_from(value).map_err(|_| refusal("credential-range"))?;
    }
    Ok(ids)
}

fn raw_args(a: [usize; 6]) -> SyscallArgs {
    SyscallArgs {
        arg0: a[0],
        arg1: a[1],
        arg2: a[2],
        arg3: a[3],
        arg4: a[4],
        arg5: a[5],
    }
}

/// Only the actual successful O_EXCL creation handler calls this. Every await
/// stays inside its existing exclusive effect custody. No guest resumes while
/// permission facts or the temporary zero-filled pathname page are captured.
pub(crate) async fn capture<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    call: Openat,
    binding: DescriptorBinding,
    stat: libc::stat,
) -> Result<PermissionWitness, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let (_, args) = Syscall::from(call).into_parts();
    let path = read_path(guest, args.arg1)?;
    let base = lookup_base(guest.thread_state(), &path, call.dirfd())
        .ok_or_else(|| refusal("creation-lookup-base"))?;
    let ids = kernel_ids(guest).await?;
    let page = guest
        .inject(
            Mmap::new()
                .with_len(4096)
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
    let result: Result<PermissionWitness, Error> = async {
        // The same spelling is not stable through procfs magic links or other
        // mutable symlinks. Authenticate a no-symlink lookup of the actual new
        // object; an unsupported kernel or resolution refuses, never falls back.
        let how_address = AddrMut::<[u64; 3]>::from_raw(page + 64)
            .ok_or_else(|| refusal("lookup-scratch-address"))?;
        guest.memory().write_value(
            how_address,
            &[
                (libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW) as u64,
                0,
                0x02 | 0x04, // RESOLVE_NO_MAGICLINKS | RESOLVE_NO_SYMLINKS.
            ],
        )?;
        let opened = guest
            .inject(Syscall::from_raw(
                Sysno::openat2,
                raw_args([call.dirfd() as usize, args.arg1, page + 64, 24, 0, 0]),
            ))
            .await
            .map_err(|error| refusal(&format!("lookup-unproved: {error}")))?;
        let probe_fd = i32::try_from(opened).map_err(|_| refusal("lookup-fd-range"))?;
        let observed = tool.inject_fstat(guest, probe_fd).await;
        let closed = guest.inject(Close::new().with_fd(probe_fd)).await;
        let observed = observed.map_err(|_| refusal("lookup-stat"))?;
        if closed.is_err()
            || crate::stat::DetStat::from(observed).raw_inode() != binding.inode
            || observed.st_mode != stat.st_mode
            || observed.st_uid != stat.st_uid
            || observed.st_gid != stat.st_gid
        {
            return Err(refusal("lookup-object-changed"));
        }
        let filesystem = crate::parallel_inputs::filesystem(guest, binding.slot.fd).await?;
        if !crate::parallel_inputs::ordinary_filesystem(filesystem) {
            return Err(refusal("filesystem-unsupported"));
        }
        let mut outcomes = [[0; 8]; 4];
        for (row, values) in outcomes.iter_mut().enumerate() {
            let empty = row >= 2;
            let flags = (if empty { libc::AT_EMPTY_PATH } else { 0 })
                | (if row % 2 == 1 { libc::AT_EACCESS } else { 0 });
            for (mode, errno) in values.iter_mut().enumerate() {
                if DescriptorBinding::from_thread_state(guest.thread_state(), binding.slot.fd)?
                    != binding
                {
                    return Err(refusal("capture-binding-changed"));
                }
                let result = guest
                    .inject(Syscall::from_raw(
                        Sysno::faccessat2,
                        raw_args([
                            if empty {
                                binding.slot.fd as usize
                            } else {
                                call.dirfd() as usize
                            },
                            if empty { page } else { args.arg1 },
                            mode,
                            flags as usize,
                            0,
                            0,
                        ]),
                    ))
                    .await;
                *errno = match result {
                    Ok(0) => 0,
                    Err(Errno::EACCES) => libc::EACCES,
                    Err(Errno::EROFS) => libc::EROFS,
                    // Transient failures are not timeless permission facts.
                    other => return Err(refusal(&format!("permission-probe: {other:?}"))),
                };
            }
        }
        if kernel_ids(guest).await? != ids
            || DescriptorBinding::from_thread_state(guest.thread_state(), binding.slot.fd)?
                != binding
        {
            return Err(refusal("capture-context-changed"));
        }
        Ok(PermissionWitness {
            path,
            base,
            creator_ids: ids,
            requested_mode: call
                .mode()
                .ok_or_else(|| refusal("creation-mode-missing"))?
                .bits(),
            effective_mode: stat.st_mode,
            owner_ids: [stat.st_uid, stat.st_gid],
            filesystem,
            outcomes,
        })
    }
    .await;
    let cleanup = guest
        .inject(
            Munmap::new()
                .with_addr(Addr::<libc::c_void>::from_raw(page))
                .with_len(4096),
        )
        .await;
    match result {
        Err(error) => Err(error),
        Ok(_) if cleanup.is_err() => Err(refusal("scratch-cleanup")),
        Ok(witness) => Ok(witness),
    }
}

enum Selection {
    Existing(Decision),
    /// Classification only. The handler still needs the retained object grant.
    PermissionProof,
}

fn permission_candidate(decision: &Decision) -> bool {
    matches!(decision, Decision::Refuse(reason)
        if reason == "outside-logical-set" || reason == "descriptor-unproven")
}

pub(crate) enum Answer {
    Value(Result<i64, Errno>),
    ExistingNative,
    GrantedNative(crate::parallel_permission::Grant),
}

/// Select a permission fact or authenticate an ordered directory query. No
/// native permission query runs here; the accounted handler executes it once.
async fn decision<G, T>(guest: &mut G, syscall: &Syscall) -> Result<Selection, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    crate::record_or_replay::require_private_directory_query(guest.config(), T::stream_role())
        .map_err(|reason| anyhow::anyhow!(reason))?;
    let (number, args) = (*syscall).into_parts();
    let call = AccessCall::parse(number, args).ok_or_else(|| refusal("wrong-dispatch"))?;
    if let Some(errno) = call.args_error() {
        return Ok(Selection::Existing(Decision::Answer(errno)));
    }
    let path = match read_path(guest, call.path_address) {
        Ok(path) => path,
        Err(Error::Errno(errno)) => {
            return Ok(Selection::Existing(Decision::Answer(errno.into_raw())));
        }
        Err(error) => return Err(error),
    };
    if path.is_empty() && call.flags & libc::AT_EMPTY_PATH as u32 == 0 {
        return Ok(Selection::Existing(Decision::Answer(libc::ENOENT)));
    }
    let state = guest.thread_state();
    let owner = LeaseOwner::from_thread_state(state)?;
    let descriptor = if path.is_empty() {
        DescriptorBinding::from_thread_state(state, call.dirfd).ok()
    } else {
        None
    };
    let query = Query {
        owner,
        call,
        base: lookup_base(state, &path, call.dirfd),
        path: path.clone(),
        descriptor,
    };
    let decision = crate::tool_global::owned_file_access(guest, query).await?;
    if let Decision::Answer(_) = decision {
        return Ok(Selection::Existing(decision));
    }
    let selected = retain_native_profile(
        number,
        select_directory(
            decision,
            crate::parallel_directory::validate(guest, &path).await,
        )?,
    );
    if permission_candidate(&selected) {
        return Ok(Selection::PermissionProof);
    }
    let Decision::Refuse(reason) = selected else {
        return Ok(Selection::Existing(selected));
    };
    use std::os::unix::ffi::OsStrExt;
    Err(anyhow::anyhow!(
        "logical-frontier-effect-unsupported: {number}: logical-owned-file-access-{reason}: dirfd={} path={:?} mode={} flags=0x{:x}",
        call.dirfd,std::ffi::OsStr::from_bytes(&path),call.mode,call.flags,
    ).into())
}

// The only merge of the old observer policy with new directory authority.
// A failed proof stays failed even when the old registry says CurrentPath.
fn select_directory(prior: Decision, proof: Result<bool, Error>) -> Result<Decision, Error> {
    match proof? {
        true => Ok(Decision::OrderedDirectory),
        false => match prior {
            Decision::CurrentPath => Ok(Decision::CurrentPath),
            Decision::Refuse(reason) => Ok(Decision::Refuse(reason)),
            Decision::Answer(_) | Decision::OrderedDirectory => Err(refusal("wrong-decision")),
        },
    }
}

// No new directory candidate means the original observer policy still applies.
// In particular, CurrentPath does not add faccessat/faccessat2 to that policy.
fn retain_native_profile(number: Sysno, decision: Decision) -> Decision {
    match decision {
        Decision::CurrentPath if !legacy_access(number) => {
            Decision::Refuse("outside-existing-native-profile".into())
        }
        decision => decision,
    }
}

fn answer_selected(number: Sysno, decision: Decision) -> Result<Option<Result<i64, Errno>>, Error> {
    match retain_native_profile(number, decision) {
        Decision::Answer(0) => Ok(Some(Ok(0))),
        Decision::Answer(errno) => Ok(Some(Err(Errno::new(errno)))),
        Decision::CurrentPath | Decision::OrderedDirectory => Ok(None),
        Decision::Refuse(_) => Err(refusal("unauthenticated-native-query")),
    }
}

/// The pre-effect fence authenticates without executing a native query.
pub(crate) async fn check<G, T>(guest: &mut G, syscall: &Syscall) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    decision(guest, syscall).await.map(|_| ())
}

/// Repeat selection in the accounted handler. Only the private grant permits
/// the new native route; an unproved candidate cannot become plain passthrough.
pub(crate) async fn answer<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    syscall: &Syscall,
) -> Result<Answer, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    match decision(guest, syscall).await? {
        Selection::PermissionProof => Ok(Answer::GrantedNative(
            crate::parallel_permission::prepare(tool, guest, *syscall).await?,
        )),
        Selection::Existing(decision) => match answer_selected(syscall.number(), decision)? {
            Some(value) => Ok(Answer::Value(value)),
            None => Ok(Answer::ExistingNative),
        },
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::parallel_files::TaskRegistrations;
    use crate::types::DetPid;
    use crate::types::FilesId;
    use crate::types::MmId;

    fn owner() -> LeaseOwner {
        let task = DetPid::from_raw(17);
        LeaseOwner {
            thread: task,
            process: task,
            mm: MmId::initial(task),
            files: FilesId::initial(task),
            lifetime: TaskRegistrations::default().register(task, task).unwrap(),
        }
    }

    fn witness() -> PermissionWitness {
        // A possible Linux state: real uid cannot search the parent directory;
        // effective uid owns it and the file. The file gives others read only.
        // These unit facts test selection, not authenticity of kernel capture.
        PermissionWitness {
            path: b"/created".to_vec(),
            base: AccessBase::Absolute,
            creator_ids: [1001, 1002, 1003, 1004],
            requested_mode: 0o744,
            effective_mode: libc::S_IFREG | 0o744,
            owner_ids: [1002, 1004],
            filesystem: 0x0102_1994,
            outcomes: [
                [libc::EACCES; 8],
                [0; 8],
                [
                    0,
                    libc::EACCES,
                    libc::EACCES,
                    libc::EACCES,
                    0,
                    libc::EACCES,
                    libc::EACCES,
                    libc::EACCES,
                ],
                [0; 8],
            ],
        }
    }

    fn query(mode: u32, flags: u32, path: &[u8]) -> Query {
        Query {
            owner: owner(),
            call: AccessCall {
                dirfd: 17,
                path_address: 0x1234,
                mode,
                flags,
            },
            path: path.to_vec(),
            base: Some(AccessBase::Absolute),
            descriptor: None,
        }
    }

    #[test]
    fn regular_permission_candidate_never_grants_plain_passthrough() {
        for reason in ["outside-logical-set", "descriptor-unproven"] {
            let candidate = Decision::Refuse(reason.into());
            assert!(permission_candidate(&candidate));
            assert!(
                answer_selected(Sysno::access, candidate).is_err(),
                "classification alone cannot grant native execution"
            );
        }
        for decision in [
            Decision::CurrentPath,
            Decision::OrderedDirectory,
            Decision::Answer(0),
            Decision::Refuse("outside-existing-native-profile".into()),
            Decision::Refuse("unrecognized-proof-failure".into()),
        ] {
            assert!(
                !permission_candidate(&decision),
                "only the two unproved-object outcomes are candidates"
            );
        }
        assert!(
            select_directory(
                Decision::Refuse("outside-logical-set".into()),
                Err(
                    anyhow::anyhow!("logical-private-directory-mount-root-or-metadata-changed")
                        .into()
                )
            )
            .is_err(),
            "failed directory proof cannot become a regular-file candidate"
        );
    }

    #[test]
    fn ordinary_outside_access_keeps_base_fallback() {
        assert_eq!(
            select_directory(Decision::CurrentPath, Ok(false)).unwrap(),
            Decision::CurrentPath,
            "noncandidate access must preserve the base CurrentPath decision"
        );
    }

    #[test]
    fn noncandidate_queries_keep_the_native_syscall_allowlist_in_both_paths() {
        for number in [Sysno::access, Sysno::faccessat, Sysno::faccessat2] {
            let prior = select_directory(Decision::CurrentPath, Ok(false)).unwrap();
            let checked = retain_native_profile(number, prior);
            if number == Sysno::access {
                assert_eq!(checked, Decision::CurrentPath);
                assert_eq!(
                    answer_selected(number, Decision::CurrentPath).unwrap(),
                    None
                );
            } else {
                assert_eq!(
                    checked,
                    Decision::Refuse("outside-existing-native-profile".into())
                );
                assert_eq!(
                    answer_selected(number, Decision::CurrentPath)
                        .unwrap_err()
                        .to_string(),
                    "logical-owned-file-access-unauthenticated-native-query"
                );
            }
            assert_eq!(
                answer_selected(number, Decision::OrderedDirectory).unwrap(),
                None
            );
        }
    }

    #[test]
    fn noncandidate_queries_do_not_bypass_an_outstanding_lease() {
        for reason in ["outside-logical-set", "descriptor-unproven"] {
            let selected = select_directory(Decision::Refuse(reason.into()), Ok(false)).unwrap();
            assert_eq!(selected, Decision::Refuse(reason.into()));
            assert!(answer_selected(Sysno::access, selected).is_err());
        }
    }

    #[test]
    fn private_directory_failure_never_falls_back_to_current_path() {
        let failed = select_directory(
            Decision::CurrentPath,
            Err(anyhow::anyhow!("logical-private-directory-mount-root-or-metadata-changed").into()),
        );
        assert_eq!(
            failed.as_ref().err().map(ToString::to_string).as_deref(),
            Some("logical-private-directory-mount-root-or-metadata-changed"),
            "failed proof must remain a named refusal"
        );
        assert_eq!(
            select_directory(Decision::Refuse("outside-logical-set".into()), Ok(true)).unwrap(),
            Decision::OrderedDirectory
        );
    }

    #[test]
    fn all_modes_and_flag_combinations_preserve_each_linux_result() {
        let witness = witness();
        for bits in 0..8 {
            let flags = if bits & 1 != 0 { libc::AT_EACCESS } else { 0 }
                | if bits & 2 != 0 {
                    libc::AT_SYMLINK_NOFOLLOW
                } else {
                    0
                }
                | if bits & 4 != 0 {
                    libc::AT_EMPTY_PATH
                } else {
                    0
                };
            for mode in 0..8 {
                let q = query(mode, flags as u32, b"/created");
                let expected = if bits & 1 != 0 { 0 } else { libc::EACCES };
                assert_eq!(
                    witness.answer(&q, false),
                    Some(Decision::Answer(expected)),
                    "path mode={mode} flags={flags:#x}"
                );
                let q = query(mode, flags as u32, b"");
                let expected = if bits & 4 == 0 {
                    libc::ENOENT
                } else if bits & 1 != 0 || mode == 0 || mode == 4 {
                    0
                } else {
                    libc::EACCES
                };
                assert_eq!(
                    witness.answer(&q, true),
                    Some(Decision::Answer(expected)),
                    "empty-fd mode={mode} flags={flags:#x}"
                );
            }
        }
    }

    #[test]
    fn real_credentials_cannot_borrow_effective_or_fd_permission() {
        let witness = witness();
        assert_eq!(
            witness.answer(&query(0, 0, b"/created"), false),
            Some(Decision::Answer(libc::EACCES))
        );
        assert_eq!(
            witness.answer(&query(0, libc::AT_EACCESS as u32, b"/created"), false),
            Some(Decision::Answer(0))
        );
        assert_eq!(
            witness.answer(&query(0, libc::AT_EMPTY_PATH as u32, b""), true),
            Some(Decision::Answer(0))
        );
    }

    #[test]
    fn raw_faccessat_ignores_unused_register_and_ints_truncate() {
        let args = raw_args([
            0x1234_5678_ffff_ff9c,
            0x1234,
            0x8765_4321_0000_0007,
            usize::MAX,
            0,
            0,
        ]);
        let old = AccessCall::parse(Sysno::faccessat, args).unwrap();
        assert_eq!(old.dirfd, libc::AT_FDCWD);
        assert_eq!((old.mode, old.flags, old.args_error()), (7, 0, None));
        let new = AccessCall::parse(Sysno::faccessat2, args).unwrap();
        assert_eq!(new.flags, u32::MAX);
        assert_eq!(new.args_error(), Some(libc::EINVAL));
        let old = AccessCall::parse(Sysno::access, raw_args([0x5678, 4, 99, 99, 0, 0])).unwrap();
        assert_eq!(
            (old.dirfd, old.path_address, old.mode, old.flags),
            (libc::AT_FDCWD, 0x5678, 4, 0)
        );
        assert_eq!(AccessCall::parse(Sysno::read, raw_args([0; 6])), None);
    }

    #[test]
    fn invalid_mode_or_flags_is_einval_before_path_lookup() {
        let witness = witness();
        for mode in [8, 16, u32::MAX] {
            assert_eq!(
                witness.answer(&query(mode, 0, b"/unknown"), false),
                Some(Decision::Answer(libc::EINVAL))
            );
        }
        for flags in [1, 0x8000_0000, KNOWN_FLAGS | 0x80] {
            assert_eq!(
                witness.answer(&query(0, flags, b"/unknown"), false),
                Some(Decision::Answer(libc::EINVAL))
            );
        }
    }

    #[test]
    fn unknown_alias_or_unbound_empty_fd_never_uses_a_witness() {
        let witness = witness();
        assert_eq!(
            witness.answer(&query(0, 0, b"/other/../created"), false),
            None
        );
        assert_eq!(
            witness.answer(&query(0, libc::AT_EMPTY_PATH as u32, b""), false),
            None
        );
        assert_eq!(
            witness.answer(&query(0, 0, b""), false),
            Some(Decision::Answer(libc::ENOENT))
        );
    }

    #[test]
    fn enotdir_requires_the_same_base_and_proved_ancestor_search() {
        let witness = witness();
        assert_eq!(
            witness.answer(&query(0, libc::AT_EACCESS as u32, b"/created/child"), false),
            Some(Decision::Answer(libc::ENOTDIR))
        );
        assert_eq!(witness.answer(&query(0, 0, b"/created/child"), false), None);
        assert_eq!(
            witness.answer(&query(0, libc::AT_EACCESS as u32, b"/created-other"), false),
            None
        );
        let mut q = query(0, libc::AT_EACCESS as u32, b"/created/child");
        q.base = Some(AccessBase::Cwd);
        assert_eq!(witness.answer(&q, false), None);
    }

    #[test]
    fn relative_directory_rebinding_does_not_match() {
        let mut witness = witness();
        let id = OpenFileId::new(owner().thread, 1);
        witness.path = b"created".to_vec();
        witness.base = AccessBase::Directory(id);
        let mut q = query(0, libc::AT_EACCESS as u32, b"created");
        q.base = Some(AccessBase::Directory(id));
        assert_eq!(witness.answer(&q, false), Some(Decision::Answer(0)));
        q.base = Some(AccessBase::Directory(OpenFileId::new(owner().thread, 2)));
        assert_eq!(witness.answer(&q, false), None);
    }
}

#[cfg(test)]
pub(crate) fn registry_test_witness() -> PermissionWitness {
    PermissionWitness {
        path: b"/created".to_vec(),
        base: AccessBase::Absolute,
        creator_ids: [1000; 4],
        requested_mode: 0o600,
        effective_mode: libc::S_IFREG | 0o600,
        owner_ids: [1000; 2],
        filesystem: 0x0102_1994,
        outcomes: [[
            0,
            libc::EACCES,
            0,
            libc::EACCES,
            0,
            libc::EACCES,
            0,
            libc::EACCES,
        ]; 4],
    }
}
