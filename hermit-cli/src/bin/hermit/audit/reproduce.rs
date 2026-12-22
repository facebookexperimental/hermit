/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! `hermit reproduce DIR`: rerun an audited step and check its output.
//!
//! In order, before anything runs:
//!
//! 1. `step.json` is read and parsed, and must be the canonical bytes this
//!    hermit writes, with no output option in its inputs; the step ID is
//!    their SHA-256;
//! 2. `listing.json` and every object the record names (stdout, stderr and
//!    each kept file) must have the digests the record gives them, and each
//!    kept file must be in the listing with its digest;
//! 3. the running hermit's executable must be the one the record names;
//! 4. this host must have every capability the recorded execution's host had.
//!
//! A failed check refuses (exit 122), naming what failed. Then the step is
//! rerun with `--audit` into a new directory (`DIR/reproductions/N`, or
//! `--into`), and the two records are compared: the same invocation and the
//! same whole-output digest, then each kept file, is **REPRODUCED** (exit
//! 0). Otherwise the first difference is printed (exit 1): the invocation, the
//! exit, a byte offset in stdout or stderr, or a path and field of the
//! listing. Both listings are kept.

use std::path::Path;
use std::path::PathBuf;

use clap::Args;
use hermit::Error;
use hermit::ExitStatus;

use super::listing::Entry;
use super::listing::Listing;
use super::listing::unescape_bytes;
use super::objects::ObjectDir;
use super::record;
use super::record::Execution;
use super::record::RecordFileError;
use super::record::Reproduction;
use super::record::StepRecord;
use crate::app::container::PolicyRefusal;

/// The verdict line of a reproduced step.
pub(crate) const REPRODUCED: &str = "REPRODUCED";
/// The verdict line of a step whose rerun differs.
pub(crate) const DIFFERENT: &str = "DIFFERENT";
/// The verdict a refused rerun's execution record notes: it did not run the
/// recorded invocation, so it is not a reproduction.
pub(crate) const REFUSED: &str = "REFUSED";

/// Rerun an audited step (`hermit run --audit=DIR`) and check that it
/// produces the output its record holds.
#[derive(Debug, Args)]
pub(crate) struct ReproduceOpts {
    /// The record directory `hermit run --audit=DIR` wrote. The checks before
    /// the rerun refuse (exit 122) a record whose step.json, listing.json or
    /// objects were changed, a hermit other than the recorded one, a host
    /// without CPUID faulting or an exact branch counter where the recorded
    /// host had them, and an image whose content is not the recorded image's.
    /// The rerun's own record is written to DIR/reproductions/N. Exit 0 for
    /// REPRODUCED, 1 for DIFFERENT (the same invocation with a different
    /// output; the first difference is printed), 122 for a refusal (including
    /// a rerun that did not run the recorded invocation), 124 when the rerun's
    /// --timeout ended it, 125 for a failure.
    #[clap(value_name = "DIR")]
    dir: PathBuf,

    /// Write the rerun's record to this directory, which must be absent or
    /// empty (anything else is refused, exit 122), instead of
    /// DIR/reproductions/N.
    #[clap(long, value_name = "DIR")]
    into: Option<PathBuf>,

    /// Where to find the step's image, as `hermit run --image` takes it,
    /// instead of where the recorded execution found it (DIR/execution.json).
    /// Its content must be the recorded image's.
    #[clap(long, value_name = "OCI-REFERENCE")]
    image: Option<String>,
}

fn refused(message: String) -> Error {
    Error::new(PolicyRefusal).context(message)
}

/// A record that passed the checks before the rerun.
struct Checked {
    record: StepRecord,
    step_id: String,
    listing: Listing,
    objects: ObjectDir,
}

impl ReproduceOpts {
    pub(crate) fn main(&self) -> Result<ExitStatus, Error> {
        let checked = check_record(&self.dir)?;
        let execution = read_execution(&self.dir)?;
        check_binary(&checked.record, execution.as_ref())?;
        check_host(execution.as_ref())?;
        let locator = match (
            &self.image,
            execution.as_ref().and_then(|e| e.image_locator.clone()),
        ) {
            (Some(image), _) => image.clone(),
            (None, Some(recorded)) => recorded,
            (None, None) => {
                return Err(refused(format!(
                    "{} does not say where the step's image was; pass --image REFERENCE \
                     naming an image with the recorded content ({})",
                    self.dir.join(record::EXECUTION_FILE).display(),
                    checked.record.image.describe()
                )));
            }
        };
        check_image(&locator, &checked.record.image)?;
        let (into, created) = match &self.into {
            Some(into) => (into.clone(), claim_into(into)?),
            None => (next_reproduction_dir(&self.dir)?, true),
        };
        let rerun = rerun(&checked, &locator, &into);
        if created && !matches!(rerun, Ok(Rerun::Recorded(_))) {
            // The rerun wrote no record: give back the directory claimed for
            // it (`remove_dir` removes only an empty directory).
            let _ = std::fs::remove_dir(&into);
        }
        let rerun = match rerun? {
            Rerun::Recorded(rerun) => rerun,
            Rerun::Failed(status) => return Ok(status),
        };
        // Outputs are compared only for the same invocation: a rerun that ran
        // anything else is not a reproduction, so it is refused, never
        // reported as DIFFERENT.
        let (recorded, again) = (checked.record.invocation()?, rerun.record.invocation()?);
        if recorded != again {
            let path = first_json_difference(&recorded, &again, String::new())
                .unwrap_or_else(|| "/".to_owned());
            let difference = format!("the rerun's invocation differs at {path}");
            // The rerun's directory keeps its record, marked as refused, so it
            // never passes for an ordinary record.
            note_verdict(&into, &checked.step_id, REFUSED, Some(&difference))?;
            return Err(refused(format!(
                "the rerun did not run the recorded invocation; first difference at {path}. \
                 Its record is in {}, marked refused in its execution.json. A reproduction \
                 compares outputs only for the same invocation. The Hermit binary is the \
                 recorded one, so if step.json was not edited this is a Hermit defect: report \
                 it with both record directories.",
                into.display()
            )));
        }
        let difference = first_difference(&checked, &rerun)?;
        let verdict = if difference.is_none() {
            REPRODUCED
        } else {
            DIFFERENT
        };
        note_verdict(&into, &checked.step_id, verdict, difference.as_deref())?;
        match difference {
            None => {
                println!(
                    "{REPRODUCED} step {}: whole output equal (sha256 {}), exit {}, same \
                     invocation (sha256 {})",
                    checked.step_id,
                    checked.record.result.output,
                    record::exit_text(&checked.record.result.exit),
                    checked.record.invocation_digest()?,
                );
                for kept in &checked.record.result.kept {
                    println!("  {} equal (sha256 {})", kept.path, kept.sha256);
                }
                println!("  the rerun's record: {}", into.display());
                Ok(ExitStatus::Exited(0))
            }
            Some(difference) => {
                println!(
                    "{DIFFERENT} step {}: first difference: {difference}",
                    checked.step_id
                );
                println!(
                    "  the record's listing: {}; the rerun's: {}",
                    self.dir.join(record::LISTING_FILE).display(),
                    into.join(record::LISTING_FILE).display()
                );
                eprintln!("HERMIT_REPRODUCE_DIFFERENT class=reproduce-different");
                Ok(ExitStatus::Exited(
                    hermit::HERMIT_VERIFICATION_DIVERGENCE_EXIT,
                ))
            }
        }
    }
}

/// Refuses a record whose inputs name an output option, naming each: the
/// options `drop_outputs` removes, which hermit never records. The rerun
/// takes every recorded option, so it would write where such a record says,
/// on this host.
fn refuse_recorded_outputs(step_path: &Path, record: &StepRecord) -> Result<(), Error> {
    let named = crate::app::manifest::recorded_outputs(&record.inputs.global, &record.inputs.run);
    if named.is_empty() {
        return Ok(());
    }
    Err(refused(format!(
        "{} names {} in its inputs: hermit never records an output option, so the record was \
         edited, and a rerun would write where it says. Reproduce the record as hermit wrote it.",
        step_path.display(),
        named.join(", ")
    )))
}

/// Checks 1 and 2: the record's own files.
fn check_record(dir: &Path) -> Result<Checked, Error> {
    let step_path = dir.join(record::STEP_FILE);
    let bytes = record::read_record_file(dir, record::STEP_FILE, record::MAX_RECORD_JSON_BYTES)
        .map_err(|error| match error {
            RecordFileError::Refused(reason) => refused(reason),
            RecordFileError::Missing(message) | RecordFileError::Io(message) => {
                anyhow::anyhow!("{message}. Give the directory `hermit run --audit=DIR` wrote.")
            }
        })?;
    let record = StepRecord::parse(&bytes).map_err(|error| {
        refused(format!(
            "{} is not a valid audited step record: {error:#}",
            step_path.display()
        ))
    })?;
    if record.canonical_bytes()? != bytes {
        return Err(refused(format!(
            "{} is not in the canonical form hermit writes, so its bytes, and the step ID \
             taken over them, are not the ones recorded",
            step_path.display()
        )));
    }
    refuse_recorded_outputs(&step_path, &record)?;
    let step_id = detcore::Digest::new(&bytes).to_string();

    let listing_path = dir.join(record::LISTING_FILE);
    let listing_bytes =
        record::read_record_file(dir, record::LISTING_FILE, record::MAX_LISTING_BYTES)
            .map_err(|error| refused(error.to_string()))?;
    let listing_digest = detcore::Digest::new(&listing_bytes).to_string();
    if listing_digest != record.result.listing.sha256 {
        return Err(refused(format!(
            "{} has SHA-256 {listing_digest}, and the step record names {}: the listing was \
             changed after it was written",
            listing_path.display(),
            record.result.listing.sha256
        )));
    }
    let listing = Listing::parse(&listing_bytes)
        .map_err(|error| refused(format!("{}: {error:#}", listing_path.display())))?;
    if listing.entries.len() != record.result.listing.entries {
        return Err(refused(format!(
            "{} holds {} entries, and the step record says {}",
            listing_path.display(),
            listing.entries.len(),
            record.result.listing.entries
        )));
    }

    let objects = ObjectDir::open(dir).map_err(|error| refused(format!("{error:#}")))?;
    let check = |what: &str, sha256: &str, size: u64| -> Result<(), Error> {
        let actual = objects
            .check(sha256)
            .map_err(|error| refused(format!("the record's {what}: {error}")))?;
        if actual != size {
            return Err(refused(format!(
                "the record's {what}: object {sha256} holds {actual} bytes, and the record \
                 says {size}"
            )));
        }
        Ok(())
    };
    check(
        "stdout",
        &record.result.stdout.sha256,
        record.result.stdout.size,
    )?;
    check(
        "stderr",
        &record.result.stderr.sha256,
        record.result.stderr.size,
    )?;
    for kept in &record.result.kept {
        check(&format!("kept file {}", kept.path), &kept.sha256, kept.size)?;
        match listing.entry(&kept.path) {
            Some(entry) if entry.sha256.as_deref() == Some(kept.sha256.as_str()) => {}
            _ => {
                return Err(refused(format!(
                    "the record keeps {} with SHA-256 {}, and its listing does not hold that \
                     file with that digest",
                    kept.path, kept.sha256
                )));
            }
        }
    }
    Ok(Checked {
        record,
        step_id,
        listing,
        objects,
    })
}

/// The recorded execution (`execution.json`), which names the host it ran
/// on, the hermit path and where the image was. A record without one is
/// still checked and rerun, with a note that the host check is skipped. One
/// that does not load is refused, naming the file.
fn read_execution(dir: &Path) -> Result<Option<Execution>, Error> {
    let path = dir.join(record::EXECUTION_FILE);
    match record::read_record_file(dir, record::EXECUTION_FILE, record::MAX_RECORD_JSON_BYTES) {
        Ok(bytes) => Execution::parse(&bytes)
            .map(Some)
            .map_err(|error| refused(format!("{}: {error:#}", path.display()))),
        Err(RecordFileError::Missing(_)) => {
            eprintln!(
                "hermit: note: {} is missing, so the recorded host is unknown and the host \
                 check is skipped",
                path.display()
            );
            Ok(None)
        }
        Err(error) => Err(refused(error.to_string())),
    }
}

/// Check 3: the running hermit is the recorded one.
fn check_binary(record: &StepRecord, execution: Option<&Execution>) -> Result<(), Error> {
    let running = record::hermit_binary_sha256()?;
    if running != record.hermit.binary_sha256 {
        let recorded_path = execution
            .map(|execution| {
                format!(
                    ", which the recorded execution ran as {}",
                    execution.hermit.path
                )
            })
            .unwrap_or_default();
        return Err(refused(format!(
            "this hermit's executable has SHA-256 {running}, and the step was recorded by one \
             with SHA-256 {} ({}{recorded_path}). Another Hermit can schedule the guest \
             differently, so the comparison would not test the record. Run `hermit reproduce` \
             with the recorded hermit executable.",
            record.hermit.binary_sha256, record.hermit.version
        )));
    }
    Ok(())
}

/// The host capabilities an audited run relies on: the ptrace backend's
/// CPUID faulting and the exact branch counter that drives virtual time. A
/// capability no audited run uses (KVM) is not compared.
const RELIED_ON: &[(&str, &[&str])] = &[
    (
        "cpuid-faulting",
        &["host_capabilities", "cpuid-faulting", "present"],
    ),
    ("exact-branch-counter", &["exact_branch_counter", "present"]),
];

/// Check 4: this host has each capability the run relies on that the
/// recorded execution's host had.
fn check_host(execution: Option<&Execution>) -> Result<(), Error> {
    let Some(execution) = execution else {
        return Ok(());
    };
    let current = serde_json::to_value(
        detcore_model::host_capability::HostCapabilitiesReport::probe(
            crate::app::host_capabilities::exact_branch_counter_verdict(),
        ),
    )?;
    let missing = missing_capabilities(&execution.host, &current);
    if missing.is_empty() {
        Ok(())
    } else {
        Err(refused(format!(
            "the recorded execution's host had {}, which this host does not; rerun on a host \
             that has them (see `hermit host-capabilities`)",
            missing.join(" and ")
        )))
    }
}

/// The capabilities in [`RELIED_ON`] that `recorded` (a host capabilities
/// report) has present and `current` does not.
fn missing_capabilities(recorded: &serde_json::Value, current: &serde_json::Value) -> Vec<String> {
    let present = |report: &serde_json::Value, path: &[&str]| {
        path.iter()
            .try_fold(report, |value, key| value.get(*key))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    };
    RELIED_ON
        .iter()
        .filter(|(_, path)| present(recorded, path) && !present(current, path))
        .map(|(name, _)| (*name).to_owned())
        .collect()
}

/// Check 5: the image at `locator` has the recorded content. A rerun on any
/// other image would not test the record, so it is refused here, before the
/// rerun, naming both identities.
fn check_image(locator: &str, recorded: &record::StepImage) -> Result<(), Error> {
    let found = crate::app::image::resolved_image_identity(locator).map_err(|error| {
        refused(format!(
            "cannot resolve the step's image at {locator}: {error:#}. Pass --image naming an \
             image with the recorded content ({})",
            recorded.describe()
        ))
    })?;
    let found = record::StepImage::of(&found);
    if found != *recorded {
        return Err(refused(format!(
            "the image at {locator} is {}, and the step ran on {}: the image changed after the \
             step was recorded, so a rerun would not test the record. Pass --image naming an \
             image with the recorded content",
            found.describe(),
            recorded.describe()
        )));
    }
    Ok(())
}

/// Claims the first free `DIR/reproductions/N`, from 1, by creating it: one
/// that another reproduction created first is taken, and the next is tried.
/// `DIR/reproductions` must be a directory of the record's own, never a
/// symbolic link: the record's structure is as much someone else's as its
/// contents, and a link would put the rerun's record wherever it points.
fn next_reproduction_dir(dir: &Path) -> Result<PathBuf, Error> {
    let parent = dir.join("reproductions");
    let unusable = |path: &Path, error: std::io::Error| {
        refused(format!(
            "cannot create {}: {error}. Give the rerun's record another directory with \
             --into DIR",
            path.display()
        ))
    };
    // `create_dir_all` accepts a symbolic link to an existing directory, and
    // creates nothing through it; the check below refuses one.
    std::fs::create_dir_all(&parent).map_err(|error| unusable(&parent, error))?;
    let meta = std::fs::symlink_metadata(&parent).map_err(|error| unusable(&parent, error))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(refused(format!(
            "{} is a symbolic link, not a directory of the record's own, so the rerun's \
             record would be written outside the record directory. Remove it, or give the \
             rerun's record another directory with --into DIR",
            parent.display()
        )));
    }
    for n in 1u32.. {
        let candidate = parent.join(n.to_string());
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(unusable(&candidate, error)),
        }
    }
    Err(anyhow::anyhow!(
        "no free directory under {}",
        parent.display()
    ))
}

/// Claims `--into DIR` for the rerun's record, before the rerun starts: DIR
/// must be absent, and is then created, or an empty directory. A record is
/// never written over another or beside other files, and only so is a
/// step.json found in DIR after the rerun the rerun's own. Returns whether
/// DIR was created here.
fn claim_into(into: &Path) -> Result<bool, Error> {
    if let Some(parent) = into
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| refused(format!("cannot create {}: {error}", parent.display())))?;
    }
    match std::fs::create_dir(into) {
        Ok(()) => return Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(refused(format!(
                "cannot create --into {}: {error}",
                into.display()
            )));
        }
    }
    let meta = std::fs::symlink_metadata(into)
        .map_err(|error| refused(format!("cannot inspect --into {}: {error}", into.display())))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(refused(format!(
            "--into {} exists and is not a directory. Give a new or empty directory.",
            into.display()
        )));
    }
    let mut entries = std::fs::read_dir(into)
        .map_err(|error| refused(format!("cannot read --into {}: {error}", into.display())))?;
    if entries.next().is_some() {
        return Err(refused(format!(
            "--into {} names a directory that is not empty; the rerun's record is never \
             written over another record or beside other files. Give a new or empty \
             directory.",
            into.display()
        )));
    }
    Ok(false)
}

/// A rerun's record.
struct RerunRecord {
    record: StepRecord,
    listing: Listing,
    objects: ObjectDir,
}

enum Rerun {
    Recorded(Box<RerunRecord>),
    /// The rerun wrote no record; its status is passed on.
    Failed(ExitStatus),
}

/// The rerun: `EXE run --config CONFIG --audit INTO --audit-expect-image
/// IMAGE`, where CONFIG holds the record's options and command and IMAGE is
/// the record's image. The rerun resolves the image at its locator again,
/// after `check_image`, and refuses content other than IMAGE before it
/// reads the image's config, materializes the image or starts the guest
/// (`RunOpts::bind_audit_image`), so an image that changes
/// between the check and the rerun is refused by name, never run. Variables
/// in this process's environment that set hermit options (`HERMIT_*`) are
/// removed, so that the rerun runs exactly the recorded options; its stdin
/// is `/dev/null`.
fn rerun_command(
    exe: &Path,
    config: &Path,
    into: &Path,
    image: &record::StepImage,
) -> Result<std::process::Command, Error> {
    let mut command = std::process::Command::new(exe);
    command
        .arg("run")
        .arg("--config")
        .arg(config)
        .arg("--audit")
        .arg(into)
        .arg("--audit-expect-image")
        .arg(serde_json::to_string(image)?)
        .stdin(std::process::Stdio::null());
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"HERMIT_") {
            command.env_remove(name);
        }
    }
    Ok(command)
}

/// Reruns the step ([`rerun_command`]), with `--image` the checked image
/// `locator`.
fn rerun(checked: &Checked, locator: &str, into: &Path) -> Result<Rerun, Error> {
    let record = &checked.record;
    let mut config = crate::app::run_config::from_step_inputs(
        &record.inputs,
        &record.command,
        &record.hermit.version,
    )?;
    config.run.insert("image".to_owned(), locator.into());
    let file = tempfile::Builder::new()
        .prefix("hermit-reproduce-")
        .suffix(".yaml")
        .tempfile()?;
    crate::app::run_config::write(file.path(), &config)?;
    let exe = std::env::current_exe()
        .map_err(|error| anyhow::anyhow!("cannot locate this hermit: {error}"))?;
    let output = rerun_command(&exe, file.path(), into, &record.image)?
        .output()
        .map_err(|error| anyhow::anyhow!("cannot start the rerun: {error}"))?;
    let step_path = into.join(record::STEP_FILE);
    let bytes = match read_rerun_step(&step_path)? {
        Some(bytes) => bytes,
        None => {
            // No record: the rerun failed, was refused or timed out, and said
            // why on its stderr.
            {
                use std::io::Write;
                let mut err = std::io::stderr().lock();
                err.write_all(&output.stderr)?;
            }
            return match output.status.code() {
                Some(code @ (122 | 124 | 125)) => Ok(Rerun::Failed(ExitStatus::Exited(code))),
                code => Err(anyhow::anyhow!(
                    "the rerun ended with status {code:?} and wrote no record; its stderr is \
                     above"
                )),
            };
        }
    };
    let rerun = StepRecord::parse(&bytes)
        .map_err(|error| anyhow::anyhow!("the rerun's record does not load: {error:#}"))?;
    let listing = Listing::parse(&std::fs::read(into.join(record::LISTING_FILE))?)?;
    let objects = ObjectDir::open(into)?;
    Ok(Rerun::Recorded(Box::new(RerunRecord {
        record: rerun,
        listing,
        objects,
    })))
}

/// The rerun's `step.json`, or `None` when the rerun wrote none. As in
/// `check_host`, only a missing file means there is none: any other error
/// reading it is a failure naming the file, never "no record" with the
/// rerun's status passed on.
fn read_rerun_step(step_path: &Path) -> Result<Option<Vec<u8>>, Error> {
    match std::fs::read(step_path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow::anyhow!(
            "cannot read the rerun's record {}: {error}",
            step_path.display()
        )),
    }
}

/// The first difference between the outputs of the record and of its rerun
/// of the same invocation, or `None` when the rerun reproduced it.
fn first_difference(checked: &Checked, rerun: &RerunRecord) -> Result<Option<String>, Error> {
    let original = &checked.record;
    let again = &rerun.record;
    let (a, b) = (&original.result, &again.result);
    if a.output == b.output {
        // The listing holds each kept file's digest, so these agree; they
        // are compared anyway, because they are what a user holds.
        for kept in &a.kept {
            match b.kept.iter().find(|other| other.path == kept.path) {
                Some(other) if other.sha256 == kept.sha256 => {}
                Some(other) => {
                    return Ok(Some(format!(
                        "kept file {}: SHA-256 {} in the record and {} in the rerun",
                        kept.path, kept.sha256, other.sha256
                    )));
                }
                None => {
                    return Ok(Some(format!(
                        "kept file {} is not in the rerun's output",
                        kept.path
                    )));
                }
            }
        }
        if let Some(extra) = b
            .kept
            .iter()
            .find(|other| !a.kept.iter().any(|k| k.path == other.path))
        {
            return Ok(Some(format!(
                "the rerun kept {}, which the record does not",
                extra.path
            )));
        }
        return Ok(None);
    }
    if a.exit != b.exit {
        return Ok(Some(format!(
            "exit {} in the record and {} in the rerun",
            record::exit_text(&a.exit),
            record::exit_text(&b.exit)
        )));
    }
    for (stream, mine, theirs) in [
        ("stdout", &a.stdout, &b.stdout),
        ("stderr", &a.stderr, &b.stderr),
    ] {
        if mine != theirs {
            let recorded = checked
                .objects
                .read(&mine.sha256)
                .map_err(|error| refused(format!("{error}")))?;
            let again = rerun.objects.read(&theirs.sha256)?;
            let offset = recorded
                .iter()
                .zip(again.iter())
                .position(|(x, y)| x != y)
                .unwrap_or(recorded.len().min(again.len()));
            return Ok(Some(format!(
                "{stream} at byte {offset} ({} bytes in the record, {} in the rerun)",
                recorded.len(),
                again.len()
            )));
        }
    }
    Ok(Some(
        first_listing_difference(&checked.listing, &rerun.listing).unwrap_or_else(|| {
            "the listings have different digests but no differing entry".to_owned()
        }),
    ))
}

/// The first difference between two listings, walking both in path order.
pub(crate) fn first_listing_difference(record: &Listing, rerun: &Listing) -> Option<String> {
    let (a, b) = (&record.entries, &rerun.entries);
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match unescape_bytes(&a[i].path).cmp(&unescape_bytes(&b[j].path)) {
            std::cmp::Ordering::Less => {
                return Some(format!(
                    "{} is in the record and not in the rerun",
                    a[i].path
                ));
            }
            std::cmp::Ordering::Greater => {
                return Some(format!(
                    "{} is in the rerun and not in the record",
                    b[j].path
                ));
            }
            std::cmp::Ordering::Equal => {
                if let Some(field) = first_entry_difference(&a[i], &b[j]) {
                    return Some(format!("{}: {field}", a[i].path));
                }
            }
        }
        i += 1;
        j += 1;
    }
    if i < a.len() {
        return Some(format!(
            "{} is in the record and not in the rerun",
            a[i].path
        ));
    }
    if j < b.len() {
        return Some(format!(
            "{} is in the rerun and not in the record",
            b[j].path
        ));
    }
    if record.schema != rerun.schema {
        return Some(format!(
            "listing schema {} in the record and {} in the rerun",
            record.schema, rerun.schema
        ));
    }
    None
}

fn first_entry_difference(a: &Entry, b: &Entry) -> Option<String> {
    let show = |value: Option<String>| value.unwrap_or_else(|| "none".to_owned());
    let fields: [(&str, String, String); 9] = [
        ("kind", a.kind.name().to_owned(), b.kind.name().to_owned()),
        ("mode", a.mode.clone(), b.mode.clone()),
        ("uid", a.uid.to_string(), b.uid.to_string()),
        ("gid", a.gid.to_string(), b.gid.to_string()),
        (
            "size",
            show(a.size.map(|s| s.to_string())),
            show(b.size.map(|s| s.to_string())),
        ),
        ("sha256", show(a.sha256.clone()), show(b.sha256.clone())),
        ("target", show(a.target.clone()), show(b.target.clone())),
        (
            "link",
            show(a.link.map(|l| l.to_string())),
            show(b.link.map(|l| l.to_string())),
        ),
        (
            "xattrs",
            format!("{:?}", a.xattrs),
            format!("{:?}", b.xattrs),
        ),
    ];
    fields
        .into_iter()
        .find(|(_, x, y)| x != y)
        .map(|(field, x, y)| format!("{field} is {x} in the record and {y} in the rerun"))
}

/// The JSON path (`/inputs/run/seed`) of the first difference between two
/// documents, visiting object keys in byte order.
pub(crate) fn first_json_difference(
    a: &serde_json::Value,
    b: &serde_json::Value,
    path: String,
) -> Option<String> {
    use serde_json::Value;
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let mut keys: Vec<&String> = x.keys().chain(y.keys()).collect();
            keys.sort_by(|p, q| p.as_bytes().cmp(q.as_bytes()));
            keys.dedup();
            keys.into_iter().find_map(|key| {
                first_json_difference(
                    x.get(key).unwrap_or(&Value::Null),
                    y.get(key).unwrap_or(&Value::Null),
                    format!("{path}/{key}"),
                )
            })
        }
        (Value::Array(x), Value::Array(y)) => (0..x.len().max(y.len())).find_map(|index| {
            first_json_difference(
                x.get(index).unwrap_or(&Value::Null),
                y.get(index).unwrap_or(&Value::Null),
                format!("{path}/{index}"),
            )
        }),
        _ if a == b => None,
        _ => Some(if path.is_empty() {
            "/".to_owned()
        } else {
            path
        }),
    }
}

/// Writes the verdict into the rerun's execution record.
fn note_verdict(
    into: &Path,
    step_id: &str,
    verdict: &str,
    difference: Option<&str>,
) -> Result<(), Error> {
    let path = into.join(record::EXECUTION_FILE);
    let mut execution = Execution::parse(&std::fs::read(&path)?)?;
    execution.reproduction = Some(Reproduction {
        of: step_id.to_owned(),
        verdict: verdict.to_owned(),
        first_difference: difference.map(str::to_owned),
    });
    record::write_file(&path, &super::canonical_bytes(&execution)?)
}

#[cfg(test)]
mod tests {
    use super::super::listing::EntryKind;
    use super::*;

    fn entry(path: &str, mode: &str, sha256: Option<&str>) -> Entry {
        Entry {
            path: path.to_owned(),
            kind: if sha256.is_some() {
                EntryKind::File
            } else {
                EntryKind::Dir
            },
            mode: mode.to_owned(),
            uid: 0,
            gid: 0,
            size: sha256.map(|_| 1),
            sha256: sha256.map(str::to_owned),
            target: None,
            link: None,
            xattrs: Vec::new(),
        }
    }

    /// The rerun carries the record's image as `--audit-expect-image`, so it
    /// refuses content that changed after `check_image`, and the value it
    /// passes is the record's image exactly, parsed as the rerun parses it.
    #[test]
    fn the_rerun_expects_the_records_image() {
        let image = super::super::record::tests::sample().image;
        let command = rerun_command(
            Path::new("/bin/hermit"),
            Path::new("/tmp/config.yaml"),
            Path::new("/tmp/into"),
            &image,
        )
        .unwrap();
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect();
        let at = args
            .iter()
            .position(|arg| arg == "--audit-expect-image")
            .unwrap_or_else(|| panic!("no --audit-expect-image in {args:?}"));
        assert_eq!(
            args[at + 1].parse::<record::StepImage>().unwrap(),
            image,
            "{args:?}"
        );
        assert_eq!(
            &args[..at],
            [
                "run",
                "--config",
                "/tmp/config.yaml",
                "--audit",
                "/tmp/into"
            ],
            "{args:?}"
        );
    }

    fn listing(entries: Vec<Entry>) -> Listing {
        Listing {
            schema: super::super::listing::LISTING_SCHEMA.to_owned(),
            entries,
        }
    }

    #[test]
    fn the_first_listing_difference_names_a_path_and_field() {
        let a = listing(vec![
            entry("/outbox", "0755", None),
            entry("/outbox/a", "0644", Some("aa")),
        ]);
        assert_eq!(first_listing_difference(&a, &a.clone()), None);
        let mode = listing(vec![
            entry("/outbox", "0755", None),
            entry("/outbox/a", "0600", Some("aa")),
        ]);
        assert_eq!(
            first_listing_difference(&a, &mode).unwrap(),
            "/outbox/a: mode is 0644 in the record and 0600 in the rerun"
        );
        let missing = listing(vec![entry("/outbox", "0755", None)]);
        assert_eq!(
            first_listing_difference(&a, &missing).unwrap(),
            "/outbox/a is in the record and not in the rerun"
        );
        let extra = listing(vec![
            entry("/outbox", "0755", None),
            entry("/outbox/0", "0644", Some("00")),
            entry("/outbox/a", "0644", Some("aa")),
        ]);
        assert_eq!(
            first_listing_difference(&a, &extra).unwrap(),
            "/outbox/0 is in the rerun and not in the record"
        );
    }

    #[test]
    fn the_first_json_difference_is_a_path_in_key_order() {
        let a = serde_json::json!({"inputs": {"run": {"seed": 1, "epoch": "x"}}, "z": [1, 2]});
        let b = serde_json::json!({"inputs": {"run": {"seed": 2, "epoch": "y"}}, "z": [1, 3]});
        assert_eq!(
            first_json_difference(&a, &b, String::new()).as_deref(),
            Some("/inputs/run/epoch")
        );
        let c = serde_json::json!({"z": [1]});
        assert_eq!(
            first_json_difference(&serde_json::json!({"z": [1, 2]}), &c, String::new()).as_deref(),
            Some("/z/1")
        );
        assert_eq!(first_json_difference(&a, &a, String::new()), None);
    }

    #[test]
    fn a_relied_on_capability_present_on_the_recorded_host_and_absent_here_is_named() {
        // The report's real shape: a map of capabilities, and the counter.
        let report = |cpuid: bool, kvm: bool, counter: bool| {
            serde_json::to_value(detcore_model::host_capability::HostCapabilitiesReport {
                schema: 1,
                host_capabilities: [
                    (
                        detcore_model::host_capability::HostCapability::CpuidFaulting,
                        detcore_model::host_capability::CapabilityVerdict {
                            present: cpuid,
                            evidence: "e".to_owned(),
                        },
                    ),
                    (
                        detcore_model::host_capability::HostCapability::Kvm,
                        detcore_model::host_capability::CapabilityVerdict {
                            present: kvm,
                            evidence: "e".to_owned(),
                        },
                    ),
                ]
                .into_iter()
                .collect(),
                exact_branch_counter: detcore_model::host_capability::CapabilityVerdict {
                    present: counter,
                    evidence: "e".to_owned(),
                },
            })
            .unwrap()
        };
        let recorded = report(true, true, true);
        assert!(missing_capabilities(&recorded, &recorded).is_empty());
        // KVM is not relied on: its absence here is not refused.
        assert!(missing_capabilities(&recorded, &report(true, false, true)).is_empty());
        assert_eq!(
            missing_capabilities(&recorded, &report(false, true, true)),
            ["cpuid-faulting"]
        );
        assert_eq!(
            missing_capabilities(&recorded, &report(false, true, false)),
            ["cpuid-faulting", "exact-branch-counter"]
        );
        // A capability the recorded host lacked is not required here.
        assert!(
            missing_capabilities(&report(false, false, false), &report(false, false, false))
                .is_empty()
        );
    }

    /// An `execution.json` that is not a regular file (here a directory) is
    /// refused, naming it: only a missing one skips the host check.
    #[test]
    fn an_unreadable_execution_record_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(read_execution(dir.path()).unwrap().is_none());
        std::fs::create_dir(dir.path().join(record::EXECUTION_FILE)).unwrap();
        let error = read_execution(dir.path()).err().unwrap();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
        let message = format!("{error:#}");
        assert!(message.contains("is not a regular file"), "{message}");
        assert!(message.contains(record::EXECUTION_FILE), "{message}");
    }

    /// A `reproductions` that is a symbolic link to a directory is refused,
    /// naming it, and the link's target gains nothing.
    #[test]
    fn a_symlinked_reproductions_directory_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let elsewhere = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir.path().join("reproductions")).unwrap();
        let error = next_reproduction_dir(dir.path()).unwrap_err();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
        let message = format!("{error:#}");
        assert!(
            message.contains("reproductions is a symbolic link"),
            "{message}"
        );
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    /// Each reproduction claims its numbered directory by creating it, so two
    /// reproductions of one record never get the same directory.
    #[test]
    fn reproductions_claim_the_first_free_numbered_directory() {
        let dir = tempfile::TempDir::new().unwrap();
        let first = next_reproduction_dir(dir.path()).unwrap();
        assert_eq!(first, dir.path().join("reproductions/1"));
        assert!(first.is_dir(), "{} was not claimed", first.display());
        assert_eq!(
            next_reproduction_dir(dir.path()).unwrap(),
            dir.path().join("reproductions/2")
        );
        std::fs::create_dir(dir.path().join("reproductions/3")).unwrap();
        assert_eq!(
            next_reproduction_dir(dir.path()).unwrap(),
            dir.path().join("reproductions/4")
        );
    }

    /// `--into` must be absent (it is created) or an empty directory; a
    /// directory with anything in it, or a file, is refused by name.
    #[test]
    fn into_must_be_absent_or_an_empty_directory() {
        let parent = tempfile::TempDir::new().unwrap();
        let fresh = parent.path().join("a/fresh");
        assert!(claim_into(&fresh).unwrap());
        assert!(fresh.is_dir());
        assert!(!claim_into(&fresh).unwrap());
        std::fs::write(fresh.join(record::STEP_FILE), b"{}").unwrap();
        let error = claim_into(&fresh).unwrap_err();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some());
        assert!(format!("{error:#}").contains("not empty"), "{error:#}");
        let file = parent.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let error = claim_into(&file).unwrap_err();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some());
        assert!(
            format!("{error:#}").contains("not a directory"),
            "{error:#}"
        );
    }

    /// The checks before the rerun refuse a record whose objects or listing
    /// were changed, naming the file, and accept an intact one.
    #[test]
    fn a_changed_object_or_listing_is_refused_before_any_rerun() {
        use super::super::listing::Kept;
        use super::super::record::Blob;
        use super::super::record::ListingRef;
        use super::super::record::whole_output_digest;

        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let (kept_digest, _) = objects.store(&b"kept"[..]).unwrap();
        objects.store(&b"out\n"[..]).unwrap();
        objects.store(&b""[..]).unwrap();
        let mut record = super::super::record::tests::sample();
        let entries = listing(vec![
            entry("/outbox", "0755", None),
            entry("/outbox/a", "0644", Some(&kept_digest.to_string())),
        ]);
        let listing_bytes = entries.canonical_bytes().unwrap();
        std::fs::write(dir.path().join(record::LISTING_FILE), &listing_bytes).unwrap();
        record.result.listing = ListingRef {
            schema: entries.schema.clone(),
            sha256: detcore::Digest::new(&listing_bytes).to_string(),
            entries: 2,
        };
        record.result.stdout = Blob::of(b"out\n");
        record.result.stderr = Blob::of(b"");
        record.result.kept = vec![Kept {
            path: "/outbox/a".to_owned(),
            sha256: kept_digest.to_string(),
            size: 4,
        }];
        record.result.output = whole_output_digest(
            &record.result.exit,
            &record.result.stdout,
            &record.result.stderr,
            &record.result.listing.sha256,
        )
        .unwrap();
        let step = dir.path().join(record::STEP_FILE);
        std::fs::write(&step, record.canonical_bytes().unwrap()).unwrap();
        check_record(dir.path()).unwrap();

        // One flipped byte in the kept object.
        let object = dir
            .path()
            .join(super::super::objects::OBJECTS_DIR)
            .join(kept_digest.to_string());
        let mut bytes = std::fs::read(&object).unwrap();
        bytes[0] ^= 1;
        std::fs::remove_file(&object).unwrap();
        std::fs::write(&object, &bytes).unwrap();
        let error = check_record(dir.path()).err().unwrap();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
        let message = format!("{error:#}");
        assert!(message.contains("/outbox/a"), "{message}");
        assert!(message.contains(&kept_digest.to_string()), "{message}");
        bytes[0] ^= 1;
        std::fs::remove_file(&object).unwrap();
        std::fs::write(&object, &bytes).unwrap();
        check_record(dir.path()).unwrap();

        // A changed listing.
        let listing_path = dir.path().join(record::LISTING_FILE);
        let mut changed = listing_bytes.clone();
        changed.push(b' ');
        std::fs::write(&listing_path, &changed).unwrap();
        let message = format!("{:#}", check_record(dir.path()).err().unwrap());
        assert!(message.contains("listing was changed"), "{message}");
        std::fs::write(&listing_path, &listing_bytes).unwrap();

        // A step.json that is not canonical.
        let mut pretty = serde_json::to_string_pretty(&record).unwrap();
        pretty.push('\n');
        std::fs::write(&step, pretty).unwrap();
        let message = format!("{:#}", check_record(dir.path()).err().unwrap());
        assert!(message.contains("canonical"), "{message}");
    }

    /// A record whose inputs name an output option is refused before any
    /// rerun, naming each one. Hermit never records an output option
    /// (`drop_outputs`), and a rerun would write where the record says.
    #[test]
    fn a_record_naming_an_output_option_is_refused_before_any_rerun() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut record = super::super::record::tests::sample();
        record
            .inputs
            .global
            .insert("log-file".to_owned(), serde_json::json!("/tmp/hermit.log"));
        record
            .inputs
            .global
            .insert("log-ring".to_owned(), serde_json::json!("64K"));
        record.inputs.global.insert(
            "log-ring-file".to_owned(),
            serde_json::json!("/tmp/hermit.ring"),
        );
        record.inputs.run.insert(
            "summary-json".to_owned(),
            serde_json::json!("/tmp/summary.json"),
        );
        std::fs::write(
            dir.path().join(record::STEP_FILE),
            record.canonical_bytes().unwrap(),
        )
        .unwrap();
        let error = check_record(dir.path()).err().unwrap();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
        let message = format!("{error:#}");
        assert!(message.contains("--log-file"), "{message}");
        assert!(message.contains("--log-ring,"), "{message}");
        assert!(message.contains("--log-ring-file"), "{message}");
        assert!(message.contains("--summary-json"), "{message}");
    }

    /// Only a missing `step.json` means the rerun wrote no record. One that
    /// exists and cannot be read is a failure naming it, so the rerun's own
    /// status is never passed on in its place.
    #[test]
    fn a_rerun_record_that_cannot_be_read_is_a_failure_not_no_record() {
        let dir = tempfile::TempDir::new().unwrap();
        let step = dir.path().join(record::STEP_FILE);
        assert_eq!(read_rerun_step(&step).unwrap(), None);
        // A directory where the file should be: reading it fails (EISDIR).
        std::fs::create_dir(&step).unwrap();
        let message = format!("{:#}", read_rerun_step(&step).unwrap_err());
        assert!(message.contains(&step.display().to_string()), "{message}");
        std::fs::remove_dir(&step).unwrap();
        std::fs::write(&step, b"{}").unwrap();
        assert_eq!(read_rerun_step(&step).unwrap(), Some(b"{}".to_vec()));
    }
}
