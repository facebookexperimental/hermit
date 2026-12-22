/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use reverie::Errno;
#[cfg(target_arch = "x86_64")]
use reverie::RdtscResult;
use reverie::syscalls::AddrMut;
use reverie::syscalls::PollFd;
use reverie::syscalls::StatBuf;
use reverie::syscalls::StatxBuf;
use reverie::syscalls::Syscall;
use reverie::syscalls::Timespec;
use reverie::syscalls::Timeval;
use reverie::syscalls::Timezone;
use reverie::syscalls::ioctl;
use serde::Deserialize;
use serde::Serialize;

const SIOCETHTOOL: usize = 0x8946;

/// Returns the stable error used for legacy ioctls whose nested output cannot
/// be represented by the currently pinned Reverie decoder.
pub fn deterministic_ioctl_error(request: &ioctl::Request<'_>) -> Option<Errno> {
    match request {
        // SIOCETHTOOL stores its output behind the data pointer nested in an
        // ifreq. Treating it as an opaque request would lose guest-visible
        // memory updates, so reject it identically during record and replay.
        ioctl::Request::SIOCETHTOOL(_) | ioctl::Request::Other(SIOCETHTOOL, _) => {
            Some(Errno::ENODEV)
        }
        _ => None,
    }
}

/// Whether `request` is an ioctl Reverie decodes that only reads its
/// argument, so recording keeps its status alone and replay returns it: the
/// asynchronous-I/O controls `FIOASYNC`, `FIOSETOWN` and `SIOCSPGRP`. Reverie's
/// output reader has no arm for them (`ioctl::Request::read_output` and
/// `direction` panic), so a recording that reached one stopped Hermit
/// (<https://github.com/facebookexperimental/hermit/issues/605>).
pub fn ioctl_status_only(request: &ioctl::Request<'_>) -> bool {
    matches!(
        request,
        ioctl::Request::FIOASYNC(_) | ioctl::Request::FIOSETOWN(_) | ioctl::Request::SIOCSPGRP(_)
    )
}

/// The `int` an ioctl Reverie decodes writes back through its argument, for
/// the requests its output reader has no arm for: `TIOCGETD` (a terminal's
/// line discipline) and the owner queries `FIOGETOWN` and `SIOCGPGRP`.
/// Recording keeps the status and, on success, those bytes, and replay
/// writes them back, as for `fcntl_output`. `None` for any other request;
/// `Some(None)` for a null argument.
pub fn ioctl_int_output(request: &ioctl::Request<'_>) -> Option<Option<AddrMut<'static, u8>>> {
    let address = match request {
        ioctl::Request::TIOCGETD(address)
        | ioctl::Request::FIOGETOWN(address)
        | ioctl::Request::SIOCGPGRP(address) => address.map(|address| address.as_raw()),
        _ => return None,
    };
    Some(address.and_then(AddrMut::from_raw))
}

/// The size of the `int` [`ioctl_int_output`] names.
pub const IOCTL_INT_OUTPUT_SIZE: usize = std::mem::size_of::<libc::c_int>();

// TODO-HUMAN-REVIEW(PR-3601)
/// Returns the output buffer and its size for an xattr query (`getxattr`,
/// `lgetxattr`, `fgetxattr` and the `listxattr` family), or `None` for any
/// other syscall. A zero size only asks for the length the value needs: the
/// kernel copies nothing out and returns that length.
pub fn xattr_query_output(syscall: &Syscall) -> Option<(Option<AddrMut<'_, u8>>, usize)> {
    match syscall {
        Syscall::Getxattr(call) => Some((call.value().map(|a| a.cast()), call.size())),
        Syscall::Lgetxattr(call) => Some((call.value().map(|a| a.cast()), call.size())),
        Syscall::Fgetxattr(call) => Some((call.value().map(|a| a.cast()), call.size())),
        Syscall::Listxattr(call) => Some((call.list().map(|a| a.cast()), call.size())),
        Syscall::Llistxattr(call) => Some((call.list().map(|a| a.cast()), call.size())),
        Syscall::Flistxattr(call) => Some((call.list().map(|a| a.cast()), call.size())),
        _ => None,
    }
}

/// Returns the output buffer and its size for an `fcntl` command that writes a
/// result through its argument instead of returning it: `F_GETOWN_EX`, the
/// record-lock queries `F_GETLK`, `F_GETLK64` and `F_OFD_GETLK`, and the
/// write-hint queries. Recording keeps those bytes, and replay writes them
/// back; returning only the recorded status would leave the guest's struct as
/// it was (<https://github.com/rrnewton/hermit/issues/2289>). glibc implements
/// `fcntl(F_GETOWN)` with `F_GETOWN_EX`, so this also covers `F_GETOWN`.
pub fn fcntl_output(
    call: &reverie::syscalls::Fcntl,
) -> Option<(Option<AddrMut<'static, u8>>, usize)> {
    use reverie::syscalls::FcntlCmd;
    let out = |addr: Option<usize>, len: usize| Some((addr.and_then(AddrMut::from_raw), len));
    match call.cmd() {
        // `struct f_owner_ex { int type; pid_t pid; }`.
        FcntlCmd::F_GETOWN_EX(addr) => out(
            addr.map(|a| a.as_raw()),
            std::mem::size_of::<[libc::c_int; 2]>(),
        ),
        FcntlCmd::F_GETLK(addr) | FcntlCmd::F_OFD_GETLK(addr) => {
            out(addr.map(|a| a.as_raw()), std::mem::size_of::<libc::flock>())
        }
        FcntlCmd::F_GETLK64(addr) => out(
            addr.map(|a| a.as_raw()),
            std::mem::size_of::<libc::flock64>(),
        ),
        FcntlCmd::F_GET_RW_HINT(addr) | FcntlCmd::F_GET_FILE_RW_HINT(addr) => {
            out(addr.map(|a| a.as_raw()), std::mem::size_of::<u64>())
        }
        _ => None,
    }
}

/// An event. This contains everything needed to verify and reproduce the
/// execution of a syscall.
#[derive(Debug, Serialize, Deserialize)]
pub struct Event {
    /// The event that we use to reconstruct the outputs of the original syscall.
    /// This is `Some` if need to record this syscall. If the syscall is already
    /// deterministic, then this is `None`.
    ///
    /// If a recorded syscall failed, then this is `Some(Err(Errno))`. That is,
    /// the failure should be reproduced during replay.
    pub event: Result<SyscallEvent, Errno>,
}

/// A `SyscallEvent` contains all the necessary information to replay a system
/// call.
///
/// Note that we only need a small amount of information to replay a syscall. The
/// only side effects observable by the user are:
///  1. Mutable pointers
///  2. Return values.
///
/// No registers are modified by the kernel except for `rax` (the return value).
/// Therefore, registers themselves do not need to be recorded since they are
/// strictly inputs. However, any arguments that are pointers that point to
/// mutable data expected to be modified by the kernel need to be recorded. If
/// this rule is applied uniformly for all syscalls, then we should be able to
/// implement full record and replay.
#[derive(Debug, Serialize, Deserialize)]
pub enum SyscallEvent {
    Bytes(Vec<u8>),
    /// The flattened output bytes of a vectored read (`readv`/`preadv`/
    /// `preadv2`). The bytes are stored contiguously in read order; on replay
    /// they are scattered back across the guest's `iovec` buffers. The length of
    /// the vector is exactly the return value of the syscall.
    Readv(Vec<u8>),
    Write(i64),
    Mmap(MmapEvent),
    Recvmsg(RecvmsgEvent),
    /// A syscall whose only value we care about is the return value. For many
    /// syscalls, this is often the only output of the syscall and thus it is the
    /// only piece of information that needs to be recorded.
    Return(i64),
    Stat(StatEvent),
    Statfs(Vec<u8>),
    Statx(StatxBuf),
    /// x86 only: aarch64 has no `rdtsc`, so its recordings number every later
    /// variant one lower, and a recording made on one architecture does not
    /// decode on the other. Recordings do not yet carry their architecture, so
    /// nothing refuses such a replay by name.
    #[cfg(target_arch = "x86_64")]
    Rdtsc(RdtscResult),
    Ioctl(ioctl::Output),
    Timespec(TimespecEvent),
    Timeofday((Timeval, Timezone)),
    Poll(PollEvent),
    SockOpt(SockOptEvent),
    EpollWait(EpollWaitEvent),
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#662): Audit the replay filesystem event schema.
    Open(OpenEvent),
    /// Result of `mkdir`/`mkdirat` plus the physical side effect replay must
    /// reconstruct when the recorded call found an existing directory.
    Mkdir(MkdirEvent),
    // TODO-HUMAN-REVIEW(#557): Audit the V2 record/replay event schema.
    WriteV2(WriteEvent),
    ReadV2(ReadEvent),
    ReadvV2(ReadEvent),
    FtruncateV2(FtruncateEvent),
    /// Destination length after a successful clone ioctl.
    FileClone(FileCloneEvent),
    /// A successful exec and the executable images required immediately before
    /// replaying it. Failed execs use the enclosing [`Event::event`] error.
    Exec(ExecEvent),
    /// The result and mutable output fields of a raw `ppoll` call.
    Ppoll(PpollEvent),
    /// The result and mutable output fields of a raw `select` or `pselect6`
    /// call.
    Select(SelectEvent),
    /// The result of a guest-semantic `madvise` and the file-backed contents
    /// replay must restore over its anonymous replacement mappings.
    Madvise(MadviseEvent),
    /// The outcome and peer-address copy-out of an `accept4` that the kernel
    /// completed.
    Accept(AcceptEvent),
    /// What a `sendfile` copied and where its input stopped, with its output
    /// side recorded as a write's is
    /// (<https://github.com/rrnewton/hermit/issues/4416>).
    Sendfile(SendfileEvent),
    // Appended, never inserted: bincode numbers variants by position, so a
    // variant placed among the ones above would renumber every later event
    // in recordings and fixtures written before it.
    // AUTONOMOUS-BOT-IMPLEMENTED (6805): recorded passthrough
    // file-content effects.
    Truncate(TruncateEvent),
    Fallocate(FallocateEvent),
    /// A recorded open with the regular file's identity. The recorder
    /// writes this form for every open and replay accepts only it;
    /// [`Self::Open`] stays as the pre-identity form so streams written
    /// before it still decode as the format they were written in. That
    /// decodability doesn't admit an old recording: the exact record
    /// version gate refuses one before any stream is opened.
    OpenV2(OpenEventV2),
}

/// Recorded result and effects of `sendfile`. Replay applies them rather than
/// running the copy again: its descriptors need not name the recorded files.
#[derive(Debug, Serialize, Deserialize)]
pub struct SendfileEvent {
    /// The bytes copied.
    pub bytes: Vec<u8>,
    /// The value the kernel left in the guest's offset argument, when it
    /// passed one; otherwise the copy moved the input's position.
    pub offset_after: Option<i64>,
    /// The copy's result and output side, as a write of `bytes` to the output
    /// descriptor records them.
    pub write: WriteEvent,
    /// Whether the guest's offset argument was read-only, so Linux made the
    /// copy and then failed writing the final offset back: the call returns
    /// EFAULT whatever the copy returned, and the argument is unchanged.
    pub offset_fault: bool,
}

/// Recorded output and signal side effects of a read syscall.
// TODO-HUMAN-REVIEW(#557): Audit the recorded signalfd side-effect API.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReadEvent {
    /// Bytes returned to the guest.
    pub bytes: Vec<u8>,
    /// Number of pending SIGPIPE instances consumed by this signalfd read.
    pub consumed_sigpipe_count: u64,
    /// Kernel object whose state must advance during replay.
    pub replay_fd_kind: ReplayFdKind,
}

/// Recorded result and side effects of a write-family syscall.
// TODO-HUMAN-REVIEW(#557): Audit the recorded output and SIGPIPE API.
#[derive(Debug, Serialize, Deserialize)]
pub struct WriteEvent {
    pub result: Result<i64, Errno>,
    /// Original captured output stream aliased by the descriptor, if any.
    pub output_fd: Option<i32>,
    /// Byte offset used when the captured output endpoint is a regular file.
    pub output_offset: Option<i64>,
    /// Whether the write advances the captured open-file description offset.
    pub advances_output_offset: bool,
    /// Whether the kernel generated SIGPIPE together with EPIPE.
    pub generated_sigpipe: bool,
    /// Kernel object whose state must advance during replay.
    pub replay_fd_kind: ReplayFdKind,
    /// Offset at which a regular-file write began.
    pub replay_file_offset: Option<i64>,
    /// Whether the regular-file write advanced its open-file description.
    pub replay_file_advances_offset: bool,
}

/// Recorded result and file-content effect of pathname
/// `truncate` (6805): replay truncates the shared backing of the
/// recorded file, not only the disposable-root pathname.
#[derive(Debug, Serialize, Deserialize)]
pub struct TruncateEvent {
    /// Recorded syscall result.
    pub result: Result<i64, Errno>,
    /// The truncated regular file's identity (`stat` device and
    /// inode), when the recorder could name it.
    pub file_id: Option<(u64, u64)>,
    /// Requested file length.
    pub length: libc::off_t,
}

/// Recorded result and file/output effects of `fallocate`
/// (6805): the write-side classification of its descriptor, as a
/// write's is recorded, so replay can route the extent effect to
/// the shared backing or the captured output endpoint.
#[derive(Debug, Serialize, Deserialize)]
pub struct FallocateEvent {
    pub write: WriteEvent,
}

/// Recorded result and captured-output side effect of ftruncate.
// TODO-HUMAN-REVIEW(#557): Audit the recorded ftruncate side-effect API.
#[derive(Debug, Serialize, Deserialize)]
pub struct FtruncateEvent {
    /// Recorded syscall result.
    pub result: Result<i64, Errno>,
    /// Original captured output stream aliased by the descriptor, if any.
    pub output_fd: Option<i32>,
    /// Requested file length.
    pub length: libc::off_t,
    /// Whether the target was a regular file during recording.
    pub replay_regular_file: bool,
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(#662): Audit descriptor-kind replay side effects.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReplayFdKind {
    None,
    Eventfd,
    RegularFile,
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(#662): Audit physical-open replay policy.
#[derive(Debug, Serialize, Deserialize)]
pub struct OpenEvent {
    /// Recorded syscall result.
    pub result: Result<i64, Errno>,
    /// Which filesystem object must exist physically during replay.
    pub materialize: OpenMaterialization,
}

/// A recorded open as the current recorder writes it: [`OpenEvent`]
/// beside the regular file's identity. It's a new appended variant
/// rather than a field on `OpenEvent`, because bincode reads a struct's
/// fields by position and a third field would consume the next event's
/// bytes in a stream written before it.
#[derive(Debug, Serialize, Deserialize)]
pub struct OpenEventV2 {
    /// Recorded syscall result.
    pub result: Result<i64, Errno>,
    /// Which filesystem object must exist physically during replay.
    pub materialize: OpenMaterialization,
    /// The recorded regular file's identity (`stat` device and
    /// inode), for a successful open of one. Independent opens of
    /// the same file carry the same identity, so replay can bind
    /// every placeholder descriptor of the file to the one shared
    /// backing its mappings use, instead of only the descriptor a
    /// mapping was made through (6805 Astra B2).
    pub file_id: Option<(u64, u64)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum OpenMaterialization {
    None,
    RegularFile,
    Directory,
}

/// Recorded result and replay-side materialization policy for `mkdir` and
/// `mkdirat`.
#[derive(Debug, Serialize, Deserialize)]
pub struct MkdirEvent {
    /// Recorded syscall result returned unchanged to the replayed guest.
    pub result: Result<i64, Errno>,
    /// True only when an `EEXIST` result was caused by a directory at the final
    /// path component (not by a regular file or symlink).
    pub existing_directory: bool,
}

/// A successful `execve`/`execveat` attempt. The event is written only from the
/// post-exec callback, so its presence is proof that Linux replaced the image.
#[derive(Debug, Serialize, Deserialize)]
pub struct ExecEvent {
    pub request: ExecRequest,
    pub executable: ExecImage,
    pub target: ExecTarget,
    pub dependencies: Vec<ExecDependency>,
}

/// Raw pathname bytes and lookup context supplied to `execveat`. Detcore
/// canonicalizes `execve` into this form before the recorder sees it.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecRequest {
    pub dirfd: libc::c_int,
    pub path: Vec<u8>,
    pub flags: libc::c_int,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExecImage {
    pub digest: detcore::Digest,
    pub mode: u32,
}

/// Guest-visible state of a descriptor used as an executable object. Replay
/// restores this descriptor from the recorded image before asking Linux to
/// resolve an `AT_EMPTY_PATH` or procfs-fd exec request.
#[derive(Debug, Serialize, Deserialize)]
pub struct ExecDescriptor {
    /// Descriptor named by the exec request.
    pub target_fd: libc::c_int,
    pub status_flags: libc::c_int,
    pub offset: Option<libc::off_t>,
    /// Every descriptor that shared the target's open-file description before
    /// exec. `FD_CLOEXEC` belongs to each descriptor rather than the shared
    /// open-file description, so it is captured per alias.
    pub aliases: Vec<ExecDescriptorAlias>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExecDescriptorAlias {
    pub fd: libc::c_int,
    pub descriptor_flags: libc::c_int,
}

/// How the main target is reconstructed. Ordinary paths are materialized using
/// their recorded symlink topology. Procfs/fd magic links and `AT_EMPTY_PATH`
/// must already resolve to the recorded live object and are verified instead.
#[derive(Debug, Serialize, Deserialize)]
pub enum ExecTarget {
    Materialize(ExecMaterialization),
    VerifyLive,
    RestoreDescriptor(ExecDescriptor),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExecMaterialization {
    pub base: ExecMaterializationBase,
    pub path: Vec<u8>,
    pub symlinks: Vec<crate::record_replay_path::ResolvedSymlink>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum ExecMaterializationBase {
    Root,
    Cwd,
    DirectoryFd(libc::c_int),
}

/// A shebang or ELF interpreter required by the recorded image.
#[derive(Debug, Serialize, Deserialize)]
pub struct ExecDependency {
    pub base: ExecMaterializationBase,
    pub path: Vec<u8>,
    pub image: ExecImage,
    pub symlinks: Vec<crate::record_replay_path::ResolvedSymlink>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileCloneEvent {
    /// Final logical destination length.
    pub length: u64,
    /// Destination offset where the recorded source image begins.
    pub destination_offset: u64,
    /// Logical length of the cloned source range.
    pub replacement_length: u64,
    /// Whether the clone replaces the complete destination image.
    pub truncate_destination: bool,
    /// Recorded representation of the final destination image.
    pub image: FileCloneImage,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum FileCloneImage {
    /// Allocated data extents stored directly in the event stream.
    Extents(Vec<FileExtent>),
    /// Path relative to the recording data directory for a streamed snapshot.
    Sidecar(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileExtent {
    /// Byte offset of this extent.
    pub offset: u64,
    /// Extent contents.
    pub bytes: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MmapEvent {
    /// The address where the memory shall be mapped.
    pub addr: usize,
    /// The contents of the memory map. Note that this may be less than the
    /// requested `length`.
    ///
    /// Encoded as a byte string. bincode writes a byte string exactly as it
    /// writes a byte sequence (a u64 length, then the bytes), so recordings are
    /// unchanged, but it reads a byte string with one read for the whole
    /// buffer, where serde's sequence form reads one byte per call: the verify
    /// replay of a run spent most of its decoding time there.
    #[serde(with = "serde_bytes")]
    pub buf: Vec<u8>,
    /// For a `MAP_SHARED` mapping, the file it maps and where, so that replay
    /// makes the mappings of one file share memory as they did here.
    pub shared: Option<SharedMapping>,
}
/// The file a `MAP_SHARED` mapping maps, by its identity during recording,
/// the mapping's offset in it, and the access mode of the descriptor it was
/// mapped through. For a mapping of `/dev/zero` the file is the new shmem
/// object Linux made for that mapping (`shmem_zero_setup`), as
/// `/proc/<tid>/maps` names it, so no other mapping shares it but the
/// mapping's copies in forked children. Recording refuses a mapping of that
/// object's own file (`/proc/<pid>/map_files`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedMapping {
    /// `st_dev` of the mapped file.
    pub device: u64,
    /// `st_ino` of the mapped file.
    pub inode: u64,
    /// Offset of the mapping in the file.
    pub offset: u64,
    /// The mapped descriptor's access mode (`O_RDONLY`, `O_WRONLY` or
    /// `O_RDWR`), from its file status flags: replay opens the file's backing
    /// with it, so a later `mprotect` is allowed or refused as it was.
    pub access: i32,
}

/// Recorded outcome of a guest-semantic `madvise`.
///
/// Replay maps recorded files as anonymous memory, so advice whose effect
/// depends on the backing store cannot simply run live.
#[derive(Debug, Serialize, Deserialize)]
pub struct MadviseEvent {
    pub result: Result<i64, Errno>,
    /// Length of the prefix of the advised range that replay applies live.
    /// It is shorter than the guest's length when Linux stopped at a
    /// file-backed mapping that replay represents anonymously.
    pub live_len: usize,
    /// File-backed contents observed after the call, which replay writes
    /// over the zero pages its anonymous mappings expose.
    pub refills: Vec<MadviseRefill>,
}

/// Contents of one file-backed range after a recorded `madvise`.
#[derive(Debug, Serialize, Deserialize)]
pub struct MadviseRefill {
    pub addr: usize,
    pub bytes: Vec<u8>,
    /// `PROT_*` bits of the mapping, restored after replay writes the bytes.
    pub prot: i32,
}

/// The guest-visible outputs of an `accept` or `accept4` that the kernel
/// completed.
///
/// Linux takes the connection off the queue before it copies the peer address
/// out, so the copy-out can still fail with `EFAULT` or `EINVAL` after memory
/// has changed. Such a call is recorded here with its error and the writes that
/// preceded it; a call that failed before the kernel accepted anything is
/// recorded as a plain error event.
#[derive(Debug, Serialize, Deserialize)]
pub struct AcceptEvent {
    /// The descriptor number of the accepted connection, or the error the
    /// address copy-out returned, in which case no descriptor was installed.
    pub result: Result<i32, Errno>,
    /// The prefix of the peer address written to the guest's buffer. It is
    /// shorter than the truncated address when the copy-out faulted, and empty
    /// when the guest passed no address buffer.
    pub addr: Vec<u8>,
    /// The full address length written back through `addrlen`, or `None` when
    /// nothing was written there.
    pub addr_len: Option<libc::socklen_t>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RecvmsgEvent {
    pub result: i64,
    pub iovs: Vec<Vec<u8>>,
    pub name: Vec<u8>,
    pub name_len: libc::socklen_t,
    pub control: Vec<u8>,
    pub control_len: usize,
    pub flags: libc::c_int,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct StatEvent {
    #[serde(with = "StatBuf")]
    pub statbuf: libc::stat,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct TimespecEvent {
    pub timespec: Timespec,
}

/// Records every guest-visible output of a raw `poll` call.
#[derive(Serialize, Deserialize, Debug)]
pub struct PollEvent {
    /// The exact return value or errno observed while recording.
    pub result: Result<i64, Errno>,

    /// Whether the guest supplied a non-null pollfd pointer.
    pub fds_pointer_present: bool,

    /// The post-kernel pollfd output. Successful calls contain the complete
    /// array. An EFAULT may contain only the readable prefix because Linux can
    /// fault after writing earlier `revents` entries.
    pub fds: Option<Vec<PollFd>>,
}

/// A `poll` that a signal ended in the kernel with `ERESTART_RESTARTBLOCK`: its
/// pollfd array and length. With no handler to run, Linux restarts such a poll
/// through the guest's own `restart_syscall` (`do_restart_poll`), which writes
/// the array's `revents` and returns as the poll would. The recorder runs that
/// `restart_syscall` in place and records its outputs as a [`PollEvent`];
/// replay serves them back. Each thread keeps one until its next syscall.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InterruptedPoll {
    /// The guest's pollfd array address, 0 for none.
    pub fds: u64,
    /// Its length.
    pub nfds: u64,
}

impl InterruptedPoll {
    /// The poll `fds`/`nfds` ended with `result`, if a signal ended it in the
    /// kernel with `ERESTART_RESTARTBLOCK`.
    pub fn after(
        fds: Option<AddrMut<'_, PollFd>>,
        nfds: u64,
        result: &Result<i64, Errno>,
    ) -> Option<Self> {
        matches!(result, Err(Errno::ERESTART_RESTARTBLOCK)).then(|| Self {
            fds: fds.map_or(0, |fds| fds.as_raw() as u64),
            nfds,
        })
    }

    /// Whether `syscall` is the kernel's restart of this poll: a
    /// `restart_syscall` whose argument registers still hold the poll's
    /// array and length, as Linux leaves them when it restarts a call.
    pub fn restarted_by(&self, syscall: &Syscall) -> bool {
        use reverie::syscalls::SyscallInfo;
        let (number, args) = syscall.into_parts();
        number == reverie::syscalls::Sysno::restart_syscall
            && args.arg0 as u64 == self.fds
            && args.arg1 as u64 == self.nfds
    }

    /// The pollfd array address.
    pub fn fds_address(&self) -> Option<AddrMut<'static, PollFd>> {
        AddrMut::from_raw(self.fds as usize)
    }
}

/// Records every guest-visible output of a raw `ppoll` call.
///
/// Unlike `poll`, Linux treats the timeout as an in-out parameter. The pollfd
/// and timeout copyouts are independent of the return value. Linux writes
/// `revents` before attempting the remaining-time copyout and preserves the
/// syscall result when that later write faults. Keep both output snapshots
/// alongside the nested result so replay can restore the writes in kernel order
/// before returning either success or the error.
#[derive(Serialize, Deserialize, Debug)]
pub struct PpollEvent {
    /// The exact return value or errno observed while recording.
    pub result: Result<i64, Errno>,

    /// Whether the guest supplied a non-null pollfd pointer.
    pub fds_pointer_present: bool,

    /// Complete output on success or the readable output prefix on EFAULT.
    pub fds: Option<Vec<PollFd>>,

    /// Whether the guest supplied a non-null raw timeout pointer.
    pub timeout_pointer_present: bool,

    /// The exact remaining timeout after the kernel call. Raw `ppoll` mutates
    /// this continuously; replay must restore the captured value without
    /// rounding, freezing, or synthesizing it.
    pub timeout: Option<Timespec>,
}

/// Records every guest-visible output of a raw `select` or `pselect6` call.
///
/// Linux copies the three descriptor sets out only when the call succeeds, or
/// partially before an EFAULT. It may then write the remaining time into a
/// non-null timeout (a `struct timeval` for `select`, a `struct timespec` for
/// `pselect6`); the recorder keeps the post-call bytes whether or not it did.
/// Replay restores the writes in that order before returning the recorded
/// result.
#[derive(Serialize, Deserialize, Debug)]
pub struct SelectEvent {
    /// The exact return value or errno observed while recording.
    pub result: Result<i64, Errno>,

    /// Post-kernel bytes of the read, write and exception sets, in argument
    /// order. Each holds the readable prefix of the set's `FDS_BYTES(nfds)`
    /// range, with `nfds` clamped to the guest's descriptor table, or `None`
    /// when the pointer was null or the kernel did not copy the sets out.
    pub fd_sets: [Option<Vec<u8>>; 3],

    /// Post-kernel bytes of the timeout, when its pointer was non-null and
    /// readable. Replay restores them exactly, without rounding or freezing.
    pub timeout: Option<Vec<u8>>,
}

/// Bytes Linux copies in and out for each descriptor set of `nfds` bits:
/// whole `long`s, as `FDS_BYTES` in fs/select.c.
pub fn fd_set_bytes(nfds: i32) -> usize {
    const LONG_BYTES: usize = std::mem::size_of::<libc::c_long>();
    usize::try_from(nfds).map_or(0, |nfds| nfds.div_ceil(8 * LONG_BYTES) * LONG_BYTES)
}

#[derive(Serialize, Deserialize, Debug)]
pub struct EpollWaitEvent {
    /// Raw initialized epoll_event bytes returned by the kernel.
    pub events: Vec<u8>,
    /// The number of initialized events in the buffer.
    pub updated: usize,
    /// Whether replay must wait on the guest-created kernel epoll set.
    pub replay_kernel_side_effect: bool,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SockOptEvent {
    /// The (possibly truncated) value.
    pub value: Vec<u8>,

    /// The length of the value. If this is the same as `value.len()`, then
    /// no truncation of the value occurred.
    pub length: libc::socklen_t,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a poll a signal ended with `ERESTART_RESTARTBLOCK` is kept, and
    /// only a `restart_syscall` that still names its array and length is its
    /// restart.
    #[test]
    fn only_a_restart_naming_an_interrupted_poll_restarts_it() {
        use reverie::syscalls::SyscallArgs;
        use reverie::syscalls::Sysno;
        let fds = AddrMut::<PollFd>::from_raw(0x7000);
        assert_eq!(InterruptedPoll::after(fds, 2, &Ok(1)), None);
        assert_eq!(InterruptedPoll::after(fds, 2, &Err(Errno::EINTR)), None);
        let poll = InterruptedPoll::after(fds, 2, &Err(Errno::ERESTART_RESTARTBLOCK))
            .expect("an interrupted poll is kept");
        assert_eq!(
            poll,
            InterruptedPoll {
                fds: 0x7000,
                nfds: 2
            }
        );
        assert_eq!(poll.fds_address().map(|fds| fds.as_raw()), Some(0x7000));
        let call = |number, fds, nfds| {
            Syscall::from_raw(number, SyscallArgs::new(fds, nfds, 300, 0, 0, 0))
        };
        assert!(poll.restarted_by(&call(Sysno::restart_syscall, 0x7000, 2)));
        assert!(!poll.restarted_by(&call(Sysno::restart_syscall, 0x7000, 3)));
        assert!(!poll.restarted_by(&call(Sysno::restart_syscall, 0x8000, 2)));
        assert!(!poll.restarted_by(&call(Sysno::poll, 0x7000, 2)));
        // A poll of no array keeps 0 for it.
        let none = InterruptedPoll::after(None, 0, &Err(Errno::ERESTART_RESTARTBLOCK))
            .expect("an interrupted poll is kept");
        assert!(none.restarted_by(&call(Sysno::restart_syscall, 0, 0)));
        assert_eq!(none.fds_address(), None);
    }

    #[test]
    fn siocethtool_has_a_deterministic_error() {
        let request = ioctl::Request::SIOCETHTOOL(None);

        assert_eq!(deterministic_ioctl_error(&request), Some(Errno::ENODEV));

        let legacy_request = ioctl::Request::Other(SIOCETHTOOL, 0x1234);
        assert_eq!(
            deterministic_ioctl_error(&legacy_request),
            Some(Errno::ENODEV)
        );
    }

    #[test]
    fn neighboring_unknown_ioctl_is_not_rejected() {
        let request = ioctl::Request::Other(SIOCETHTOOL - 1, 0x1234);

        assert_eq!(deterministic_ioctl_error(&request), None);
    }

    /// The asynchronous-I/O controls record their status alone; TIOCGETD and
    /// the owner queries record the int they write; every other request is
    /// neither. Each of these requests decodes from its raw number as the
    /// typed request named here.
    #[test]
    fn async_io_ioctls_record_their_status_or_their_int() {
        let at = 0x7000_usize;
        for (raw, status_only, int_output) in [
            (0x5452, true, false),       // FIOASYNC
            (0x8901, true, false),       // FIOSETOWN
            (0x8902, true, false),       // SIOCSPGRP
            (0x5424, false, true),       // TIOCGETD
            (0x8903, false, true),       // FIOGETOWN
            (0x8904, false, true),       // SIOCGPGRP
            (0x5401, false, false),      // TCGETS
            (0x5421, false, false),      // FIONBIO
            (0x8004_54cf, false, false), // TUNGETFEATURES
        ] {
            let request = ioctl::Request::from_raw(raw, at);
            assert!(
                !matches!(request, ioctl::Request::Other(..)) || raw == 0x8004_54cf,
                "{raw:#x} decodes as {request:?}"
            );
            assert_eq!(ioctl_status_only(&request), status_only, "{request:?}");
            assert_eq!(
                ioctl_int_output(&request).map(|address| address.map(|a| a.as_raw())),
                int_output.then_some(Some(at)),
                "{request:?}"
            );
        }
        assert!(
            matches!(
                ioctl_int_output(&ioctl::Request::TIOCGETD(None)),
                Some(None)
            ),
            "a null argument"
        );
    }

    /// Variants a recording can already hold keep their bincode numbers,
    /// and an open written before file identities keeps its exact bytes:
    /// the passthrough and open-with-identity forms are appended, so a
    /// stream like `testdata/mmap_one_file.stream` decodes and re-encodes
    /// unchanged. The exact record version gate, not this decoder, is what
    /// refuses an old recording.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn new_events_are_appended_and_the_old_open_keeps_its_bytes() {
        let discriminant = |event: &Event| {
            let encoded = bincode::serde::encode_to_vec(event, bincode::config::legacy()).unwrap();
            u32::from_le_bytes(encoded[4..8].try_into().unwrap())
        };
        let open = Event {
            event: Ok(SyscallEvent::Open(OpenEvent {
                result: Ok(3),
                materialize: OpenMaterialization::RegularFile,
            })),
        };
        assert_eq!(discriminant(&open), 16);
        let encoded = bincode::serde::encode_to_vec(&open, bincode::config::legacy()).unwrap();
        let (decoded, consumed): (Event, usize) =
            bincode::serde::decode_from_slice(&encoded, bincode::config::legacy()).unwrap();
        assert_eq!(consumed, encoded.len());
        assert!(matches!(
            decoded.event,
            Ok(SyscallEvent::Open(OpenEvent {
                result: Ok(3),
                materialize: OpenMaterialization::RegularFile,
            }))
        ));
        for (event, expected) in [
            (
                Event {
                    event: Ok(SyscallEvent::Truncate(TruncateEvent {
                        result: Ok(0),
                        file_id: Some((7, 11)),
                        length: 5,
                    })),
                },
                29,
            ),
            (
                Event {
                    event: Ok(SyscallEvent::Fallocate(FallocateEvent {
                        write: WriteEvent {
                            result: Ok(0),
                            output_fd: None,
                            output_offset: None,
                            advances_output_offset: false,
                            generated_sigpipe: false,
                            replay_fd_kind: ReplayFdKind::RegularFile,
                            replay_file_offset: None,
                            replay_file_advances_offset: false,
                        },
                    })),
                },
                30,
            ),
            (
                Event {
                    event: Ok(SyscallEvent::OpenV2(OpenEventV2 {
                        result: Ok(3),
                        materialize: OpenMaterialization::RegularFile,
                        file_id: Some((7, 11)),
                    })),
                },
                31,
            ),
        ] {
            assert_eq!(discriminant(&event), expected);
        }
    }

    #[test]
    fn mkdir_event_schema_preserves_directory_classification() {
        let events = vec![
            Event {
                event: Ok(SyscallEvent::Mkdir(MkdirEvent {
                    result: Err(Errno::EEXIST),
                    existing_directory: true,
                })),
            },
            Event {
                event: Ok(SyscallEvent::Mkdir(MkdirEvent {
                    result: Err(Errno::ENOENT),
                    existing_directory: false,
                })),
            },
        ];
        let encoded = bincode::serde::encode_to_vec(&events, bincode::config::legacy()).unwrap();
        let (decoded, consumed): (Vec<Event>, usize) =
            bincode::serde::decode_from_slice(&encoded, bincode::config::legacy()).unwrap();

        assert_eq!(consumed, encoded.len());
        let [first, second] = decoded.as_slice() else {
            panic!("unexpected mkdir event count")
        };
        assert!(matches!(
            &first.event,
            Ok(SyscallEvent::Mkdir(MkdirEvent {
                result: Err(Errno::EEXIST),
                existing_directory: true,
            }))
        ));
        assert!(matches!(
            &second.event,
            Ok(SyscallEvent::Mkdir(MkdirEvent {
                result: Err(Errno::ENOENT),
                existing_directory: false,
            }))
        ));
    }

    #[test]
    fn exec_event_schema_preserves_non_utf8_paths_and_topology() {
        let event = Event {
            event: Ok(SyscallEvent::Exec(ExecEvent {
                request: ExecRequest {
                    dirfd: libc::AT_FDCWD,
                    path: b"relative/\xff-program".to_vec(),
                    flags: 0,
                },
                executable: ExecImage {
                    digest: detcore::Digest::new(b"program"),
                    mode: 0o751,
                },
                target: ExecTarget::Materialize(ExecMaterialization {
                    base: ExecMaterializationBase::Cwd,
                    path: b"relative/\xff-program".to_vec(),
                    symlinks: vec![crate::record_replay_path::ResolvedSymlink {
                        lookup_index: 1,
                        target: b"target-\xfe".to_vec(),
                    }],
                }),
                dependencies: Vec::new(),
            })),
        };
        let encoded = bincode::serde::encode_to_vec(&event, bincode::config::legacy()).unwrap();
        let (decoded, consumed): (Event, usize) =
            bincode::serde::decode_from_slice(&encoded, bincode::config::legacy()).unwrap();

        assert_eq!(consumed, encoded.len());
        let Ok(SyscallEvent::Exec(decoded)) = decoded.event else {
            panic!("unexpected exec event")
        };
        assert_eq!(decoded.request.path, b"relative/\xff-program");
        let ExecTarget::Materialize(materialization) = decoded.target else {
            panic!("unexpected exec target policy")
        };
        assert_eq!(materialization.path, b"relative/\xff-program");
        assert_eq!(materialization.symlinks[0].target, b"target-\xfe");
    }
}
