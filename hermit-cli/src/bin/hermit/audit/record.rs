/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The step record (`step.json`) and the execution record
//! (`execution.json`) of an audited run.
//!
//! The step record is the run manifest at [`SCHEMA_V5`], kind `audited`:
//! the guest command, the run's options under their long names (outputs
//! left out, as in every manifest), the image's content identity
//! ([`StepImage`]), the guest's final environment, the Hermit binary's
//! digest and the source revision its build embedded, and the `result`. It
//! holds nothing about one particular execution or host, so two people who
//! run the same step write the same `step.json`, whatever path or tag they
//! found the image by: where the image was (the `--image` value), the start
//! time, the host and the binary's path go to `execution.json` instead.
//!
//! Three digests:
//!
//! - the **whole-output digest** ([`whole_output_digest`]) covers the exit,
//!   stdout, stderr and the listing;
//! - the **invocation digest** ([`StepRecord::invocation_digest`]) covers
//!   everything except the `result`: the same invocation digest means the
//!   same command, options, image content, environment and Hermit. The
//!   image's content identity stands for the root digest a later step of the
//!   plan adds;
//! - the **step ID** ([`StepRecord::step_id`]) is the SHA-256 of
//!   `step.json`'s bytes, which are canonical JSON.

use std::path::Path;

use detcore::Digest;
use hermit::Error;
use hermit::build_info::SourceRevision;
use serde::Deserialize;
use serde::Serialize;

use super::listing::Kept;
use super::listing::LISTING_SCHEMA;
use crate::app::manifest;
use crate::app::manifest::SCHEMA_V5;
use crate::app::manifest::is_sha256_hex;

/// The record files, relative to the record directory.
pub(crate) const STEP_FILE: &str = "step.json";
pub(crate) const LISTING_FILE: &str = "listing.json";
pub(crate) const EXECUTION_FILE: &str = "execution.json";

/// The most bytes `hermit reproduce` reads from a record's step.json or
/// execution.json: far more than any record hermit writes (the guest command,
/// environment and options), and a bound on the memory a record from someone
/// else can make the reader fill.
pub(crate) const MAX_RECORD_JSON_BYTES: u64 = 64 << 20;

/// The most bytes `hermit reproduce` reads from a record's listing.json. The
/// listing holds one entry per path of the run's writable view, so it grows
/// with the guest's output; 1 GiB is several million entries.
pub(crate) const MAX_LISTING_BYTES: u64 = 1 << 30;

/// Why a record file was not read. Each message names the file.
#[derive(Debug)]
pub(crate) enum RecordFileError {
    /// The file does not exist.
    Missing(String),
    /// The file could not be opened or read: an I/O error, not a policy.
    Io(String),
    /// The file is not read on principle: a symbolic link, not a regular
    /// file, or larger than the bound.
    Refused(String),
}

impl std::fmt::Display for RecordFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(message) | Self::Io(message) | Self::Refused(message) => {
                f.write_str(message)
            }
        }
    }
}

/// Reads `dir/name`, a file of a record that may come from someone else, the
/// way the record's objects are opened: the open follows no symbolic link and
/// never waits (`O_NOFOLLOW | O_NONBLOCK`, so a FIFO is refused instead of
/// waited on), the descriptor must be a regular file, and at most `max` bytes
/// are read.
pub(crate) fn read_record_file(
    dir: &Path,
    name: &str,
    max: u64,
) -> Result<Vec<u8>, RecordFileError> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(name);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                RecordFileError::Missing(format!("cannot read {}: {error}", path.display()))
            } else if error.raw_os_error() == Some(libc::ELOOP) {
                RecordFileError::Refused(format!(
                    "{} is a symbolic link; a record's files are read only as regular files \
                     in its own directory",
                    path.display()
                ))
            } else {
                RecordFileError::Io(format!("cannot read {}: {error}", path.display()))
            }
        })?;
    let meta = file.metadata().map_err(|error| {
        RecordFileError::Io(format!("cannot inspect {}: {error}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(RecordFileError::Refused(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let too_large = |size: u64| {
        RecordFileError::Refused(format!(
            "{} holds {size} bytes, more than the {max} hermit reads from a record's {name}",
            path.display()
        ))
    };
    if meta.len() > max {
        return Err(too_large(meta.len()));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| RecordFileError::Io(format!("cannot read {}: {error}", path.display())))?;
    if bytes.len() as u64 > max {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(bytes)
}

/// The fixed names of a traced audited run's sinks in the record
/// directory, outside `step.json` so tracing never moves the step
/// identity.
pub(crate) const TRACE_FILE: &str = "access-trace.jsonl";
pub(crate) const SCHEDULE_FILE: &str = "schedule.json";

/// The step record's `kind`.
pub(crate) const KIND_AUDITED: &str = "audited";

/// The execution record's format.
pub(crate) const EXECUTION_SCHEMA: &str = "hermit-step-execution/v1";

/// The `schema` field inside the whole-output digest's document.
pub(crate) const OUTPUT_SCHEMA: &str = "hermit-whole-output/v1";

/// The Hermit that ran the step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepHermit {
    /// As `hermit --version` prints it.
    pub(crate) version: String,
    /// The SHA-256 of the executable that ran.
    pub(crate) binary_sha256: String,
    /// The source revision the executable's build embedded
    /// ([`hermit::build_info::source_revision`]): the Git commit and dirty
    /// flag of a stamped Cargo build, the fbsource revision of a stamped
    /// fbcode build, each `null` where the build embedded none.
    pub(crate) source: SourceRevision,
}

impl StepHermit {
    /// The running hermit: its version text, its executable's digest, and
    /// the source revision its build embedded. A malformed embedded revision
    /// is refused here, before anything runs, rather than recorded.
    pub(crate) fn running() -> Result<Self, Error> {
        let source = hermit::build_info::source_revision().map_err(|error| {
            anyhow::anyhow!("--audit cannot record this hermit's source revision: {error}")
        })?;
        Ok(StepHermit {
            version: crate::app::version::Version::get().to_owned(),
            binary_sha256: hermit_binary_sha256()?,
            source,
        })
    }
}

/// The image a step ran on, by content alone: a run manifest's resolved
/// [`manifest::Image`] without the reference it was found by, which names a
/// place (a tag in a store), not content. Where the image was is in
/// `execution.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepImage {
    pub(crate) source: manifest::ImageSource,
    /// The canonical content identity, as [`manifest::Image::identity`].
    pub(crate) identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) manifest_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) image_id: Option<String>,
}

impl StepImage {
    /// The content of a resolved image.
    pub(crate) fn of(image: &manifest::Image) -> Self {
        StepImage {
            source: image.source,
            identity: image.identity.clone(),
            manifest_digest: image.manifest_digest.clone(),
            image_id: image.image_id.clone(),
        }
    }

    /// Checks the identity's shape as a run manifest checks its image, the
    /// reference aside.
    fn validate(&self) -> Result<(), Error> {
        manifest::Image {
            source: self.source,
            reference: (self.source == manifest::ImageSource::PodmanStore)
                .then(|| "reference-not-recorded".to_owned()),
            identity: self.identity.clone(),
            manifest_digest: self.manifest_digest.clone(),
            image_id: self.image_id.clone(),
        }
        .validate()
    }

    /// The identity as a refusal names it.
    pub(crate) fn describe(&self) -> String {
        let source = match self.source {
            manifest::ImageSource::PodmanStore => "podman-store image ID",
            manifest::ImageSource::OciDir => "oci-dir manifest sha256",
            manifest::ImageSource::DockerArchive => "docker-archive config sha256",
        };
        format!("{source} {}", self.identity)
    }
}

/// `--audit-expect-image`'s value: the image as a step record writes it
/// (JSON), its identity checked as the record's is.
impl std::str::FromStr for StepImage {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        let image: StepImage = serde_json::from_str(value)
            .map_err(|error| format!("not a step record's image (JSON): {error}"))?;
        image
            .validate()
            .map_err(|error| format!("not a step record's image identity: {error:#}"))?;
        Ok(image)
    }
}

/// Bytes the record names by digest and size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Blob {
    pub(crate) sha256: String,
    pub(crate) size: u64,
}

#[cfg(test)]
impl Blob {
    pub(crate) fn of(bytes: &[u8]) -> Self {
        Blob {
            sha256: Digest::new(bytes).to_string(),
            size: bytes.len() as u64,
        }
    }
}

/// The listing a record names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListingRef {
    pub(crate) schema: String,
    pub(crate) sha256: String,
    pub(crate) entries: usize,
}

/// What the run produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepResult {
    pub(crate) exit: manifest::Exit,
    pub(crate) stdout: Blob,
    pub(crate) stderr: Blob,
    pub(crate) listing: ListingRef,
    /// The whole-output digest ([`whole_output_digest`]).
    pub(crate) output: String,
    /// Every file under `/outbox`, sorted by path; each is stored as an
    /// object.
    pub(crate) kept: Vec<Kept>,
    /// Refusals Hermit made on the run's behalf. An audited run that one
    /// would refuse is not recorded, so this is empty in this version.
    pub(crate) policy_refusals: Vec<String>,
}

/// One `step.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepRecord {
    /// Always [`SCHEMA_V5`].
    pub(crate) schema: String,
    /// Always [`KIND_AUDITED`].
    pub(crate) kind: String,
    pub(crate) hermit: StepHermit,
    pub(crate) command: manifest::Command,
    pub(crate) inputs: manifest::Inputs,
    pub(crate) image: StepImage,
    /// The guest's environment, sorted by name.
    pub(crate) guest_env: Vec<(String, String)>,
    /// The guest's stdin: always empty (`null`) in this version, which
    /// refuses a run whose stdin holds anything.
    pub(crate) stdin: Option<Blob>,
    pub(crate) result: StepResult,
}

/// The document the whole-output digest is taken over.
#[derive(Serialize)]
struct WholeOutput<'a> {
    schema: &'static str,
    exit: &'a manifest::Exit,
    stdout: &'a Blob,
    stderr: &'a Blob,
    listing: &'a str,
}

/// The whole-output digest: the SHA-256 of the canonical JSON of
/// `{schema, exit, stdout: {sha256, size}, stderr: {sha256, size}, listing}`,
/// where `listing` is the listing digest.
pub(crate) fn whole_output_digest(
    exit: &manifest::Exit,
    stdout: &Blob,
    stderr: &Blob,
    listing_sha256: &str,
) -> Result<String, Error> {
    Ok(super::canonical_digest(&WholeOutput {
        schema: OUTPUT_SCHEMA,
        exit,
        stdout,
        stderr,
        listing: listing_sha256,
    })?
    .to_string())
}

impl StepRecord {
    /// The bytes `step.json` holds: canonical JSON, no trailing newline.
    pub(crate) fn canonical_bytes(&self) -> Result<Vec<u8>, Error> {
        super::canonical_bytes(self)
    }

    /// The step ID: the SHA-256 of `step.json`'s bytes.
    pub(crate) fn step_id(&self) -> Result<String, Error> {
        Ok(Digest::new(&self.canonical_bytes()?).to_string())
    }

    /// The invocation digest: the record without its `result`.
    pub(crate) fn invocation_digest(&self) -> Result<String, Error> {
        Ok(Digest::new(super::canonical_json(&self.invocation()?).as_bytes()).to_string())
    }

    /// The record without its `result`, as JSON: what the invocation digest
    /// covers, and what a rerun must match.
    pub(crate) fn invocation(&self) -> Result<serde_json::Value, Error> {
        let mut value = serde_json::to_value(self)?;
        value
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("a step record encodes as an object"))?
            .remove("result");
        Ok(value)
    }

    /// Parses `step.json`, refusing anything this version did not write: a
    /// schema other than [`SCHEMA_V5`], a kind other than `audited`, unknown
    /// keys, a host-drawn input, malformed digests, or a `result` whose
    /// whole-output digest does not match its parts.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let record: StepRecord = serde_json::from_slice(bytes)
            .map_err(|e| anyhow::anyhow!("not an audited step record: {e}"))?;
        record.validate()?;
        Ok(record)
    }

    fn validate(&self) -> Result<(), Error> {
        anyhow::ensure!(
            self.schema == SCHEMA_V5,
            "the step record's schema is {:?}; this hermit reads {SCHEMA_V5:?}",
            self.schema
        );
        anyhow::ensure!(
            self.kind == KIND_AUDITED,
            "the step record's kind is {:?}; this hermit reads {KIND_AUDITED:?}",
            self.kind
        );
        anyhow::ensure!(
            self.inputs.host_drawn.is_empty(),
            "the step record names inputs drawn from the host ({:?}), which an audited run \
             never has",
            self.inputs.host_drawn
        );
        anyhow::ensure!(
            self.stdin.is_none(),
            "the step record names a stdin, which this hermit's audited runs never have"
        );
        anyhow::ensure!(
            self.result.policy_refusals.is_empty(),
            "the step record names policy refusals ({:?}), which this hermit's audited runs \
             never record",
            self.result.policy_refusals
        );
        // Where the image was belongs to one execution (execution.json); a
        // shared record names the image by content alone.
        anyhow::ensure!(
            !self.inputs.run.contains_key("image"),
            "the step record names where its image was (inputs.run.image), which a step \
             record never holds; the image is named by its content identity"
        );
        self.image.validate()?;
        let hex = |what: &str, value: &str| {
            anyhow::ensure!(
                is_sha256_hex(value),
                "the step record's {what} {value:?} is not a SHA-256"
            );
            Ok(())
        };
        hex("hermit.binary_sha256", &self.hermit.binary_sha256)?;
        self.hermit
            .source
            .validate()
            .map_err(|error| anyhow::anyhow!("the step record's hermit.source: {error}"))?;
        hex("result.stdout.sha256", &self.result.stdout.sha256)?;
        hex("result.stderr.sha256", &self.result.stderr.sha256)?;
        hex("result.listing.sha256", &self.result.listing.sha256)?;
        hex("result.output", &self.result.output)?;
        for kept in &self.result.kept {
            hex(&format!("kept {}", kept.path), &kept.sha256)?;
        }
        anyhow::ensure!(
            self.result.listing.schema == LISTING_SCHEMA,
            "the step record's listing schema is {:?}; this hermit reads {LISTING_SCHEMA:?}",
            self.result.listing.schema
        );
        let output = whole_output_digest(
            &self.result.exit,
            &self.result.stdout,
            &self.result.stderr,
            &self.result.listing.sha256,
        )?;
        anyhow::ensure!(
            output == self.result.output,
            "the step record's whole-output digest {} is not the digest of its exit, stdout, \
             stderr and listing ({output}), so the record was edited",
            self.result.output
        );
        Ok(())
    }
}

/// The Hermit binary that ran an execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecutionHermit {
    pub(crate) binary_sha256: String,
    /// Where it was on this host.
    pub(crate) path: String,
}

/// A reproduction's outcome, in the reproduction's execution record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reproduction {
    /// The step ID of the record that was reproduced.
    pub(crate) of: String,
    /// `REPRODUCED`, `DIFFERENT`, or `REFUSED` for a rerun that did not run
    /// the recorded invocation.
    pub(crate) verdict: String,
    /// The first difference, for `DIFFERENT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) first_difference: Option<String>,
}

/// One `execution.json`: the facts about one execution of a step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Execution {
    /// Always [`EXECUTION_SCHEMA`].
    pub(crate) schema: String,
    /// The step ID this execution produced.
    pub(crate) step: String,
    /// When the run started, RFC 3339 in UTC, from the host clock.
    pub(crate) started: String,
    pub(crate) hermit: ExecutionHermit,
    /// The host's capabilities, as `hermit host-capabilities --json` prints
    /// them.
    pub(crate) host: serde_json::Value,
    /// Where this execution found its image: the `--image` value, a local
    /// image's path made absolute. `hermit reproduce` reruns from here unless
    /// given `--image`; the step record holds only the image's content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) image_locator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reproduction: Option<Reproduction>,
}

impl Execution {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let execution: Execution = serde_json::from_slice(bytes)
            .map_err(|e| anyhow::anyhow!("not an execution record: {e}"))?;
        anyhow::ensure!(
            execution.schema == EXECUTION_SCHEMA,
            "the execution record's schema is {:?}; this hermit reads {EXECUTION_SCHEMA:?}",
            execution.schema
        );
        Ok(execution)
    }
}

/// An exit as Hermit's summary lines say it: `3`, or `signal 6`.
pub(crate) fn exit_text(exit: &manifest::Exit) -> String {
    match (exit.code, exit.signal) {
        (Some(code), _) => code.to_string(),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "unknown".to_owned(),
    }
}

/// The SHA-256 of the running executable, as a step record names it.
pub(crate) fn hermit_binary_sha256() -> Result<String, Error> {
    let digest = Digest::digest_path("/proc/self/exe")
        .map_err(|e| anyhow::anyhow!("cannot read this hermit's executable: {e}"))?;
    Ok(digest.to_string())
}

/// Writes `bytes` to `path` atomically, mode 0644 (a record is meant to be
/// shared): a temporary file in the same directory, then a rename.
pub(crate) fn write_file(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    let directory = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no directory", path.display()))?;
    let mut file = tempfile::NamedTempFile::new_in(directory)
        .map_err(|e| anyhow::anyhow!("cannot write in {}: {e}", directory.display()))?;
    std::io::Write::write_all(&mut file, bytes)
        .map_err(|e| anyhow::anyhow!("cannot write {}: {e}", path.display()))?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o644))
        .map_err(|e| anyhow::anyhow!("cannot set the mode of {}: {e}", path.display()))?;
    file.persist(path)
        .map_err(|e| anyhow::anyhow!("cannot write {}: {e}", path.display()))?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use super::*;

    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    pub(crate) fn sample() -> StepRecord {
        let stdout = Blob::of(b"out\n");
        let stderr = Blob::of(b"");
        let listing = ListingRef {
            schema: LISTING_SCHEMA.to_owned(),
            sha256: Digest::new(b"listing").to_string(),
            entries: 3,
        };
        let exit = manifest::Exit {
            code: Some(3),
            signal: None,
        };
        let output = whole_output_digest(&exit, &stdout, &stderr, &listing.sha256).unwrap();
        StepRecord {
            schema: SCHEMA_V5.to_owned(),
            kind: KIND_AUDITED.to_owned(),
            hermit: StepHermit {
                version: "0.5.7 (test)".to_owned(),
                binary_sha256: Digest::new(b"hermit").to_string(),
                source: SourceRevision {
                    commit: Some(SAMPLE_COMMIT.to_owned()),
                    dirty: Some(false),
                    fbsource_revision: None,
                },
            },
            command: manifest::Command {
                program: Some("/bin/guest".to_owned()),
                args: vec!["one".to_owned()],
                cwd: None,
            },
            inputs: manifest::Inputs {
                global: BTreeMap::new(),
                run: BTreeMap::from([
                    ("strict".to_owned(), true.into()),
                    ("epoch".to_owned(), "2026-01-01T00:00:00Z".into()),
                ]),
                host_drawn: BTreeMap::new(),
            },
            image: StepImage {
                source: manifest::ImageSource::OciDir,
                identity: Digest::new(b"manifest").to_string(),
                manifest_digest: Some(format!("sha256:{}", Digest::new(b"manifest"))),
                image_id: None,
            },
            guest_env: vec![("PATH".to_owned(), "/bin".to_owned())],
            stdin: None,
            result: StepResult {
                exit,
                stdout,
                stderr,
                listing,
                output,
                kept: vec![Kept {
                    path: "/outbox/a".to_owned(),
                    sha256: Digest::new(b"a").to_string(),
                    size: 1,
                }],
                policy_refusals: Vec::new(),
            },
        }
    }

    #[test]
    fn a_step_record_round_trips_through_its_canonical_bytes() {
        let record = sample();
        let bytes = record.canonical_bytes().unwrap();
        assert_eq!(StepRecord::parse(&bytes).unwrap(), record);
        assert_eq!(record.step_id().unwrap(), Digest::new(&bytes).to_string());
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with(r#"{"command":"#), "{text}");
        assert!(!text.contains(": ") && !text.contains(", "), "{text}");
        assert!(!text.ends_with('\n'));
        assert!(text.contains(r#""schema":"hermit-recording-manifest/v5""#));
        assert!(text.contains(r#""kind":"audited""#));
    }

    #[test]
    fn the_invocation_digest_ignores_the_result_only() {
        let record = sample();
        let base = record.invocation_digest().unwrap();
        let mut other = record.clone();
        other.result.exit.code = Some(0);
        other.result.kept.clear();
        assert_eq!(other.invocation_digest().unwrap(), base);
        assert_ne!(other.step_id().unwrap(), record.step_id().unwrap());
        // Anything that changes what runs changes the digest.
        let mut argument = record.clone();
        argument.command.args = vec!["two".to_owned()];
        assert_ne!(argument.invocation_digest().unwrap(), base);
        let mut seed = record.clone();
        seed.inputs.run.insert("seed".to_owned(), 7.into());
        assert_ne!(seed.invocation_digest().unwrap(), base);
        let mut image = record.clone();
        image.image.identity = Digest::new(b"other").to_string();
        image.image.manifest_digest = Some(format!("sha256:{}", image.image.identity));
        assert_ne!(image.invocation_digest().unwrap(), base);
        let mut source = record.clone();
        source.hermit.source.dirty = Some(true);
        assert_ne!(source.invocation_digest().unwrap(), base);
        let mut hermit = record;
        hermit.hermit.binary_sha256 = Digest::new(b"other hermit").to_string();
        assert_ne!(hermit.invocation_digest().unwrap(), base);
    }

    #[test]
    fn the_hermits_source_revision_is_recorded_and_checked() {
        let parse = |record: &StepRecord| StepRecord::parse(&record.canonical_bytes().unwrap());
        let record = sample();
        let text = String::from_utf8(record.canonical_bytes().unwrap()).unwrap();
        assert!(
            text.contains(&format!(
                r#""source":{{"commit":"{SAMPLE_COMMIT}","dirty":false,"fbsource_revision":null}}"#
            )),
            "{text}"
        );
        let mut fbsource = sample();
        fbsource.hermit.source = SourceRevision {
            commit: None,
            dirty: None,
            fbsource_revision: Some(SAMPLE_COMMIT.to_owned()),
        };
        assert_eq!(parse(&fbsource).unwrap(), fbsource);
        let mut nothing = sample();
        nothing.hermit.source = SourceRevision {
            commit: None,
            dirty: None,
            fbsource_revision: None,
        };
        assert_eq!(parse(&nothing).unwrap(), nothing);

        let mut short = sample();
        short.hermit.source.commit = Some(SAMPLE_COMMIT[..12].to_owned());
        let error = parse(&short).unwrap_err();
        assert!(error.to_string().contains("hermit.source"), "{error:#}");
        let mut no_dirty_flag = sample();
        no_dirty_flag.hermit.source.dirty = None;
        let error = parse(&no_dirty_flag).unwrap_err();
        assert!(error.to_string().contains("dirty flag"), "{error:#}");
        let mut unknown = serde_json::to_value(sample()).unwrap();
        unknown["hermit"]["source"]
            .as_object_mut()
            .unwrap()
            .insert("built_at".to_owned(), "2026-11-30".into());
        assert!(StepRecord::parse(unknown.to_string().as_bytes()).is_err());
    }

    /// The format is a prototype with no compatibility shims: a step record
    /// without `hermit.source`, or at the previous schema (v4), is refused.
    #[test]
    fn a_record_without_the_source_revision_or_at_v4_is_refused() {
        let mut without = serde_json::to_value(sample()).unwrap();
        without["hermit"].as_object_mut().unwrap().remove("source");
        let error =
            StepRecord::parse(&super::super::canonical_json(&without).into_bytes()).unwrap_err();
        assert!(error.to_string().contains("source"), "{error:#}");
        let mut v4 = sample();
        v4.schema = "hermit-recording-manifest/v4".to_owned();
        let error = StepRecord::parse(&v4.canonical_bytes().unwrap()).unwrap_err();
        assert!(error.to_string().contains(SCHEMA_V5), "{error:#}");
    }

    /// The running hermit records the source revision its own build
    /// embedded, and nothing it derived at run time.
    #[test]
    fn the_running_hermit_records_its_builds_source_revision() {
        let running = StepHermit::running().unwrap();
        assert_eq!(
            running.source,
            hermit::build_info::source_revision().unwrap()
        );
        assert_eq!(running.binary_sha256, hermit_binary_sha256().unwrap());
    }

    #[test]
    fn an_edited_or_foreign_record_is_refused() {
        let parse = |record: &StepRecord| StepRecord::parse(&record.canonical_bytes().unwrap());
        let mut output = sample();
        output.result.stdout = Blob::of(b"other\n");
        let error = parse(&output).unwrap_err();
        assert!(error.to_string().contains("edited"), "{error:#}");
        let mut schema = sample();
        schema.schema = manifest::SCHEMA_V3.to_owned();
        assert!(parse(&schema).is_err());
        let mut kind = sample();
        kind.kind = "history".to_owned();
        assert!(parse(&kind).is_err());
        let mut drawn = sample();
        drawn
            .inputs
            .host_drawn
            .insert("epoch".to_owned(), "host-now".to_owned());
        assert!(parse(&drawn).is_err());
        let mut digest = sample();
        digest.hermit.binary_sha256 = "not hex".to_owned();
        assert!(parse(&digest).is_err());
        let mut refusals = sample();
        refusals.result.policy_refusals = vec!["x".to_owned()];
        assert!(parse(&refusals).is_err());
        // Where the image was is never in a shared record.
        let mut located = sample();
        located
            .inputs
            .run
            .insert("image".to_owned(), "oci-dir:/srv/images/image".into());
        let error = parse(&located).unwrap_err();
        assert!(error.to_string().contains("inputs.run.image"), "{error:#}");
        let mut identity = sample();
        identity.image.identity = "not hex".to_owned();
        assert!(parse(&identity).is_err());
        // The image is named by content alone: a reference (a tag, a place in
        // a store) is not a field of the step record's image.
        let mut referenced = serde_json::to_value(sample()).unwrap();
        referenced["image"]
            .as_object_mut()
            .unwrap()
            .insert("reference".to_owned(), "example.com/a:tag".into());
        let error =
            StepRecord::parse(super::super::canonical_json(&referenced).as_bytes()).unwrap_err();
        assert!(error.to_string().contains("reference"), "{error:#}");
        let mut unknown = serde_json::to_value(sample()).unwrap();
        unknown
            .as_object_mut()
            .unwrap()
            .insert("extra".to_owned(), 1.into());
        assert!(StepRecord::parse(unknown.to_string().as_bytes()).is_err());
    }

    #[test]
    fn the_whole_output_digest_covers_each_part() {
        let record = sample();
        let result = &record.result;
        let base = whole_output_digest(
            &result.exit,
            &result.stdout,
            &result.stderr,
            &result.listing.sha256,
        )
        .unwrap();
        assert_eq!(base, result.output);
        let signal = manifest::Exit {
            code: None,
            signal: Some(6),
        };
        assert_ne!(
            whole_output_digest(
                &signal,
                &result.stdout,
                &result.stderr,
                &result.listing.sha256
            )
            .unwrap(),
            base
        );
        assert_ne!(
            whole_output_digest(
                &result.exit,
                &result.stderr,
                &result.stdout,
                &result.listing.sha256
            )
            .unwrap(),
            base
        );
        assert_ne!(
            whole_output_digest(
                &result.exit,
                &result.stdout,
                &result.stderr,
                &"0".repeat(64)
            )
            .unwrap(),
            base
        );
    }

    /// Run manifests v1 to v3 still load, and a step record given where a
    /// manifest is expected is refused with the command that reads it.
    #[test]
    fn the_manifest_reader_redirects_a_step_record() {
        let error =
            manifest::parse(std::str::from_utf8(&sample().canonical_bytes().unwrap()).unwrap())
                .unwrap_err();
        assert!(error.to_string().contains("hermit reproduce"), "{error:#}");
        let v3 = serde_json::json!({
            "schema": manifest::SCHEMA_V3,
            "hermit": {"version": "x"},
            "id": "0123456789abcdef0123456789abcdef",
            "kind": "history",
            "created": "2026-01-01T00:00:00.000000Z",
            "command": {"program": "/bin/true", "args": []},
            "inputs": {},
        });
        manifest::parse(&v3.to_string()).unwrap();
    }

    #[test]
    fn an_execution_record_round_trips_and_checks_its_schema() {
        let execution = Execution {
            schema: EXECUTION_SCHEMA.to_owned(),
            step: Digest::new(b"step").to_string(),
            started: "2026-11-20T00:00:00.000000Z".to_owned(),
            hermit: ExecutionHermit {
                binary_sha256: Digest::new(b"hermit").to_string(),
                path: "/usr/bin/hermit".to_owned(),
            },
            host: serde_json::json!({"cpuid-faulting": true}),
            image_locator: Some("oci-dir:/srv/images/image".to_owned()),
            reproduction: None,
        };
        let bytes = super::super::canonical_bytes(&execution).unwrap();
        assert_eq!(Execution::parse(&bytes).unwrap(), execution);
        let mut other = execution;
        other.schema = "hermit-step-execution/v0".to_owned();
        assert!(Execution::parse(&super::super::canonical_bytes(&other).unwrap()).is_err());
    }

    /// A record file is read only as a regular file of the record's own: a
    /// symbolic link (even to the same bytes), a FIFO (refused, never waited
    /// on: a wait would hang this test) and a file over the bound are refused
    /// by name; a missing file is reported as missing.
    #[test]
    fn record_files_are_read_only_as_bounded_regular_files() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("real.json"), b"{}").unwrap();
        assert_eq!(read_record_file(dir.path(), "real.json", 2).unwrap(), b"{}");

        std::os::unix::fs::symlink(dir.path().join("real.json"), dir.path().join("link.json"))
            .unwrap();
        match read_record_file(dir.path(), "link.json", 2) {
            Err(RecordFileError::Refused(reason)) => {
                assert!(reason.contains("link.json is a symbolic link"), "{reason}")
            }
            other => panic!("a symbolic link was not refused: {other:?}"),
        }

        let fifo = dir.path().join("fifo.json");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        match read_record_file(dir.path(), "fifo.json", 2) {
            Err(RecordFileError::Refused(reason)) => {
                assert!(
                    reason.contains("fifo.json is not a regular file"),
                    "{reason}"
                )
            }
            other => panic!("a FIFO was not refused: {other:?}"),
        }

        match read_record_file(dir.path(), "real.json", 1) {
            Err(RecordFileError::Refused(reason)) => {
                assert!(
                    reason.contains("holds 2 bytes, more than the 1"),
                    "{reason}"
                )
            }
            other => panic!("a file over the bound was not refused: {other:?}"),
        }

        assert!(matches!(
            read_record_file(dir.path(), "absent.json", 2),
            Err(RecordFileError::Missing(_))
        ));
    }
}
