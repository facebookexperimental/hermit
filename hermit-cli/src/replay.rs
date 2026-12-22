/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::ffi::OsString;
use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::io::Seek;
use std::io::SeekFrom;
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;

use reverie::ExitStatus;
use reverie::process::Mount;
use reverie::process::MountFlags;
use reverie::process::Output;
use reverie::process::Stdio;

use crate::chroot::TempChroot;
use crate::consts::EXEC_FILES_NAME;
use crate::error::Context;
use crate::error::Error;
use crate::event::ExecEvent;
use crate::event::ExecImage;
use crate::event::ExecTarget;
use crate::event::SyscallEvent;
use crate::event_stream::EventReader;
use crate::event_stream::EventStreamId;
use crate::metadata::Metadata;
use crate::metadata::RECORD_VERSION;
use crate::metadata::record_or_replay_config;
type Tracer = reverie_ptrace::Tracer<detcore::GlobalState>;

/// Qualifies this host for replaying the recording in `dir`, in the calling
/// process (`qualified_host_facts`). A caller that runs the replay in a
/// container calls this before it forks the container, as `hermit replay` and
/// a recording qualify: `Replay::spawn`'s own qualification then reuses this
/// process's ([`crate::cpu_profile_admission::admit`] qualifies once per
/// process). Without it a host qualification cache miss runs the XINUSE probe
/// inside the replay, whose log then holds the probe's lines and whose guest
/// thread ids move by the probe's threads
/// (<https://github.com/facebookexperimental/hermit/issues/118>).
pub fn qualify_host_for_replay(dir: &Path, gdbserver: bool) -> Result<(), Error> {
    qualified_host_facts(&Metadata::load(dir)?, gdbserver).map(drop)
}

/// A v3 recording replays only on a host that qualifies with the same host
/// facts, under the same table
/// (https://github.com/rrnewton/hermit/issues/4243): the recorded facts, once
/// this host qualifies with them. Any other profile needs no qualification
/// (`None`).
fn qualified_host_facts(
    metadata: &Metadata,
    gdbserver: bool,
) -> Result<Option<detcore_model::cpu_profile::HostXstate>, Error> {
    if metadata.cpu_profile == detcore_model::cpu_profile::CpuProfile::X86_64V2LegacyBroadwell
        && metadata.version > crate::metadata::LAST_PRE_PSABI_RECORD_VERSION
    {
        // Renaming a psABI-era recording to the legacy profile must
        // not skip its table digest: legacy is only ever migrated
        // to from pre-split versions at load. The psABI era begins
        // after the last pre-psABI version, not at whatever
        // RECORD_VERSION is today.
        return Err(crate::cpu_profile_admission::CpuProfileRefusal::new(
            metadata.cpu_profile,
            "the recording names the legacy x86-64-v2 table at a psABI-era \
             recording version; only a pre-split recording replays on it",
        )
        .into());
    }
    if metadata.cpu_profile == detcore_model::cpu_profile::CpuProfile::X86_64V2 {
        crate::cpu_profile_admission::check_recorded_table_digest(
            metadata.cpu_profile,
            metadata.cpu_table_digest.as_deref(),
        )?;
        return Ok(None);
    }
    if metadata.cpu_profile != detcore_model::cpu_profile::CpuProfile::X86_64V3 {
        return Ok(None);
    }
    let refuse = |why: String| {
        crate::cpu_profile_admission::CpuProfileRefusal::new(metadata.cpu_profile, why)
    };
    let recorded = crate::cpu_profile_admission::precheck_replay(
        metadata.cpu_profile,
        metadata.cpu_profile_host.as_ref(),
        metadata.cpu_table_digest.as_deref(),
    )?;
    let request = crate::cpu_profile_admission::record_or_replay_request(gdbserver);
    let (_probe, host) = crate::cpu_profile_admission::admit(&request).map_err(refuse)?;
    if let Some(fact) = crate::cpu_profile_admission::first_difference(&recorded, &host) {
        return Err(refuse(format!(
            "this host differs from the recording's in {fact}, so the guest would see a \
             different CPU"
        ))
        .into());
    }
    Ok(Some(recorded))
}

/// Represents a replay that is currently running.
pub struct Replay {
    // The running tracee.
    tracer: Tracer,

    // The chroot. When dropped, everything in this directory will be
    // recursively deleted.
    chroot: TempChroot,

    // Retires this replay root's physical-file trust entries on every exit
    // path, including cancellation or a spawn/wait error.
    _materialization_scope: hermit_replay::ReplayMaterializationScope,

    // Tokenless descriptor-table exits before this replay, for
    // the end-of-run check in an autonomous (exact) replay.
    tokenless_baseline: usize,
    exact: bool,
}

impl Replay {
    /// Spawns a new replay using the provided base directory where the replay
    /// data is stored.
    pub async fn spawn(
        dir: &Path,
        capture_output: bool,
        gdbserver: Option<u16>,
        mounts: &[Mount],
        write_output_files: bool,
    ) -> Result<Self, Error> {
        let metadata = Metadata::load(dir)?;
        crate::cpu_profile_admission::check_record_or_replay(metadata.cpu_profile)?;
        if let Some(reason) = &metadata.replay_refused {
            // A policy refusal (exit 122), as the version gate below is.
            return Err(crate::metadata::record_format_refusal(format!(
                "This recording cannot be replayed faithfully: {reason}"
            )));
        }

        let recording_version = &metadata.version;
        let replayer_version = &RECORD_VERSION;
        if !replayer_version.compatible_with(recording_version) {
            return Err(crate::metadata::record_format_refusal(format!(
                "Version mismatch, recording version {:?}, replayer version {:?}; record it \
                 again with this build, or replay it with the build that made it",
                recording_version, replayer_version
            )));
        }

        let mut command = metadata.command();

        if capture_output {
            command.stdin(Stdio::null());
            command.stdout(Stdio::piped());
            command.stderr(Stdio::piped());
        }

        let mut config = record_or_replay_config(dir);
        config.replaying = true;
        // Whether the recording served a guest's write to its own memory on a
        // read-only `/proc`: the recording's decision, never re-made here (a
        // recording without it served none). This host's policy cannot change
        // the replay, whose forced writes go through `PTRACE_POKEDATA`, which
        // forces under every policy; a host that would decide otherwise is
        // named.
        config.proc_mem_force = crate::metadata::replay_proc_mem_force(&metadata);
        crate::proc_mount::report_proc_mem_mismatch(
            metadata.proc_readonly,
            &metadata.proc_mem_force,
            &crate::proc_mem_probe::arm(),
        );
        config.replay_write_output_files = write_output_files;
        // The profile the recording ran, which `record` resolved before it
        // started (absent in an old recording: x86-64-v2). Never the profile
        // this invocation would choose, and never derived again from the
        // program: a replay runs the CPU its recording saw.
        config.cpu_profile = metadata.cpu_profile;
        if let Some(recorded) = qualified_host_facts(&metadata, gdbserver.is_some())? {
            config.cpu_profile_host = Some(recorded);
        }
        // Recorder events contain the raw bytes from the recording namespace.
        // Reapply Detcore's sanitizer with the recording-time mount IDs, not
        // the unrelated IDs of this fresh replay namespace.
        config.mountinfo_root_rewrites = metadata.mountinfo_root_rewrites.clone();
        config.mountinfo_mount_ids = metadata.mountinfo_mount_ids.clone();
        config.mountinfo_mount_ids_captured = metadata.mountinfo_mount_ids_captured;
        config.mount_id_assignment_order = metadata.mount_id_assignment_order.clone();
        // The recording container's mount table: the guest's mountinfo and
        // mounts read the bytes they read at recording.
        config.container_mount_table = metadata.container_mount_table.clone();
        // The recording's `/proc` level: a replay sees the names its recording
        // saw.
        config.proc_level = metadata.proc_level.unwrap_or_default();
        // The recording's schedule: a chaos recording replays under its seed.
        metadata.schedule.apply(&mut config);
        // The RCB coordinates the event stream counts: admit only this
        // replay's own identity, before the chroot or any guest exists.
        crate::metadata::admit_recorded_rcb_identity(
            &config,
            &metadata,
            &format!("hermit replay {}", dir.display()),
        )?;
        let sequentialize_threads = config.sequentialize_threads;

        let (chroot, bootstrap_program, materialization_scope, replay_mounts) =
            prepare_chroot(dir, &metadata, mounts)
                .context("Failed to create chroot environment")?;
        // `Command::program` resets argv[0], so restore the recorded value.
        command.program(&bootstrap_program).arg0(&metadata.arg0);

        for mount in replay_mounts {
            command.mount(mount);
        }

        // bind mount fbcode otherwise many program can fail to execve due to missing
        // shared libraries. This path only exists on Meta hosts; skip it elsewhere
        // (e.g. generic external CI runners) where the missing source would make
        // mount(2) fail with ENOENT.
        //
        // The bind-mount target directory is created here, in the parent process,
        // rather than via `Mount::touch_target()`. `touch_target` defers directory
        // creation to the cloned child immediately before `execve`, where
        // reverie-process runs it on a fixed 4 KiB clone stack (see
        // reverie-process `clone.rs`). Its `create_dir_all`/`touch_path` helpers
        // each place a `[0; PATH_MAX]` (4 KiB) buffer on that stack, overflowing
        // it and corrupting the `envp` pointer that the child then passes to
        // `execve`. That made the guest's initial `execve` fail with `EFAULT` on
        // every Meta-host replay (recording spawns without mounts, so it was
        // unaffected), so replay diverged from the recording at syscall #1.
        // Pre-creating the target keeps the child's pre-exec path allocation-free.
        let fbcode = Path::new("/usr/local/fbcode");
        if fbcode.exists() {
            // prepare_chroot created this target before recorded symlinks were
            // installed, so the controller-visible mount path cannot escape.
            let target = chroot.path().join("usr/local/fbcode");
            command.mount(Mount::bind(fbcode, &target).readonly());
            command.mount(
                Mount::new(target)
                    .flags(MountFlags::MS_BIND | MountFlags::MS_REMOUNT | MountFlags::MS_RDONLY),
            );
        }

        // Keep process-relative executable aliases (`/proc/self/exe`,
        // `/proc/thread-self/exe`, and `/proc/self/fd/N`) attached to the
        // replayed guest. Resolving those spellings in the controller would
        // select Hermit itself. The target is pre-created to avoid allocation
        // in reverie-process's small pre-exec clone stack.
        let proc_target = chroot.path().join("proc");
        command.mount(Mount::proc().allow_readonly_fallback().target(&proc_target));

        command.chroot(chroot.path());

        crate::cpu_profile_admission::refuse_unadmitted_launch(&config, true)?;
        // A sequentialized replay tells gdbserver not to serialize guests,
        // because Detcore already does.
        let gdbserver = gdbserver.map(crate::gdbserver::connection).transpose()?;
        crate::install_fatal_core_register_reader();
        let exact = gdbserver.is_none();
        let tokenless_baseline = hermit_replay::descriptor_table_tokenless_exits();
        let tracer =
            hermit_replay::spawn_tracer(command, config, gdbserver, sequentialize_threads).await?;
        let proc_readonly = crate::proc_mount::guest_proc_readonly(tracer.guest_pid());
        crate::proc_mount::report_proc_mode(metadata.proc_readonly, proc_readonly);

        Ok(Self {
            tracer,
            chroot,
            _materialization_scope: materialization_scope,
            tokenless_baseline,
            exact,
        })
    }

    /// Waits with the original materialization/chroot guards held through cleanup.
    pub async fn wait(
        self,
        control: std::rc::Rc<crate::ptrace_completion::Control>,
    ) -> Result<ExitStatus, crate::Error> {
        let Self {
            tracer,
            chroot,
            _materialization_scope,
            tokenless_baseline,
            exact,
        } = self;
        let (exit_status, global_state) = crate::ptrace_completion::wait(tracer, control).await?;
        let terminal_outcome = global_state.terminal_outcome();
        let finalized = global_state.clean_up(false, &None).await;
        finish_replay_chroot(finalized, chroot)?;
        // Tokenless enforcement precedes the terminal outcome: a
        // scheduler-ended conversion must not accept the run.
        let terminal_present = exact_replay_outcome(
            exact,
            tokenless_baseline,
            hermit_replay::descriptor_table_tokenless_exits(),
            terminal_outcome.is_some(),
        )?;
        // A recording of a deadlocked guest replays to the same deadlock.
        if terminal_present {
            let outcome = terminal_outcome.expect("terminal outcome checked above");
            return Err(crate::Error::new(crate::SchedulerEndedRun::new(
                outcome, None,
            )));
        }
        Ok(exit_status)
    }

    /// Captures output with the same owner/guard contract as plain replay.
    pub async fn wait_with_output(
        self,
        control: std::rc::Rc<crate::ptrace_completion::Control>,
    ) -> Result<Output, crate::Error> {
        let Self {
            tracer,
            chroot,
            _materialization_scope,
            tokenless_baseline,
            exact,
        } = self;
        let (output, global_state) =
            crate::ptrace_completion::wait_with_output(tracer, control).await?;
        let terminal_outcome = global_state.terminal_outcome();
        let finalized = global_state.clean_up(false, &None).await;
        finish_replay_chroot(finalized, chroot)?;
        // As in wait(): the tokenless gate precedes the terminal
        // outcome, whose conversion must not accept the run.
        let terminal_present = exact_replay_outcome(
            exact,
            tokenless_baseline,
            hermit_replay::descriptor_table_tokenless_exits(),
            terminal_outcome.is_some(),
        )?;
        if terminal_present {
            let outcome = terminal_outcome.expect("terminal outcome checked above");
            return Err(crate::Error::new(crate::SchedulerEndedRun::new(
                outcome,
                Some(output),
            )));
        }
        Ok(output)
    }
}

/// The end-of-replay tokenless-exit gate and its ordering: in
/// an exact (autonomous) replay the named tokenless failure is
/// decided *before* a terminal outcome is honoured, so the
/// scheduler-ended conversion in verify can never accept a run
/// whose descriptor-table membership leaked. Returns whether a
/// terminal outcome is present for the caller to honour next.
fn exact_replay_outcome(
    exact: bool,
    tokenless_baseline: usize,
    tokenless_now: usize,
    terminal_present: bool,
) -> Result<bool, Error> {
    if exact {
        hermit_replay::check_descriptor_table_tokens(tokenless_baseline, tokenless_now)
            .map_err(Error::msg)?;
    }
    Ok(terminal_present)
}

// Explicit close still runs on finalization failure; retain its failure too.
fn finish_replay_chroot(finalized: Result<(), Error>, chroot: TempChroot) -> Result<(), Error> {
    let removed = chroot.remove().map_err(Error::from);
    detcore::combine_finalization(finalized, removed)
}

fn prepare_replay_mounts(chroot: &TempChroot, mounts: &[Mount]) -> io::Result<Vec<Mount>> {
    mounts
        .iter()
        .map(|mount| {
            let target = chroot.relpath(mount.get_target());
            let source_is_file = match mount.get_source() {
                Some(source) => fs::metadata(source)?.is_file(),
                None => false,
            };
            if source_is_file {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                match fs::symlink_metadata(&target) {
                    Ok(metadata) if metadata.file_type().is_file() => {}
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!(
                                "replay mount target {} is not a regular file",
                                target.display()
                            ),
                        ));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&target)?;
                    }
                    Err(error) => return Err(error),
                }
            } else {
                fs::create_dir_all(&target)?;
            }
            Ok(mount.clone().target(target))
        })
        .collect()
}

/// Creates the temporary chroot directory.
fn prepare_chroot(
    dir: &Path,
    metadata: &Metadata,
    mounts: &[Mount],
) -> io::Result<(
    TempChroot,
    PathBuf,
    hermit_replay::ReplayMaterializationScope,
    Vec<Mount>,
)> {
    let chroot = TempChroot::new_in(dir)?;

    // Mount targets must be created before recorded paths install symlinks.
    // prepare_replay_mounts uses controller-side path traversal, which is safe
    // only while this new chroot is empty; afterward a recorded absolute
    // symlink could redirect target creation outside the replay root.
    let replay_mounts = prepare_replay_mounts(&chroot, mounts)?;
    let fbcode = Path::new("/usr/local/fbcode");
    if fbcode.exists() {
        chroot.create_dir_all(fbcode)?;
    }
    let replay_root = crate::record_replay_path::open_directory_path(chroot.path())?;
    let materialization_scope =
        hermit_replay::ReplayMaterializationScope::new(replay_root.as_raw_fd())?;

    // These are replay-owned mount/alias points, so create them while the
    // chroot is still empty. No recorded symlink topology has been installed
    // yet, making TempChroot's path-based helpers safe here.
    chroot.create_dir_all(Path::new("/proc"))?;
    chroot.create_dir_all(Path::new("/dev"))?;
    chroot.symlink(Path::new("/proc/self/fd"), Path::new("/dev/fd"))?;

    let bootstrap = read_bootstrap_exec_event(dir, metadata)?;
    let ExecTarget::Materialize(target) = &bootstrap.target else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recorded bootstrap exec does not contain materializable path topology",
        ));
    };
    let target_path = PathBuf::from(OsString::from_vec(target.path.clone()));
    let root_snapshot = fs::canonicalize(
        dir.join(EXEC_FILES_NAME)
            .join(bootstrap.executable.digest.to_string()),
    )?;
    let canonical_chroot = fs::canonicalize(chroot.path())?;
    let controller_relative =
        padded_bootstrap_path(&canonical_chroot, bootstrap.request.path.len())?;
    let bootstrap_program = canonical_chroot.join(&controller_relative);

    // `TracerBuilder` validates the program before entering the chroot, so use
    // a padded private copy backed by the immutable recording snapshot. The
    // replayer overwrites this trapped pathname buffer with the recorded path
    // before Linux sees the exec, so kernel-built argv/auxv/stack state remains
    // identical to recording.
    stage_recorded_exec_image(
        &replay_root,
        &replay_root,
        &root_snapshot,
        &controller_relative,
        &[],
        &bootstrap.executable,
        true,
    )?;
    stage_recorded_exec_image(
        &replay_root,
        &replay_root,
        &root_snapshot,
        &bootstrap_program,
        &[],
        &bootstrap.executable,
        true,
    )?;
    stage_recorded_exec_image(
        &replay_root,
        &replay_root,
        &root_snapshot,
        &target_path,
        &target.symlinks,
        &bootstrap.executable,
        false,
    )?;

    crate::record_replay_path::ensure_directory_path_follow_final(
        &replay_root,
        &replay_root,
        &metadata.current_dir,
    )?;
    let replay_cwd = crate::record_replay_path::resolve_existing_path(
        &replay_root,
        &replay_root,
        &metadata.current_dir,
        false,
    )?
    .object;
    for dependency in &bootstrap.dependencies {
        let path = PathBuf::from(OsString::from_vec(dependency.path.clone()));
        let start = match &dependency.base {
            crate::event::ExecMaterializationBase::Root => &replay_root,
            crate::event::ExecMaterializationBase::Cwd => &replay_cwd,
            crate::event::ExecMaterializationBase::DirectoryFd(fd) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bootstrap dependency requires unavailable directory descriptor {fd}"),
                ));
            }
        };
        stage_recorded_exec_image(
            &replay_root,
            start,
            &dir.join(EXEC_FILES_NAME)
                .join(dependency.image.digest.to_string()),
            &path,
            &dependency.symlinks,
            &dependency.image,
            false,
        )?;
    }

    ensure_replay_standard_directories(&replay_root)?;

    Ok((
        chroot,
        bootstrap_program,
        materialization_scope,
        replay_mounts,
    ))
}

/// Chooses a controller-visible pathname whose byte length is at least the
/// recorded exec pathname, allowing the trapped pathname buffer to be safely
/// overwritten in place before kernel injection. Every component remains
/// within Linux NAME_MAX and the complete path remains below PATH_MAX.
fn padded_bootstrap_path(chroot: &Path, minimum_absolute_len: usize) -> io::Result<PathBuf> {
    const COMPONENT_LIMIT: usize = 255;
    const FINAL_COMPONENT_MINIMUM: usize = 3;

    let mut relative = PathBuf::from(".hermit-record-replay-bootstrap");
    loop {
        let prefix_len = chroot.join(&relative).as_os_str().as_bytes().len() + 1;
        let final_len = minimum_absolute_len
            .saturating_sub(prefix_len)
            .max(FINAL_COMPONENT_MINIMUM);
        if final_len <= COMPONENT_LIMIT {
            relative.push("e".repeat(final_len));
            break;
        }
        let directory_len = (final_len - COMPONENT_LIMIT).min(COMPONENT_LIMIT);
        relative.push("p".repeat(directory_len));
    }
    let absolute_len = chroot.join(&relative).as_os_str().as_bytes().len();
    if absolute_len < minimum_absolute_len || absolute_len >= libc::PATH_MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "cannot construct padded replay bootstrap path of at least {minimum_absolute_len} bytes"
            ),
        ));
    }
    Ok(relative)
}

/// Creates directories that may overlap recorded executable symlink topology.
/// Descriptor-only traversal keeps absolute symlink targets rooted inside the
/// replay chroot and rejects a final symlink instead of following host paths.
fn ensure_replay_standard_directories(replay_root: &OwnedFd) -> io::Result<()> {
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#653)
    // Successful recorded mkdir calls must have their parent in the replay root.
    crate::record_replay_path::ensure_directory_path_follow_final(
        replay_root,
        replay_root,
        Path::new("/tmp"),
    )?;
    crate::record_replay_path::ensure_directory_path_follow_final(
        replay_root,
        replay_root,
        Path::new("/var/tmp"),
    )
}

/// Reads the root thread's first successful exec without consuming the stream
/// used by the runtime replayer. Valid pre-exec events remain in that independent
/// runtime stream. The first successful exec is validated immediately so a later
/// exec cannot mask a corrupt bootstrap record.
fn read_bootstrap_exec_event(dir: &Path, metadata: &Metadata) -> io::Result<ExecEvent> {
    let mut events = EventReader::open(dir, &EventStreamId::root())?;
    let mut count = 0_u64;
    let exec = loop {
        let event = events.next_event().map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("no successful root exec after {count} events: {error}"),
            )
        })?;
        count = count.checked_add(1).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "root event count overflow before successful exec",
            )
        })?;
        if let Ok(SyscallEvent::Exec(exec)) = event.event {
            break exec;
        }
    };
    let expected_path = metadata.exe.as_os_str().as_bytes();
    if exec.request.dirfd != libc::AT_FDCWD
        || exec.request.flags != 0
        || exec.request.path != expected_path
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "recorded bootstrap exec request does not match metadata executable {:?}",
                metadata.exe
            ),
        ));
    }
    match &exec.target {
        ExecTarget::Materialize(materialization)
            if matches!(
                &materialization.base,
                crate::event::ExecMaterializationBase::Root
            ) && materialization.path == expected_path => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "recorded bootstrap exec is missing root-relative path topology",
            ));
        }
    }
    Ok(exec)
}

/// Materializes one immutable recorded image at its original guest pathname.
/// The source is opened without following symlinks and verified by digest;
/// destination traversal is confined to the pinned replay root and follows
/// only the symlinks captured in the bootstrap event.
fn stage_recorded_exec_image(
    replay_root: &OwnedFd,
    start: &OwnedFd,
    source_path: &Path,
    guest_path: &Path,
    symlinks: &[crate::record_replay_path::ResolvedSymlink],
    image: &ExecImage,
    require_absent: bool,
) -> io::Result<()> {
    if guest_path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bootstrap replay path is empty",
        ));
    }
    let mut source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(source_path)?;
    let metadata = source.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bootstrap replay source is not a regular file: {source_path:?}"),
        ));
    }
    let digest = detcore::Digest::digest_reader(&mut source)?;
    if digest != image.digest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "recorded bootstrap image digest mismatch: expected {}, found {}",
                image.digest, digest
            ),
        ));
    }
    source.seek(SeekFrom::Start(0))?;
    if require_absent {
        match crate::record_replay_path::resolve_existing_path(
            replay_root,
            start,
            guest_path,
            false,
        ) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("private replay bootstrap path already exists: {guest_path:?}"),
                ));
            }
        }
    }
    crate::record_replay_path::materialize_regular_file(
        replay_root,
        start,
        guest_path,
        symlinks,
        &mut source,
        image.digest,
        image.mode,
    )?;
    let staged =
        crate::record_replay_path::resolve_existing_path(replay_root, start, guest_path, false)?;
    hermit_replay::remember_materialized_object(replay_root.as_raw_fd(), staged.object.as_raw_fd())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A planted tokenless anomaly alongside a terminal outcome
    /// must fail by name (never be converted to an accepted
    /// scheduler-ended run); a clean terminal outcome is kept.
    #[test]
    fn tokenless_gate_precedes_a_terminal_outcome() {
        let failure = exact_replay_outcome(true, 3, 4, true)
            .expect_err("a planted tokenless exit must fail before the terminal outcome");
        assert!(
            format!("{failure:#}").contains("replay descriptor-table token missing"),
            "{failure:#}"
        );
        assert!(exact_replay_outcome(true, 3, 3, true).unwrap());
        assert!(!exact_replay_outcome(true, 3, 3, false).unwrap());
        assert!(exact_replay_outcome(false, 3, 4, true).unwrap());
    }

    /// A psABI-era recording renamed to the legacy profile is
    /// refused by name: legacy is only ever migrated to from
    /// pre-split versions at load, never named by a new recording.
    /// The era begins at 0x1a1, the version after the last pre-psABI
    /// one, whatever RECORD_VERSION is now; the last pre-psABI version
    /// itself is not refused here.
    #[test]
    fn replay_refuses_a_renamed_psabi_era_legacy_recording() {
        let legacy_at = |version: serde_json::Value| -> crate::metadata::Metadata {
            serde_json::from_value(serde_json::json!({
                "exe": "/bin/true",
                "program": "true",
                "arg0": "true",
                "args": [],
                "current_dir": "/",
                "hostname": null,
                "domainname": null,
                "envs": {},
                "version": version,
                "cpu_profile": "x86-64-v2-legacy",
            }))
            .unwrap()
        };
        for version in [
            serde_json::json!(0x1a1),
            serde_json::to_value(crate::metadata::RECORD_VERSION).unwrap(),
        ] {
            let refused = qualified_host_facts(&legacy_at(version.clone()), false).unwrap_err();
            assert!(
                format!("{refused:#}").contains("only a pre-split recording replays on it"),
                "version {version}: {refused:#}"
            );
        }
        let last_pre_psabi =
            serde_json::to_value(crate::metadata::LAST_PRE_PSABI_RECORD_VERSION).unwrap();
        assert_eq!(last_pre_psabi, serde_json::json!(0x1a0));
        assert!(matches!(
            qualified_host_facts(&legacy_at(last_pre_psabi), false),
            Ok(None)
        ));
    }

    /// Replay refuses a recording from before the inode numbering change
    /// (RECORD_VERSION 0x123) as soon as it reads the metadata, before it
    /// starts the guest, whose procfs reads would otherwise be re-rendered
    /// with numbers the recording's guest never saw.
    #[tokio::test]
    async fn replay_refuses_a_recording_from_before_inode_request_ordinals() {
        let dir = tempfile::tempdir().unwrap();
        let metadata = serde_json::json!({
            "exe": "/bin/true",
            "program": "true",
            "arg0": "true",
            "args": [],
            "current_dir": "/",
            "hostname": null,
            "domainname": null,
            "envs": {},
            "version": 0x122,
        });
        fs::write(
            dir.path().join(crate::consts::METADATA_NAME),
            metadata.to_string(),
        )
        .unwrap();
        let error = match Replay::spawn(dir.path(), false, None, &[], false).await {
            Ok(_) => panic!("replay accepted a 0x122 recording"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("Version mismatch, recording version RecordVersion(290)"),
            "unexpected refusal: {error}"
        );
    }

    /// Conservative Unix pairing changes which SCM_RIGHTS fstat probes enter
    /// a binary recording. The preceding epoch must be refused before any
    /// guest or event stream is opened, not accepted until a later desync.
    #[tokio::test]
    async fn replay_refuses_recordings_from_before_conservative_unix_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let metadata = serde_json::json!({
            "exe": "/hermit-version-regression/must-not-start",
            "program": "must-not-start",
            "arg0": "must-not-start",
            "args": [],
            "current_dir": "/",
            "hostname": null,
            "domainname": null,
            "envs": {},
            "version": 0x196,
        });
        fs::write(
            dir.path().join(crate::consts::METADATA_NAME),
            metadata.to_string(),
        )
        .unwrap();
        let error = match Replay::spawn(dir.path(), false, None, &[], false).await {
            Ok(_) => panic!("replay accepted the pre-pairing 0x196 recording"),
            Err(error) => error,
        };
        assert!(
            error.is::<detcore::preemptions::RecordFormatRefusal>(),
            "a version mismatch is the policy refusal, not an internal failure: {error:#}"
        );
        let error = error.to_string();
        assert!(
            error.contains("Version mismatch, recording version RecordVersion(406)"),
            "the old epoch must be refused before guest startup: {error}"
        );
        assert!(
            error.contains(&format!("replayer version {RECORD_VERSION:?}")),
            "the refusal must identify this replayer's epoch: {error}"
        );
    }

    /// A recording at the current epoch states the RCB identity its event
    /// stream counts: none stated, one this build does not know, and one
    /// for another (backend-local) clock are each the typed policy
    /// refusal before the guest starts, not an internal failure.
    #[tokio::test]
    async fn replay_refuses_a_recording_without_this_runs_rcb_identity() {
        // The fixture binds the psABI v2 table digest a
        // current-version recording carries, so spawn reaches the
        // RCB-identity refusal this test asserts instead of the
        // table-digest one.
        let profile = detcore_model::cpu_profile::CpuProfile::X86_64V2;
        let digest = crate::record::hex_digest(&detcore::virtual_cpuid_digest(&detcore::Config {
            cpu_profile: profile,
            ..Default::default()
        }));
        for (identity, cause) in [
            (None, "states no RCB coordinate identity"),
            (
                Some(serde_json::json!("rcb:cond-retired:user:v9")),
                "unknown RCB coordinate identity",
            ),
            (
                Some(serde_json::json!({"backend_local": "test:other-clock:v1"})),
                "test:other-clock:v1",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut metadata = serde_json::json!({
                "exe": "/bin/true",
                "program": "true",
                "arg0": "true",
                "args": [],
                "current_dir": "/",
                "hostname": null,
                "domainname": null,
                "envs": {},
                "cpu_profile": serde_json::to_value(profile).unwrap(),
                "cpu_table_digest": digest.clone(),
                "version": serde_json::to_value(RECORD_VERSION).unwrap(),
            });
            if let Some(identity) = identity {
                metadata["rcb_identity"] = identity;
            }
            fs::write(
                dir.path().join(crate::consts::METADATA_NAME),
                metadata.to_string(),
            )
            .unwrap();
            let error = match Replay::spawn(dir.path(), false, None, &[], false).await {
                Ok(_) => panic!("replay accepted a recording without this run's RCB identity"),
                Err(error) => error,
            };
            assert!(
                error.is::<detcore::preemptions::RecordFormatRefusal>(),
                "{error:#}"
            );
            assert!(format!("{error:#}").contains(cause), "{error:#}");
        }
    }

    /// A recording whose run recorded a replay refusal is refused before the
    /// guest starts, with the recorded reason
    /// (https://github.com/rrnewton/hermit/issues/3994).
    #[tokio::test]
    async fn replay_refuses_a_recording_that_recorded_a_replay_refusal() {
        for reason in [
            "a SIGKILL victim had a background operation outstanding",
            // The recorder's reason for a successful TIOCLINUX
            // (https://github.com/facebookexperimental/hermit/issues/546).
            "TIOCLINUX succeeded on a virtual console; its result depends on its subcommand, and \
             this recording keeps only the value it returned, not the byte some subcommands \
             write through the argument",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let metadata = serde_json::json!({
                "exe": "/bin/true",
                "program": "true",
                "arg0": "true",
                "args": [],
                "current_dir": "/",
                "hostname": null,
                "domainname": null,
                "envs": {},
                "version": serde_json::to_value(RECORD_VERSION).unwrap(),
                "replay_refused": reason,
            });
            fs::write(
                dir.path().join(crate::consts::METADATA_NAME),
                metadata.to_string(),
            )
            .unwrap();
            let error = match Replay::spawn(dir.path(), false, None, &[], false).await {
                Ok(_) => panic!("replay accepted a recording that refuses replay"),
                Err(error) => error,
            };
            // A policy refusal (exit 122), typed as the version gate's is.
            assert!(
                error.is::<detcore::preemptions::RecordFormatRefusal>(),
                "a refused replay is the policy refusal, not an internal failure: {error:#}"
            );
            let message = error.to_string();
            assert!(
                message.contains(&format!("cannot be replayed faithfully: {reason}")),
                "unexpected refusal: {message}"
            );
            assert_eq!(
                crate::SerializableError::from(error).kind(),
                crate::FailureKind::PolicyRefusal
            );
        }
    }

    #[test]
    fn private_bootstrap_path_is_long_enough_without_oversized_components() {
        let chroot = Path::new("/tmp/replay-root");
        let minimum = 3_000;
        let relative = padded_bootstrap_path(chroot, minimum).unwrap();
        let absolute = chroot.join(&relative);

        assert!(absolute.as_os_str().as_bytes().len() >= minimum);
        assert!(absolute.as_os_str().as_bytes().len() < libc::PATH_MAX as usize);
        assert!(
            relative
                .components()
                .all(|component| component.as_os_str().as_bytes().len() <= 255)
        );
    }

    #[test]
    fn private_bootstrap_staging_rejects_regular_file_collision() {
        let data = tempfile::tempdir().unwrap();
        let source_path = data.path().join("source");
        fs::write(&source_path, b"recorded").unwrap();
        let chroot = TempChroot::new_in(data.path()).unwrap();
        let destination = Path::new("/private-bootstrap");
        fs::write(chroot.relpath(destination), b"collision").unwrap();
        let replay_root = crate::record_replay_path::open_directory_path(chroot.path()).unwrap();
        let image = ExecImage {
            digest: detcore::Digest::new(b"recorded"),
            mode: 0o755,
        };

        let error = stage_recorded_exec_image(
            &replay_root,
            &replay_root,
            &source_path,
            destination,
            &[],
            &image,
            true,
        )
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(chroot.relpath(destination)).unwrap(), b"collision");
    }

    #[test]
    fn materialization_scope_retires_pins_on_early_error() {
        let data = tempfile::tempdir().unwrap();
        let source_path = data.path().join("source");
        fs::write(&source_path, b"recorded").unwrap();
        let chroot = TempChroot::new_in(data.path()).unwrap();
        let replay_root = crate::record_replay_path::open_directory_path(chroot.path()).unwrap();
        let image = ExecImage {
            digest: detcore::Digest::new(b"recorded"),
            mode: 0o755,
        };

        let result: io::Result<()> = (|| {
            let _scope = hermit_replay::ReplayMaterializationScope::new(replay_root.as_raw_fd())?;
            stage_recorded_exec_image(
                &replay_root,
                &replay_root,
                &source_path,
                Path::new("/staged"),
                &[],
                &image,
                false,
            )?;
            assert_eq!(
                hermit_replay::registered_materialized_count(replay_root.as_raw_fd()),
                1
            );
            Err(io::Error::other("forced post-staging failure"))
        })();

        assert!(result.is_err());
        assert_eq!(
            hermit_replay::registered_materialized_count(replay_root.as_raw_fd()),
            0
        );
    }

    #[test]
    fn replay_directory_creation_cannot_follow_absolute_symlink_outside_root() {
        let data = tempfile::tempdir().unwrap();
        let chroot = TempChroot::new_in(data.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let canary = outside.path().join("canary");
        fs::write(&canary, b"untouched").unwrap();
        std::os::unix::fs::symlink(outside.path(), chroot.relpath(Path::new("/work"))).unwrap();

        let replay_root = crate::record_replay_path::open_directory_path(chroot.path()).unwrap();
        crate::record_replay_path::ensure_directory_path(
            &replay_root,
            &replay_root,
            Path::new("/work/created"),
        )
        .unwrap();
        ensure_replay_standard_directories(&replay_root).unwrap();

        assert!(!outside.path().join("created").exists());
        assert_eq!(fs::read(&canary).unwrap(), b"untouched");
        assert!(chroot.relpath(outside.path()).join("created").is_dir());
    }

    #[test]
    fn requested_mount_targets_are_rebased_into_the_replay_chroot() {
        let data_dir = tempfile::tempdir().unwrap();
        let chroot = TempChroot::new_in(data_dir.path()).unwrap();
        let mounts = prepare_replay_mounts(&chroot, &[Mount::tmpfs("/test")]).unwrap();

        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].get_target(), chroot.path().join("test"));
        assert!(chroot.path().join("test").is_dir());
    }

    #[test]
    fn mount_targets_preempt_recorded_symlink_redirection() {
        let data_dir = tempfile::tempdir().unwrap();
        let chroot = TempChroot::new_in(data_dir.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mounts = prepare_replay_mounts(&chroot, &[Mount::tmpfs("/work/inside")]).unwrap();

        assert_eq!(mounts[0].get_target(), chroot.path().join("work/inside"));
        assert!(chroot.path().join("work/inside").is_dir());
        let error = std::os::unix::fs::symlink(outside.path(), chroot.path().join("work"))
            .expect_err("a later recorded symlink must not replace a prepared mount path");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(!outside.path().join("inside").exists());
    }

    #[test]
    fn existing_regular_file_is_a_valid_replay_bind_target() {
        let data_dir = tempfile::tempdir().unwrap();
        let source = data_dir.path().join("source");
        fs::write(&source, b"source").unwrap();
        let chroot = TempChroot::new_in(data_dir.path()).unwrap();
        let target = chroot.path().join("mounted-file");
        fs::write(&target, b"existing").unwrap();

        let mounts =
            prepare_replay_mounts(&chroot, &[Mount::bind(&source, "/mounted-file")]).unwrap();

        assert_eq!(mounts[0].get_target(), target);
        assert_eq!(
            fs::read(chroot.path().join("mounted-file")).unwrap(),
            b"existing"
        );
    }
}

#[cfg(test)]
mod finalization_tests {
    use super::*;

    #[tokio::test]
    async fn terminal_error_does_not_skip_explicit_chroot_close() {
        let directory = tempfile::tempdir().unwrap();
        let chroot = TempChroot::new_in(directory.path()).unwrap();
        let path = chroot.path().to_owned();
        fs::write(path.join("backing"), b"owned until finalization").unwrap();
        let error = finish_replay_chroot(
            Err(crate::error::terminal_replay_refusal_for_test().await),
            chroot,
        )
        .unwrap_err();
        assert!(error.is::<detcore::TerminalReplayRefusal>());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn terminal_and_explicit_close_errors_are_both_retained() {
        let directory = tempfile::tempdir().unwrap();
        let chroot = TempChroot::new_in(directory.path()).unwrap();
        let path = chroot.path().to_owned();
        let moved = directory.path().join("original-root");
        fs::rename(&path, &moved).unwrap();
        fs::write(&path, b"not a directory").unwrap();
        let error = finish_replay_chroot(
            Err(crate::error::terminal_replay_refusal_for_test().await),
            chroot,
        )
        .unwrap_err();
        let pair = error
            .downcast_ref::<detcore::FinalizationFailure>()
            .unwrap();
        assert!(pair.primary().is::<detcore::TerminalReplayRefusal>());
        assert!(pair.secondary().is::<io::Error>());
        assert!(moved.is_dir());
    }
}
