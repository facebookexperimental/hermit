/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;

use hermit_record::Tracer;
use reverie::ExitStatus;
use reverie::process::Command;
use reverie::process::Output;

use crate::consts::EXE_NAME;
use crate::consts::METADATA_NAME;
use crate::error::Context;
use crate::error::Error;
use crate::metadata::Metadata;
use crate::metadata::RecordOptions;
use crate::metadata::record_or_replay_config;
use crate::ptrace_completion::Control;
use crate::ptrace_completion::{self};

type MountIdentityProvenance = Option<(Vec<u64>, Vec<u64>)>;

/// Represents a recording that is currently running.
pub struct Record {
    /// The running tracee.
    tracer: Tracer,
    metadata: Metadata,
    metadata_path: PathBuf,
    /// This recording's claim on its test-hook note, which only its own
    /// finalization reads (`detcore::detlog::Recording`).
    recording: detcore::detlog::Recording,
}

impl Record {
    /// Spawns a recording with exact mountinfo provenance captured from the
    /// completed recording container namespace.
    ///
    /// `options` are what `record start` chose; `None` is a library caller
    /// that chose nothing, whose recording names no network choice and takes
    /// the default `/proc` level, CPU profile and schedule.
    pub async fn spawn_with_mountinfo(
        command: Command,
        dir: &Path,
        mountinfo: crate::MountProvenance,
        mountinfo_mount_ids: Option<Vec<u64>>,
        options: Option<RecordOptions>,
    ) -> Result<Self, Error> {
        // Every recording starts here, whichever API later completes it: it
        // takes an identity of its own, under which the recorder files its
        // test-hook note. This comes before anything else: a directory that a
        // live recording in this process already records into is refused by
        // name (`RecordingInProgress`), and a start that fails later drops its
        // identity and clears nothing of another recording's.
        let recording = detcore::detlog::Recording::begin(dir)?;
        let local_networking = options.as_ref().map(|options| options.local_networking);
        let options = options.unwrap_or_default();
        // A tape schedule and its bytes travel together, checked once here:
        // either alone would record one schedule and state another.
        if let (crate::metadata::RecordedSchedule::ChaosChoiceTape { tape, .. }, Some(bytes)) =
            (options.schedule, &options.choice_tape)
            && detcore::Digest::new(bytes) != tape
        {
            anyhow::bail!(
                "the schedule states tape {tape}, but the bytes given aren't that tape \
                 (RecordOptions::choice_tape beside RecordedSchedule::ChaosChoiceTape)"
            );
        }
        if options.schedule.has_choice_tape() != options.choice_tape.is_some() {
            anyhow::bail!(
                "a recording scheduled by a choice tape needs the tape's bytes, and tape \
                 bytes need that schedule (RecordOptions::choice_tape beside \
                 RecordedSchedule::ChaosChoiceTape)"
            );
        }
        let cpu_profile = options.cpu_profile;
        crate::cpu_profile_admission::check_record(cpu_profile)?;
        let mut metadata = Metadata::new(&command)?;
        metadata.local_networking = local_networking;
        // A recording always names its level, so its replay does not depend
        // on the replaying Hermit's default.
        metadata.proc_level = Some(options.proc_level);
        metadata.schedule = options.schedule;
        // The tape goes into the recording before its metadata states it and
        // before any guest starts. Both phases answer choices from this
        // copy, so a caller editing the file it named cannot move either.
        if let Some(tape) = &options.choice_tape {
            let path = dir.join(crate::consts::CHOICE_TAPE_NAME);
            fs::write(&path, tape)
                .with_context(|| format!("Failed to record the choice tape {:?}", path))?;
        }
        // Under x86-64-v3 the host must qualify, and the recording binds the
        // host facts the guest's answers come from
        // (https://github.com/rrnewton/hermit/issues/4243).
        let cpu_profile_host = if cpu_profile.is_default() {
            None
        } else {
            let request = crate::cpu_profile_admission::record_or_replay_request(false);
            let (_probe, host) = crate::cpu_profile_admission::admit(&request).map_err(|why| {
                crate::cpu_profile_admission::CpuProfileRefusal::new(cpu_profile, why)
            })?;
            Some(host)
        };
        metadata.cpu_profile = cpu_profile;
        metadata.cpu_profile_host = cpu_profile_host.clone();
        metadata.cpu_profile_residual = (cpu_profile
            == detcore_model::cpu_profile::CpuProfile::X86_64V3)
            .then(|| detcore_model::cpu_profile::V3_RESIDUAL.to_owned());
        metadata.mountinfo_root_rewrites = mountinfo.root_rewrites;
        metadata.container_mount_table = mountinfo.container_mount_table;
        metadata.mountinfo_mount_ids_captured = mountinfo_mount_ids.is_some();
        metadata.mountinfo_mount_ids = mountinfo_mount_ids.unwrap_or_default();

        let exe = dir.join(EXE_NAME);

        // Record the full program executable to `{hermit_data}/{id}/exe`.
        //
        // TODO: Handle shebang lines.
        fs::copy(&metadata.exe, &exe)
            .with_context(|| format!("Failed to record {:?}", metadata.exe))?;

        let mut config = record_or_replay_config(dir);
        config.cpu_profile = cpu_profile;
        config.cpu_profile_host = cpu_profile_host;
        // The host's `/proc/<pid>/mem` forced-write policy decides whether
        // the recording serves a guest's write to its own memory on a
        // read-only `/proc`; its replays take the same decision from here.
        let proc_mem_force = crate::proc_mem_probe::arm();
        metadata.proc_mem_force = proc_mem_force.clone();
        config.proc_mem_force = proc_mem_force;
        // Every profile whose table a future replayer must be able to
        // tell from another binds its digest. The legacy v2 table is
        // the exception: recordings of its era carry no digest, and
        // it is never chosen for a new recording.
        if cpu_profile != detcore_model::cpu_profile::CpuProfile::X86_64V2LegacyBroadwell {
            metadata.cpu_table_digest = Some(hex_digest(&detcore::virtual_cpuid_digest(&config)));
        }

        // The coordinates this recording's event stream will count, stated
        // before the guest starts so a replay can admit only the same
        // identity. A contradicted clock claim refuses here, by name.
        metadata.rcb_identity = Some(
            detcore::preemptions::boundary_recording::history_identity_to_json(
                &crate::metadata::record_rcb_identity(&config)?,
            ),
        );
        let metadata_path = dir.join(METADATA_NAME);
        write_metadata(fs::File::create(&metadata_path)?, &metadata)
            .context("Failed to serialize metadata")?;

        config.mountinfo_root_rewrites = metadata.mountinfo_root_rewrites.clone();
        config.mountinfo_mount_ids = metadata.mountinfo_mount_ids.clone();
        config.mountinfo_mount_ids_captured = metadata.mountinfo_mount_ids_captured;
        config.mount_id_assignment_order = metadata.mount_id_assignment_order.clone();
        config.container_mount_table = metadata.container_mount_table.clone();
        config.proc_level = metadata.proc_level.unwrap_or_default();
        metadata.schedule.apply(&mut config, dir)?;

        crate::cpu_profile_admission::refuse_unadmitted_launch(&config, true)?;
        crate::install_fatal_core_register_reader();
        let tracer = hermit_record::spawn_tracer(command, config).await?;

        metadata.proc_readonly = crate::proc_mount::guest_proc_readonly(tracer.guest_pid());
        crate::proc_mount::report_proc_mode(None, metadata.proc_readonly);

        Ok(Self {
            tracer,
            metadata,
            metadata_path,
            recording,
        })
    }

    fn persist_completed_metadata(
        metadata: &mut Metadata,
        metadata_path: &Path,
        provenance: Option<(Vec<u64>, Vec<u64>)>,
        recording: &detcore::detlog::Recording,
    ) -> Result<(), Error> {
        if let Some((mountinfo_order, assignment_order)) = provenance {
            metadata.mountinfo_mount_ids = mountinfo_order;
            metadata.mountinfo_mount_ids_captured = true;
            metadata.mount_id_assignment_order = assignment_order;
        }
        metadata.replay_refused = recording.replay_refusal();
        // Also persist the proc mode observed after guest setup, even when no
        // mount-identity provenance was collected. Do this only after joining
        // the recording, so a metadata write failure cannot abandon a tracee.
        write_metadata_atomically(metadata, metadata_path)
    }

    /// The error of a recording whose run failed, after its directory is
    /// marked as one replay refuses when the run recorded a replay refusal
    /// (`refusal`, from `detcore::detlog::Recording::replay_refusal`): the run stopped
    /// on an operation that cannot be replayed faithfully, and the directory,
    /// which a library caller keeps, must refuse replay by name at load. The
    /// mark is written with `write` (atomically, after the run's cleanup)
    /// and `error` is returned unchanged. A mark that cannot be written is
    /// named in the returned error, never reported as made. Without a
    /// refusal nothing is written.
    fn mark_failed_recording(
        metadata: &mut Metadata,
        metadata_path: &Path,
        error: Error,
        refusal: Option<String>,
        write: impl FnOnce(&Metadata, &Path) -> Result<(), Error>,
    ) -> Error {
        let Some(reason) = refusal else {
            return error;
        };
        metadata.replay_refused = Some(reason);
        match write(metadata, metadata_path) {
            Ok(()) => error,
            Err(write_error) => error.context(format!(
                "the recording could not be marked unreplayable ({write_error:#}); if this \
                 directory is kept, it must not be replayed"
            )),
        }
    }

    fn finish_completed_metadata(
        metadata: &mut Metadata,
        metadata_path: &Path,
        provenance: Result<MountIdentityProvenance, Error>,
        finalized: Result<(), Error>,
        recording: &detcore::detlog::Recording,
    ) -> Result<(), Error> {
        let provenance = detcore::combine_finalization(provenance, finalized)?;
        Self::persist_completed_metadata(metadata, metadata_path, provenance, recording)
    }

    /// Waits for the recording to finish and returns its exit status.
    pub async fn wait(self, control: Rc<Control>) -> Result<ExitStatus, Error> {
        let Self {
            tracer,
            mut metadata,
            metadata_path,
            recording,
        } = self;
        let (exit_status, global_state) = match ptrace_completion::wait(tracer, control).await {
            Ok(completed) => completed,
            Err(error) => {
                return Err(Self::mark_failed_recording(
                    &mut metadata,
                    &metadata_path,
                    error,
                    recording.replay_refusal(),
                    write_metadata_atomically,
                ));
            }
        };
        let terminal_outcome = global_state.terminal_outcome();
        let provenance = global_state
            .mount_identity_provenance()
            .map(|value| value.map(|p| (p.mountinfo_order, p.assignment_order)))
            .map_err(Error::msg);
        let finalized = global_state.clean_up(false, &None).await;
        // Publish completed metadata only after provenance and finalization succeed.
        Self::finish_completed_metadata(
            &mut metadata,
            &metadata_path,
            provenance,
            finalized,
            &recording,
        )?;
        // A deadlocked guest's recording is complete: its replay deadlocks at
        // the same point.
        if let Some(outcome) = terminal_outcome {
            return Err(Error::new(crate::SchedulerEndedRun::new(outcome, None)));
        }
        Ok(exit_status)
    }

    /// Waits for the recording to finish and collects its output.
    pub async fn wait_with_output(self, control: Rc<Control>) -> Result<Output, Error> {
        let Self {
            tracer,
            mut metadata,
            metadata_path,
            recording,
        } = self;
        let (output, global_state) =
            match ptrace_completion::wait_with_output(tracer, control).await {
                Ok(completed) => completed,
                Err(error) => {
                    return Err(Self::mark_failed_recording(
                        &mut metadata,
                        &metadata_path,
                        error,
                        recording.replay_refusal(),
                        write_metadata_atomically,
                    ));
                }
            };
        let terminal_outcome = global_state.terminal_outcome();
        let provenance = global_state
            .mount_identity_provenance()
            .map(|value| value.map(|p| (p.mountinfo_order, p.assignment_order)))
            .map_err(Error::msg);
        let finalized = global_state.clean_up(false, &None).await;
        // Publish completed metadata only after provenance and finalization succeed.
        Self::finish_completed_metadata(
            &mut metadata,
            &metadata_path,
            provenance,
            finalized,
            &recording,
        )?;
        if let Some(outcome) = terminal_outcome {
            return Err(Error::new(crate::SchedulerEndedRun::new(
                outcome,
                Some(output),
            )));
        }
        Ok(output)
    }
}

/// The lowercase hex form of a digest, as the recording stores it.
pub(crate) fn hex_digest(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Writes a recording's metadata as pretty JSON through a buffer: serde_json
/// issues one write(2) per token to an unbuffered file, and a container mount
/// table makes that thousands of lines.
fn write_metadata(file: impl std::io::Write, metadata: &Metadata) -> std::io::Result<()> {
    let mut writer = std::io::BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, metadata)?;
    std::io::Write::flush(&mut writer)
}

/// Replaces `metadata_path` with `metadata` atomically: a temporary file in
/// the same directory, renamed over it, so a reader sees the old complete
/// file or the new one. It is not synced.
fn write_metadata_atomically(metadata: &Metadata, metadata_path: &Path) -> Result<(), Error> {
    let directory = metadata_path
        .parent()
        .ok_or_else(|| Error::msg("recording metadata path has no parent"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    write_metadata(temporary.as_file_mut(), metadata)
        .context("Failed to serialize final recording metadata")?;
    temporary
        .persist(metadata_path)
        .map_err(|error| error.error)
        .context("Failed to persist final recording metadata")?;
    Ok(())
}

#[cfg(test)]
mod finalization_tests {
    use detcore::detlog;

    use super::*;

    #[tokio::test]
    async fn failed_finalization_preserves_original_metadata_bytes_and_provenance_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("metadata.json");
        let mut metadata = Metadata::new(&Command::new(std::env::current_exe().unwrap())).unwrap();
        let recording = detlog::Recording::begin(directory.path()).unwrap();
        for provenance_fails in [false, true] {
            fs::write(&path, b"original metadata sentinel").unwrap();
            let provenance = if provenance_fails {
                Err(Error::msg("provenance failed first"))
            } else {
                Ok(None)
            };
            let error = Record::finish_completed_metadata(
                &mut metadata,
                &path,
                provenance,
                Err(crate::error::terminal_replay_refusal_for_test().await),
                &recording,
            )
            .unwrap_err();
            assert_eq!(fs::read(&path).unwrap(), b"original metadata sentinel");
            assert_eq!(
                crate::SerializableError::from(error).kind(),
                if provenance_fails {
                    crate::FailureKind::Error
                } else {
                    crate::FailureKind::PolicyRefusal
                }
            );
        }
        Record::finish_completed_metadata(&mut metadata, &path, Ok(None), Ok(()), &recording)
            .unwrap();
        let actual: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(actual.is_object());
    }

    /// A failed recording that recorded a replay refusal is marked with it
    /// and keeps its error, typed and classified as it was; a mark that
    /// cannot be written is named and never reported as made; with no
    /// refusal nothing is written and the error is unchanged.
    #[tokio::test]
    async fn a_failed_recording_is_marked_with_its_replay_refusal() {
        const REASON: &str = "TIOCGPTPEER is unsupported under record and replay";
        let refusal = || {
            Error::new(reverie::Error::Tool(
                anyhow::Error::new(detcore::UnsupportedSyscallError(
                    reverie::syscalls::Sysno::ioctl,
                ))
                .context(REASON),
            ))
        };
        let classified = |error: Error| crate::SerializableError::from(error).kind();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("metadata.json");
        let mut metadata = Metadata::new(&Command::new(std::env::current_exe().unwrap())).unwrap();

        // Written: the directory refuses replay with the reason.
        let error = Record::mark_failed_recording(
            &mut metadata,
            &path,
            refusal(),
            Some(REASON.to_owned()),
            write_metadata_atomically,
        );
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["replay_refused"], REASON);
        assert!(!format!("{error:#}").contains("could not be marked"));
        assert_eq!(classified(error), crate::FailureKind::PolicyRefusal);

        // Not written: the failure is named, the error keeps its class.
        fs::write(&path, b"original metadata sentinel").unwrap();
        let error = Record::mark_failed_recording(
            &mut metadata,
            &path,
            refusal(),
            Some(REASON.to_owned()),
            |_, _| Err(Error::msg("disk full")),
        );
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("could not be marked unreplayable (disk full)")
                && rendered.contains("it must not be replayed")
                && rendered.contains(REASON),
            "{rendered}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"original metadata sentinel");
        assert_eq!(classified(error), crate::FailureKind::PolicyRefusal);

        // No refusal recorded: nothing is written, the error is unchanged.
        let mut unmarked = Metadata::new(&Command::new(std::env::current_exe().unwrap())).unwrap();
        let error = Record::mark_failed_recording(
            &mut unmarked,
            &path,
            Error::msg("an unrelated failure"),
            None,
            |_, _| panic!("nothing is written without a refusal"),
        );
        assert_eq!(format!("{error:#}"), "an unrelated failure");
        assert_eq!(unmarked.replay_refused, None);
        assert_eq!(fs::read(&path).unwrap(), b"original metadata sentinel");
    }

    /// Starts a recording as every recording starts, through
    /// `Record::spawn_with_mountinfo`, of a program that does not exist: the
    /// start runs, and fails before any guest runs. Returns its error, as
    /// rendered.
    async fn start_a_recording(directory: &Path) -> String {
        let missing = Command::new("/definitely/missing/hermit-test-hook-note");
        let provenance = crate::MountProvenance::default();
        let start = Record::spawn_with_mountinfo(missing, directory, provenance, None, None);
        let Err(error) = start.await else {
            panic!("a missing program starts no guest");
        };
        format!("{error:#}")
    }

    /// The `replay_refused` of the metadata at `path`; `None` when none was
    /// written.
    fn persisted_refusal(path: &Path) -> Option<String> {
        let bytes = fs::read(path).ok()?;
        let metadata: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        metadata["replay_refused"].as_str().map(str::to_owned)
    }

    /// A writer of a finished recording's metadata, as both completion APIs
    /// write it: `Record::wait` and `Record::wait_with_output` persist a
    /// completed recording through `finish_completed_metadata`, and mark a
    /// failed one through `mark_failed_recording` with the recording's own
    /// refusal.
    type Writer = fn(&mut Metadata, &Path, &detlog::Recording);

    /// The completed and the failed writer, by name.
    fn writers() -> [(&'static str, Writer); 2] {
        let completed: Writer = |metadata, path, recording| {
            Record::finish_completed_metadata(metadata, path, Ok(None), Ok(()), recording).unwrap();
        };
        let failed: Writer = |metadata, path, recording| {
            let refusal = recording.replay_refusal();
            let error = Error::msg("the run failed");
            let write = write_metadata_atomically;
            let _ = Record::mark_failed_recording(metadata, path, error, refusal, write);
        };
        [("completed", completed), ("failed", failed)]
    }

    /// Finishes `recording`, whose data directory is `directory`, with
    /// `write`, and returns the `replay_refused` it left in memory and on
    /// disk.
    fn finish(
        recording: &detlog::Recording,
        directory: &Path,
        write: Writer,
    ) -> [Option<String>; 2] {
        let path = directory.join("metadata.json");
        let mut metadata = Metadata::new(&Command::new(std::env::current_exe().unwrap())).unwrap();
        write(&mut metadata, &path, recording);
        [metadata.replay_refused, persisted_refusal(&path)]
    }

    /// Whether each of `refusals`, in memory and on disk, names `note`. Only
    /// notes are asserted: the process-wide replay refusal is outside these
    /// tests.
    fn naming(refusals: &[Option<String>; 2], note: &str) -> [bool; 2] {
        refusals
            .each_ref()
            .map(|refused| refused.as_deref().is_some_and(|text| text.contains(note)))
    }

    /// A test hook's note belongs to the recording the hook changed: a
    /// hook-free recording after it in the same process, as a library
    /// caller makes, carries no note, through each writer, in memory and on
    /// disk. The recorder files each note under the identity its root thread
    /// looked up by the recording's directory (`detlog::recording_in`).
    #[test]
    fn a_hook_free_recording_after_a_hooked_one_carries_no_note() {
        const NOTE: &str = "a test hook changed what the first recording recorded";
        for (outcome, write) in writers() {
            let first = tempfile::tempdir().unwrap();
            let recording = detlog::Recording::begin(first.path()).unwrap();
            detlog::note_test_hook(detlog::recording_in(first.path()), NOTE);
            let finished = finish(&recording, first.path(), write);
            assert_eq!(naming(&finished, NOTE), [true, true], "{outcome}");
            drop(recording);

            let second = tempfile::tempdir().unwrap();
            let recording = detlog::Recording::begin(second.path()).unwrap();
            let finished = finish(&recording, second.path(), write);
            assert_eq!(naming(&finished, NOTE), [false, false], "{outcome}");
        }
    }

    /// Recordings that overlap in one process each persist only their own
    /// note. A's hook fires; B begins; A's hook fires again, and A keeps its
    /// first note; then B finishes, and then A, through each writer: B
    /// carries neither of A's notes, in memory or on disk, and A carries its
    /// first. B's start clears nothing of A's.
    #[test]
    fn overlapping_recordings_each_persist_only_their_own_note() {
        const FIRST: &str = "the hook changed recording A before B began";
        const LATER: &str = "the hook changed recording A again after B began";
        for (outcome, write) in writers() {
            let a_directory = tempfile::tempdir().unwrap();
            let b_directory = tempfile::tempdir().unwrap();
            let a = detlog::Recording::begin(a_directory.path()).unwrap();
            let a_root = detlog::recording_in(a_directory.path());
            detlog::note_test_hook(a_root, FIRST);
            let b = detlog::Recording::begin(b_directory.path()).unwrap();
            assert_ne!(detlog::recording_in(b_directory.path()), a_root);
            detlog::note_test_hook(a_root, LATER);
            let b_finished = finish(&b, b_directory.path(), write);
            assert_eq!(naming(&b_finished, FIRST), [false, false], "{outcome}: B");
            assert_eq!(naming(&b_finished, LATER), [false, false], "{outcome}: B");
            drop(b);
            let a_finished = finish(&a, a_directory.path(), write);
            assert_eq!(naming(&a_finished, FIRST), [true, true], "{outcome}: A");
            assert_eq!(naming(&a_finished, LATER), [false, false], "{outcome}: A");
        }
    }

    /// A failed startup during a live recording clears nothing of it: A's
    /// hook fires, B's start through `Record::spawn_with_mountinfo` fails
    /// and leaves nothing behind, and A still persists its note, through
    /// each writer, in memory and on disk.
    #[tokio::test]
    async fn a_failed_startup_keeps_a_live_recordings_note() {
        const NOTE: &str = "the hook changed recording A before B failed to start";
        for (outcome, write) in writers() {
            let a_directory = tempfile::tempdir().unwrap();
            let b_directory = tempfile::tempdir().unwrap();
            let a = detlog::Recording::begin(a_directory.path()).unwrap();
            let a_root = detlog::recording_in(a_directory.path());
            detlog::note_test_hook(a_root, NOTE);
            start_a_recording(b_directory.path()).await;
            assert_eq!(detlog::recording_in(b_directory.path()), None);
            assert_eq!(detlog::recording_in(a_directory.path()), a_root);
            let a_finished = finish(&a, a_directory.path(), write);
            assert_eq!(naming(&a_finished, NOTE), [true, true], "{outcome}");
        }
    }

    /// A start into the directory of a live recording is refused by name,
    /// before anything else, and takes nothing from it. A begins in P. B's
    /// start through `Record::spawn_with_mountinfo` into P comes before A's
    /// root looks its identity up, and is refused as a recording already in
    /// progress there, not as the missing program it names: so the start
    /// begins first, and in exactly the directory it is given. A's root then
    /// finds A's identity, and A's note persists through each writer, in
    /// memory and on disk.
    #[tokio::test]
    async fn a_duplicate_start_keeps_the_live_recordings_note() {
        const NOTE: &str = "the hook changed recording A after B's start in its directory";
        for (outcome, write) in writers() {
            let directory = tempfile::tempdir().unwrap();
            let a = detlog::Recording::begin(directory.path()).unwrap();
            let bound = detlog::recording_in(directory.path());
            let refused = start_a_recording(directory.path()).await;
            let expected = format!(
                "a recording into {} is already in progress in this process; a second recording \
                 into the same directory is refused",
                directory.path().display()
            );
            assert_eq!(refused, expected, "{outcome}");
            let a_root = detlog::recording_in(directory.path());
            assert!(a_root.is_some(), "{outcome}: A's root finds no identity");
            assert_eq!(a_root, bound, "{outcome}: A's root finds another identity");
            detlog::note_test_hook(a_root, NOTE);
            let a_finished = finish(&a, directory.path(), write);
            assert_eq!(naming(&a_finished, NOTE), [true, true], "{outcome}");
        }
    }
}
