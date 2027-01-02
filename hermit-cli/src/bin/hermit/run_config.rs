/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Run configuration files: `hermit run --config FILE` and
//! `hermit run --save-config FILE`.
//!
//! A run config is a YAML document (JSON is accepted, being YAML) that names
//! `hermit run` options by their long flag names:
//!
//! ```yaml
//! schema: hermit-run-config/v1
//! hermit-version: 0.4.1 (2026-10-08, source revision not embedded)
//! global:                 # options before the subcommand: hermit [GLOBAL] run
//!   backend: ptrace
//!   log: info
//! run:                    # options of `hermit run`
//!   epoch: 2026-10-08T17:33:00.123456789+00:00
//!   seed: 42
//!   verify: true          # a flag: `true` gives it, `false` is the same as omitting it
//!   env: [FOO=1, HOME]    # a repeatable option: a list, one entry per occurrence
//! program: /bin/echo
//! args: [hello]
//! ```
//!
//! The contract is that a run config means exactly what typing its options
//! would. Loading turns every entry into the command-line option it names
//! (`--seed=42`, `--env=FOO=1`, ...) and hands the result to the same clap
//! parser as a typed command line, so value syntax, conflicts and
//! requirements are checked once, in one place, for both. Nothing here knows
//! what any particular option means; a new `hermit run` option is part of
//! the format the moment it exists. The `run_config` tests require a
//! round-trip sample for every option, so an option that does not survive
//! save and load fails a test rather than a reproduction.
//!
//! Precedence, highest first: an option given on the command line, the
//! file, the option's environment variable (`HERMIT_EPOCH`, `HERMIT_LOG`, ...),
//! its default. A command-line option replaces the file's value for that
//! option, a repeatable option's whole list included. A guest program on the
//! command line replaces the file's `program` and `args` together. The file
//! outranks the environment because it names its values explicitly, while
//! an inherited variable is exactly the kind of implicit input it records.
//!
//! `--save-config` writes the options the invocation was given, on the
//! command line or through their environment variables, plus the implicit
//! inputs Hermit resolved for the run: an epoch sampled from the host clock
//! or adopted from a replayed recording, and the seed `--seed-from` chose.
//! It does not write defaults: an explicit default can collide with clap's
//! conflict rules (`--network=local` beside `--no-namespace`), so the file
//! reproduces the run under the hermit that wrote it, whose version it
//! records. The host environment that `--base-env=host` passes through is
//! not recorded; `--base-env=minimal` or `--base-env=empty` with `--env`
//! makes the guest environment explicit.
//!
//! Unknown keys are refused, and so is a `schema` other than [`SCHEMA`]. The
//! top-level `seccomp:` key is reserved for a future syscall policy section
//! and is refused until that exists.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use clap::Arg;
use clap::ArgAction;
use clap::ArgMatches;
use clap::Command;
use clap::builder::ValueParser;
use clap::parser::ValueSource;
use hermit::Error;
use serde::Deserialize;
use serde::Serialize;
use serde_yaml::Value;

/// The `schema` values of the format this hermit reads; it writes
/// [`SCHEMA_V2`]. v2 is the x86-64-v2 psABI split: in a v1 document
/// `cpu-profile: x86-64-v2` named the legacy Broadwell table, so
/// [`parse`] notes the pre-split era for one and it reruns on the
/// legacy table its name meant then, not the psABI table the name
/// means now.
pub(crate) const SCHEMA: &str = "hermit-run-config/v1";
pub(crate) const SCHEMA_V2: &str = "hermit-run-config/v2";

const RUN: &str = "run";
const CONFIG_ID: &str = "config";
const SAVE_CONFIG_ID: &str = "save_config";
const FROM_ID: &str = "from";
const MANIFEST_ID: &str = "manifest";
const PROGRAM_ID: &str = "program";
const ARGS_ID: &str = "args";

/// The long names of the `hermit run` options whose resolved values
/// `--save-config` writes in place of what was given.
pub(crate) const EPOCH_KEY: &str = "epoch";
pub(crate) const SEED_KEY: &str = "seed";
pub(crate) const SEED_FROM_KEY: &str = "seed-from";
pub(crate) const PID_BASE_KEY: &str = "pid-base";
pub(crate) const CPU_PROFILE_KEY: &str = "cpu-profile";
const REPLAY_NETWORKING_KEY: &str = "replay-networking";

/// One run config document. See the module documentation for the format.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunConfig {
    /// Always [`SCHEMA`].
    pub(crate) schema: String,
    /// The version of the hermit that wrote the file. Informational: it is
    /// never checked.
    #[serde(
        rename = "hermit-version",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) hermit_version: Option<String>,
    /// Options that come before the subcommand, by long name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) global: BTreeMap<String, Value>,
    /// Options of `hermit run`, by long name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) run: BTreeMap<String, Value>,
    /// The guest program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) program: Option<String>,
    /// The guest program's arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) args: Vec<String>,
    /// Reserved for a future syscall policy section; refused when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seccomp: Option<Value>,
}

impl RunConfig {
    fn new() -> Self {
        RunConfig {
            schema: SCHEMA_V2.to_owned(),
            hermit_version: Some(crate::app::version::Version::get().to_owned()),
            global: BTreeMap::new(),
            run: BTreeMap::new(),
            program: None,
            args: Vec::new(),
            seccomp: None,
        }
    }

    /// The document `--save-config` writes.
    pub(crate) fn to_yaml(&self) -> Result<String, Error> {
        let body = serde_yaml::to_string(self).context("cannot encode the run config as YAML")?;
        if let Some(backend) = self.global.get("backend").and_then(Value::as_str)
            && super::backend_hook::validate_name(backend).is_ok()
        {
            return Ok(format!(
                "# Written by executable-selected backend `{backend}`. Reproduce with the same\n\
                 # backend executable and `run --config FILE`; options given on that command\n\
                 # line replace the ones here.\n{body}"
            ));
        }
        Ok(format!(
            "# Written by `hermit run --save-config`. Reproduce the run with\n\
             # `hermit run --config FILE`; options given on that command line\n\
             # replace the ones here.\n{body}"
        ))
    }
}

/// Parses a run config document, refusing a missing or different `schema`,
/// unknown top-level keys and the reserved `seccomp` section. Option keys are
/// checked when the document is applied to a command ([`expand_argv`]).
pub(crate) fn parse(text: &str) -> Result<RunConfig, Error> {
    let document: Value =
        serde_yaml::from_str(text).context("the file is not a YAML (or JSON) document")?;
    let Value::Mapping(map) = &document else {
        anyhow::bail!(
            "a run config is a mapping that starts with `schema: {SCHEMA_V2}`; this document \
             is a {}",
            kind(&document)
        );
    };
    let pre_psabi = match map.get("schema") {
        None => anyhow::bail!(
            "the document has no `schema` key; a run config starts with `schema: {SCHEMA_V2}`. \
             Write one with `hermit run --save-config FILE`."
        ),
        Some(Value::String(schema)) if schema == SCHEMA_V2 => false,
        Some(Value::String(schema)) if schema == SCHEMA => true,
        Some(other) => {
            let written_by = map
                .get("hermit-version")
                .and_then(Value::as_str)
                .map(|version| format!(" (it was written by hermit {version})"))
                .unwrap_or_default();
            anyhow::bail!(
                "the document has schema {}{written_by}, but this hermit reads only \
                 `{SCHEMA}` and `{SCHEMA_V2}`. Load it with the hermit that wrote it, or \
                 write it again with this hermit's `hermit run --save-config FILE`.",
                display_value(other)
            );
        }
    };
    // In a v1 document `cpu-profile: x86-64-v2` named the legacy
    // Broadwell table, and an absent profile resolves auto as it
    // did then. Note the era: resolution maps a v2 result back to
    // the legacy table, so the config reruns on the CPU it saved.
    if pre_psabi {
        note_pre_psabi_era();
    }
    const KEYS: &str = "`schema`, `hermit-version`, `global`, `run`, `program` and `args`";
    for key in map.keys() {
        if !matches!(
            key.as_str(),
            Some("schema" | "hermit-version" | "global" | "run" | "program" | "args" | "seccomp")
        ) {
            anyhow::bail!(
                "{} is not a run config key; the keys are {KEYS}",
                display_value(key)
            );
        }
    }
    let config: RunConfig = serde_yaml::from_value(document).with_context(|| {
        format!("a run config's keys are {KEYS}, described in docs/USER_GUIDE.md")
    })?;
    if config.seccomp.is_some() {
        anyhow::bail!(
            "the `seccomp` section is reserved for a syscall policy that this hermit does not \
             support yet; remove it from the file"
        );
    }
    Ok(config)
}

/// Reads and parses the run config at `path`.
pub(crate) fn read(path: &Path) -> Result<RunConfig, Error> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read run config {}", path.display()))?;
    parse(&text).with_context(|| format!("cannot load run config {}", path.display()))
}

/// Says so when a manifest's run started in another directory: a rerun
/// resolves relative paths against its own.
fn note_another_directory(manifest: &crate::app::manifest::Manifest) {
    let here = std::env::current_dir().ok();
    if let Some(there) = &manifest.command.cwd
        && here.as_deref() != Some(Path::new(there))
    {
        eprintln!(
            "hermit: note: the run this manifest records started in {there}; relative paths \
             in it resolve against the current directory"
        );
    }
}

/// [`from_manifest`] for the manifest read from `path`. A network
/// recording's rerun replays its trace: the trace the manifest names,
/// checked against the digest it recorded, becomes `--replay-networking`. A
/// syscall recording is replayed with `hermit replay`, not rerun.
pub(crate) fn from_manifest_at(
    manifest: &crate::app::manifest::Manifest,
    path: &Path,
) -> Result<RunConfig, Error> {
    use crate::app::manifest::Kind;
    let mut config = from_manifest(manifest)?;
    match manifest.kind {
        Kind::InputsOnly | Kind::History => {}
        Kind::Network => {
            let trace = crate::app::manifest::checked_network_trace(manifest, path)?;
            let trace = trace.to_str().ok_or_else(|| {
                anyhow::anyhow!("network trace path {} is not UTF-8", trace.display())
            })?;
            config
                .run
                .insert(REPLAY_NETWORKING_KEY.to_owned(), trace.into());
        }
        Kind::FullSyscall => anyhow::bail!(
            "{} describes a syscall recording, which `hermit run --from` does not rerun; replay \
             it with: hermit replay {}",
            path.display(),
            crate::app::manifest::directory_of(path).display()
        ),
    }
    Ok(config)
}

/// The run config a manifest's `inputs` and `command` stand for, which
/// `hermit run --from` loads as `--config` loads a file.
///
/// A manifest without a `cpu-profile` reruns the x86-64-v2 its era
/// meant: Hermit has saved the profile whenever auto resolved it,
/// so a manifest without one is from a run that presented
/// x86-64-v2 (the default before auto chose by the host) or
/// launched nothing — the psABI table at the current schema, the
/// legacy table at a pre-split schema (noted here for resolution
/// to map). Only a manifest is read this way; a run config file
/// without the key keeps auto, whose v2 result an old document
/// likewise maps back to the legacy table.
pub(crate) fn from_manifest(manifest: &crate::app::manifest::Manifest) -> Result<RunConfig, Error> {
    let section = |entries: &BTreeMap<String, serde_json::Value>| {
        entries
            .iter()
            .map(|(long, value)| {
                serde_json::from_value(value.clone())
                    .map(|value| (long.clone(), value))
                    .with_context(|| {
                        format!("the manifest's value for {long} is not an option value")
                    })
            })
            .collect::<Result<BTreeMap<String, Value>, Error>>()
    };
    let mut config = RunConfig::new();
    config.hermit_version = Some(manifest.hermit.version.clone());
    config.global = section(&manifest.inputs.global)?;
    config.run = section(&manifest.inputs.run)?;
    let _cpu_profile = config
        .run
        .entry(CPU_PROFILE_KEY.to_owned())
        .or_insert_with(|| {
            detcore_model::cpu_profile::CpuProfile::X86_64V2
                .name()
                .into()
        });
    // A pre-split manifest (schema v1/v2) naming x86-64-v2 meant the
    // legacy Broadwell table, and so does a manifest of any schema
    // whose recorded choice is that table (one an era-migrated run
    // wrote before its inputs named the choice). Note the era:
    // resolution maps a v2 result back to that table, so the
    // manifest reruns on the CPU it recorded, exactly as a
    // recording of its era replays. A manifest whose inputs name
    // x86-64-v2-legacy directly needs no mapping, and noting the
    // era is then a no-op.
    if manifest.schema != crate::app::manifest::SCHEMA_V3
        || manifest.cpu_profile.as_ref().is_some_and(|choice| {
            choice.profile == detcore_model::cpu_profile::CpuProfile::X86_64V2LegacyBroadwell
        })
    {
        note_pre_psabi_era();
    }
    if let (Some(host), Some(digest)) = (&manifest.cpu_profile_host, &manifest.cpu_table_digest) {
        RECORDED_CPU.with(|recorded| *recorded.borrow_mut() = Some((host.clone(), digest.clone())));
    }
    config.program = manifest.command.program.clone();
    config.args = manifest.command.args.clone();
    Ok(config)
}

/// The run config an audited step record's `inputs` and `command` stand for,
/// which `hermit reproduce` loads with `--config` to rerun the step. Unlike
/// [`from_manifest`] it adds nothing: a step record names every option its
/// run was given, and was written after the x86-64-v2 psABI split, so there
/// is no era to note and no profile to default.
pub(crate) fn from_step_inputs(
    inputs: &crate::app::manifest::Inputs,
    command: &crate::app::manifest::Command,
    hermit_version: &str,
) -> Result<RunConfig, Error> {
    // A rerun opens and writes an output option's path on this host, at
    // startup, before any `--audit` check: one never reaches a config.
    let outputs = crate::app::manifest::recorded_outputs(&inputs.global, &inputs.run);
    anyhow::ensure!(
        outputs.is_empty(),
        "the step record's inputs name {}, which hermit never records; a rerun would write \
         there",
        outputs.join(", ")
    );
    let section = |entries: &BTreeMap<String, serde_json::Value>| {
        entries
            .iter()
            .map(|(long, value)| {
                serde_json::from_value(value.clone())
                    .map(|value| (long.clone(), value))
                    .with_context(|| {
                        format!("the step record's value for {long} is not an option value")
                    })
            })
            .collect::<Result<BTreeMap<String, Value>, Error>>()
    };
    let mut config = RunConfig::new();
    config.hermit_version = Some(hermit_version.to_owned());
    config.global = section(&inputs.global)?;
    config.run = section(&inputs.run)?;
    config.program = command.program.clone();
    config.args = command.args.clone();
    Ok(config)
}

/// One section of a manifest's `inputs`: option values by long name.
pub(crate) type JsonSection = BTreeMap<String, serde_json::Value>;

/// The `global` and `run` sections of a manifest's `inputs` for `config`,
/// the run config `--save-config` would write for the run.
pub(crate) fn to_manifest_parts(config: &RunConfig) -> Result<(JsonSection, JsonSection), Error> {
    let section = |entries: &BTreeMap<String, Value>| {
        entries
            .iter()
            .map(|(long, value)| {
                serde_json::to_value(value)
                    .map(|value| (long.clone(), value))
                    .with_context(|| format!("cannot encode the value of {long} as JSON"))
            })
            .collect::<Result<BTreeMap<_, _>, Error>>()
    };
    Ok((section(&config.global)?, section(&config.run)?))
}

/// Writes `config` to `path` as `--save-config` does, and reads the text back
/// so that a document that would not load is an error now rather than when
/// someone tries to reproduce the run.
pub(crate) fn write(path: &Path, config: &RunConfig) -> Result<(), Error> {
    let text = config.to_yaml()?;
    let reread = parse(&text).context("the run config this hermit encoded does not parse back")?;
    if reread != *config {
        anyhow::bail!(
            "the run config this hermit encoded parses back differently:\nwritten: \
             {config:?}\nread back: {reread:?}"
        );
    }
    std::fs::write(path, text)
        .with_context(|| format!("cannot write --save-config {}", path.display()))
}

/// How an option takes its value, and so how a run config spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// `key: true` gives the flag; `false` omits it.
    Flag,
    /// `key: N` gives the flag N times.
    Count,
    /// `key: VALUE`, one value.
    One,
    /// `key: [VALUE, ...]`, one entry per occurrence.
    Many,
}

/// One option a run config section may name.
#[derive(Clone, Debug)]
struct OptionSpec {
    id: String,
    long: String,
    shape: Shape,
}

fn shape(arg: &Arg) -> Option<Shape> {
    match arg.get_action() {
        ArgAction::SetTrue | ArgAction::SetFalse => Some(Shape::Flag),
        ArgAction::Count => Some(Shape::Count),
        ArgAction::Set => Some(Shape::One),
        ArgAction::Append => Some(Shape::Many),
        _ => None,
    }
}

/// The options of `command` that a run config can name: every option with
/// a long name, in declaration order. Positional arguments are the
/// document's `program` and `args`.
fn option_specs(command: &Command) -> Vec<OptionSpec> {
    command
        .get_arguments()
        .filter(|arg| !arg.is_positional())
        .filter_map(|arg| {
            Some(OptionSpec {
                id: arg.get_id().as_str().to_owned(),
                long: arg.get_long()?.to_owned(),
                shape: shape(arg)?,
            })
        })
        .collect()
}

/// Options that belong to one invocation rather than to the run it
/// configures, so a run config neither holds nor accepts them.
fn invocation_only(id: &str) -> Option<&'static str> {
    match id {
        CONFIG_ID => Some("a run config cannot load another run config"),
        FROM_ID => Some("a run config cannot load a manifest"),
        MANIFEST_ID => Some(
            "whether to write a manifest is a choice of the invocation, not part of the run; \
             pass --manifest on the command line",
        ),
        SAVE_CONFIG_ID => Some(
            "where to save a config is a choice of the invocation, not part of the run; pass \
             --save-config on the command line",
        ),
        _ => None,
    }
}

fn run_command(command: &Command) -> &Command {
    command
        .find_subcommand(RUN)
        .expect("the hermit command has a `run` subcommand")
}

/// The run config holding the options of a parsed `hermit run` invocation
/// that were given on the command line or through an environment variable.
/// `global_matches` and `command` are the whole `hermit` invocation;
/// `run_matches` is its `run` subcommand.
pub(crate) fn capture(
    command: &Command,
    global_matches: &ArgMatches,
    run_matches: &ArgMatches,
) -> Result<RunConfig, Error> {
    let mut config = RunConfig::new();
    config.global = capture_section(command, global_matches)?;
    config.run = capture_section(run_command(command), run_matches)?;
    let positional = |id: &str| -> Result<Vec<String>, Error> {
        run_matches
            .get_raw(id)
            .into_iter()
            .flatten()
            .map(|value| utf8(value, id))
            .collect()
    };
    config.program = positional(PROGRAM_ID)?.pop();
    config.args = positional(ARGS_ID)?;
    Ok(config)
}

/// The global options `matches` took from the command line, respelled as
/// `--long[=VALUE]` tokens, for a command that reruns as `hermit [GLOBAL]
/// run --from` (`hermit replay`). Options from the environment are left to
/// the environment the rerun inherits.
pub(crate) fn global_tokens(
    command: &Command,
    matches: &ArgMatches,
) -> Result<Vec<OsString>, Error> {
    let specs = option_specs(command);
    let mut section = capture_section(command, matches)?;
    section.retain(|long, _| {
        specs.iter().any(|spec| {
            spec.long == *long && matches.value_source(&spec.id) == Some(ValueSource::CommandLine)
        })
    });
    file_tokens(Section::Global, &section, command, |_| false)
}

fn capture_section(
    command: &Command,
    matches: &ArgMatches,
) -> Result<BTreeMap<String, Value>, Error> {
    let mut section = BTreeMap::new();
    for spec in option_specs(command) {
        if invocation_only(&spec.id).is_some()
            || !matches!(
                matches.value_source(&spec.id),
                Some(ValueSource::CommandLine | ValueSource::EnvVariable)
            )
        {
            continue;
        }
        let raw = || -> Result<Vec<Value>, Error> {
            matches
                .get_raw(&spec.id)
                .into_iter()
                .flatten()
                .map(|value| utf8(value, &spec.long).map(|value| scalar(&value)))
                .collect()
        };
        let value = match spec.shape {
            Shape::Flag => Value::Bool(true),
            Shape::Count => Value::Number(u64::from(matches.get_count(&spec.id)).into()),
            Shape::One => raw()?
                .pop()
                .with_context(|| format!("--{} was given without a value", spec.long))?,
            Shape::Many => Value::Sequence(raw()?),
        };
        section.insert(spec.long, value);
    }
    Ok(section)
}

fn utf8(value: &OsStr, option: &str) -> Result<String, Error> {
    value.to_str().map(str::to_owned).with_context(|| {
        format!(
            "cannot save {option}: its value {value:?} is not UTF-8, which a YAML run config \
             cannot hold"
        )
    })
}

/// A command-line value as YAML: a canonical unsigned integer becomes a
/// number, anything else a string, so the value loads back as the same text.
fn scalar(text: &str) -> Value {
    match text.parse::<u64>() {
        Ok(number) if number.to_string() == text => Value::Number(number.into()),
        _ => Value::String(text.to_owned()),
    }
}

// The document the last expansion loaded predates the x86-64-v2
// psABI split, so an `x86-64-v2` it expands to named the legacy
// Broadwell table. Expansion is single-threaded CLI startup;
// `main` takes this once after parsing and hands it to the run
// options, whose resolution maps a psABI result back to the
// legacy table the document saved. The document's own token
// parses as the psABI profile, so argv alone cannot carry this.
// The era maps only a profile the document named or left
// absent: where the command line itself names `--cpu-profile`,
// that explicit choice wins and the era is not taken.
std::thread_local! {
    static PRE_PSABI_ERA: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CLI_CPU_PROFILE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static RECORDED_CPU: std::cell::RefCell<Option<(detcore_model::cpu_profile::HostXstate, String)>> = const { std::cell::RefCell::new(None) };
}

/// Note that the document being expanded was written before the
/// psABI split. Called by [`parse`] (schema v1) and
/// [`from_manifest`] (manifest schema v1/v2, or a manifest whose
/// recorded choice is the legacy table).
fn note_pre_psabi_era() {
    PRE_PSABI_ERA.with(|era| era.set(true));
}

/// Note that the invocation being expanded names `--cpu-profile`
/// itself, so no document era may reinterpret it.
fn note_cli_cpu_profile() {
    CLI_CPU_PROFILE.with(|given| given.set(true));
}

/// Take the era noted by the last expansion, if any: a
/// pre-psABI document whose profile the command line did not
/// itself name.
pub(crate) fn take_recorded_cpu() -> Option<(detcore_model::cpu_profile::HostXstate, String)> {
    let recorded = RECORDED_CPU.with(|recorded| recorded.borrow_mut().take());
    let cli = CLI_CPU_PROFILE.with(|given| given.get());
    recorded.filter(|_| !cli)
}

pub(crate) fn take_pre_psabi_era() -> bool {
    let era = PRE_PSABI_ERA.with(|era| era.take());
    let cli = CLI_CPU_PROFILE.with(|given| given.take());
    era && !cli
}

/// Rewrites a `hermit [GLOBAL] run --config FILE [OPTIONS] [-- PROGRAM ARGS]`
/// invocation into the command line it means: the file's options and guest,
/// less every option the command line gives itself, followed by the
/// command line's own options and guest. Returns `None`, leaving the
/// invocation to the ordinary parser, when it is not a `hermit run` that
/// names `--config`, or when it does not parse even leniently (an unknown
/// option, `--help`), which that parser then reports.
#[cfg(test)]
pub(crate) fn expand_argv(
    command: &Command,
    argv: &[OsString],
) -> Result<Option<Vec<OsString>>, Error> {
    expand_argv_for_application(command, argv, None)
}

/// A separately linked executable owns its selected backend identity. Saved
/// configs/manifests use the existing `global.backend` string to bind that
/// identity: only the matching executable may consume it without a built-in
/// `--backend` enum. Ordinary Hermit still parses the value normally and
/// refuses an unknown backend instead of silently choosing ptrace.
/// An external executable also refuses files with no saved backend identity;
/// the ordinary executable retains its implicit builtin default.
pub(super) fn expand_argv_for_application(
    command: &Command,
    argv: &[OsString],
    application_backend: Option<&str>,
) -> Result<Option<Vec<OsString>>, Error> {
    // Each expansion notes its own document's era from a clean slate.
    PRE_PSABI_ERA.with(|era| era.set(false));
    CLI_CPU_PROFILE.with(|given| given.set(false));
    RECORDED_CPU.with(|recorded| *recorded.borrow_mut() = None);
    expand_argv_with_selection(command, argv, application_backend)
}

/// The selected executable parses the complete option schema. Only its shared
/// global selector is consumed here, using the same option names/arity as run
/// config expansion. The original Unix argv used for exec is never modified.
/// A matching explicit selector is consumed for this executable's parser; it
/// cannot override a missing/different saved executable backend identity.
pub(super) fn application_arguments(
    command: &Command,
    argv: &[OsString],
    application: &str,
) -> Result<(Vec<OsString>, bool), Error> {
    super::backend_hook::validate_name(application)?;
    let mut normalized = None;
    if let Ok(mut prefix) = command_prefix(command, argv)
        && let Some(backend) = prefix.backend()?
    {
        anyhow::ensure!(
            backend == OsStr::new(application),
            "this executable selects backend `{application}`, but the command line selects {}; \
             use the executable for that backend instead",
            backend.to_string_lossy(),
        );
        let (_, command_index) = prefix.command.as_ref().ok_or_else(|| {
            anyhow::anyhow!("an executable-selected --backend requires a subcommand")
        })?;
        // Re-spell only the parsed global prefix. Raw guest operands, including
        // non-UTF8 values and every byte after `--`, remain the original tail.
        prefix.matches.remove_many::<OsString>("backend");
        let mut parsed = vec![argv.first().cloned().unwrap_or_else(|| "hermit".into())];
        parsed.extend(given_tokens(command, &prefix.matches));
        parsed.extend_from_slice(&argv[*command_index..]);
        normalized = Some(parsed);
    }
    let input = normalized.as_deref().unwrap_or(argv);
    let expanded = expand_argv_with_selection(command, input, Some(application))?;
    let config_applied = expanded.is_some();
    Ok((expanded.unwrap_or_else(|| input.to_vec()), config_applied))
}

fn expand_argv_with_selection(
    command: &Command,
    argv: &[OsString],
    application_backend: Option<&str>,
) -> Result<Option<Vec<OsString>>, Error> {
    let names = |long: &str| {
        let with_value = format!("{long}=");
        argv.iter()
            .any(|arg| arg == long || arg.to_str().is_some_and(|arg| arg.starts_with(&with_value)))
    };
    if !names("--config") && !names("--from") {
        return Ok(None);
    }
    let Ok(matches) = lenient_command(command).try_get_matches_from(argv) else {
        return Ok(None);
    };
    let Some(run_matches) = matches.subcommand_matches(RUN) else {
        return Ok(None);
    };
    if run_matches.value_source("cpu_profile") == Some(ValueSource::CommandLine) {
        note_cli_cpu_profile();
    }
    let Some((path, mut config)) = input_config(run_matches, true)? else {
        return Ok(None);
    };
    if let Some(application) = application_backend {
        let backend = config.global.remove("backend").with_context(|| {
            format!(
                "{} has no saved backend identity, but this executable selects `{application}`; \
                 use the executable for the saved backend instead",
                path.display(),
            )
        })?;
        anyhow::ensure!(
            backend.as_str() == Some(application),
            "{} selects backend {}, but this executable selects `{application}`; \
             use the executable for the saved backend instead",
            path.display(),
            display_value(&backend),
        );
    }
    let run = run_command(command);
    let given =
        |matches: &ArgMatches, id: &str| matches.value_source(id) == Some(ValueSource::CommandLine);
    let in_section = |section: Section, entries, matches| {
        file_tokens(section, entries, command, |id| given(matches, id))
            .with_context(|| format!("cannot load run config {}", path.display()))
    };

    let mut expanded = vec![argv.first().cloned().unwrap_or_else(|| "hermit".into())];
    expanded.extend(in_section(Section::Global, &config.global, &matches)?);
    expanded.extend(given_tokens(command, &matches));
    expanded.push(RUN.into());
    expanded.extend(in_section(Section::Run, &config.run, run_matches)?);
    expanded.extend(given_tokens(run, run_matches));
    let guest: Vec<OsString> = if run_matches.contains_id(PROGRAM_ID) {
        [PROGRAM_ID, ARGS_ID]
            .into_iter()
            .flat_map(|id| run_matches.get_many::<OsString>(id).into_iter().flatten())
            .cloned()
            .collect()
    } else {
        config
            .program
            .iter()
            .chain(&config.args)
            .map(OsString::from)
            .collect()
    };
    if !guest.is_empty() {
        expanded.push("--".into());
        expanded.extend(guest);
    }
    Ok(Some(expanded))
}

/// Read just the explicitly located config/manifest. Dispatch selection uses
/// the same resolver without emitting the ordinary rerun-directory note;
/// complete expansion in the selected executable still owns that note.
fn input_config(
    run_matches: &ArgMatches,
    note_directory: bool,
) -> Result<Option<(PathBuf, RunConfig)>, Error> {
    let given_paths = |id: &str| -> Vec<&OsString> {
        run_matches
            .get_many::<OsString>(id)
            .into_iter()
            .flatten()
            .collect()
    };
    let (configs, manifests) = (given_paths(CONFIG_ID), given_paths(FROM_ID));
    let input = match (configs.as_slice(), manifests.as_slice()) {
        ([], []) => return Ok(None),
        ([path], []) => (PathBuf::from(path), read(Path::new(path))?),
        ([], [spec]) => {
            use crate::app::manifest::Target;
            let path = match crate::app::manifest::resolve(&crate::app::manifest::data_dir(), spec)?
            {
                Target::Manifest(path) => path,
                Target::Recording { data_dir, id } => anyhow::bail!(
                    "{} is a syscall recording, which `hermit run --from` does not rerun; \
                     replay it with: hermit replay {}",
                    spec.to_string_lossy(),
                    data_dir.join(id.to_string()).display()
                ),
            };
            let manifest = crate::app::manifest::read(&path)?;
            if note_directory {
                note_another_directory(&manifest);
            }
            (path.clone(), from_manifest_at(&manifest, &path)?)
        }
        ([_, ..], [_, ..]) => {
            anyhow::bail!("--config and --from both name a run's options; give one of them")
        }
        (paths, []) | ([], paths) => anyhow::bail!(
            "--{} was given {} times; give one",
            if configs.is_empty() { "from" } else { "config" },
            paths.len()
        ),
    };
    Ok(Some(input))
}

struct CommandPrefix {
    matches: ArgMatches,
    command: Option<(String, usize)>,
}

impl CommandPrefix {
    fn backend(&self) -> Result<Option<&OsStr>, Error> {
        let values: Vec<_> = self
            .matches
            .get_many::<OsString>("backend")
            .into_iter()
            .flatten()
            .collect();
        match values.as_slice() {
            [] => Ok(None),
            [value] => Ok(Some(value.as_os_str())),
            _ => anyhow::bail!("--backend was given {} times; give one", values.len()),
        }
    }
}

/// Parse only the actual global prefix. Treat the subcommand and all of its
/// raw operands as an external tail; no backend-specific option arity can
/// affect which global --backend this parser owns.
fn command_prefix(command: &Command, argv: &[OsString]) -> Result<CommandPrefix, Error> {
    let matches = lenient_scope(command, false)
        .allow_external_subcommands(true)
        .external_subcommand_value_parser(ValueParser::os_string())
        .try_get_matches_from(argv)?;
    let selected = if let Some((name, tail)) = matches.subcommand() {
        let count = tail.get_many::<OsString>("").into_iter().flatten().count();
        let index = argv
            .len()
            .checked_sub(count + 1)
            .ok_or_else(|| anyhow::anyhow!("shared subcommand has an invalid raw-argv boundary"))?;
        anyhow::ensure!(
            argv.get(index).is_some_and(|arg| arg == name),
            "shared subcommand does not match its original raw-argv boundary"
        );
        Some((name.to_owned(), index))
    } else {
        None
    };
    Ok(CommandPrefix {
        matches,
        command: selected,
    })
}

/// Proven shared inputs for wrapper dispatch. This is not a full app parse or
/// a verdict: the selected executable still parses its complete option schema.
#[derive(Debug)]
pub(super) struct ExternalSelection {
    pub(super) backend: String,
    pub(super) pending_verification: Option<PathBuf>,
}

/// Select only from known shared option grammar and structured config fields.
/// Unknown extension-option arity and an undelimited guest are deliberately
/// unsupported wrapper forms: use the selected executable directly for them.
/// Neither an unknown option value nor a guest operand is scanned for control
/// flags, config paths or report destinations.
pub(super) fn external_selection(
    command: &Command,
    argv: &[OsString],
) -> Result<Option<ExternalSelection>, Error> {
    use clap::ValueEnum;

    let Ok(prefix) = command_prefix(command, argv) else {
        return Ok(None);
    };
    let explicit = prefix
        .backend()?
        .map(|value| {
            value.to_str().ok_or_else(|| {
                anyhow::anyhow!("backend identity must be UTF8; raw guest operands need not be")
            })
        })
        .transpose()?;
    let builtin = |name| <hermit::Backend as ValueEnum>::from_str(name, false).is_ok();
    if explicit.is_some_and(builtin) {
        return Ok(None);
    }
    let Some((name, index)) = &prefix.command else {
        return Ok(None);
    };
    if name != RUN {
        anyhow::ensure!(
            explicit.is_none(),
            "external backend selection currently supports `run`; use the backend executable directly for other commands"
        );
        return Ok(None);
    }
    let options = match shared_options_before_guest(command, argv, *index) {
        Ok(matches) => matches,
        Err(_) if explicit.is_none() => return Ok(None),
        Err(error) => return Err(error).context("external dispatch cannot prove shared option ownership; use the backend executable directly, or keep only known shared options before an explicit `--` guest boundary"),
    };
    let run = options
        .subcommand_matches(RUN)
        .ok_or_else(|| anyhow::anyhow!("shared selection lost its run subcommand"))?;
    let saved = match input_config(run, false) {
        Ok(saved) => saved,
        // Until a config actually identifies an external backend, keep its
        // ordinary parser/descriptor/error ordering. An explicit external
        // selector owns the early refusal instead; it must never fall back.
        Err(_) if explicit.is_none() => return Ok(None),
        Err(error) => return Err(error),
    };
    let configured = saved
        .as_ref()
        .and_then(|(_, config)| config.global.get("backend"));
    let selected = match (explicit, configured) {
        (Some(name), _) => Some(name),
        (None, Some(Value::String(name))) => Some(name.as_str()),
        (None, Some(value)) => anyhow::bail!(
            "`global.backend` must be a backend name, not {}",
            display_value(value)
        ),
        (None, None) => None,
    };
    let Some(selected) = selected else {
        return Ok(None);
    };
    if builtin(selected) {
        return Ok(None);
    }
    super::backend_hook::validate_name(selected)?;
    hermit::compatibility::ExecutableIdentity::backend(selected)?;
    if saved.is_some() {
        anyhow::ensure!(
            configured.and_then(Value::as_str) == Some(selected),
            "saved backend identity must exist and match executable-selected backend `{selected}`; use the executable for the saved backend instead"
        );
    }
    let pending_verification =
        pending_verification_path(run, saved.as_ref().map(|(_, config)| config))?;
    Ok(Some(ExternalSelection {
        backend: selected.to_owned(),
        pending_verification,
    }))
}

fn shared_options_before_guest(
    command: &Command,
    argv: &[OsString],
    command_index: usize,
) -> Result<ArgMatches, Error> {
    let parser = || shared_selection_parser(command);
    if let Ok(matches) = parser().try_get_matches_from(argv) {
        return Ok(matches);
    }
    // A candidate boundary is accepted only when the entire known-option
    // prefix parses WITHOUT positionals. `--` used as a known option's value
    // therefore cannot be mistaken for the guest delimiter.
    for index in command_index + 1..argv.len() {
        if argv[index] == "--"
            && let Ok(matches) = parser().try_get_matches_from(&argv[..index])
        {
            return Ok(matches);
        }
    }
    anyhow::bail!("ambiguous extension option or undelimited guest arguments")
}

fn shared_selection_parser(command: &Command) -> Command {
    lenient_scope(command, false).subcommand(lenient_scope(run_command(command), false))
}

/// A failed dispatch still stamps a report whose ownership is provable before
/// an unknown option/operand. Select the longest COMPLETE shared-option prefix,
/// without positionals or an unknown-option catch-all. Nothing after that
/// prefix is interpreted, even if it resembles --config/--verify-json.
pub(super) fn external_refusal_pending(
    command: &Command,
    argv: &[OsString],
) -> Result<Option<PathBuf>, Error> {
    use clap::ValueEnum;
    let Ok(prefix) = command_prefix(command, argv) else {
        return Ok(None);
    };
    let explicit = prefix.backend()?.and_then(OsStr::to_str);
    let builtin = |name| <hermit::Backend as ValueEnum>::from_str(name, false).is_ok();
    if explicit.is_some_and(builtin) {
        return Ok(None);
    }
    let Some((name, index)) = &prefix.command else {
        return Ok(None);
    };
    if name != RUN {
        return Ok(None);
    }
    let mut parsed = None;
    for end in (*index + 1..=argv.len()).rev() {
        if let Ok(matches) = shared_selection_parser(command).try_get_matches_from(&argv[..end]) {
            parsed = Some(matches);
            break;
        }
    }
    let Some(parsed) = parsed else {
        return Ok(None);
    };
    let run = parsed
        .subcommand_matches(RUN)
        .context("shared prefix lost its run command")?;
    let saved = match input_config(run, false) {
        Ok(saved) => saved,
        // A missing/invalid file cannot grant a report path. If the explicit
        // external selector is proven, the known CLI fields still can.
        Err(_) if explicit.is_some() => None,
        Err(_) => return Ok(None),
    };
    let configured = saved
        .as_ref()
        .and_then(|(_, config)| config.global.get("backend"))
        .and_then(Value::as_str);
    let Some(selected) = explicit.or(configured) else {
        return Ok(None);
    };
    if builtin(selected) {
        return Ok(None);
    }
    pending_verification_path(run, saved.as_ref().map(|(_, config)| config))
}

/// Select only the two common failure-report fields, with the existing CLI >
/// file precedence and scalar rules. Unknown backend config keys are left for
/// the selected executable's COMPLETE parser; they cannot grant report-path or
/// verification authority. No report is written by selection itself.
fn pending_verification_path(
    run: &ArgMatches,
    config: Option<&RunConfig>,
) -> Result<Option<PathBuf>, Error> {
    let given = |id| run.value_source(id) == Some(ValueSource::CommandLine);
    let verify = if given("verify") {
        run.get_count("verify") != 0
    } else {
        match config.and_then(|config| config.run.get("verify")) {
            None | Some(Value::Bool(false)) => false,
            Some(Value::Bool(true)) => true,
            Some(value) => anyhow::bail!(
                "`run.verify` must be true or false, not {}",
                display_value(value)
            ),
        }
    };
    if !verify {
        return Ok(None);
    }
    if given("verify_json") {
        let paths: Vec<_> = run
            .get_many::<OsString>("verify_json")
            .into_iter()
            .flatten()
            .collect();
        anyhow::ensure!(
            paths.len() == 1,
            "--verify-json must name exactly one report destination"
        );
        return Ok(Some(PathBuf::from(paths[0])));
    }
    config
        .and_then(|config| config.run.get("verify-json"))
        .map(|value| {
            scalar_text(value).map(PathBuf::from).ok_or_else(|| {
                anyhow::anyhow!(
                    "`run.verify-json` must be a single path value, not {}",
                    display_value(value)
                )
            })
        })
        .transpose()
}

/// A copy of the `hermit` command that accepts every option of the global
/// level and of `run` with any value and in any combination, keeping only
/// the names and value arity. It finds what the command line gave without
/// applying the rules that the file's options may be what satisfies, such as
/// `--verify-strict` requiring `--verify`.
fn lenient_command(command: &Command) -> Command {
    lenient_scope(command, true)
        .allow_external_subcommands(true)
        .subcommand(lenient_scope(run_command(command), true))
}

fn lenient_scope(source: &Command, include_positionals: bool) -> Command {
    let positionals = source
        .get_arguments()
        .filter(|arg| arg.is_positional())
        .count();
    let mut index = 0;
    let mut copy = Command::new(source.get_name().to_owned())
        .disable_help_flag(true)
        .disable_version_flag(true)
        .trailing_var_arg(include_positionals && source.is_trailing_var_arg_set());
    for arg in source.get_arguments() {
        let mut lenient = Arg::new(arg.get_id().as_str().to_owned());
        if arg.is_positional() {
            if !include_positionals {
                continue;
            }
            index += 1;
            lenient = lenient.index(index).value_parser(ValueParser::os_string());
            lenient = if index == positionals {
                lenient
                    .action(ArgAction::Append)
                    .num_args(0..)
                    .allow_hyphen_values(true)
                    .trailing_var_arg(source.is_trailing_var_arg_set())
            } else {
                lenient.action(ArgAction::Set)
            };
            copy = copy.arg(lenient);
            continue;
        }
        if let Some(long) = arg.get_long() {
            lenient = lenient.long(long.to_owned());
        }
        if let Some(short) = arg.get_short() {
            lenient = lenient.short(short);
        }
        if let Some(aliases) = arg.get_all_aliases() {
            lenient = lenient.aliases(aliases.into_iter().map(str::to_owned));
        }
        if let Some(shorts) = arg.get_all_short_aliases() {
            lenient = lenient.short_aliases(shorts);
        }
        // A global option may follow the subcommand, as on a typed command line.
        lenient = lenient.global(arg.is_global_set());
        lenient = match shape(arg) {
            Some(Shape::Flag | Shape::Count) => lenient.action(ArgAction::Count),
            _ => lenient
                .action(ArgAction::Append)
                .value_parser(ValueParser::os_string())
                .num_args(1)
                .allow_hyphen_values(arg.is_allow_hyphen_values_set())
                .require_equals(arg.is_require_equals_set()),
        };
        copy = copy.arg(lenient);
    }
    copy
}

/// The command-line options of a lenient parse, respelled as `--long[=VALUE]`
/// tokens, `--config` left out.
fn given_tokens(command: &Command, matches: &ArgMatches) -> Vec<OsString> {
    let mut tokens = Vec::new();
    for spec in option_specs(command) {
        if spec.id == CONFIG_ID
            || spec.id == FROM_ID
            || matches.value_source(&spec.id) != Some(ValueSource::CommandLine)
        {
            continue;
        }
        match spec.shape {
            Shape::Flag | Shape::Count => {
                for _ in 0..matches.get_count(&spec.id) {
                    tokens.push(format!("--{}", spec.long).into());
                }
            }
            Shape::One | Shape::Many => {
                for value in matches.get_many::<OsString>(&spec.id).into_iter().flatten() {
                    tokens.push(valued_token(&spec.long, value));
                }
            }
        }
    }
    tokens
}

fn valued_token(long: &str, value: &OsStr) -> OsString {
    let mut token = OsString::from(format!("--{long}="));
    token.push(value);
    token
}

/// The two option sections of a run config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    /// `global:`, the options before the subcommand.
    Global,
    /// `run:`, the options of `hermit run`.
    Run,
}

impl Section {
    fn name(self) -> &'static str {
        match self {
            Section::Global => "global",
            Section::Run => RUN,
        }
    }

    /// The command whose options this section names, given the whole
    /// `hermit` command.
    fn command(self, hermit: &Command) -> &Command {
        match self {
            Section::Global => hermit,
            Section::Run => run_command(hermit),
        }
    }

    fn other(self) -> Section {
        match self {
            Section::Global => Section::Run,
            Section::Run => Section::Global,
        }
    }

    fn help(self) -> &'static str {
        match self {
            Section::Global => "`hermit --help`",
            Section::Run => "`hermit run --help`",
        }
    }
}

/// The command-line tokens for one section of a run config, skipping the
/// options `given` reports the command line gives itself. `hermit` is the
/// whole `hermit` command.
fn file_tokens(
    section: Section,
    entries: &BTreeMap<String, Value>,
    hermit: &Command,
    given: impl Fn(&str) -> bool,
) -> Result<Vec<OsString>, Error> {
    let specs = option_specs(section.command(hermit));
    let mut tokens = Vec::new();
    for (key, value) in entries {
        let Some(spec) = specs.iter().find(|spec| spec.long == *key) else {
            anyhow::bail!("{}", unknown_key(section, key, hermit));
        };
        let section = section.name();
        if let Some(reason) = invocation_only(&spec.id) {
            anyhow::bail!("`{section}.{key}` is not allowed in a run config: {reason}");
        }
        if given(&spec.id) {
            continue;
        }
        let wrong = |expected: &str| {
            anyhow::anyhow!(
                "`{section}.{key}` must be {expected}, not {}",
                display_value(value)
            )
        };
        match (spec.shape, value) {
            (Shape::Flag, Value::Bool(true)) => tokens.push(format!("--{key}").into()),
            (Shape::Flag, Value::Bool(false)) => {}
            (Shape::Flag, _) => {
                return Err(wrong(
                    "`true` (a flag; write `true` to give it, or leave the key out)",
                ));
            }
            (Shape::Count, Value::Number(number)) => {
                let count = number
                    .as_u64()
                    .ok_or_else(|| wrong("a count (a non-negative integer)"))?;
                for _ in 0..count {
                    tokens.push(format!("--{key}").into());
                }
            }
            (Shape::Count, _) => return Err(wrong("a count (a non-negative integer)")),
            (Shape::One, Value::Sequence(_)) => {
                return Err(wrong(&format!(
                    "one value (--{key} is not repeatable, so it takes no list)"
                )));
            }
            (Shape::One, value) => {
                let text = scalar_text(value).ok_or_else(|| wrong("a single value"))?;
                tokens.push(valued_token(key, OsStr::new(&text)));
            }
            (Shape::Many, Value::Sequence(values)) => {
                for value in values {
                    let text =
                        scalar_text(value).ok_or_else(|| wrong("a list of single values"))?;
                    tokens.push(valued_token(key, OsStr::new(&text)));
                }
            }
            (Shape::Many, value) => {
                let text = scalar_text(value).ok_or_else(|| wrong("a list of single values"))?;
                tokens.push(valued_token(key, OsStr::new(&text)));
            }
        }
    }
    Ok(tokens)
}

/// The command-line text of a YAML scalar, or `None` for a null, list or
/// mapping.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Null | Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => None,
    }
}

/// Why `key` names no option of `section`, with the spelling that would.
/// `hermit` is the whole `hermit` command.
fn unknown_key(section: Section, key: &str, hermit: &Command) -> String {
    let command = section.command(hermit);
    let names = |section: Section, key: &str| {
        option_specs(section.command(hermit))
            .iter()
            .any(|spec| spec.long == key)
    };
    let by_alias = command.get_arguments().find(|arg| {
        arg.get_all_aliases()
            .is_some_and(|aliases| aliases.contains(&key))
    });
    let hyphenated = key.replace('_', "-");
    let other = section.other();
    let suggestion = if let Some(long) = by_alias.and_then(Arg::get_long) {
        format!("`{key}` is an alias; write the option's name, `{long}`")
    } else if names(section, &hyphenated) {
        format!("keys are long option names, with hyphens: write `{hyphenated}`")
    } else if names(other, key) || names(other, &hyphenated) {
        format!(
            "it is an option of the `{}` section; move it there",
            other.name()
        )
    } else {
        format!(
            "the keys of `{}` are the long option names {} shows, without their leading `--`",
            section.name(),
            section.help()
        )
    };
    format!("`{}.{key}` names no option: {suggestion}", section.name())
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Sequence(_) => "list",
        Value::Mapping(_) => "mapping",
        Value::Tagged(_) => "tagged value",
    }
}

fn display_value(value: &Value) -> String {
    match value {
        Value::String(text) => format!("`{text}`"),
        Value::Number(number) => format!("`{number}`"),
        Value::Bool(flag) => format!("`{flag}`"),
        other => format!("a {}", kind(other)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;
    use std::time::UNIX_EPOCH;

    use clap::CommandFactory;

    use super::*;

    /// The clock the saving parse samples an omitted epoch from.
    const SAVING_CLOCK: u64 = 1_700_000_000;
    /// The clock the loading parse would sample, if the file did not give
    /// the epoch.
    const LOADING_CLOCK: u64 = 1_800_000_000;

    /// One sample invocation per option a run config can hold: its long name
    /// and command-line tokens that give it a non-default value (with any
    /// option it requires), here for the global options. An option
    /// without a row fails `every_option_has_a_round_trip_sample`, so a new
    /// option cannot join `hermit run` without proving it survives a save and
    /// a load.
    const GLOBAL_SAMPLES: &[(&str, &[&str])] = &[
        ("log", &["--log=info"]),
        (
            "log-file",
            &["-l", "debug", "--log-file=/nonexistent/hermit.log"],
        ),
        ("max-log-bytes", &["--max-log-bytes=8G"]),
        (
            "log-ring",
            &["--log-ring=1M", "--log-ring-file=/nonexistent/ring.log"],
        ),
        (
            "log-ring-file",
            &["--log-ring-file=/nonexistent/ring.log", "--log-ring=1M"],
        ),
        ("backend", &["--backend", "ptrace"]),
        (
            "unsafe-ignore-host-seccomp",
            &["--unsafe-ignore-host-seccomp"],
        ),
    ];

    /// The `run` rows of the sample table; see [`GLOBAL_SAMPLES`].
    const RUN_SAMPLES: &[(&str, &[&str])] = &[
        ("in-guest-exec-stop", &["--in-guest-exec-stop"]),
        ("kvm-processor", &["--kvm-processor=window"]),
        ("kvm-addresses", &["--kvm-addresses=window"]),
        (
            "require-first-instruction",
            &["--require-first-instruction"],
        ),
        #[cfg(any(feature = "native-exec", feature = "native-exec-input-admission"))]
        (
            "native-exec-inputs",
            &[
                "--verify",
                "--native-exec-inputs=/fixtures/native-exec-inputs.json",
            ],
        ),
        ("happens-before", &["--happens-before=/tmp/hb.json"]),
        (
            "hb-list-events",
            &["--happens-before=/tmp/hb.json", "--hb-list-events"],
        ),
        ("fatal-core-dir", &["--fatal-core-dir=/tmp/cores"]),
        (
            "fatal-core-max-bytes",
            &["--fatal-core-dir=/tmp/cores", "--fatal-core-max-bytes=1000"],
        ),
        (
            "fatal-core-total-max-bytes",
            &[
                "--fatal-core-dir=/tmp/cores",
                "--fatal-core-total-max-bytes=2000",
            ],
        ),
        ("no-virtualize-time", &["--no-virtualize-time"]),
        ("no-virtualize-cpuid", &["--no-virtualize-cpuid"]),
        ("cpu-profile", &["--cpu-profile", "x86-64-v3"]),
        ("epoch", &["--epoch", "2001-02-03T04:05:06.123Z"]),
        ("seed", &["--seed=7"]),
        ("rng-seed", &["--rng-seed=18446744073709551615"]),
        ("fuzz-seed", &["--fuzz-seed=9"]),
        ("clock-multiplier", &["--clock-multiplier=1.50"]),
        ("no-virtualize-metadata", &["--no-virtualize-metadata"]),
        ("sequentialize-threads", &["--sequentialize-threads"]),
        ("runs-post-fork", &["--runs-post-fork=parent"]),
        ("passthru-opt", &["--passthru-opt"]),
        (
            "untrap-passthrough-syscalls",
            &["--untrap-passthrough-syscalls"],
        ),
        ("imprecise-timers", &["--imprecise-timers"]),
        ("eager-lone-preemptions", &["--eager-lone-preemptions"]),
        ("no-signal-state-copy", &["--no-signal-state-copy"]),
        ("chaos", &["--chaos"]),
        (
            "chaos-timeslice-range",
            &["--chaos", "--chaos-timeslice-range=1000..2000000"],
        ),
        (
            "chaos-timeslice-draw",
            &[
                "--chaos",
                "--chaos-timeslice-range=1000..2000000",
                "--chaos-timeslice-draw=run",
            ],
        ),
        ("fuzz-futexes", &["--fuzz-futexes"]),
        ("chaos-target-races", &["--chaos-target-races"]),
        (
            "chaos-per-thread-slowdown",
            &["--chaos-per-thread-slowdown"],
        ),
        (
            "chaos-slowdown-max-factor",
            &["--chaos-slowdown-max-factor=4.0"],
        ),
        ("chaos-epoch-length-ns", &["--chaos-epoch-length-ns=100"]),
        (
            "chaos-instruction-offset",
            &["--chaos-instruction-offset=8"],
        ),
        (
            "chaos-timed-wait-spread",
            &["--chaos-timed-wait-spread=2.5"],
        ),
        (
            "chaos-passover-bound",
            &["--chaos", "--chaos-passover-bound=8"],
        ),
        ("record-preemptions", &["--record-preemptions"]),
        (
            "strict-schedule-boundaries",
            &[
                "--strict-schedule-boundaries",
                "--record-preemptions-to=/tmp/boundaries.json",
            ],
        ),
        (
            "record-preemptions-to",
            &["--record-preemptions-to=/tmp/p.json"],
        ),
        (
            "replay-preemptions-from",
            &["--replay-preemptions-from=/tmp/r.json"],
        ),
        ("choice-tape", &["--chaos", "--choice-tape=/tmp/t.bin"]),
        (
            "choice-controller",
            &["--chaos", "--choice-controller=/tmp/c.sock"],
        ),
        (
            "choice-record",
            &[
                "--chaos",
                "--choice-tape=/tmp/t.bin",
                "--choice-record=/tmp/c.jsonl",
            ],
        ),
        (
            "replay-schedule-from",
            &["--replay-schedule-from=/tmp/s.json"],
        ),
        (
            "replay-edited-preemptions",
            &[
                "--replay-preemptions-from=/tmp/r.json",
                "--replay-edited-preemptions",
            ],
        ),
        ("replay-exhausted-panic", &["--replay-exhausted-panic"]),
        ("die-on-desync", &["--die-on-desync"]),
        (
            "replay-continue-fairly",
            &[
                "--replay-schedule-from=/tmp/s.json",
                "--replay-continue-fairly",
            ],
        ),
        (
            "stacktrace-event",
            &["--stacktrace-event=3", "-s", "5,/tmp/st.txt"],
        ),
        (
            "stacktrace-at-schedule-positions",
            &[
                "--replay-schedule-from=/tmp/s.json",
                "--stacktrace-event=3",
                "--stacktrace-at-schedule-positions",
            ],
        ),
        ("stacktrace-signal", &["--stacktrace-signal=SIGINT"]),
        ("preemption-stacktrace", &["--preemption-stacktrace"]),
        (
            "preemption-stacktrace-log-file",
            &["--preemption-stacktrace-log-file=/tmp/pst.log"],
        ),
        ("deterministic-io", &["--deterministic-io"]),
        (
            "panic-on-unsupported-syscalls",
            &["--panic-on-unsupported-syscalls"],
        ),
        ("panic-on-rbc-overshoot", &["--panic-on-rcb-overshoot"]),
        ("kill-daemons", &["--kill-daemons"]),
        ("gdbserver", &["--gdbserver"]),
        ("gdbserver-port", &["--gdbserver-port=4321"]),
        ("dap-listen", &["--dap-listen=127.0.0.1:4711"]),
        (
            "dap-gdb",
            &["--dap-listen=127.0.0.1:4711", "--dap-gdb=/usr/bin/gdb"],
        ),
        ("max-timeslice", &["--preemption-timeout=disabled"]),
        (
            "post-crash-timeslice",
            &["--post-crash-timeslice=400000000"],
        ),
        ("target-timeslice", &["--target-timeslice=5000"]),
        (
            "target-timeslice-syscalls-only",
            &[
                "--target-timeslice=5000",
                "--target-timeslice-syscalls-only",
            ],
        ),
        ("futex-wake-yields", &["--futex-wake-yields"]),
        ("pipe-wake-latency", &["--pipe-wake-latency=1000000"]),
        ("expired-wait-charge", &["--expired-wait-charge=once"]),
        ("sleep-registration", &["--sleep-registration=when-chosen"]),
        (
            "work-span-report",
            &["--work-span-report=/tmp/work-span.json"],
        ),
        (
            "record-access-trace-to",
            &[
                "--record-preemptions-to=/tmp/p.json",
                "--record-access-trace-to=/tmp/a.access",
            ],
        ),
        (
            "access-trace-from",
            &[
                "--record-preemptions-to=/tmp/p.json",
                "--record-access-trace-to=/tmp/a.access",
                "--access-trace-from=5",
            ],
        ),
        (
            "access-trace-max-records",
            &[
                "--record-preemptions-to=/tmp/p.json",
                "--record-access-trace-to=/tmp/a.access",
                "--access-trace-max-records=9",
            ],
        ),
        (
            "access-trace-max-bytes",
            &[
                "--record-preemptions-to=/tmp/p.json",
                "--record-access-trace-to=/tmp/a.access",
                "--access-trace-max-bytes=4096",
            ],
        ),
        ("rewrite-exclusives", &["--rewrite-exclusives"]),
        (
            "rewrite-exclusives-also",
            &[
                "--rewrite-exclusives",
                "--rewrite-exclusives-also=/tmp/liblse.so",
            ],
        ),
        (
            "rewrite-exclusives-mode",
            &["--rewrite-exclusives", "--rewrite-exclusives-mode=memory"],
        ),
        (
            "watch",
            &[
                "--record-preemptions-to=/tmp/p.json",
                "--record-access-trace-to=/tmp/a.access",
                "--watch=0x404010:8:w",
                "--watch=0x404020:1:rw",
            ],
        ),
        (
            "watch-from",
            &[
                "--record-preemptions-to=/tmp/p.json",
                "--record-access-trace-to=/tmp/a.access",
                "--watch=0x404010",
                "--watch-from=3",
            ],
        ),
        ("scheduler-turn-cost", &["--scheduler-turn-cost=10000"]),
        ("cap-preemption-charge", &["--cap-preemption-charge"]),
        ("virtual-timeout", &["--virtual-timeout=1000"]),
        (
            "release-barrier-sleep-limit",
            &["--release-barrier-sleep-limit=1500ms"],
        ),
        (
            "release-barrier-backstop",
            &["--release-barrier-backstop=700s"],
        ),
        ("sigint-instakill", &["--sigint-instakill"]),
        ("warn-non-zero-binds", &["--warn-non-zero-binds"]),
        ("sched-heuristic", &["--sched-heuristic=random"]),
        ("sched-seed", &["--sched-seed=11"]),
        (
            "sched-sticky-random-param",
            &["--sched-sticky-random-param=0.5"],
        ),
        ("stop-after-turn", &["--stop-after-turn=3"]),
        ("signal-at", &["--signal-at=turn=3:SIGUSR1"]),
        ("stop-after-iter", &["--stop-after-iter=4"]),
        (
            "debug-externalize-sockets",
            &["--debug-externalize-sockets"],
        ),
        ("debug-futex-mode", &["--debug-futex-mode=polling"]),
        ("no-rcb-time", &["--no-rcb-time"]),
        ("detlog-anon", &["--detlog-anon"]),
        ("detlog-heap", &["--detlog-heap"]),
        ("detlog-stack", &["--detlog-stack"]),
        ("detlog-regs", &["--detlog-regs"]),
        ("no-detlog-io-buffers", &["--no-detlog-io-buffers"]),
        ("detlog-regs-cadence", &["--detlog-regs-cadence=2"]),
        ("sysinfo-uptime-offset", &["--sysinfo-uptime-offset=60"]),
        ("memory", &["--memory=2GB"]),
        ("virtual-cpus", &["--virtual-cpus=4"]),
        ("kernel-release", &["--kernel-release=6.8.0-31-generic"]),
        ("proc", &["--proc=standard"]),
        (
            "interrupt-at",
            &["--interrupt-at=1:100", "--interrupt-at", "2:200"],
        ),
        ("strict", &["--strict"]),
        (
            "allow-unsupported-syscalls",
            &["--allow-unsupported-syscalls"],
        ),
        ("timeout", &["--timeout=30"]),
        ("no-sequentialize-threads", &["--no-sequentialize-threads"]),
        ("no-deterministic-io", &["--no-deterministic-io"]),
        ("pin-threads", &["--pin-threads"]),
        ("no-pin-threads", &["--no-pin-threads"]),
        ("pinned-cpu", &["--pinned-cpu=wait:30"]),
        (
            "pinned-cpu-dir",
            &["--pinned-cpu-dir=/srv/hermit-cpu-locks"],
        ),
        ("pinned-cpu-notice", &["--pinned-cpu-notice=off"]),
        ("skid-margin", &["--skid-margin=5"]),
        (
            "mount",
            &[
                "--mount=type=tmpfs,target=/x",
                "--mount",
                "type=bind,source=/tmp,target=/y",
            ],
        ),
        ("bind", &["--bind=/tmp", "--bind=/etc:/tmp/etc"]),
        ("network", &["--net=host"]),
        ("record-networking", &["--record-networking=/tmp/new.trace"]),
        ("replay-networking", &["--replay-networking=/tmp/old.trace"]),
        ("namespace-only", &["--lite"]),
        ("no-namespace", &["--core-only"]),
        ("real-root-no-userns", &["--real-root-no-userns"]),
        ("pid-base", &["--no-namespace", "--pid-base=4000"]),
        ("strace-only", &["--strace-only"]),
        ("tmp", &["--tmp=/tmp/guest tmp"]),
        ("image", &["--image=docker.io/library/busybox@sha256:00"]),
        // The empty value, because clearing an Entrypoint is the form a
        // recorded builder run is likeliest to lose.
        (
            "entrypoint",
            &[
                "--image=docker.io/library/busybox@sha256:00",
                "--entrypoint=",
            ],
        ),
        ("audit", &["--audit=/tmp/audit record"]),
        // INTERNAL (`hermit reproduce`'s rerun): saved as given, like any
        // option; a step record's `inputs` leave it out.
        (
            "audit-expect-image",
            &[
                "--audit=/tmp/audit record",
                r#"--audit-expect-image={"source":"oci-dir","identity":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","manifest_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
            ],
        ),
        ("seed-from", &["--seed-from=Args"]),
        (
            "chaos-seeded-timeslice",
            &["--chaos", "--chaos-seeded-timeslice"],
        ),
        ("verify", &["--verify"]),
        ("verify-verbose", &["--verify", "--verify-verbose"]),
        ("verify-strict", &["--verify", "--verify-strict"]),
        ("verify-allow", &["--verify-allow=both"]),
        ("print-verify-logs", &["--verify", "--verify-logs"]),
        ("keep-logs", &["--verify", "--keep-logs"]),
        (
            "verify-log-dir",
            &["--verify", "--keep-logs", "--verify-log-dir=/tmp/vl"],
        ),
        ("verify-json", &["--verify", "--verify-json=/tmp/v.json"]),
        ("verify-run", &["--verify-run=/tmp/vr"]),
        (
            "verify-cpu-profile",
            &["--verify-run=/tmp/vr", "--verify-cpu-profile=/tmp/vr-cpu"],
        ),
        // Saved as given; a run loaded from a file refuses it, as its
        // descriptor is adopted only from the command line at entry.
        (
            "native-exec-shared-inputs",
            &["--verify-run=/tmp/vr", "--native-exec-shared-inputs=9"],
        ),
        ("summary", &["-u"]),
        ("summary-json", &["--summary-json=/tmp/s.json"]),
        (
            "backend-engagement-json",
            &["--backend-engagement-json=/tmp/be.json"],
        ),
        ("analyze-networking", &["--analyze-networking"]),
        ("base-env", &["--base-env=empty"]),
        (
            "env",
            &["-e", "A=1", "--env=B= two words ", "--env=PASS_THROUGH"],
        ),
        ("workdir", &["--workdir=/tmp"]),
        ("save-config", &["--save-config=/tmp/x.yaml"]),
        ("manifest", &["--manifest=never"]),
    ];

    /// Further forms of an option the table above already samples once,
    /// where one form can't prove what another risks. The census in
    /// `every_option_has_a_round_trip_sample` reads the table alone, so
    /// it still holds exactly one row per option; both round trips read
    /// these as well.
    const EXTRA_RUN_SAMPLES: &[(&str, &[&str])] = &[
        // The empty entrypoint is the form likeliest to be lost, and the
        // JSON array is the one with quoting to lose: brackets, quotes,
        // an escaped quote and a space, all inside one scalar string.
        (
            "entrypoint",
            &[
                "--image=docker.io/library/busybox@sha256:00",
                r#"--entrypoint=["/bin/bash","-lc","echo \"hi there\""]"#,
            ],
        ),
    ];

    /// Every sample row with its section.
    fn samples() -> impl Iterator<Item = (Section, &'static str, &'static [&'static str])> {
        let rows = |section, rows: &'static [(&'static str, &'static [&'static str])]| {
            rows.iter()
                .map(move |(long, tokens)| (section, *long, *tokens))
        };
        rows(Section::Global, GLOBAL_SAMPLES).chain(rows(Section::Run, RUN_SAMPLES))
    }

    /// [`samples`] and the further forms in [`EXTRA_RUN_SAMPLES`], which
    /// is what a round trip has to carry.
    fn sample_forms() -> impl Iterator<Item = (Section, &'static str, &'static [&'static str])> {
        samples().chain(
            EXTRA_RUN_SAMPLES
                .iter()
                .map(|(long, tokens)| (Section::Run, *long, *tokens)),
        )
    }

    /// The guest every sample runs, with arguments that look like options.
    const GUEST: &[&str] = &["--", "/bin/echo", "x", "-y", "--seed=3"];

    fn argv(global: &[&str], run: &[&str], guest: &[&str]) -> Vec<OsString> {
        std::iter::once("hermit")
            .chain(global.iter().copied())
            .chain(std::iter::once(RUN))
            .chain(run.iter().copied())
            .chain(guest.iter().copied())
            .map(OsString::from)
            .collect()
    }

    fn sample_argv(section: Section, tokens: &[&str]) -> Vec<OsString> {
        match section {
            Section::Global => argv(tokens, &[], GUEST),
            Section::Run => argv(&[], tokens, GUEST),
        }
    }

    /// What a run config must reproduce of a parsed invocation: the global
    /// options and the `run` options, compared field by field.
    #[derive(Debug, PartialEq, Eq)]
    struct Parsed {
        global: String,
        run: String,
    }

    fn parse_at(argv: &[OsString], seconds: u64) -> (crate::app::Args, ArgMatches) {
        let matches = crate::app::Args::command()
            .try_get_matches_from(argv)
            .unwrap_or_else(|error| panic!("{argv:?} should parse: {error}"));
        let args = crate::app::args_from_matches_with_clock(&matches, || {
            UNIX_EPOCH + Duration::from_secs(seconds)
        })
        .unwrap_or_else(|error| panic!("{argv:?} should parse: {error}"));
        (args, matches)
    }

    fn parsed(args: &crate::app::Args) -> Parsed {
        let crate::app::Subcommand::Run(run) = &args.command else {
            panic!("not a `run` command: {args:?}");
        };
        Parsed {
            global: format!("{:#?}", args.global),
            run: run.config_equivalence_key(),
        }
    }

    fn load(path: &Path, run: &[&str]) -> Vec<OsString> {
        let mut command_line = argv(&[], &["--config"], &[]);
        command_line.push(path.into());
        command_line.extend(run.iter().map(OsString::from));
        expand_argv(&crate::app::Args::command(), &command_line)
            .unwrap_or_else(|error| panic!("{command_line:?} should load: {error:#}"))
            .unwrap_or_else(|| panic!("{command_line:?} names --config"))
    }

    /// Parses `argv`, saves it as `--save-config` would, loads the file
    /// through `--config` at a later clock, and returns both parses and the
    /// saved document.
    fn save_and_load(argv: &[OsString]) -> (Parsed, Parsed, RunConfig) {
        let (mut args, matches) = parse_at(argv, SAVING_CLOCK);
        let config = capture(
            &crate::app::Args::command(),
            &matches,
            matches.subcommand_matches(RUN).unwrap(),
        )
        .unwrap();
        let crate::app::Subcommand::Run(run) = &mut args.command else {
            panic!("{argv:?} is not a `run` command");
        };
        run.set_config_capture(config);
        let saved = run.saved_run_config().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run.yaml");
        write(&path, &saved).unwrap();
        assert_eq!(read(&path).unwrap(), saved);
        let (reloaded, _) = parse_at(&load(&path, &[]), LOADING_CLOCK);
        (parsed(&args), parsed(&reloaded), saved)
    }

    /// A manifest stands for the run config `--save-config` would write: for
    /// every option, a manifest made from an invocation that gives it, loaded
    /// with `--from`, reproduces every parsed field, as `--config` does
    /// (https://github.com/rrnewton/hermit/issues/4271). The one difference:
    /// a manifest that names no CPU profile reruns x86-64-v2
    /// ([`from_manifest`]), so the invocation compared with the rerun names
    /// it too.
    #[test]
    fn every_option_survives_a_manifest_and_from() {
        for (section, long, tokens) in sample_forms() {
            let named_v2 = match section {
                Section::Global => argv(tokens, &["--cpu-profile", "x86-64-v2"], GUEST),
                Section::Run => argv(
                    &[],
                    &[tokens, &["--cpu-profile", "x86-64-v2"][..]].concat(),
                    GUEST,
                ),
            };
            let argv = sample_argv(section, tokens);
            let (mut args, matches) = parse_at(&argv, SAVING_CLOCK);
            let config = capture(
                &crate::app::Args::command(),
                &matches,
                matches.subcommand_matches(RUN).unwrap(),
            )
            .unwrap();
            let crate::app::Subcommand::Run(run) = &mut args.command else {
                panic!("{argv:?} is not a `run` command");
            };
            run.set_config_capture(config);
            let saved = run.saved_run_config().unwrap();
            let (global, run_inputs) = to_manifest_parts(&saved).unwrap();
            let manifest = crate::app::manifest::Manifest::new(
                hermit::Id::unique(),
                crate::app::manifest::Kind::InputsOnly,
                crate::app::manifest::Command {
                    program: saved.program.clone(),
                    args: saved.args.clone(),
                    cwd: None,
                },
                crate::app::manifest::Inputs {
                    global,
                    run: run_inputs,
                    host_drawn: BTreeMap::new(),
                },
            );
            let names_a_profile = saved.run.contains_key(CPU_PROFILE_KEY);
            let mut expected = saved.run.clone();
            expected
                .entry(CPU_PROFILE_KEY.to_owned())
                .or_insert_with(|| Value::from("x86-64-v2"));
            assert_eq!(from_manifest(&manifest).unwrap().run, expected, "--{long}");
            let directory = tempfile::tempdir().unwrap();
            let path = directory
                .path()
                .join("id")
                .join(crate::app::manifest::MANIFEST_NAME);
            crate::app::manifest::write(&path, &manifest).unwrap();
            let command_line = argv_for_from(path.parent().unwrap());
            let expanded = expand_argv(&crate::app::Args::command(), &command_line)
                .unwrap()
                .expect("--from expands");
            let (reloaded, _) = parse_at(&expanded, LOADING_CLOCK);
            let invocation = if names_a_profile {
                parsed(&args)
            } else {
                parsed(&parse_at(&named_v2, SAVING_CLOCK).0)
            };
            assert_eq!(invocation, parsed(&reloaded), "--{long}: {manifest:#?}");
        }
    }

    /// Set in the child of [`a_resolved_auto_profile_is_saved_and_reloads_as_named`]
    /// that checks the unset case.
    const UNSET_PROFILE_CHILD: &str = "HERMIT_TEST_RUN_CONFIG_UNSET_PROFILE_CHILD";

    /// A run whose auto profile resolved saves the resolved profile, so that
    /// `--config` and `--from` a manifest run that named profile rather than
    /// resolving again; a named profile is saved as given, and a run that
    /// resolved nothing saves no profile, so that `--config` reloads auto
    /// while `--from` a manifest reruns x86-64-v2, the profile every run
    /// presented before auto chose by the host. That last case runs in a
    /// child given no HERMIT_CPU_PROFILE, since the capture keeps a profile
    /// the environment supplies.
    #[test]
    fn a_resolved_auto_profile_is_saved_and_reloads_as_named() {
        use detcore_model::cpu_profile::CpuProfile;
        let unset_child = std::env::var_os(UNSET_PROFILE_CHILD).is_some();
        // The parsed run's profile, from its field-by-field rendering.
        let profile_of = |parsed: &Parsed| {
            parsed
                .run
                .lines()
                .find(|line| line.trim_start().starts_with("cpu_profile:"))
                .unwrap_or_else(|| panic!("no cpu_profile in {parsed:?}"))
                .trim()
                .to_owned()
        };
        let save = |run_args: &[&str], resolved: Option<CpuProfile>| {
            let argv = argv(&[], run_args, GUEST);
            let (mut args, matches) = parse_at(&argv, SAVING_CLOCK);
            let config = capture(
                &crate::app::Args::command(),
                &matches,
                matches.subcommand_matches(RUN).unwrap(),
            )
            .unwrap();
            let crate::app::Subcommand::Run(run) = &mut args.command else {
                panic!("{argv:?} is not a `run` command");
            };
            run.set_config_capture(config);
            if let Some(profile) = resolved {
                run.set_auto_resolution(profile);
            }
            run.saved_run_config().unwrap()
        };
        let reload = |saved: &RunConfig| {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("run.yaml");
            write(&path, saved).unwrap();
            let by_config = parsed(&parse_at(&load(&path, &[]), LOADING_CLOCK).0);
            let (global, run_inputs) = to_manifest_parts(saved).unwrap();
            let manifest = crate::app::manifest::Manifest::new(
                hermit::Id::unique(),
                crate::app::manifest::Kind::InputsOnly,
                crate::app::manifest::Command {
                    program: saved.program.clone(),
                    args: saved.args.clone(),
                    cwd: None,
                },
                crate::app::manifest::Inputs {
                    global,
                    run: run_inputs,
                    host_drawn: BTreeMap::new(),
                },
            );
            let path = directory
                .path()
                .join("id")
                .join(crate::app::manifest::MANIFEST_NAME);
            crate::app::manifest::write(&path, &manifest).unwrap();
            let expanded = expand_argv(
                &crate::app::Args::command(),
                &argv_for_from(path.parent().unwrap()),
            )
            .unwrap()
            .expect("--from expands");
            let by_from = parsed(&parse_at(&expanded, LOADING_CLOCK).0);
            (by_config, by_from)
        };
        // The profile both reloads run, which must otherwise agree too.
        let reloaded = |saved: &RunConfig| {
            let (by_config, by_from) = reload(saved);
            assert_eq!(by_config, by_from);
            profile_of(&by_config)
        };
        let named = |profile: &str| {
            let argv = argv(&[], &["--cpu-profile", profile], GUEST);
            profile_of(&parsed(&parse_at(&argv, LOADING_CLOCK).0))
        };
        if unset_child {
            // Nothing resolved, nothing given: no profile is saved. A run
            // config reloads the unset (auto) default again, not a named
            // v2; a manifest reruns the named v2. Everything else agrees.
            assert_eq!(std::env::var_os("HERMIT_CPU_PROFILE"), None);
            let saved = save(&[], None);
            assert_eq!(saved.run.get(CPU_PROFILE_KEY), None);
            let (by_config, by_from) = reload(&saved);
            assert_eq!(profile_of(&by_config), named("auto"));
            assert_ne!(profile_of(&by_config), named("x86-64-v2"));
            assert_eq!(profile_of(&by_from), named("x86-64-v2"));
            assert_eq!(by_config.global, by_from.global);
            let without_profile = |parsed: &Parsed| {
                parsed
                    .run
                    .lines()
                    .filter(|line| !line.trim_start().starts_with("cpu_profile:"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            assert_eq!(without_profile(&by_config), without_profile(&by_from));
            return;
        }
        for (given, resolved) in [
            (&[][..], CpuProfile::X86_64V2),
            (&[][..], CpuProfile::X86_64V3),
            (&["--cpu-profile", "auto"][..], CpuProfile::X86_64V3),
        ] {
            let saved = save(given, Some(resolved));
            assert_eq!(
                saved.run.get(CPU_PROFILE_KEY),
                Some(&Value::from(resolved.name())),
                "{given:?}"
            );
            assert_eq!(reloaded(&saved), named(resolved.name()), "{given:?}");
        }
        // A named profile is saved as given, and reloads as named.
        let saved = save(&["--cpu-profile", "x86-64-v2"], None);
        assert_eq!(
            saved.run.get(CPU_PROFILE_KEY),
            Some(&Value::from("x86-64-v2"))
        );
        assert_eq!(reloaded(&saved), named("x86-64-v2"));
        let test = format!(
            "{}::a_resolved_auto_profile_is_saved_and_reloads_as_named",
            module_path!().split_once("::").unwrap().1
        );
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture", "--test-threads=1"])
            .env(UNSET_PROFILE_CHILD, "1")
            .env_remove("HERMIT_CPU_PROFILE")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("test result: ok. 1 passed;"),
            "the unset-profile child did not pass exactly once: {}\nstdout:\n{stdout}\nstderr:\n{}",
            child.status,
            String::from_utf8_lossy(&child.stderr)
        );
    }

    fn argv_for_from(path: &Path) -> Vec<OsString> {
        let mut command_line = argv(&[], &["--from"], &[]);
        command_line.push(path.into());
        command_line
    }

    /// A run config cannot hold `--from` or `--manifest`, which belong to
    /// one invocation.
    #[test]
    fn a_run_config_refuses_from_and_manifest() {
        let directory = tempfile::tempdir().unwrap();
        for entry in ["from: /x", "manifest: always"] {
            let path = config_file(
                &directory,
                &format!("schema: {SCHEMA}\nrun:\n  {entry}\nprogram: /bin/true\n"),
            );
            let mut command_line = argv(&[], &["--config"], &[]);
            command_line.push(path.into());
            assert!(
                expand_argv(&crate::app::Args::command(), &command_line).is_err(),
                "{entry}"
            );
        }
    }

    /// A network manifest's rerun replays the trace it names, resolved
    /// against the manifest's directory; a syscall recording's manifest is
    /// refused with the `hermit replay` command to use instead.
    #[test]
    fn from_a_network_manifest_replays_its_trace() {
        use crate::app::manifest;
        let directory = tempfile::tempdir().unwrap();
        let trace = directory.path().join("net.trace");
        std::fs::write(&trace, b"HERMIT-NET-TRACE\x04\0\0\0").unwrap();
        let (sha256, bytes) = manifest::digest_and_size(&trace).unwrap();
        let mut document = manifest::Manifest::new(
            hermit::Id::unique(),
            manifest::Kind::Network,
            manifest::Command {
                program: Some("/bin/true".to_owned()),
                args: Vec::new(),
                cwd: None,
            },
            manifest::Inputs {
                global: BTreeMap::new(),
                run: BTreeMap::from([("seed".to_owned(), 7.into())]),
                host_drawn: BTreeMap::new(),
            },
        );
        document.artifacts = Some(manifest::Artifacts {
            network_trace: Some(manifest::NetworkTrace {
                path: "net.trace".to_owned(),
                format: manifest::NETWORK_TRACE_FORMAT.to_owned(),
                version: Some(4),
                sha256: Some(sha256),
                bytes: Some(bytes),
            }),
            syscall_recording: None,
        });
        let path = manifest::network_manifest_path(&trace);
        let config = from_manifest_at(&document, &path).unwrap();
        assert_eq!(
            config.run[REPLAY_NETWORKING_KEY],
            Value::from(trace.to_str().unwrap())
        );
        assert_eq!(config.run["seed"], Value::from(7));

        document.kind = manifest::Kind::FullSyscall;
        let error = from_manifest_at(&document, &path).unwrap_err();
        assert!(format!("{error:#}").contains("hermit replay"), "{error:#}");
    }

    /// A pre-psABI manifest (schema v1/v2) that would rerun
    /// x86-64-v2 meant the legacy table then; it migrates to that
    /// table at resolution (the era is noted for it), exactly as
    /// a recording of its era replays. The same document at the
    /// current schema notes no era and reruns as written.
    #[test]
    fn a_pre_psabi_manifest_notes_the_legacy_era() {
        use crate::app::manifest;
        let mut document = manifest::Manifest::new(
            hermit::Id::unique(),
            manifest::Kind::InputsOnly,
            manifest::Command {
                program: Some("/bin/date".to_owned()),
                args: Vec::new(),
                cwd: None,
            },
            manifest::Inputs {
                global: BTreeMap::new(),
                run: BTreeMap::new(),
                host_drawn: BTreeMap::new(),
            },
        );
        assert!(from_manifest(&document).is_ok());
        assert!(!take_pre_psabi_era());
        document.schema = manifest::SCHEMA.to_owned();
        assert!(from_manifest(&document).is_ok());
        assert!(take_pre_psabi_era());
        // A current-schema manifest whose recorded choice is the
        // legacy table (written by an era-migrated run before its
        // inputs named the choice) notes the era too, so its
        // x86-64-v2 input still reruns on the table it presented.
        document.schema = manifest::SCHEMA_V3.to_owned();
        document.cpu_profile = Some(hermit::cpu_profile_admission::ProfileChoice {
            profile: detcore_model::cpu_profile::CpuProfile::X86_64V2LegacyBroadwell,
            reason: hermit::cpu_profile_admission::ProfileReason::Explicit,
            detail: None,
        });
        assert!(from_manifest(&document).is_ok());
        assert!(take_pre_psabi_era());
    }

    /// The era maps only a profile the document named or left
    /// absent: an explicit `--cpu-profile` on the command line
    /// being expanded wins over a pre-psABI document, so its
    /// x86-64-v2 (or auto) means what it means today.
    #[test]
    fn an_explicit_cpu_profile_takes_no_pre_psabi_era() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("old.yaml");
        std::fs::write(
            &path,
            format!("schema: {SCHEMA}\nrun: {{cpu-profile: x86-64-v2}}\nprogram: /bin/true\n"),
        )
        .unwrap();
        load(&path, &[]);
        assert!(take_pre_psabi_era(), "the document's own v2 migrates");
        load(&path, &["--cpu-profile=x86-64-v2"]);
        assert!(
            !take_pre_psabi_era(),
            "an explicit x86-64-v2 is the psABI table, era or not"
        );
        load(&path, &["--cpu-profile=auto"]);
        assert!(
            !take_pre_psabi_era(),
            "the command line's own auto resolves the current way"
        );
    }

    #[test]
    fn a_manifest_hands_its_recorded_cpu_to_the_run() {
        use crate::app::manifest;
        let mut document = manifest::Manifest::new(
            hermit::Id::unique(),
            manifest::Kind::InputsOnly,
            manifest::Command {
                program: Some("/bin/true".into()),
                args: Vec::new(),
                cwd: None,
            },
            manifest::Inputs {
                global: BTreeMap::new(),
                run: BTreeMap::new(),
                host_drawn: BTreeMap::new(),
            },
        );
        let host = detcore_model::cpu_profile::HostXstate {
            vendor: [1, 2, 3],
            signature: 4,
            xcr0: 0x2e7,
            xsave_leaves: Vec::new(),
            xcomp_supp: 0x2e7,
            xcomp_perm: 0x2e7,
            xcomp_guest_perm: 0x2e7,
            xfeature_max: 20,
            probe_cases: 33,
            probe_forced_exit: false,
        };
        document.cpu_profile_host = Some(host.clone());
        document.cpu_table_digest = Some("digest".into());
        assert!(from_manifest(&document).is_ok());
        assert_eq!(take_recorded_cpu(), Some((host.clone(), "digest".into())));
        assert!(from_manifest(&document).is_ok());
        note_cli_cpu_profile();
        assert_eq!(
            take_recorded_cpu(),
            None,
            "a named profile drops recorded facts"
        );
        CLI_CPU_PROFILE.with(|given| given.set(false));
    }

    /// `--from` and `--config` together are refused, as two sources for one
    /// run's options.
    #[test]
    fn from_and_config_together_are_refused() {
        let mut command_line = argv(&[], &["--config=/nonexistent.yaml", "--from"], &[]);
        command_line.push("/nonexistent".into());
        let error = expand_argv(&crate::app::Args::command(), &command_line).unwrap_err();
        assert!(
            format!("{error:#}").contains("give one of them"),
            "{error:#}"
        );
    }

    #[test]
    fn every_option_has_a_round_trip_sample() {
        let hermit = crate::app::Args::command();
        let options: BTreeSet<(&str, String)> = [Section::Global, Section::Run]
            .into_iter()
            .flat_map(|section| {
                option_specs(section.command(&hermit))
                    .into_iter()
                    .filter(|spec| spec.id != CONFIG_ID && spec.id != FROM_ID)
                    .map(move |spec| (section.name(), spec.long))
            })
            .collect();
        let sampled: BTreeSet<(&str, String)> = samples()
            .map(|(section, long, _)| (section.name(), long.to_owned()))
            .collect();
        assert_eq!(
            sampled.len(),
            samples().count(),
            "an option has two sample rows"
        );
        assert_eq!(
            options.difference(&sampled).collect::<Vec<_>>(),
            Vec::<&(&str, String)>::new(),
            "these options have no sample row proving they survive --save-config and --config"
        );
        assert_eq!(
            sampled.difference(&options).collect::<Vec<_>>(),
            Vec::<&(&str, String)>::new(),
            "these sample rows name no option"
        );
    }

    /// The optional value's implicit mappings mode and both explicit modes
    /// must retain their actual typed values through the production save/load
    /// path, not merely parse successfully.
    #[test]
    fn anonymous_mapping_log_modes_survive_save_and_load() {
        use detcore_model::config::DetlogAnon;

        for (spelling, expected, saved_value) in [
            ("--detlog-anon", DetlogAnon::Mappings, "mappings"),
            ("--detlog-anon=mappings", DetlogAnon::Mappings, "mappings"),
            ("--detlog-anon=pages", DetlogAnon::Pages, "pages"),
        ] {
            let argv = sample_argv(Section::Run, &[spelling]);
            let (args, _) = parse_at(&argv, SAVING_CLOCK);
            let crate::app::Subcommand::Run(run) = args.command else {
                panic!("not a run command");
            };
            assert_eq!(run.det_opts.det_config.detlog_anon, Some(expected));
            let (before, after, saved) = save_and_load(&argv);
            assert_eq!(before, after, "{spelling}");
            assert_eq!(saved.run["detlog-anon"], Value::from(saved_value));

            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("run.yaml");
            write(&path, &saved).unwrap();
            let (reloaded, _) = parse_at(&load(&path, &[]), LOADING_CLOCK);
            let crate::app::Subcommand::Run(run) = reloaded.command else {
                panic!("not a run command");
            };
            assert_eq!(run.det_opts.det_config.detlog_anon, Some(expected));
        }
    }

    /// The guarantee itself: for every option, saving an invocation that
    /// gives it and loading the file reproduces every parsed field.
    #[test]
    fn every_option_survives_save_and_load() {
        let (default, reloaded_default, _) = save_and_load(&sample_argv(Section::Run, &[]));
        assert_eq!(default, reloaded_default);
        for (section, long, tokens) in sample_forms() {
            let (before, after, saved) = save_and_load(&sample_argv(section, tokens));
            assert_eq!(before, after, "--{long}: {saved:#?}");
            let entries = match section {
                Section::Global => &saved.global,
                Section::Run => &saved.run,
            };
            if invocation_only(&long.replace('-', "_")).is_some() {
                // Never written, and left out of the comparison key.
                assert!(!entries.contains_key(long), "{saved:#?}");
            } else {
                assert!(entries.contains_key(long), "--{long}: {saved:#?}");
                assert_ne!(
                    before, default,
                    "the --{long} sample {tokens:?} parses to the defaults, so it proves nothing"
                );
            }
            assert_eq!(saved.program.as_deref(), Some("/bin/echo"));
            assert_eq!(saved.args, ["x", "-y", "--seed=3"]);
        }
    }

    #[test]
    fn exec_stop_config_round_trip_preserves_the_not_ready_refusal() {
        let (before, after, saved) =
            save_and_load(&sample_argv(Section::Run, &["--in-guest-exec-stop"]));
        assert_eq!(before, after);
        assert_eq!(saved.run["in-guest-exec-stop"], true);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("exec-stop.yaml");
        write(&path, &saved).unwrap();
        let args = run_options(&load(&path, &[]));
        let crate::app::Subcommand::Run(run) = args.command else {
            unreachable!()
        };
        let error = run.refuse_unready_exec_stop().unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::app::container::PolicyRefusal>()
                .is_some(),
            "{error:#}"
        );
        assert!(
            error.to_string().contains("exec-stop-runtime-not-ready"),
            "{error:#}"
        );
    }

    /// An epoch sampled from the host clock is written out, so a load at
    /// another time starts from the saved epoch.
    #[test]
    fn a_host_clock_epoch_is_saved_and_reused() {
        let (before, after, saved) = save_and_load(&sample_argv(Section::Run, &[]));
        assert_eq!(saved.run[EPOCH_KEY], "2023-11-14T22:13:20+00:00");
        assert_eq!(before, after);
    }

    /// A value from an option's environment variable is an implicit input,
    /// and is saved as an explicit one.
    #[test]
    fn an_environment_variable_value_is_saved() {
        const VARIABLE: &str = "HERMIT_RUN_CONFIG_TEST_ONLY_VARIABLE";
        // SAFETY: no other code reads or writes this test-only variable.
        unsafe { std::env::set_var(VARIABLE, "from-env") };
        let command = Command::new("probe")
            .arg(Arg::new("probe").long("probe").env(VARIABLE))
            .arg(Arg::new("unset").long("unset").default_value("default"));
        let matches = command.clone().try_get_matches_from(["probe"]).unwrap();
        let section = capture_section(&command, &matches).unwrap();
        assert_eq!(
            section,
            BTreeMap::from([("probe".to_owned(), "from-env".into())])
        );
    }

    fn config_file(directory: &tempfile::TempDir, text: &str) -> std::path::PathBuf {
        let path = directory.path().join("run.yaml");
        std::fs::write(&path, text).unwrap();
        path
    }

    fn run_options(argv: &[OsString]) -> crate::app::Args {
        parse_at(argv, LOADING_CLOCK).0
    }

    /// The command line outranks the file option by option: a repeatable
    /// option's list is replaced whole, and the options it does not give
    /// come from the file. Short spellings count as given.
    #[test]
    fn command_line_options_replace_the_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = config_file(
            &directory,
            "schema: hermit-run-config/v2\n\
             global: {log: info, log-file: /from/file.log}\n\
             run: {seed: 1, env: [A=1, B=2], verify: true, summary: true}\n\
             program: /bin/from-file\n\
             args: [x]\n",
        );
        let mut command_line = argv(&["--log-file=/from/cli.log"], &["--config"], &[]);
        command_line.push(path.clone().into());
        command_line.extend(["--seed=2", "-e", "C=3"].map(OsString::from));
        let expanded = expand_argv(&crate::app::Args::command(), &command_line)
            .unwrap()
            .unwrap();
        let args = run_options(&expanded);
        assert_eq!(
            args.global.log,
            Some(tracing::level_filters::LevelFilter::INFO)
        );
        assert_eq!(args.global.log_file, Some("/from/cli.log".into()));
        let crate::app::Subcommand::Run(run) = &args.command else {
            panic!("{expanded:?}");
        };
        let expected = run_options(&argv(
            &["--log=info", "--log-file=/from/cli.log"],
            &["--seed=2", "--env=C=3", "--verify", "--summary"],
            &["--", "/bin/from-file", "x"],
        ));
        let crate::app::Subcommand::Run(expected) = &expected.command else {
            unreachable!()
        };
        assert_eq!(
            run.config_equivalence_key(),
            expected.config_equivalence_key()
        );

        // A guest on the command line replaces the file's program and args.
        let args = run_options(&load(&path, &["--", "/bin/from-cli", "-y"]));
        let crate::app::Subcommand::Run(run) = &args.command else {
            unreachable!()
        };
        let expected = run_options(&argv(
            &["--log=info", "--log-file=/from/file.log"],
            &[
                "--seed=1",
                "--env=A=1",
                "--env=B=2",
                "--verify",
                "--summary",
            ],
            &["--", "/bin/from-cli", "-y"],
        ));
        let crate::app::Subcommand::Run(expected) = &expected.command else {
            unreachable!()
        };
        assert_eq!(
            run.config_equivalence_key(),
            expected.config_equivalence_key()
        );
    }

    /// The file's options can satisfy what the command line's require, and
    /// the combined command line is checked like a typed one.
    #[test]
    fn the_combined_command_line_is_checked_as_one() {
        let directory = tempfile::tempdir().unwrap();
        let path = config_file(
            &directory,
            "{\"schema\": \"hermit-run-config/v1\", \"run\": {\"verify\": true}, \"program\": \"/bin/true\"}",
        );
        run_options(&load(&path, &["--verify-strict"]));

        let path = config_file(
            &directory,
            "schema: hermit-run-config/v1\nrun: {verify-strict: true}\n",
        );
        let expanded = load(&path, &["--", "/bin/true"]);
        let error = crate::app::Args::command()
            .try_get_matches_from(&expanded)
            .unwrap_err()
            .to_string();
        assert!(error.contains("--verify"), "{error}");
    }

    /// `false` for a flag is the same as leaving it out.
    #[test]
    fn a_false_flag_is_omitted() {
        let directory = tempfile::tempdir().unwrap();
        let path = config_file(
            &directory,
            "schema: hermit-run-config/v1\nrun: {verify: false, seed: 4}\nprogram: /bin/true\n",
        );
        let mut expected = argv(&[], &["--seed=4"], &["--", "/bin/true"]);
        assert_eq!(load(&path, &[]), expected);
        expected.truncate(3);
        assert_ne!(expected, Vec::<OsString>::new());
    }

    fn load_error(text: &str) -> String {
        let directory = tempfile::tempdir().unwrap();
        let path = config_file(&directory, text);
        let mut command_line = argv(&[], &["--config"], &[]);
        command_line.push(path.into());
        format!(
            "{:#}",
            expand_argv(&crate::app::Args::command(), &command_line).unwrap_err()
        )
    }

    #[test]
    fn unknown_keys_are_refused_with_the_working_spelling() {
        for (text, expected) in [
            (
                "schema: hermit-run-config/v1\nrun: {no_namespace: true}\n",
                "`run.no_namespace` names no option: keys are long option names, with hyphens: \
                 write `no-namespace`",
            ),
            (
                "schema: hermit-run-config/v1\nrun: {lite: true}\n",
                "`run.lite` names no option: `lite` is an alias; write the option's name, \
                 `namespace-only`",
            ),
            (
                "schema: hermit-run-config/v1\nrun: {backend: ptrace}\n",
                "`run.backend` names no option: it is an option of the `global` section",
            ),
            (
                "schema: hermit-run-config/v1\nglobal: {seed: 3}\n",
                "`global.seed` names no option: it is an option of the `run` section",
            ),
            (
                "schema: hermit-run-config/v1\nrun: {frobnicate: 1}\n",
                "the keys of `run` are the long option names `hermit run --help` shows",
            ),
            (
                "schema: hermit-run-config/v1\nruns: {}\n",
                "`runs` is not a run config key; the keys are `schema`",
            ),
            (
                "schema: hermit-run-config/v1\nrun: {config: other.yaml}\n",
                "a run config cannot load another run config",
            ),
            (
                "schema: hermit-run-config/v1\nrun: {save-config: x.yaml}\n",
                "pass --save-config on the command line",
            ),
        ] {
            let error = load_error(text);
            assert!(error.contains(expected), "{text}: {error}");
        }
    }

    #[test]
    fn a_missing_or_different_schema_is_refused() {
        for (text, expected) in [
            (
                "schema: hermit-run-config/v3\nhermit-version: '9.9'\nrun: {new-option: 1}\n",
                "the document has schema `hermit-run-config/v3` (it was written by hermit 9.9), \
                 but this hermit reads only `hermit-run-config/v1` and `hermit-run-config/v2`",
            ),
            (
                "run: {seed: 1}\n",
                "the document has no `schema` key; a run config starts with `schema: \
                 hermit-run-config/v2`",
            ),
            ("schema: 1\n", "the document has schema `1`"),
            ("- schema\n", "this document is a list"),
            ("schema: [\n", "not a YAML (or JSON) document"),
        ] {
            let error = load_error(text);
            assert!(error.contains(expected), "{text}: {error}");
        }
    }

    #[test]
    fn the_reserved_seccomp_section_is_refused() {
        let error = load_error(
            "{\"schema\": \"hermit-run-config/v1\", \"seccomp\": {\"defaultAction\": \"SCMP_ACT_ERRNO\"}}",
        );
        assert!(
            error.contains("the `seccomp` section is reserved"),
            "{error}"
        );
    }

    #[test]
    fn values_of_the_wrong_shape_are_refused() {
        for (text, expected) in [
            (
                "schema: hermit-run-config/v1\nrun: {verify: yes}\n",
                "`run.verify` must be `true` (a flag",
            ),
            (
                "schema: hermit-run-config/v1\nrun: {seed: [1, 2]}\n",
                "`run.seed` must be one value (--seed is not repeatable, so it takes no list)",
            ),
            (
                "schema: hermit-run-config/v1\nrun: {seed: null}\n",
                "`run.seed` must be a single value, not a null",
            ),
            (
                "schema: hermit-run-config/v1\nrun: {env: [{A: 1}]}\n",
                "`run.env` must be a list of single values",
            ),
        ] {
            let error = load_error(text);
            assert!(error.contains(expected), "{text}: {error}");
        }
        // A single value is a one-entry list.
        let directory = tempfile::tempdir().unwrap();
        let path = config_file(
            &directory,
            "schema: hermit-run-config/v1\nrun: {env: A=1}\n",
        );
        assert_eq!(load(&path, &[]), argv(&[], &["--env=A=1"], &[]));
    }

    /// Only a top-level `hermit run` that names `--config` is rewritten.
    #[test]
    fn other_invocations_are_left_to_the_parser() {
        let hermit = crate::app::Args::command();
        for command_line in [
            argv(&[], &[], &["--", "/bin/echo", "--config", "x"]),
            argv(&[], &["--config=x", "--help"], &[]),
            ["hermit", "oci", "run", "--config=x", "image", "/bin/true"]
                .map(OsString::from)
                .to_vec(),
            argv(&[], &["--seed=1"], &["--", "/bin/true"]),
        ] {
            assert_eq!(
                expand_argv(&hermit, &command_line).unwrap(),
                None,
                "{command_line:?}"
            );
        }
        let error = expand_argv(&hermit, &argv(&[], &["--config=a", "--config=b"], &[]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("--config was given 2 times"), "{error}");
    }

    /// A global option given after the subcommand, as clap allows for one
    /// declared global, is saved in the `global` section and recognised on a
    /// command line that loads a config.
    #[test]
    fn a_global_option_after_the_subcommand_is_saved_and_loaded() {
        let command_line = argv(&[], &["--unsafe-ignore-host-seccomp"], GUEST);
        let (before, after, saved) = save_and_load(&command_line);
        assert_eq!(before, after);
        assert_eq!(
            saved.global["unsafe-ignore-host-seccomp"], true,
            "{saved:?}"
        );
        assert!(!saved.run.contains_key("unsafe-ignore-host-seccomp"));

        let directory = tempfile::tempdir().unwrap();
        let path = config_file(
            &directory,
            "schema: hermit-run-config/v1\nprogram: /bin/true\n",
        );
        let expanded = load(&path, &["--unsafe-ignore-host-seccomp"]);
        assert!(
            run_options(&expanded).global.unsafe_ignore_host_seccomp,
            "{expanded:?}"
        );
    }

    /// The names `--save-config` substitutes resolved values under are real
    /// options of `hermit run`.
    #[test]
    fn resolved_input_keys_name_run_options() {
        let hermit = crate::app::Args::command();
        let longs: Vec<String> = option_specs(run_command(&hermit))
            .into_iter()
            .map(|spec| spec.long)
            .collect();
        for key in [EPOCH_KEY, SEED_KEY, SEED_FROM_KEY] {
            assert!(longs.iter().any(|long| long == key), "{key}");
        }
    }

    #[test]
    fn dispatch_selection_preserves_raw_guest_controls_and_shared_report_ownership() {
        use std::os::unix::ffi::OsStringExt;

        let schema = crate::app::Args::command();
        let mut raw = [
            "hermit",
            "--backend",
            "dynamorio",
            "run",
            "--verify",
            "--verify-json",
            "report.json",
            "--",
            "/bin/echo",
            "--backend",
            "ptrace",
            "--config",
            "/must-not-be-read",
            "--verify-json",
            "/not-the-report",
        ]
        .map(OsString::from)
        .to_vec();
        raw.push(OsString::from_vec(vec![b'x', 0xff]));
        let before = raw.clone();
        let selected = external_selection(&schema, &raw).unwrap().unwrap();
        assert_eq!(selected.backend, "dynamorio");
        assert_eq!(
            selected.pending_verification,
            Some(PathBuf::from("report.json"))
        );
        assert_eq!(raw, before, "selection must not rewrite raw exec argv");
        let (parsed, config_applied) = application_arguments(&schema, &raw, "dynamorio").unwrap();
        assert!(!config_applied);
        let delimiter = parsed.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(&parsed[delimiter..], &raw[7..]);
        assert_eq!(parsed.first(), raw.first());
        assert_eq!(parsed[1], "run");

        let raw = [
            "hermit",
            "--log-file=--backend",
            "run",
            "--",
            "/bin/echo",
            "dynamorio",
        ]
        .map(OsString::from);
        assert!(external_selection(&schema, &raw).unwrap().is_none());
    }

    #[test]
    fn dispatch_selection_refuses_unknown_arity_and_undelimited_guest_forms() {
        let schema = crate::app::Args::command();
        for raw in [
            vec![
                "hermit",
                "--backend",
                "dynamorio",
                "run",
                "--extension",
                "--config",
                "/not-a-config",
                "--",
                "/bin/true",
            ],
            vec![
                "hermit",
                "--backend",
                "dynamorio",
                "run",
                "/bin/echo",
                "--config",
                "/guest-operand",
            ],
            vec![
                "hermit",
                "--backend",
                "dynamorio",
                "run",
                "--extension=value",
                "--",
                "/bin/true",
            ],
        ] {
            let raw: Vec<_> = raw.into_iter().map(OsString::from).collect();
            let error = external_selection(&schema, &raw).unwrap_err();
            assert!(
                format!("{error:#}").contains("cannot prove shared option ownership"),
                "{error:#}"
            );
        }
        // The wrapper does not infer a config location from an unknown
        // option's possible value. Ordinary parsing still refuses that form.
        let raw = [
            "hermit",
            "run",
            "--extension",
            "--config",
            "/must-not-be-read",
        ]
        .map(OsString::from);
        assert!(external_selection(&schema, &raw).unwrap().is_none());
        assert!(external_refusal_pending(&schema, &raw).unwrap().is_none());

        let raw = [
            "hermit",
            "--backend=dynamorio",
            "run",
            "--verify",
            "--verify-json=owned.json",
            "--extension",
            "--config",
            "/must-not-be-read",
            "--verify-json=not-owned.json",
        ]
        .map(OsString::from);
        assert!(external_selection(&schema, &raw).is_err());
        assert_eq!(
            external_refusal_pending(&schema, &raw).unwrap(),
            Some(PathBuf::from("owned.json"))
        );
        let raw = [
            "hermit",
            "--backend=dynamorio",
            "run",
            "--extension",
            "--verify",
            "--verify-json=not-owned.json",
        ]
        .map(OsString::from);
        assert!(external_selection(&schema, &raw).is_err());
        assert!(
            external_refusal_pending(&schema, &raw).unwrap().is_none(),
            "an unknown option's possible operands must not acquire report authority"
        );
    }

    #[test]
    fn dispatch_config_selection_leaves_extension_fields_to_the_selected_parser() {
        let directory = tempfile::tempdir().unwrap();
        let report = directory.path().join("saved.json");
        let path = config_file(
            &directory,
            &format!(
                "schema: {SCHEMA}\nglobal: {{backend: dynamorio}}\nrun:\n  verify: true\n  verify-json: {}\n  extension-setting: value\nprogram: /bin/true\n",
                report.display()
            ),
        );
        let mut raw = ["hermit", "run", "--config"].map(OsString::from).to_vec();
        raw.push(path.into());
        let schema = crate::app::Args::command();
        let selected = external_selection(&schema, &raw).unwrap().unwrap();
        assert_eq!(selected.backend, "dynamorio");
        assert_eq!(selected.pending_verification, Some(report.clone()));
        assert!(!report.exists(), "selection is read-only");
        assert!(
            application_arguments(&schema, &raw, "dynamorio").is_err(),
            "an unregistered config field must still fail the complete parser"
        );
        let schema = schema.mut_subcommand(RUN, |run| {
            run.arg(
                Arg::new("extension_setting")
                    .long("extension-setting")
                    .action(ArgAction::Set),
            )
        });
        let (parsed, applied) = application_arguments(&schema, &raw, "dynamorio").unwrap();
        assert!(applied);
        let matches = schema.try_get_matches_from(&parsed).unwrap();
        assert_eq!(
            matches
                .subcommand_matches(RUN)
                .unwrap()
                .get_one::<String>("extension_setting")
                .map(String::as_str),
            Some("value")
        );
        assert!(matches.get_one::<hermit::Backend>("backend").is_none());
    }

    #[test]
    fn executable_selector_requires_identity_match_and_retains_cli_over_file_precedence() {
        let directory = tempfile::tempdir().unwrap();
        let path = config_file(
            &directory,
            &format!(
                "schema: {SCHEMA}\nglobal: {{backend: ptrace}}\nrun: {{verify: true, verify-json: saved.json}}\nprogram: /bin/true\n"
            ),
        );
        let schema = crate::app::Args::command();
        let mut raw = [
            "hermit",
            "--backend=dynamorio",
            "run",
            "--verify-json=cli.json",
            "--config",
        ]
        .map(OsString::from)
        .to_vec();
        raw.push(path.clone().into());
        assert!(
            external_selection(&schema, &raw).is_err(),
            "an explicit external selector cannot override a different saved backend identity"
        );
        assert!(
            application_arguments(&schema, &raw, "dynamorio").is_err(),
            "complete selected parsing must retain the same saved-identity refusal"
        );
        std::fs::write(&path, format!(
            "schema: {SCHEMA}\nglobal: {{backend: dynamorio}}\nrun: {{verify: true, verify-json: saved.json}}\nprogram: /bin/true\n")).unwrap();
        let selected = external_selection(&schema, &raw).unwrap().unwrap();
        assert_eq!(selected.backend, "dynamorio");
        assert_eq!(
            selected.pending_verification,
            Some(PathBuf::from("cli.json"))
        );
        let (parsed, applied) = application_arguments(&schema, &raw, "dynamorio").unwrap();
        assert!(applied);
        let matches = schema.clone().try_get_matches_from(&parsed).unwrap();
        assert!(matches.get_one::<hermit::Backend>("backend").is_none());
        assert_eq!(
            matches
                .subcommand_matches(RUN)
                .unwrap()
                .get_one::<PathBuf>("verify_json"),
            Some(&PathBuf::from("cli.json"))
        );
        assert!(application_arguments(&schema, &raw, "other").is_err());

        std::fs::write(&path, format!("schema: {SCHEMA}\nprogram: /bin/true\n")).unwrap();
        assert!(
            external_selection(&schema, &raw).is_err(),
            "an explicit external selector cannot supply a missing saved backend identity"
        );
        assert!(application_arguments(&schema, &raw, "dynamorio").is_err());
        std::fs::write(
            &path,
            format!("schema: {SCHEMA}\nglobal: {{backend: ptrace}}\nprogram: /bin/true\n"),
        )
        .unwrap();
        let mut saved_only = ["hermit-dynamorio", "run", "--config"]
            .map(OsString::from)
            .to_vec();
        saved_only.push(path.into());
        assert!(
            application_arguments(&schema, &saved_only, "dynamorio").is_err(),
            "a mismatching saved identity must not fall back to a builtin"
        );
        raw[1] = "--backend=ptrace".into();
        assert!(
            external_selection(&schema, &raw).unwrap().is_none(),
            "ordinary builtin selection remains the original parser's responsibility"
        );
    }

    /// A step record's inputs that hold an output option never become a
    /// rerun's config: the rerun would open and write the path the record
    /// names, on the reproducing host, before any `--audit` check runs.
    #[test]
    fn step_inputs_holding_an_output_option_are_refused() {
        let command = crate::app::manifest::Command {
            program: Some("/bin/true".to_owned()),
            args: Vec::new(),
            cwd: None,
        };
        let mut inputs = crate::app::manifest::Inputs::default();
        inputs.run.insert("seed".to_owned(), serde_json::json!(3));
        super::from_step_inputs(&inputs, &command, "v").unwrap();
        inputs
            .global
            .insert("log-ring".to_owned(), serde_json::json!("64K"));
        inputs
            .global
            .insert("log-ring-file".to_owned(), serde_json::json!("/x.ring"));
        let message = format!(
            "{:#}",
            super::from_step_inputs(&inputs, &command, "v").unwrap_err()
        );
        assert!(message.contains("--log-ring-file"), "{message}");
        assert!(message.contains("--log-ring,"), "{message}");
    }
}
