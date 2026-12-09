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
        let cpu_profile = options.unwrap_or_default().cpu_profile;
        crate::cpu_profile_admission::check_record(cpu_profile)?;
        let mut metadata = Metadata::new(&command)?;
        metadata.local_networking = options.map(|options| options.local_networking);
        // A recording always names its level, so its replay does not depend
        // on the replaying Hermit's default.
        metadata.proc_level = Some(options.unwrap_or_default().proc_level);
        metadata.schedule = options.unwrap_or_default().schedule;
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
        // The terminals the guest inherits from this process, which the
        // replay, run with no terminal, takes from the recording.
        metadata.inherited_terminals = crate::inherited_terminals();

        let exe = dir.join(EXE_NAME);

        // Record the full program executable to `{hermit_data}/{id}/exe`.
        //
        // TODO: Handle shebang lines.
        fs::copy(&metadata.exe, &exe)
            .with_context(|| format!("Failed to record {:?}", metadata.exe))?;

        let mut config = record_or_replay_config(dir);
        config.cpu_profile = cpu_profile;
        config.cpu_profile_host = cpu_profile_host;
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
        config.inherited_terminals = metadata.inherited_terminals.clone();
        config.proc_level = metadata.proc_level.unwrap_or_default();
        metadata.schedule.apply(&mut config);

        crate::cpu_profile_admission::refuse_unadmitted_launch(&config, true)?;
        crate::install_fatal_core_register_reader();
        let tracer = hermit_record::spawn_tracer(command, config).await?;

        metadata.proc_readonly = crate::proc_mount::guest_proc_readonly(tracer.guest_pid());
        crate::proc_mount::report_proc_mode(None, metadata.proc_readonly);

        Ok(Self {
            tracer,
            metadata,
            metadata_path,
        })
    }

    fn persist_completed_metadata(
        metadata: &mut Metadata,
        metadata_path: &Path,
        provenance: Option<(Vec<u64>, Vec<u64>)>,
    ) -> Result<(), Error> {
        if let Some((mountinfo_order, assignment_order)) = provenance {
            metadata.mountinfo_mount_ids = mountinfo_order;
            metadata.mountinfo_mount_ids_captured = true;
            metadata.mount_id_assignment_order = assignment_order;
        }
        metadata.replay_refused = detcore::detlog::replay_refusal();
        // Also persist the proc mode observed after guest setup, even when no
        // mount-identity provenance was collected. Do this only after joining
        // the recording, so a metadata write failure cannot abandon a tracee.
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

    fn finish_completed_metadata(
        metadata: &mut Metadata,
        metadata_path: &Path,
        provenance: Result<MountIdentityProvenance, Error>,
        finalized: Result<(), Error>,
    ) -> Result<(), Error> {
        let provenance = detcore::combine_finalization(provenance, finalized)?;
        Self::persist_completed_metadata(metadata, metadata_path, provenance)
    }

    /// Waits for the recording to finish and returns its exit status.
    pub async fn wait(self, control: Rc<Control>) -> Result<ExitStatus, Error> {
        let Self {
            tracer,
            mut metadata,
            metadata_path,
        } = self;
        let (exit_status, global_state) = ptrace_completion::wait(tracer, control).await?;
        let terminal_outcome = global_state.terminal_outcome();
        let provenance = global_state
            .mount_identity_provenance()
            .map(|value| value.map(|p| (p.mountinfo_order, p.assignment_order)))
            .map_err(Error::msg);
        // The starting signal state the guest's first image declared.
        metadata.initial_signals = global_state.initial_signals();
        let finalized = global_state.clean_up(false, &None).await;
        // Publish completed metadata only after provenance and finalization succeed.
        Self::finish_completed_metadata(&mut metadata, &metadata_path, provenance, finalized)?;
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
        } = self;
        let (output, global_state) = ptrace_completion::wait_with_output(tracer, control).await?;
        let terminal_outcome = global_state.terminal_outcome();
        let provenance = global_state
            .mount_identity_provenance()
            .map(|value| value.map(|p| (p.mountinfo_order, p.assignment_order)))
            .map_err(Error::msg);
        // The starting signal state the guest's first image declared.
        metadata.initial_signals = global_state.initial_signals();
        let finalized = global_state.clean_up(false, &None).await;
        // Publish completed metadata only after provenance and finalization succeed.
        Self::finish_completed_metadata(&mut metadata, &metadata_path, provenance, finalized)?;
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

#[cfg(test)]
mod finalization_tests {
    use super::*;

    #[tokio::test]
    async fn failed_finalization_preserves_original_metadata_bytes_and_provenance_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("metadata.json");
        let mut metadata = Metadata::new(&Command::new(std::env::current_exe().unwrap())).unwrap();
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
        Record::finish_completed_metadata(&mut metadata, &path, Ok(None), Ok(())).unwrap();
        let actual: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(actual.is_object());
    }
}
