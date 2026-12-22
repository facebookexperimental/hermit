/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

mod fs;
mod mmap;
mod network;
mod random;
mod time;

use std::collections::HashSet;
use std::fs as stdfs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::marker::PhantomData;
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use reverie::Errno;
use reverie::Error;
use reverie::ExitStatus;
use reverie::GlobalRPC;
use reverie::GlobalTool;
use reverie::Guest;
use reverie::Pid;
#[cfg(target_arch = "x86_64")]
use reverie::Rdtsc;
#[cfg(target_arch = "x86_64")]
use reverie::RdtscResult;
use reverie::Subscription;
use reverie::Tid;
use reverie::Tool;
use reverie::syscalls::Close;
use reverie::syscalls::Fcntl;
use reverie::syscalls::FcntlCmd;
use reverie::syscalls::Lseek;
use reverie::syscalls::OFlag;
use reverie::syscalls::Openat;
use reverie::syscalls::ReadAddr;
use reverie::syscalls::Syscall;
use reverie::syscalls::Sysno;
use reverie::syscalls::Whence;
use serde::Deserialize;
use serde::Serialize;

use crate::event::Event;
use crate::event::ExecDependency;
use crate::event::ExecDescriptor;
use crate::event::ExecDescriptorAlias;
use crate::event::ExecEvent;
use crate::event::ExecImage;
use crate::event::ExecMaterialization;
use crate::event::ExecMaterializationBase;
use crate::event::ExecRequest;
use crate::event::ExecTarget;
use crate::event::InterruptedPoll;
use crate::event::MkdirEvent;
use crate::event::OpenEventV2;
use crate::event::OpenMaterialization;
use crate::event::ReplayFdKind;
use crate::event::SyscallEvent;
use crate::event_stream::ChildEventStreamIds;
use crate::event_stream::DebugEvent;
use crate::event_stream::EventStreamId;
use crate::event_stream::EventWriter;
use crate::host::DescriptorAccess;
use crate::host::DescriptorKind;
use crate::host::PtraceHost;
use crate::host::RecordHost;

const MAX_EXEC_DEPENDENCY_DEPTH: usize = 5;

#[derive(Default, Serialize, Deserialize)]
pub struct RecorderThreadState {
    events: EventWriter,
    /// The poll a signal just ended in the kernel, until this thread's next
    /// syscall (`InterruptedPoll`).
    #[serde(default)]
    interrupted_poll: Option<InterruptedPoll>,
    stream_id: EventStreamId,
    child_stream_ids: ChildEventStreamIds,
    pending_exec: Option<PreparedExec>,
    bootstrapped: bool,
    /// Minted only for a fresh root state (init with no parent) and
    /// consumed once at `handle_thread_start`: whether root output
    /// capture is still owed for this state. Inherited and restored
    /// states carry `false` (or an already-consumed `false`), so they
    /// preserve the root endpoints they inherited and never recapture.
    #[serde(default)]
    fresh_root_capture: bool,
    /// A construction-time root capture failure, stored by
    /// `init_thread_state` (which cannot return an error) and
    /// returned by `handle_thread_start` before execution, so an
    /// eager host's provider error refuses the run instead of
    /// panicking during state construction. Not serialized: a
    /// restored state has already refused or captured.
    #[serde(skip)]
    capture_error: Option<io::Error>,
    /// The physical output endpoints the root guest inherited, which every
    /// thread inherits from the thread that created it (`ContainerOutputs`).
    outputs: ContainerOutputs,
    /// The root guest's regular-file output descriptions, which every thread
    /// shares with the thread that created it (`OutputDescriptions`).
    #[serde(skip)]
    output_descriptions: std::sync::Arc<OutputDescriptions>,
    /// The `HERMIT_TEST_TIOCLINUX_RESULT` test hook's setting: the recording's
    /// root thread reads it as the recording starts, and every thread inherits
    /// it from the thread that created it (`fs::tioclinux_hook_setting`).
    #[serde(default)]
    tioclinux_hook_setting: Option<String>,
    /// Whether that hook has fired in this recording: the recording's root
    /// thread starts the latch, and every thread shares it with the thread that
    /// created it (`fs::tioclinux_hook_latch`), so the hook fires at most once
    /// per recording.
    #[serde(skip)]
    tioclinux_hook_fired: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The identity detlog files this recording's test-hook notes under
    /// (`detcore::detlog::Recording`): the recording's root thread looks it up
    /// by the recording's data directory as the recording starts, and every
    /// thread inherits it from the thread that created it.
    #[serde(default)]
    recording: Option<u64>,
}

/// Duplicates of the stdout and stderr open file descriptions the root guest
/// inherited, when they are regular files, against which a captured write is
/// classified as moving the description's offset
/// (`SyscallEvent::Write::advances_output_offset`). Replay applies that flag
/// to its duplicate of the root's description (`ReplayOutputs`), so the flag
/// must describe the root's description too, whichever process wrote. Each
/// process used its own creation-time descriptors 1 and 2 before: a child
/// forked after its parent redirected stdout into a pipe wrote through a saved
/// copy of the root's description with no advance recorded, and a child whose
/// descriptor 1 was a second description of the same file recorded an advance
/// that replay applied to the root's (review of
/// https://github.com/rrnewton/hermit/pull/4037).
#[derive(Default)]
struct OutputDescriptions {
    stdout: Mutex<Option<OwnedFd>>,
    stderr: Mutex<Option<OwnedFd>>,
    /// Every guest thread the recorder has seen, any of which may still hold
    /// a descriptor for these descriptions (`release_unreferenced`).
    threads: Mutex<std::collections::BTreeSet<i32>>,
}

impl OutputDescriptions {
    fn empty(pid: Pid) -> Self {
        Self {
            stdout: Mutex::new(None),
            stderr: Mutex::new(None),
            threads: Mutex::new(std::collections::BTreeSet::from([pid.as_raw()])),
        }
    }

    fn capture<H: RecordHost, G>(access: &DescriptorAccess<'_, H, G>) -> io::Result<Self> {
        Ok(Self {
            stdout: Mutex::new(duplicate_regular_output::<H, G>(
                access,
                libc::STDOUT_FILENO,
            )?),
            stderr: Mutex::new(duplicate_regular_output::<H, G>(
                access,
                libc::STDERR_FILENO,
            )?),
            threads: Mutex::new(std::collections::BTreeSet::from([access.pid().as_raw()])),
        })
    }

    /// Whether `candidate` is the root guest's `output_fd` description.
    fn matches<H: RecordHost>(&self, output_fd: libc::c_int, candidate: &OwnedFd) -> bool {
        let output = match output_fd {
            libc::STDOUT_FILENO => &self.stdout,
            libc::STDERR_FILENO => &self.stderr,
            _ => return false,
        };
        let output = output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        output.as_ref().is_some_and(|target| {
            H::same_open_file_description(candidate.as_raw_fd(), target.as_raw_fd())
                .unwrap_or(false)
        })
    }

    /// Drops a duplicate once no guest thread holds its description, so the
    /// recorder does not keep a description alive (a lock on it, say) after
    /// the guest closed it. The access's process has just changed its
    /// descriptor table; the description stays while it or any other live
    /// guest thread still holds it, as one process's table says nothing of
    /// another's.
    fn release_unreferenced<H: RecordHost, G>(&self, access: &DescriptorAccess<'_, H, G>) {
        for output in [&self.stdout, &self.stderr] {
            let mut output = output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(target) = output.as_ref() else {
                continue;
            };
            if guest_has_open_file_description::<H, G>(access, target) {
                continue;
            }
            let mut threads = self
                .threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            threads.retain(|thread| H::guest_task_exists(access, Pid::from_raw(*thread)));
            if !threads.iter().any(|thread| {
                let thread = Pid::from_raw(*thread);
                guest_has_open_file_description::<H, ()>(
                    &DescriptorAccess::task(access.storage(), thread, thread),
                    target,
                )
            }) {
                output.take();
            }
        }
    }
}

/// The identities of the stdout and stderr the root guest inherited: the only
/// endpoints whose writes are captured as output, which replay emits again
/// because a reader outside the container consumes them. Every process's
/// `Recorder::new` sees only that process's descriptors 1 and 2 at its
/// creation, which in a child forked after its parent redirected its own
/// stdout are a pipe inside the container (flex forks each filter so). A write
/// into such a pipe was captured as output, and replay wrote it into the live
/// pipe, whose reader replay serves from the recording: once the pipe was full,
/// the writer waited forever (https://github.com/rrnewton/hermit/issues/3964).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
struct ContainerOutputs {
    stdout: Option<OutputIdentity>,
    stderr: Option<OutputIdentity>,
}

impl ContainerOutputs {
    /// Whether `metadata` names the root guest's stdout, and whether it names
    /// its stderr.
    fn matching(&self, metadata: &reverie::DescriptorMetadata) -> (bool, bool) {
        (
            self.stdout
                .is_some_and(|identity| identity.matches(metadata)),
            self.stderr
                .is_some_and(|identity| identity.matches(metadata)),
        )
    }
}

impl RecorderThreadState {
    fn push_event(&mut self, event: Event) -> Result<(), bincode::error::EncodeError> {
        self.events.push_event(event)
    }

    /// Writes out and closes the thread's streams as the thread exits
    /// (`EventWriter::finish`), or says why its recording is incomplete. The
    /// recorder then marks the recording as one replay refuses
    /// (`detcore::detlog::record_replay_refusal`, kept in its metadata), rather
    /// than let replay fail later on the cut stream, far from the cause.
    fn finish(self) -> Result<(), String> {
        let stream_id = self.stream_id;
        self.events.finish().map_err(|error| {
            format!(
                "the recording of thread stream {stream_id} could not be written in full: {error}"
            )
        })
    }

    fn push_debug_event(&mut self, event: DebugEvent) -> Result<(), bincode::error::EncodeError> {
        self.events.push_debug_event(event)
    }
}

#[derive(Debug, Serialize, Deserialize)]
enum PreparedExec {
    Ready(ExecEvent),
    Unrepresentable(String),
}

struct ExecDependencyContext<'a> {
    pid: Pid,
    root: &'a OwnedFd,
    visited: &'a mut HashSet<(libc::dev_t, libc::ino_t)>,
    dependencies: &'a mut Vec<ExecDependency>,
}

fn exec_request_uses_live_magic_path(path: &[u8]) -> bool {
    [
        b"/proc/self/".as_slice(),
        b"/proc/thread-self/".as_slice(),
        b"/dev/fd/".as_slice(),
    ]
    .into_iter()
    .any(|prefix| path.starts_with(prefix))
}

fn parse_decimal_fd(bytes: &[u8]) -> Option<libc::c_int> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0_i32, |value, byte| {
        byte.is_ascii_digit()
            .then_some(())
            .and_then(|()| value.checked_mul(10))
            .and_then(|value| value.checked_add(i32::from(*byte - b'0')))
    })
}

fn exec_request_descriptor_fd(request: &ExecRequest) -> Option<libc::c_int> {
    if request.path.is_empty() && request.flags & libc::AT_EMPTY_PATH != 0 {
        return Some(request.dirfd);
    }
    [
        b"/proc/self/fd/".as_slice(),
        b"/proc/thread-self/fd/".as_slice(),
        b"/dev/fd/".as_slice(),
    ]
    .into_iter()
    .find_map(|prefix| request.path.strip_prefix(prefix).and_then(parse_decimal_fd))
}

fn split_fd_alias(bytes: &[u8]) -> Option<(libc::c_int, Option<&[u8]>)> {
    match bytes.iter().position(|byte| *byte == b'/') {
        Some(index) => Some((
            parse_decimal_fd(&bytes[..index])?,
            Some(&bytes[index + 1..]),
        )),
        None => Some((parse_decimal_fd(bytes)?, None)),
    }
}

fn exec_magic_materialization(request: &ExecRequest) -> Option<(ExecMaterializationBase, Vec<u8>)> {
    for prefix in [
        b"/proc/self/root/".as_slice(),
        b"/proc/thread-self/root/".as_slice(),
    ] {
        if let Some(path) = request.path.strip_prefix(prefix) {
            return Some((ExecMaterializationBase::Root, path.to_vec()));
        }
    }
    for prefix in [
        b"/proc/self/cwd/".as_slice(),
        b"/proc/thread-self/cwd/".as_slice(),
    ] {
        if let Some(path) = request.path.strip_prefix(prefix) {
            return Some((ExecMaterializationBase::Cwd, path.to_vec()));
        }
    }
    for prefix in [
        b"/proc/self/fd/".as_slice(),
        b"/proc/thread-self/fd/".as_slice(),
        b"/dev/fd/".as_slice(),
    ] {
        let Some(rest) = request.path.strip_prefix(prefix) else {
            continue;
        };
        let (fd, suffix) = split_fd_alias(rest)?;
        if let Some(path) = suffix {
            return Some((ExecMaterializationBase::DirectoryFd(fd), path.to_vec()));
        }
    }
    None
}

fn exec_request_is_live_executable(request: &ExecRequest) -> bool {
    matches!(
        request.path.as_slice(),
        b"/proc/self/exe" | b"/proc/thread-self/exe"
    )
}

fn same_guest_open_file_description<H: RecordHost, G>(
    access: &DescriptorAccess<'_, H, G>,
    left: libc::c_int,
    right: libc::c_int,
) -> io::Result<bool> {
    H::guest_fds_share_description(access, left, right)
}

#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    Eq,
    Ord,
    PartialEq,
    PartialOrd
)]
struct OutputIdentity {
    device: u64,
    inode: u64,
}

#[derive(Debug, Eq, PartialEq)]
enum MkdirProbeDisposition {
    Directory(i64),
    NotDirectory,
}

fn classify_mkdir_probe(result: Result<i64, Errno>) -> Result<MkdirProbeDisposition, Errno> {
    match result {
        Ok(fd) => Ok(MkdirProbeDisposition::Directory(fd)),
        Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP) => {
            Ok(MkdirProbeDisposition::NotDirectory)
        }
        Err(error) => Err(error),
    }
}

fn require_mkdir_probe_closed(result: Result<i64, Errno>) -> Result<(), Errno> {
    match result {
        Ok(0) => Ok(()),
        Ok(_) => Err(Errno::EIO),
        Err(error) => Err(error),
    }
}

impl OutputIdentity {
    fn for_fd<H: RecordHost, G>(
        access: &DescriptorAccess<'_, H, G>,
        fd: i32,
    ) -> io::Result<Option<Self>> {
        // `Ok(None)` is an absent endpoint; a provider error is
        // preserved, never collapsed into absence.
        Ok(H::fd_metadata(access, fd)?.map(|metadata| Self {
            device: metadata.device,
            inode: metadata.inode,
        }))
    }

    fn matches(&self, metadata: &reverie::DescriptorMetadata) -> bool {
        self.device == metadata.device && self.inode == metadata.inode
    }
}

fn duplicate_regular_output<H: RecordHost, G>(
    access: &DescriptorAccess<'_, H, G>,
    fd: libc::c_int,
) -> io::Result<Option<std::os::fd::OwnedFd>> {
    let Some(metadata) = H::fd_metadata(access, fd)? else {
        return Ok(None);
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    Ok(Some(H::duplicate_guest_fd(access, access.pid(), fd)?))
}
fn guest_has_open_file_description<H: RecordHost, G>(
    access: &DescriptorAccess<'_, H, G>,
    target: &std::os::fd::OwnedFd,
) -> bool {
    let mut compared = false;
    let mut saw_any = false;
    let mut found = false;
    let listed = H::visit_descriptor_numbers(access, &mut |fd| {
        saw_any = true;
        let Ok(candidate) = H::duplicate_guest_fd(access, access.pid(), fd) else {
            return true;
        };
        match H::same_open_file_description(candidate.as_raw_fd(), target.as_raw_fd()) {
            Ok(true) => {
                found = true;
                false
            }
            Ok(false) => {
                compared = true;
                true
            }
            Err(error) => {
                tracing::debug!(
                    %error,
                    fd,
                    "could not compare guest fd while releasing captured output"
                );
                true
            }
        }
    });
    if listed.is_err() {
        return true;
    }
    found || (saw_any && !compared)
}

/// A Reverie tool that records syscalls. Note that only syscalls that cannot be
/// made deterministic are forwarded to this tool.
#[derive(Serialize, Deserialize)]
pub struct RecorderWithHost<H: RecordHost> {
    /// The backend host this recorder queries for descriptor state and
    /// descriptor duplication ([`RecordHost`]); stateless, never stored.
    #[serde(skip)]
    _host: PhantomData<H>,
    // TODO: We'll need to keep track of file descriptors here in order to
    // determine if a file descriptor should be fully recorded or simply cached
    // with a reflink. We can use `fstatfs` to figure out if the target file
    // system supports reflinks or not. All other file systems will need their
    // file interactions to be recorded on the syscall level.

    // Keep track of the data directory. Each thread uses this path to open its
    // event stream.
    data: PathBuf,
    /// The host's installed descriptor provider for this run,
    /// installed at `handle_thread_start` before output capture.
    #[serde(skip)]
    init: H::InitStorage,
    /// This process's host pid from construction, naming the table
    /// eager root capture reads (hosts with
    /// `CAPTURE_AT_CONSTRUCTION`).
    root_pid: libc::pid_t,
}

/// The recorder on the ptrace backend's host; what `hermit record`
/// instantiates today.
pub type Recorder = RecorderWithHost<PtraceHost>;

impl<H: RecordHost> Default for RecorderWithHost<H> {
    fn default() -> Self {
        Self {
            _host: PhantomData,
            data: PathBuf::new(),
            init: H::InitStorage::default(),
            root_pid: 0,
        }
    }
}

#[reverie::tool]
impl<H: RecordHost> Tool for RecorderWithHost<H> {
    type GlobalState = detcore::GlobalState;
    type ThreadState = RecorderThreadState;

    fn stream_role() -> reverie::ToolStreamRole {
        reverie::ToolStreamRole::BinaryRecord
    }

    fn new(pid: Pid, cfg: &<Self::GlobalState as GlobalTool>::Config) -> Self {
        Self {
            _host: PhantomData,
            data: cfg.replay_data.as_ref().unwrap().clone(),
            init: H::InitStorage::default(),
            root_pid: pid.as_raw(),
        }
    }

    /// First pre-execution guest boundary: install the run's
    /// descriptor provider, then capture the root endpoints only
    /// into a fresh root state (consuming its one-use flag), before
    /// any descriptor-mutating injection or recorded write.
    /// Descendant and restored states keep the endpoints they
    /// inherited and never recapture.
    async fn handle_thread_start<G: Guest<Self>>(&self, guest: &mut G) -> Result<(), Error> {
        // An eager root capture failure was stored at construction
        // (which cannot return an error); refuse before execution,
        // before installing or assigning anything.
        if let Some(error) = guest.thread_state_mut().capture_error.take() {
            return Err(error.into());
        }
        H::install(&self.init, guest.descriptor_provider());
        if !H::CAPTURE_AT_CONSTRUCTION && guest.thread_state().fresh_root_capture {
            let table = guest.tid();
            // Required capture: a provider error refuses the run
            // here (and leaves the one-use flag set), instead of
            // silently recording with output tracking disabled. An
            // absent endpoint (`Ok(None)`) is not an error.
            let stdout = OutputIdentity::for_fd::<H, G>(
                &DescriptorAccess::guest_bound(&self.init, &mut *guest, table),
                libc::STDOUT_FILENO,
            )?;
            let stderr = OutputIdentity::for_fd::<H, G>(
                &DescriptorAccess::guest_bound(&self.init, &mut *guest, table),
                libc::STDERR_FILENO,
            )?;
            let descriptions = std::sync::Arc::new(OutputDescriptions::capture::<H, G>(
                &DescriptorAccess::guest_bound(&self.init, &mut *guest, table),
            )?);
            let state = guest.thread_state_mut();
            state.outputs = ContainerOutputs { stdout, stderr };
            state.output_descriptions = descriptions;
            state.fresh_root_capture = false;
        }
        Ok(())
    }

    fn init_thread_state(
        &self,
        child: Tid,
        parent: Option<(Tid, &Self::ThreadState)>,
    ) -> Self::ThreadState {
        let stream_id = match parent {
            None => EventStreamId::root(),
            Some((_, state)) => state.child_stream_ids.next(&state.stream_id),
        };
        // Eager root capture runs here, where an error cannot be
        // returned: store its first failure for `handle_thread_start`
        // to refuse with, and leave outputs and descriptions at
        // their empty defaults. EventWriter creation below still
        // unwraps, as it has no error channel either.
        let (outputs, output_descriptions, capture_error) = match parent {
            None if H::CAPTURE_AT_CONSTRUCTION => {
                let root = Pid::from_raw(self.root_pid);
                let access = DescriptorAccess::<H, ()>::task(&self.init, root, root);
                let eager = (|| -> io::Result<_> {
                    let stdout = OutputIdentity::for_fd::<H, ()>(&access, libc::STDOUT_FILENO)?;
                    let stderr = OutputIdentity::for_fd::<H, ()>(&access, libc::STDERR_FILENO)?;
                    let descriptions = OutputDescriptions::capture::<H, ()>(&access)?;
                    Ok((
                        ContainerOutputs { stdout, stderr },
                        std::sync::Arc::new(descriptions),
                    ))
                })();
                match eager {
                    Ok((outputs, descriptions)) => (outputs, descriptions, None),
                    Err(error) => (
                        ContainerOutputs::default(),
                        std::sync::Arc::new(OutputDescriptions::empty(Pid::from_raw(
                            child.as_raw(),
                        ))),
                        Some(error),
                    ),
                }
            }
            None => (
                ContainerOutputs::default(),
                std::sync::Arc::new(OutputDescriptions::empty(Pid::from_raw(child.as_raw()))),
                None,
            ),
            Some((_, state)) => {
                state
                    .output_descriptions
                    .threads
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(child.as_raw());
                (state.outputs, state.output_descriptions.clone(), None)
            }
        };
        RecorderThreadState {
            events: EventWriter::create(&self.data, &stream_id).unwrap_or_else(|err| {
                panic!(
                    "Failed to create {:?} for recording thread {} (physical {}): {}",
                    self.data, stream_id, child, err
                )
            }),
            stream_id,
            child_stream_ids: ChildEventStreamIds::default(),
            pending_exec: None,
            interrupted_poll: None,
            bootstrapped: parent.is_some_and(|(_, state)| state.bootstrapped),
            fresh_root_capture: parent.is_none() && !H::CAPTURE_AT_CONSTRUCTION,
            capture_error,
            outputs,
            output_descriptions,
            tioclinux_hook_setting: fs::tioclinux_hook_setting(
                parent.map(|(_, state)| &state.tioclinux_hook_setting),
                fs::read_tioclinux_hook_setting,
            ),
            tioclinux_hook_fired: fs::tioclinux_hook_latch(
                parent.map(|(_, state)| &state.tioclinux_hook_fired),
            ),
            recording: match parent {
                None => detcore::detlog::recording_in(&self.data),
                Some((_, state)) => state.recording,
            },
        }
    }

    fn subscriptions(_config: &<Self::GlobalState as GlobalTool>::Config) -> Subscription {
        hermit_record_format::subscriptions::record_and_replay()
    }

    async fn on_exit_thread<G: GlobalRPC<Self::GlobalState>>(
        &self,
        tid: Tid,
        _global_state: &G,
        thread_state: Self::ThreadState,
        _exit_status: ExitStatus,
    ) -> Result<(), Error> {
        if let Err(reason) = thread_state.finish() {
            tracing::error!("[tid {tid}] {reason}");
            detcore::detlog::record_replay_refusal(&reason);
        }
        Ok(())
    }

    async fn handle_syscall_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Error> {
        self.record_raw_syscall(guest, syscall);

        // The kernel's restart of a poll a signal ended there runs in place
        // (`InterruptedPoll`); any other syscall forgets the poll.
        if let Some(poll) = guest.thread_state_mut().interrupted_poll.take()
            && poll.restarted_by(&syscall)
        {
            return Ok(self.handle_restarted_poll(guest, syscall, poll).await?);
        }

        Ok(match syscall {
            // AUTONOMOUS-BOT-IMPLEMENTED
            Syscall::Execve(_) | Syscall::Execveat(_) => self.handle_exec(guest, syscall).await,
            Syscall::Brk(_) => self.let_through(guest, syscall).await,
            Syscall::Mprotect(_) => self.let_through(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::ArchPrctl(_) => {
                // To properly handle arch_prctl, we should prevent calls from
                // using ARCH_SET_CPUID since we already do that for the
                // tracees. However, it is rare for programs to use
                // ARCH_SET_CPUID. For all other arch_prctl subfunctions, we
                // should let it through.
                self.let_through(guest, syscall).await
            }
            Syscall::Read(syscall) => self.handle_read(guest, syscall).await,
            Syscall::Pread64(syscall) => self.handle_pread64(guest, syscall).await,
            Syscall::Readv(syscall) => {
                self.handle_readv_family(
                    guest,
                    syscall.iov().map(|a| a.as_raw()),
                    syscall.len(),
                    syscall.fd(),
                    syscall.into(),
                )
                .await
            }
            Syscall::Preadv(syscall) => {
                self.handle_readv_family(
                    guest,
                    syscall.iov().map(|a| a.as_raw()),
                    syscall.iov_len(),
                    syscall.fd(),
                    syscall.into(),
                )
                .await
            }
            Syscall::Preadv2(syscall) => {
                self.handle_readv_family(
                    guest,
                    syscall.iov().map(|a| a.as_raw()),
                    syscall.iov_len() as usize,
                    syscall.fd(),
                    syscall.into(),
                )
                .await
            }
            Syscall::Recvfrom(syscall) => self.handle_recvfrom(guest, syscall).await,
            Syscall::Recvmsg(syscall) => self.handle_recvmsg(guest, syscall).await,
            Syscall::Write(syscall) => self.handle_write_family(guest, syscall.into()).await,
            Syscall::Sendfile(syscall) => self.handle_sendfile(guest, syscall).await,
            Syscall::Pwrite64(syscall) => self.handle_write_family(guest, syscall.into()).await,
            Syscall::Writev(syscall) => self.handle_write_family(guest, syscall.into()).await,
            Syscall::Pwritev(syscall) => self.handle_write_family(guest, syscall.into()).await,
            Syscall::Pwritev2(syscall) => self.handle_write_family(guest, syscall.into()).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(#3598): faccessat/faccessat2 are pure queries;
            // recording their result keeps replay off the replay chroot's files.
            Syscall::Faccessat(_) | Syscall::Other(Sysno::faccessat2, _) => {
                self.handle_simple(guest, syscall).await
            }
            #[cfg(target_arch = "x86_64")]
            Syscall::Access(_) => self.handle_simple(guest, syscall).await,
            Syscall::Lseek(_) => self.handle_simple(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Stat(syscall) => self.handle_stat_family(guest, syscall.into()).await,
            Syscall::Fstat(syscall) => self.handle_stat_family(guest, syscall.into()).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Lstat(syscall) => self.handle_stat_family(guest, syscall.into()).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Newfstatat(syscall) => self.handle_stat_family(guest, syscall.into()).await,
            #[cfg(target_arch = "aarch64")]
            Syscall::Fstatat(syscall) => self.handle_stat_family(guest, syscall.into()).await,
            Syscall::Statfs(syscall) => {
                self.handle_statfs(guest, syscall.into(), syscall.buf())
                    .await
            }
            Syscall::Fstatfs(syscall) => {
                self.handle_statfs(guest, syscall.into(), syscall.buf())
                    .await
            }
            Syscall::Statx(syscall) => self.handle_statx(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Getdents(syscall) => self.handle_getdents(guest, syscall).await,
            Syscall::Getdents64(syscall) => self.handle_getdents64(guest, syscall).await,
            Syscall::Mmap(syscall) => self.handle_mmap(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            Syscall::Madvise(syscall) => self.handle_madvise(guest, syscall).await,
            Syscall::Munmap(_) => self.let_through(guest, syscall).await,
            Syscall::Openat(_) => self.handle_open(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Open(_) => self.handle_open(guest, syscall).await,
            Syscall::Close(_) => self.handle_fd_table_mutation(guest, syscall).await,
            Syscall::Openat2(_) => self.handle_simple(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            Syscall::Mkdirat(_) => self.handle_mkdir(guest, syscall).await,
            Syscall::Mknodat(_)
            | Syscall::Fchownat(_)
            | Syscall::Linkat(_)
            | Syscall::Renameat(_)
            | Syscall::Renameat2(_)
            | Syscall::Symlinkat(_)
            | Syscall::Fchmodat(_)
            // AUTONOMOUS-BOT-IMPLEMENTED (6805 Astra B3, with fallocate
            // and truncate below)
            | Syscall::Fchmodat2(_)
            | Syscall::Utimensat(_) => self.handle_simple(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(#3598): legacy path mutations share the *at
            // forms' result-only recording.
            #[cfg(target_arch = "x86_64")]
            Syscall::Rename(_)
            | Syscall::Link(_)
            | Syscall::Symlink(_)
            | Syscall::Chmod(_)
            | Syscall::Chown(_)
            | Syscall::Lchown(_)
            | Syscall::Mknod(_)
            | Syscall::Rmdir(_) => self.handle_simple(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(#3598)
            Syscall::Chdir(_) | Syscall::Fchdir(_) => {
                self.handle_working_directory_change(guest, syscall).await
            }
            // AUTONOMOUS-BOT-IMPLEMENTED
            Syscall::Getcwd(syscall) => self.handle_getcwd(guest, syscall).await,
            Syscall::Fadvise64(_) => self.handle_simple(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-3601): descriptor syncs and metadata changes
            // record only their result. Replay returns it for a placeholder
            // descriptor and reapplies a change to a file in the replay root.
            Syscall::Fsync(_)
            | Syscall::Fdatasync(_)
            | Syscall::Syncfs(_)
            | Syscall::Fchmod(_)
            | Syscall::Fchown(_)
            | Syscall::Fsetxattr(_)
            | Syscall::Fremovexattr(_) => self.handle_simple(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-3601): path xattr changes share the other
            // path mutations' result-only recording.
            Syscall::Setxattr(_)
            | Syscall::Lsetxattr(_)
            | Syscall::Removexattr(_)
            | Syscall::Lremovexattr(_) => self.handle_simple(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-3601)
            Syscall::Getxattr(_)
            | Syscall::Lgetxattr(_)
            | Syscall::Fgetxattr(_)
            | Syscall::Listxattr(_)
            | Syscall::Llistxattr(_)
            | Syscall::Flistxattr(_) => self.handle_xattr_query(guest, syscall).await,
            Syscall::Flock(_) => self.handle_simple(guest, syscall).await,
            Syscall::Ftruncate(syscall) => self.handle_ftruncate(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(6805): Detcore-passthrough filesystem
            // effects, recorded so replay serves them instead of
            // running them against a virtual descriptor or a path
            // the replay root lacks.
            Syscall::Readahead(_) | Syscall::SyncFileRange(_) | Syscall::Chroot(_) => {
                self.handle_simple(guest, syscall).await
            }
            Syscall::Fallocate(syscall) => self.handle_fallocate(guest, syscall).await,
            Syscall::Truncate(syscall) => self.handle_truncate(guest, syscall).await,
            Syscall::Dup(_) => self.handle_simple(guest, syscall).await,
            Syscall::Dup3(_) => self.handle_fd_table_mutation(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Dup2(_) => self.handle_fd_table_mutation(guest, syscall).await,
            Syscall::Ioctl(syscall) => self.handle_ioctl(guest, syscall).await,
            Syscall::Socket(_) => self.handle_simple(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-979): pidfd_open is an input-only,
            // fd-returning syscall (like socket): record its return value so
            // the pidfd allocation is captured and can be recreated/validated
            // on replay. Without this arm it fell through to live injection and
            // the fd side effect was neither recorded nor replayed.
            Syscall::PidfdOpen(_) => self.handle_simple(guest, syscall).await,
            Syscall::ClockGettime(syscall) => self.handle_clock_gettime(guest, syscall).await,
            Syscall::ClockGetres(syscall) => self.handle_clock_getres(guest, syscall).await,
            Syscall::Gettimeofday(syscall) => self.handle_gettimeofday(guest, syscall).await,
            Syscall::Settimeofday(_) => self.handle_simple(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Time(syscall) => self.handle_time(guest, syscall).await,
            Syscall::Setsockopt(_) => self.handle_simple(guest, syscall).await,
            Syscall::Fcntl(call) if crate::event::fcntl_output(&call).is_some() => {
                self.handle_fcntl_output(guest, call).await
            }
            // FIXME: Not all fcntl cases are simple.
            Syscall::Fcntl(_) => self.handle_simple(guest, syscall).await,
            // epoll_ctl's answer depends on the kind of its target, which
            // replay may stand in for with an eventfd placeholder, so the
            // answer is recorded (https://github.com/rrnewton/hermit/issues/31).
            Syscall::EpollCtl(_) => self.handle_simple(guest, syscall).await,
            Syscall::Connect(_) => self.handle_simple(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-3871): Replay does not recreate a connection's
            // peer, so the calls that set up and tear down a connection are
            // served from the log like `connect`.
            Syscall::Bind(_) | Syscall::Listen(_) | Syscall::Shutdown(_) => {
                self.handle_simple(guest, syscall).await
            }
            Syscall::Accept(call) => self.handle_accept4(guest, call.into()).await,
            Syscall::Accept4(call) => self.handle_accept4(guest, call).await,
            Syscall::Sendto(_) => self.handle_simple(guest, syscall).await,
            Syscall::Sendmsg(_) => self.handle_simple(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Poll(syscall) => self.handle_poll(guest, syscall).await,
            Syscall::Ppoll(syscall) => self.handle_ppoll(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Select(syscall) => self.handle_select(guest, syscall).await,
            Syscall::Pselect6(syscall) => self.handle_pselect6(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::EpollWait(syscall) => self.handle_epoll_wait(guest, syscall).await,
            Syscall::EpollPwait(syscall) => self.handle_epoll_pwait(guest, syscall).await,
            Syscall::Other(Sysno::epoll_pwait2, _) => {
                self.handle_epoll_pwait2(guest, syscall).await
            }
            Syscall::Getsockopt(syscall) => self.handle_sockopt_family(guest, syscall.into()).await,
            Syscall::Getpeername(syscall) => {
                self.handle_sockopt_family(guest, syscall.into()).await
            }
            Syscall::Getsockname(syscall) => {
                self.handle_sockopt_family(guest, syscall.into()).await
            }
            Syscall::Getrandom(syscall) => self.handle_getrandom(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Readlink(syscall) => self.handle_readlink(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(6805): ordinary-path readlinkat and
            // inotify watches, recorded like their subscribed kin.
            Syscall::Readlinkat(syscall) => self.handle_readlinkat(guest, syscall).await,
            Syscall::InotifyAddWatch(_) | Syscall::InotifyRmWatch(_) => {
                self.handle_simple(guest, syscall).await
            }
            // AUTONOMOUS-BOT-IMPLEMENTED
            #[cfg(target_arch = "x86_64")]
            Syscall::Mkdir(_) => self.handle_mkdir(guest, syscall).await,
            #[cfg(target_arch = "x86_64")]
            Syscall::Unlink(_) => self.handle_simple(guest, syscall).await,
            Syscall::Unlinkat(_) => self.handle_simple(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            Syscall::Other(Sysno::close_range, _) => self.handle_close_range(guest, syscall).await,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(#2407): Preserve pidfd_getfd's returned
            // descriptor and errno in the record stream.
            Syscall::Other(Sysno::pidfd_getfd, _) => {
                self.handle_fd_table_mutation(guest, syscall).await
            }
            // Detcore also forwards syscalls outside the tools'
            // subscription (e.g. set_tid_address at thread start):
            // execute them live and record nothing, as before. The
            // agreement test below guards the subscribed set, which
            // is the set replay answers from the recording.
            unsupported => return Ok(guest.inject(unsupported).await?),
        }?)
    }

    // TODO-HUMAN-REVIEW(#2370)
    async fn handle_post_exec<G: Guest<Self>>(&self, guest: &mut G) -> Result<(), Errno> {
        let result = match guest.thread_state_mut().pending_exec.take() {
            Some(PreparedExec::Ready(event)) => {
                self.record_event(guest, Ok(SyscallEvent::Exec(event)));
                Ok(())
            }
            Some(PreparedExec::Unrepresentable(reason)) => {
                tracing::error!(
                    thread = %guest.tid(),
                    %reason,
                    "recording cannot represent successful exec"
                );
                Err(Errno::EIO)
            }
            None => Ok(()),
        };
        guest.thread_state_mut().bootstrapped = true;
        let table = guest.tid();
        let descriptions = guest.thread_state().output_descriptions.clone();
        descriptions.release_unreferenced::<H, G>(&DescriptorAccess::guest_bound(
            &self.init,
            &mut *guest,
            table,
        ));
        result
    }

    #[cfg(target_arch = "x86_64")]
    async fn handle_rdtsc_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        request: Rdtsc,
    ) -> Result<RdtscResult, Errno> {
        let result = RdtscResult::new(request);
        self.record_event(guest, Ok(SyscallEvent::Rdtsc(result)));
        Ok(result)
    }
}

impl<H: RecordHost> RecorderWithHost<H> {
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#662): Audit recorded physical-open classification.
    async fn handle_open<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;
        let table = guest.tid();
        // A vanished descriptor (Ok(None)) may record as no facts;
        // a failed facts read must not silently degrade the open
        // to no materialization and no recorded identity.
        let metadata = result.ok().and_then(|fd| {
            H::fd_metadata(
                &DescriptorAccess::guest_bound(&self.init, &mut *guest, table),
                fd as libc::c_int,
            )
            .unwrap_or_else(|error| {
                panic!(
                    "could not classify the recorded open without changing its meaning: \
                     descriptor facts failed: {error}"
                )
            })
        });
        let materialize = metadata
            .as_ref()
            .map_or(OpenMaterialization::None, |metadata| {
                if metadata.is_dir() {
                    OpenMaterialization::Directory
                } else if metadata.is_file() {
                    OpenMaterialization::RegularFile
                } else {
                    OpenMaterialization::None
                }
            });
        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(6805): recorded file identity for
        // independent-open shared-backing coherence.
        let file_id = metadata
            .as_ref()
            .filter(|metadata| metadata.is_file())
            .map(|metadata| (metadata.device, metadata.inode));
        self.record_event(
            guest,
            Ok(SyscallEvent::OpenV2(OpenEventV2 {
                result,
                materialize,
                file_id,
            })),
        );
        result
    }

    // TODO-HUMAN-REVIEW(#2370)
    /// Records enough information to distinguish the two guest-visible
    /// `EEXIST` cases: an already-existing directory needs to be reconstructed
    /// in the fresh replay root, while a file or symlink must remain an error
    /// without directory materialization.
    async fn handle_mkdir<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;
        let existing_directory = if result == Err(Errno::EEXIST) {
            self.mkdir_target_is_directory(guest, syscall)
                .await
                .unwrap_or_else(|error| {
                    panic!(
                        "could not classify recorded mkdir EEXIST target without changing its meaning: {error}"
                    )
                })
        } else {
            false
        };
        self.record_event(
            guest,
            Ok(SyscallEvent::Mkdir(MkdirEvent {
                result,
                existing_directory,
            })),
        );
        result
    }

    /// Probes the final pathname component without following a symlink. `O_PATH`
    /// avoids adding read/search-permission requirements that the original
    /// `mkdir` did not have. The temporary descriptor is closed before the
    /// guest resumes, so the probe has no persistent fd-table side effect.
    async fn mkdir_target_is_directory<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<bool, Errno> {
        let result = match syscall {
            #[cfg(target_arch = "x86_64")]
            Syscall::Mkdir(call) => {
                let path = call.path().ok_or(Errno::EFAULT)?;
                guest
                    .inject_with_retry(
                        Openat::new()
                            .with_dirfd(libc::AT_FDCWD)
                            .with_path(Some(path))
                            .with_flags(
                                OFlag::O_PATH
                                    | OFlag::O_DIRECTORY
                                    | OFlag::O_NOFOLLOW
                                    | OFlag::O_CLOEXEC,
                            ),
                    )
                    .await
            }
            Syscall::Mkdirat(call) => {
                let path = call.path().ok_or(Errno::EFAULT)?;
                guest
                    .inject_with_retry(
                        Openat::new()
                            .with_dirfd(call.dirfd())
                            .with_path(Some(path))
                            .with_flags(
                                OFlag::O_PATH
                                    | OFlag::O_DIRECTORY
                                    | OFlag::O_NOFOLLOW
                                    | OFlag::O_CLOEXEC,
                            ),
                    )
                    .await
            }
            _ => unreachable!("mkdir directory probe called for {syscall:?}"),
        };
        match classify_mkdir_probe(result)? {
            MkdirProbeDisposition::Directory(fd) => {
                let closed = guest
                    .inject_with_retry(Close::new().with_fd(fd as libc::c_int))
                    .await;
                require_mkdir_probe_closed(closed)?;
                Ok(true)
            }
            MkdirProbeDisposition::NotDirectory => Ok(false),
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#662): Audit guest FD replay classification.
    async fn fd_replay_kind<G: Guest<Self>>(
        &self,
        guest: &mut G,
        pid: Pid,
        fd: libc::c_int,
    ) -> ReplayFdKind {
        match H::classify_fd(
            &mut DescriptorAccess::guest_bound(&self.init, &mut *guest, pid),
            fd,
        )
        .await
        {
            DescriptorKind::Eventfd => ReplayFdKind::Eventfd,
            DescriptorKind::RegularFile => ReplayFdKind::RegularFile,
            DescriptorKind::Signalfd | DescriptorKind::Other => ReplayFdKind::None,
        }
    }

    async fn epoll_requires_replay_kernel_side_effect<G: Guest<Self>>(
        &self,
        guest: &mut G,
        pid: Pid,
        fd: libc::c_int,
    ) -> bool {
        let Ok(Some(fdinfo)) = H::fdinfo_text(
            &mut DescriptorAccess::guest_bound(&self.init, &mut *guest, pid),
            fd,
        )
        .await
        else {
            return false;
        };
        let mut saw_target = false;
        for target in fdinfo.lines().filter_map(|line| {
            line.strip_prefix("tfd:")?
                .split_whitespace()
                .next()?
                .parse::<libc::c_int>()
                .ok()
        }) {
            saw_target = true;
            if self.fd_replay_kind(guest, pid, target).await == ReplayFdKind::None {
                return false;
            }
        }
        saw_target
    }

    /// Whether `candidate` is the root guest's `output_fd` description, which
    /// `guest`'s thread shares (`OutputDescriptions`).
    pub(super) fn output_ofd_matches<G: Guest<Self>>(
        guest: &G,
        output_fd: libc::c_int,
        candidate: &std::os::fd::OwnedFd,
    ) -> bool {
        guest
            .thread_state()
            .output_descriptions
            .matches::<H>(output_fd, candidate)
    }

    async fn handle_fd_table_mutation<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;
        let table = guest.tid();
        let descriptions = guest.thread_state().output_descriptions.clone();
        descriptions.release_unreferenced::<H, G>(&DescriptorAccess::guest_bound(
            &self.init,
            &mut *guest,
            table,
        ));
        self.record_event(guest, result.map(SyscallEvent::Return));
        result
    }

    // TODO-HUMAN-REVIEW(#557): Audit close_range fd-table replay semantics.
    async fn handle_close_range<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Errno> {
        let Syscall::Other(Sysno::close_range, args) = syscall else {
            unreachable!("handle_close_range called for {syscall:?}");
        };

        if args.arg2 & libc::CLOSE_RANGE_UNSHARE as usize != 0 {
            let result = Err(Errno::ENOSYS);
            self.record_event(guest, result.map(SyscallEvent::Return));
            return result;
        }

        self.handle_fd_table_mutation(guest, syscall).await
    }

    fn record_raw_syscall<G: Guest<Self>>(&self, guest: &mut G, syscall: Syscall) {
        let debug_event = DebugEvent::new(syscall, &guest.memory());
        guest
            .thread_state_mut()
            .push_debug_event(debug_event)
            .unwrap();
    }

    // TODO-HUMAN-REVIEW(#2370)
    async fn handle_exec<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Errno> {
        let prepared = match self.prepare_exec(guest, syscall).await {
            Ok(event) => PreparedExec::Ready(event),
            Err(error) => PreparedExec::Unrepresentable(error.to_string()),
        };
        assert!(
            guest
                .thread_state_mut()
                .pending_exec
                .replace(prepared)
                .is_none(),
            "nested pending exec on thread {}",
            guest.tid()
        );

        // A successful exec never returns here. Its pending event is committed
        // by handle_post_exec after Linux has replaced the image.
        let initial_root_exec = guest.is_root_thread() && !guest.thread_state().bootstrapped;
        let result = guest.inject(syscall).await;
        let pending = guest.thread_state_mut().pending_exec.take();
        assert!(pending.is_some(), "failed exec lost its pending event");
        let error = result.expect_err("successful exec unexpectedly returned to syscall handler");
        if initial_root_exec && error == Errno::ENOEXEC {
            panic!(
                "record/replay does not support execvpe shell fallback for an initial executable without a recognized format; add an explicit shebang"
            );
        }
        self.record_event(guest, Err(error));
        Err(error)
    }

    async fn prepare_exec<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> io::Result<ExecEvent> {
        let call = match syscall {
            Syscall::Execve(call) => call.into(),
            Syscall::Execveat(call) => call,
            _ => unreachable!("exec preparation called for {syscall:?}"),
        };
        let path_ptr = call
            .path()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EFAULT))?;
        let path = path_ptr
            .read(&guest.memory())
            .map_err(|error| io::Error::from_raw_os_error(error.into_raw()))?;
        let request = ExecRequest {
            dirfd: call.dirfd(),
            path: path.as_os_str().as_bytes().to_vec(),
            flags: call.flags(),
        };
        let allowed_flags = libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW;
        if request.flags & !allowed_flags != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported execveat flags {:#x}", request.flags),
            ));
        }

        let pinned = if path.as_os_str().is_empty() {
            if request.flags & libc::AT_EMPTY_PATH == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOENT));
            }
            crate::record_replay_path::open_process_fd(guest.pid(), request.dirfd)?
        } else {
            self.pin_exec_path(guest, request.dirfd, path_ptr, request.flags)
                .await?
        };
        let pinned_identity = crate::record_replay_path::file_identity(pinned.as_raw_fd())?;
        if !crate::record_replay_path::is_regular_file(pinned_identity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "successful exec target would not be a regular file",
            ));
        }

        let root = crate::record_replay_path::open_process_root(guest.pid())?;
        let target = if let Some(fd) = exec_request_descriptor_fd(&request) {
            ExecTarget::RestoreDescriptor(
                self.capture_exec_descriptor(guest, fd, pinned_identity)
                    .await?,
            )
        } else if exec_request_is_live_executable(&request) {
            ExecTarget::VerifyLive
        } else {
            let (base, materialization_path) =
                if let Some(materialization) = exec_magic_materialization(&request) {
                    materialization
                } else if exec_request_uses_live_magic_path(&request.path) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "unsupported process-relative executable path {:?}",
                            path.as_os_str()
                        ),
                    ));
                } else if path.is_absolute() {
                    (
                        ExecMaterializationBase::Root,
                        path.as_os_str().as_bytes().to_vec(),
                    )
                } else if request.dirfd == libc::AT_FDCWD {
                    (
                        ExecMaterializationBase::Cwd,
                        path.as_os_str().as_bytes().to_vec(),
                    )
                } else {
                    (
                        ExecMaterializationBase::DirectoryFd(request.dirfd),
                        path.as_os_str().as_bytes().to_vec(),
                    )
                };
            let start = match &base {
                ExecMaterializationBase::Root => {
                    crate::record_replay_path::open_process_root(guest.pid())?
                }
                ExecMaterializationBase::Cwd => {
                    crate::record_replay_path::open_process_cwd(guest.pid())?
                }
                ExecMaterializationBase::DirectoryFd(fd) => {
                    crate::record_replay_path::open_process_directory_fd(guest.pid(), *fd)?
                }
            };
            let materialization_path =
                PathBuf::from(std::ffi::OsString::from_vec(materialization_path));
            let resolved = crate::record_replay_path::resolve_existing_path(
                &root,
                &start,
                &materialization_path,
                request.flags & libc::AT_SYMLINK_NOFOLLOW != 0,
            )?;
            let resolved_identity =
                crate::record_replay_path::file_identity(resolved.object.as_raw_fd())?;
            if resolved_identity.device != pinned_identity.device
                || resolved_identity.inode != pinned_identity.inode
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "descriptor path walk selected a different exec object",
                ));
            }
            ExecTarget::Materialize(ExecMaterialization {
                base,
                path: materialization_path.as_os_str().as_bytes().to_vec(),
                symlinks: resolved.symlinks,
            })
        };

        let (executable, snapshot) = self.snapshot_exec_object(&pinned)?;
        let mut dependencies = Vec::new();
        let mut visited = HashSet::new();
        let mut dependency_context = ExecDependencyContext {
            pid: guest.pid(),
            root: &root,
            visited: &mut visited,
            dependencies: &mut dependencies,
        };
        self.record_exec_dependencies(&snapshot, 0, &mut dependency_context)?;

        Ok(ExecEvent {
            request,
            executable,
            target,
            dependencies,
        })
    }

    async fn capture_exec_descriptor<G: Guest<Self>>(
        &self,
        guest: &mut G,
        target_fd: libc::c_int,
        target_identity: crate::record_replay_path::FileIdentity,
    ) -> io::Result<ExecDescriptor> {
        let status_flags = guest
            .inject_with_retry(Fcntl::new().with_fd(target_fd).with_cmd(FcntlCmd::F_GETFL))
            .await
            .map_err(|error| io::Error::from_raw_os_error(error.into_raw()))?
            as libc::c_int;
        if status_flags & libc::O_PATH == 0 && status_flags & libc::O_ACCMODE != libc::O_RDONLY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "successful descriptor exec used unsupported access flags {status_flags:#x}"
                ),
            ));
        }

        let offset = match guest
            .inject_with_retry(
                Lseek::new()
                    .with_fd(target_fd)
                    .with_offset(0)
                    .with_whence(Whence::SEEK_CUR),
            )
            .await
        {
            Ok(offset) => Some(offset as libc::off_t),
            Err(Errno::EBADF | Errno::ESPIPE) => None,
            Err(error) => return Err(io::Error::from_raw_os_error(error.into_raw())),
        };

        let pid = guest.pid();
        let mut candidate_fds = Vec::new();
        let mut scan_error: Option<io::Error> = None;
        let listed = {
            let access = DescriptorAccess::guest_bound(&self.init, &mut *guest, pid);
            H::visit_descriptor_numbers(&access, |fd| match H::fd_metadata(&access, fd) {
                Ok(Some(metadata))
                    if metadata.device == target_identity.device
                        && metadata.inode == target_identity.inode =>
                {
                    candidate_fds.push(fd);
                    true
                }
                Ok(_) => true,
                Err(error) => {
                    scan_error = Some(error);
                    false
                }
            })
        };
        listed?;
        if let Some(error) = scan_error {
            return Err(error);
        }
        candidate_fds.sort_unstable();

        let mut aliases = Vec::new();
        for fd in candidate_fds {
            if fd != target_fd
                && !same_guest_open_file_description::<H, G>(
                    &DescriptorAccess::guest_bound(&self.init, &mut *guest, pid),
                    target_fd,
                    fd,
                )?
            {
                continue;
            }
            let descriptor_flags = guest
                .inject_with_retry(Fcntl::new().with_fd(fd).with_cmd(FcntlCmd::F_GETFD))
                .await
                .map_err(|error| io::Error::from_raw_os_error(error.into_raw()))?
                as libc::c_int;
            aliases.push(ExecDescriptorAlias {
                fd,
                descriptor_flags,
            });
        }
        if !aliases.iter().any(|alias| alias.fd == target_fd) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "exec descriptor disappeared while its state was captured",
            ));
        }

        Ok(ExecDescriptor {
            target_fd,
            status_flags,
            offset,
            aliases,
        })
    }

    async fn pin_exec_path<G: Guest<Self>>(
        &self,
        guest: &mut G,
        dirfd: libc::c_int,
        path: reverie::syscalls::PathPtr<'_>,
        flags: libc::c_int,
    ) -> io::Result<OwnedFd> {
        let mut open_flags = OFlag::O_PATH | OFlag::O_CLOEXEC;
        if flags & libc::AT_SYMLINK_NOFOLLOW != 0 {
            open_flags |= OFlag::O_NOFOLLOW;
        }
        let temporary = guest
            .inject_with_retry(
                Openat::new()
                    .with_dirfd(dirfd)
                    .with_path(Some(path))
                    .with_flags(open_flags),
            )
            .await
            .map_err(|error| io::Error::from_raw_os_error(error.into_raw()))?;
        let pinned =
            crate::record_replay_path::open_process_fd(guest.pid(), temporary as libc::c_int);
        let close = guest
            .inject_with_retry(Close::new().with_fd(temporary as libc::c_int))
            .await;
        if close != Ok(0) {
            return Err(io::Error::other(format!(
                "could not close temporary exec descriptor: {close:?}"
            )));
        }
        pinned
    }

    fn snapshot_exec_object(&self, object: &OwnedFd) -> io::Result<(ExecImage, PathBuf)> {
        let before = crate::record_replay_path::file_identity(object.as_raw_fd())?;
        if !crate::record_replay_path::is_regular_file(before) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "exec snapshot source is not a regular file",
            ));
        }
        let mut input = crate::record_replay_path::open_readable_fd(object.as_raw_fd())?;
        let snapshots = self.data.join(crate::consts::EXEC_FILES_NAME);
        stdfs::create_dir_all(&snapshots)?;
        let mut temporary = tempfile::NamedTempFile::new_in(&snapshots)?;
        io::copy(&mut input, &mut temporary)?;
        temporary.flush()?;
        let after = crate::record_replay_path::file_identity(object.as_raw_fd())?;
        if before != after {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "exec source changed while it was being snapshotted",
            ));
        }

        let digest = detcore::Digest::digest_path(temporary.path())?;
        let snapshot = snapshots.join(digest.to_string());
        match temporary.persist_noclobber(&snapshot) {
            Ok(_) => {}
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                if detcore::Digest::digest_path(&snapshot)? != digest {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("recorded exec snapshot collision at {snapshot:?}"),
                    ));
                }
            }
            Err(error) => return Err(error.error),
        }

        Ok((
            ExecImage {
                digest,
                mode: before.mode & 0o7777,
            },
            snapshot,
        ))
    }

    fn record_exec_dependencies(
        &self,
        snapshot: &Path,
        depth: usize,
        context: &mut ExecDependencyContext<'_>,
    ) -> io::Result<()> {
        if depth > MAX_EXEC_DEPENDENCY_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many executable interpreter levels",
            ));
        }
        let mut header = Vec::new();
        stdfs::File::open(snapshot)?
            .take(256)
            .read_to_end(&mut header)?;
        let Some(dependency) = (if let Some(shebang) = crate::Shebang::from_buf(&header) {
            Some(shebang.interpreter().to_path_buf())
        } else {
            crate::interp::elf_get_interp(snapshot)
        }) else {
            return Ok(());
        };
        let request = ExecRequest {
            dirfd: libc::AT_FDCWD,
            path: dependency.as_os_str().as_bytes().to_vec(),
            flags: 0,
        };
        if exec_request_descriptor_fd(&request).is_some()
            || exec_request_is_live_executable(&request)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "descriptor-relative executable interpreter is unsupported: {dependency:?}"
                ),
            ));
        }
        let (base, path) = if let Some(materialization) = exec_magic_materialization(&request) {
            materialization
        } else if exec_request_uses_live_magic_path(&request.path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported process-relative executable interpreter: {dependency:?}"),
            ));
        } else if dependency.is_absolute() {
            (ExecMaterializationBase::Root, request.path)
        } else {
            (ExecMaterializationBase::Cwd, request.path)
        };
        let start = match &base {
            ExecMaterializationBase::Root => {
                crate::record_replay_path::open_process_root(context.pid)?
            }
            ExecMaterializationBase::Cwd => {
                crate::record_replay_path::open_process_cwd(context.pid)?
            }
            ExecMaterializationBase::DirectoryFd(fd) => {
                crate::record_replay_path::open_process_directory_fd(context.pid, *fd)?
            }
        };
        self.record_exec_dependency_from_start(&start, base, path, depth, context)
    }

    fn record_exec_dependency_from_start(
        &self,
        start: &OwnedFd,
        base: ExecMaterializationBase,
        path: Vec<u8>,
        depth: usize,
        context: &mut ExecDependencyContext<'_>,
    ) -> io::Result<()> {
        let dependency = PathBuf::from(std::ffi::OsString::from_vec(path.clone()));
        let resolved = crate::record_replay_path::resolve_existing_path(
            context.root,
            start,
            &dependency,
            false,
        )?;
        let identity = crate::record_replay_path::file_identity(resolved.object.as_raw_fd())?;
        if !context.visited.insert((identity.device, identity.inode)) {
            return Ok(());
        }
        let (image, dependency_snapshot) = self.snapshot_exec_object(&resolved.object)?;
        self.record_exec_dependencies(&dependency_snapshot, depth + 1, context)?;
        context.dependencies.push(ExecDependency {
            base,
            path,
            image,
            symlinks: resolved.symlinks,
        });
        Ok(())
    }

    fn record_event<G: Guest<Self>>(&self, guest: &mut G, event: Result<SyscallEvent, Errno>) {
        // Record the event.
        guest
            .thread_state_mut()
            .push_event(Event { event })
            // TODO: Log errors instead of panicking.
            .unwrap();
    }

    /// Called for syscalls to explicitly let through. This should only be called
    /// for syscalls that cannot be recorded and are necessary for the program to
    /// function correctly. Examples of syscalls that fall into this category are
    /// ones that help with memory management (e.g., `brk`, `mprotect`, `mmap`,
    /// or `munmap`) or process management (e.g., `fork`, `vfork`, `clone`).
    ///
    /// For these syscalls, we don't really need to record anything, but we
    /// record their arguments to detect any desynchronization.
    async fn let_through<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Errno> {
        guest.inject(syscall).await
    }

    /// Handles a syscall whose only value we care about is the return value
    /// (i.e., simple syscalls).
    ///
    /// For recording, this means we only record the return value of the syscall.
    /// For replay, this means we substitute the return value in lieu of actually
    /// performing the injection.
    ///
    /// The syscall must have two properties satisfied for this to be called:
    ///  1. The syscall must only have "input" arguments. That is, all arguments
    ///     must either be values or const pointers.
    ///  2. The execution of the program must not depend on anything else other
    ///     than the return value of the syscall. For example, `mmap` would violate
    ///     this rule since it affects later memory access.
    ///
    /// There are many syscalls who satisfy these two requirements.
    /// Records an `fcntl` that writes its result through its argument
    /// (`crate::event::fcntl_output`): its status, and on success the bytes it
    /// wrote, which replay writes back.
    async fn handle_fcntl_output<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: reverie::syscalls::Fcntl,
    ) -> Result<i64, Errno> {
        use reverie::syscalls::MemoryAccess;
        let (buf, len) = crate::event::fcntl_output(&call)
            .unwrap_or_else(|| unreachable!("fcntl output recording called for {call:?}"));
        let result = guest.inject(call).await;
        self.record_event(guest, result.map(SyscallEvent::Return));
        if result.is_ok() {
            let mut bytes = vec![0; len];
            let read = buf
                .ok_or(Errno::EFAULT)
                .and_then(|buf| guest.memory().read_exact(buf, &mut bytes));
            self.record_event(guest, read.map(|()| SyscallEvent::Bytes(bytes)));
        }
        result
    }

    async fn handle_simple<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        self.record_event(guest, result.map(SyscallEvent::Return));

        result
    }
}

#[cfg(test)]
mod exec_path_tests {
    use super::*;

    #[test]
    fn process_relative_magic_paths_are_classified_without_controller_lookup() {
        for path in [
            b"/proc/self/exe".as_slice(),
            b"/proc/thread-self/exe".as_slice(),
            b"/proc/self/fd/7".as_slice(),
            b"/dev/fd/7".as_slice(),
        ] {
            assert!(exec_request_uses_live_magic_path(path));
        }
        for path in [
            b"/proc/123/exe".as_slice(),
            b"/tmp/proc/self/exe".as_slice(),
            b"relative/proc/self/exe".as_slice(),
        ] {
            assert!(!exec_request_uses_live_magic_path(path));
        }
    }
}

#[cfg(test)]
mod mkdir_probe_tests {
    use super::*;

    #[test]
    fn resource_and_permission_failures_are_not_classified_as_non_directories() {
        for error in [Errno::EMFILE, Errno::ENFILE, Errno::EACCES, Errno::EPERM] {
            assert_eq!(classify_mkdir_probe(Err(error)), Err(error));
        }
    }

    #[test]
    fn file_and_symlink_probe_errors_are_not_directories() {
        for error in [Errno::ENOENT, Errno::ENOTDIR, Errno::ELOOP] {
            assert_eq!(
                classify_mkdir_probe(Err(error)),
                Ok(MkdirProbeDisposition::NotDirectory)
            );
        }
    }

    #[test]
    fn probe_close_must_succeed_exactly() {
        assert_eq!(require_mkdir_probe_closed(Ok(0)), Ok(()));
        assert_eq!(require_mkdir_probe_closed(Ok(1)), Err(Errno::EIO));
        assert_eq!(
            require_mkdir_probe_closed(Err(Errno::EINTR)),
            Err(Errno::EINTR)
        );
    }
}

#[cfg(test)]
mod finish_tests {
    use super::*;

    /// A handle that sends nothing: exiting a thread needs no RPC.
    struct NoRpc(detcore::Config);

    #[reverie::tool]
    impl GlobalRPC<detcore::GlobalState> for NoRpc {
        async fn send_rpc(
            &self,
            _message: <detcore::GlobalState as GlobalTool>::Request,
        ) -> <detcore::GlobalState as GlobalTool>::Response {
            unreachable!("a thread's exit sends no RPC")
        }

        fn config(&self) -> &detcore::Config {
            &self.0
        }
    }

    /// A thread whose streams cannot be written out in full when it exits
    /// leaves its recording marked as one replay must refuse, with the reason.
    /// Its writer is on `/dev/full`, whose every write fails with ENOSPC, as a
    /// full disk's would at the stream's last write.
    #[test]
    fn a_thread_stream_that_cannot_be_written_in_full_refuses_replay() {
        let full = || {
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap()
        };
        let mut state = RecorderThreadState {
            events: EventWriter::for_test(full(), full()),
            stream_id: EventStreamId::root().child(3),
            child_stream_ids: ChildEventStreamIds::default(),
            pending_exec: None,
            bootstrapped: true,
            fresh_root_capture: false,
            capture_error: None,
            outputs: ContainerOutputs::default(),
            output_descriptions: Default::default(),
            interrupted_poll: None,
            tioclinux_hook_setting: None,
            tioclinux_hook_fired: Default::default(),
            recording: None,
        };
        state
            .push_event(Event {
                event: Ok(SyscallEvent::Return(0)),
            })
            .unwrap();
        assert_eq!(detcore::detlog::replay_refusal(), None);
        let recorder = Recorder::default();
        let rpc = NoRpc(detcore::Config::default());
        let exit = recorder.on_exit_thread(Tid::from_raw(7), &rpc, state, ExitStatus::Exited(0));
        let mut exit = std::pin::pin!(exit);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let std::task::Poll::Ready(result) = exit.as_mut().poll(&mut context) else {
            panic!("exiting a thread waited");
        };
        result.unwrap();
        let refusal = detcore::detlog::replay_refusal().expect("no replay refusal recorded");
        let stream = EventStreamId::root().child(3);
        assert!(
            refusal.contains(&format!(
                "thread stream {stream} could not be written in full"
            )) && refusal.contains("No space left on device"),
            "{refusal}"
        );
    }
}

#[cfg(test)]
mod capture_error_tests {
    use reverie::GlobalRPC;
    use reverie::Guest;
    use reverie::Never;
    use reverie::Stack;
    use reverie::TimerSchedule;
    use reverie::Tool;
    use reverie::syscalls::Addr;
    use reverie::syscalls::AddrMut;
    use reverie::syscalls::LocalMemory;
    use reverie::syscalls::SyscallInfo;

    use super::*;

    /// An eager (construction-time capture) host whose every
    /// descriptor read fails: init must store the error, not panic.
    struct EagerErroringCaptureHost;

    impl RecordHost for EagerErroringCaptureHost {
        type InitStorage = ();

        const CAPTURE_AT_CONSTRUCTION: bool = true;

        fn install(
            _storage: &Self::InitStorage,
            _provider: Option<std::sync::Arc<dyn reverie::DescriptorProvider>>,
        ) {
        }

        fn installed(_storage: &Self::InitStorage) -> Option<&dyn reverie::DescriptorProvider> {
            None
        }

        async fn classify_fd<G: Guest<T>, T: Tool>(
            _access: &mut DescriptorAccess<'_, Self, G>,
            _fd: i32,
        ) -> DescriptorKind {
            unreachable!("eager capture error test")
        }

        async fn fd_is_eventfd<G: Guest<T>, T: Tool>(
            _access: &mut DescriptorAccess<'_, Self, G>,
            _fd: i32,
        ) -> bool {
            unreachable!("eager capture error test")
        }

        async fn fdinfo_text<G: Guest<T>, T: Tool>(
            _access: &mut DescriptorAccess<'_, Self, G>,
            _fd: i32,
        ) -> io::Result<Option<String>> {
            unreachable!("eager capture error test")
        }

        fn fd_link<G>(_access: &DescriptorAccess<'_, Self, G>, _fd: i32) -> io::Result<PathBuf> {
            unreachable!("eager capture error test")
        }

        fn fdinfo_text_at<G>(
            _access: &DescriptorAccess<'_, Self, G>,
            _fd: i32,
        ) -> io::Result<Option<String>> {
            unreachable!("eager capture error test")
        }

        fn fd_metadata<G>(
            _access: &DescriptorAccess<'_, Self, G>,
            _fd: i32,
        ) -> io::Result<Option<reverie::DescriptorMetadata>> {
            Err(io::Error::from_raw_os_error(libc::EACCES))
        }

        fn descriptor_snapshot<G>(
            _access: &DescriptorAccess<'_, Self, G>,
            _fd: i32,
        ) -> io::Result<crate::host::DescriptorSnapshot> {
            unreachable!("eager capture error test")
        }

        fn duplicate_guest_fd<G>(
            _access: &DescriptorAccess<'_, Self, G>,
            _pid: Pid,
            _fd: i32,
        ) -> io::Result<OwnedFd> {
            unreachable!("eager capture error test")
        }

        fn duplicate_guest_thread_fd<G>(
            _access: &DescriptorAccess<'_, Self, G>,
            _pid: Pid,
            _tid: Pid,
            _fd: i32,
        ) -> io::Result<OwnedFd> {
            unreachable!("eager capture error test")
        }

        fn same_open_file_description(_left: i32, _right: i32) -> io::Result<bool> {
            unreachable!("eager capture error test")
        }

        fn guest_fds_share_description<G>(
            _access: &DescriptorAccess<'_, Self, G>,
            _left: i32,
            _right: i32,
        ) -> io::Result<bool> {
            unreachable!("eager capture error test")
        }

        fn visit_descriptor_numbers<G, F: FnMut(i32) -> bool>(
            _access: &DescriptorAccess<'_, Self, G>,
            _visit: F,
        ) -> io::Result<()> {
            unreachable!("eager capture error test")
        }

        fn guest_task_exists<G>(_access: &DescriptorAccess<'_, Self, G>, _pid: Pid) -> bool {
            unreachable!("eager capture error test")
        }
    }

    #[derive(Default)]
    struct CaptureTestStack;

    #[derive(Default)]
    struct CaptureTestStackGuard;

    impl Drop for CaptureTestStackGuard {
        fn drop(&mut self) {}
    }

    impl Stack for CaptureTestStack {
        type StackGuard = CaptureTestStackGuard;

        fn size(&self) -> usize {
            0
        }

        fn capacity(&self) -> usize {
            0
        }

        fn push<'stack, T>(&mut self, _value: T) -> Addr<'stack, T> {
            panic!("test stack is never used")
        }

        fn reserve<'stack, T>(&mut self) -> AddrMut<'stack, T> {
            panic!("test stack is never used")
        }

        fn commit(self) -> Result<Self::StackGuard, Errno> {
            Ok(CaptureTestStackGuard)
        }
    }

    struct CaptureGuest {
        state: RecorderThreadState,
        config: detcore::Config,
    }

    #[reverie::tool]
    impl GlobalRPC<detcore::GlobalState> for CaptureGuest {
        async fn send_rpc(
            &self,
            _message: <detcore::GlobalState as reverie::GlobalTool>::Request,
        ) -> <detcore::GlobalState as reverie::GlobalTool>::Response {
            unreachable!("thread start refusal sends no RPC")
        }

        fn config(&self) -> &detcore::Config {
            &self.config
        }
    }

    #[reverie::tool]
    impl Guest<RecorderWithHost<EagerErroringCaptureHost>> for CaptureGuest {
        type Memory = LocalMemory;
        type Stack = CaptureTestStack;

        fn tid(&self) -> Pid {
            Pid::from_raw(std::process::id() as i32)
        }

        fn pid(&self) -> Pid {
            Pid::from_raw(std::process::id() as i32)
        }

        fn ppid(&self) -> Option<Pid> {
            None
        }

        fn is_backend_runtime_bootstrap(&self) -> bool {
            false
        }

        fn memory(&self) -> Self::Memory {
            LocalMemory::new()
        }

        fn thread_state_mut(&mut self) -> &mut RecorderThreadState {
            &mut self.state
        }

        fn thread_state(&self) -> &RecorderThreadState {
            &self.state
        }

        async fn regs(&mut self) -> libc::user_regs_struct {
            // SAFETY: all-zero general registers suffice; no register
            // is read before the refusal under test.
            unsafe { std::mem::zeroed() }
        }

        async fn stack(&mut self) -> Self::Stack {
            CaptureTestStack
        }

        async fn daemonize(&mut self) {}

        async fn inject<S: SyscallInfo>(&mut self, _syscall: S) -> Result<i64, Errno> {
            Err(Errno::ENOSYS)
        }

        async fn tail_inject<S: SyscallInfo>(&mut self, _syscall: S) -> Never {
            panic!("test guest cannot tail-inject")
        }

        fn set_timer(&mut self, _sched: TimerSchedule) -> Result<(), Error> {
            Ok(())
        }

        fn set_timer_precise(&mut self, _sched: TimerSchedule) -> Result<(), Error> {
            Ok(())
        }

        fn read_clock(&mut self) -> Result<u64, Error> {
            Ok(0)
        }
    }

    /// On an eager host, a root capture failure is stored at init
    /// (no panic, nothing assigned) and returned by
    /// `handle_thread_start` before execution. On the previous
    /// behaviour init panicked, which is this test's red form.
    #[test]
    fn eager_capture_error_is_stored_and_refused_at_thread_start() {
        let data = std::env::temp_dir().join(format!(
            "hermit-record-capture-error-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&data).unwrap();
        let recorder = RecorderWithHost::<EagerErroringCaptureHost> {
            _host: PhantomData,
            data: data.clone(),
            init: (),
            root_pid: std::process::id() as i32,
        };
        let state = recorder.init_thread_state(Tid::from_raw(std::process::id() as i32), None);
        assert_eq!(state.outputs.stdout, None);
        assert_eq!(state.outputs.stderr, None);
        assert!(state.output_descriptions.stdout.lock().unwrap().is_none());
        assert!(state.output_descriptions.stderr.lock().unwrap().is_none());

        let mut guest = CaptureGuest {
            state,
            config: detcore::Config::default(),
        };
        let started = recorder.handle_thread_start(&mut guest);
        let mut started = std::pin::pin!(started);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let std::task::Poll::Ready(result) = started.as_mut().poll(&mut context) else {
            panic!("thread start waited");
        };
        let error = result.expect_err("stored capture error must refuse thread start");
        assert_eq!(
            error.to_string(),
            io::Error::from_raw_os_error(libc::EACCES).to_string()
        );
        std::fs::remove_dir_all(&data).unwrap();
    }
}

#[cfg(test)]
mod dispatch_agreement_tests;
