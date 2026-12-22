/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The Cargo compilations authored validation steps run outside the prepared
//! selections: lint, prebuild, release, tool and guest builds. Each authored
//! step that runs one is typed here as a WHOLE command ([`AuthoredStep`]): a
//! fixed environment preamble, the complete Cargo invocation, and the typed
//! continuations that follow it ([`Continuation`]: prepare, publish, and the
//! profile's canonical unified workspace build), joined with ` && `.
//! Generation builds the step's command from that value (its authored text is
//! exactly [`AUTHORED_COMMAND`]; a command that reads the graph is rendered
//! by [`render_authored_steps`]), and records the same invocation's argv for
//! the internal pinned compile gate.
//!
//! The invocation ([`RecordedCompile`]) has no free text: its environment
//! settings, its wrapper and clippy's lint levels are closed enums with fixed
//! renderings, so every Cargo word it renders is its subcommand, `--locked`,
//! its profile or its recorded argv, and the only words after Cargo's `--`
//! are clippy lint levels. Every graph step that runs an authored compile,
//! authored or derived ([`DERIVED_STEPS`]), has one typed payload, and its
//! command must EQUAL that payload or the generator's pinned-root wrapper of
//! it ([`runs_exactly`]): no text boundary is inferred. So must each cohort
//! compile node, a typed [`CohortCompile`] whose build and record share one
//! argv and Cargo profile ([`assert_cohort_compiles`]). Every record's argv
//! must be a selection the canonical parser admits
//! (`nextest_binaries::admit_record_selection`).
//!
//! Not detected: a NEW literal Cargo invocation written into a step outside
//! these bound steps and the preparation producers. Such a site is found only
//! by the compile-site census. No text search covers it: a search for the
//! typed invocations' text would refuse a step that merely prints that text,
//! which compiles nothing, so the generator does not search command text.

/// One complete authored Cargo invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordedCompile {
    pub id: &'static str,
    /// Environment settings before the command, each a fixed rendering.
    pub env: &'static [EnvSetting],
    /// The program that execs the Cargo command, if any.
    pub wrapper: Wrapper,
    pub subcommand: Subcommand,
    /// The Cargo profile the command names: None for the dev profile,
    /// `release` for `--release`, any other name for `--profile NAME`.
    pub cargo_profile: Option<&'static str>,
    /// The package and target selection, in command order: the only Cargo
    /// words besides the subcommand, `--locked` and the profile.
    pub argv: &'static [&'static str],
}

/// An environment setting an authored invocation runs under. None selects
/// Cargo packages, targets or features.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnvSetting {
    /// `CARGO_BUILD_JOBS=8`.
    CargoBuildJobs8,
    /// Cargo timings under the E2E result root, when one is set.
    CargoTimingsUnderE2eResultRoot,
}

impl EnvSetting {
    fn text(self) -> &'static str {
        match self {
            Self::CargoBuildJobs8 => "CARGO_BUILD_JOBS=8",
            Self::CargoTimingsUnderE2eResultRoot => {
                "HERMIT_CARGO_TIMINGS_DIR=\"${E2E_RESULT_ROOT:+$E2E_RESULT_ROOT/cargo-timings}\""
            }
        }
    }
}

/// The program an authored invocation runs under, which execs its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wrapper {
    None,
    /// `./ci/run-with-core-build.sh`.
    RunWithCoreBuild,
    /// `scripts/release-path-remap.sh run`, which maps CARGO_HOME and the
    /// toolchain's rust-src out of the source paths the build embeds.
    ReleasePathRemap,
}

impl Wrapper {
    fn text(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::RunWithCoreBuild => Some("./ci/run-with-core-build.sh"),
            Self::ReleasePathRemap => Some("scripts/release-path-remap.sh run"),
        }
    }
}

/// The Cargo subcommand. Only clippy takes words after Cargo's `--`, and
/// those are lint levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Subcommand {
    Build,
    /// `clippy`, then `-- -D LINT` for each denied lint.
    Clippy {
        deny: &'static [Lint],
    },
}

/// A lint clippy is told to deny.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lint {
    Warnings,
}

impl Lint {
    fn name(self) -> &'static str {
        match self {
            Self::Warnings => "warnings",
        }
    }
}

/// The operation a clippy compile's record names; the gate checks it with
/// `cargo check` of the recorded argv (clippy compiles what check compiles;
/// its lints are outside the gate).
pub(crate) const CLIPPY_OPERATION: &str = "clippy";

pub(crate) const CLIPPY_ALL_FEATURES: RecordedCompile = RecordedCompile {
    id: "clippy-all-features",
    env: &[],
    wrapper: Wrapper::RunWithCoreBuild,
    subcommand: Subcommand::Clippy {
        deny: &[Lint::Warnings],
    },
    cargo_profile: None,
    argv: &["--workspace", "--all-targets", "--all-features"],
};
pub(crate) const WORKSPACE_LITEINST: RecordedCompile = RecordedCompile {
    id: "workspace-liteinst",
    env: &[],
    wrapper: Wrapper::None,
    subcommand: Subcommand::Build,
    cargo_profile: None,
    argv: &["--workspace", "--features", "liteinst"],
};
pub(crate) const HERMIT_LITEINST: RecordedCompile = RecordedCompile {
    id: "hermit-liteinst",
    env: &[EnvSetting::CargoBuildJobs8],
    wrapper: Wrapper::None,
    subcommand: Subcommand::Build,
    cargo_profile: None,
    argv: &[
        "-p",
        "hermit-run",
        "--features",
        "liteinst",
        "--bin",
        "hermit",
    ],
};
pub(crate) const HERMIT_RELEASE: RecordedCompile = RecordedCompile {
    id: "hermit-release",
    env: &[],
    wrapper: Wrapper::ReleasePathRemap,
    subcommand: Subcommand::Build,
    cargo_profile: Some("release"),
    argv: &["-p", "hermit-run", "--features", "liteinst"],
};
pub(crate) const MANIFEST_PLAN_BINS: RecordedCompile = RecordedCompile {
    id: "manifest-plan-bins",
    env: &[],
    wrapper: Wrapper::None,
    subcommand: Subcommand::Build,
    cargo_profile: None,
    argv: &["-p", "hermit-manifest-plan", "--bins"],
};
/// Formatted by the generator into each cohort compile node's command.
pub(crate) const CPU_WRAPPER: RecordedCompile = RecordedCompile {
    id: "cpu-wrapper",
    env: &[],
    wrapper: Wrapper::RunWithCoreBuild,
    subcommand: Subcommand::Build,
    cargo_profile: None,
    argv: &["-p", "hermit-manifest-plan", "--bin", "nextest-cpu-wrapper"],
};
/// The guest programs' package; prepare builds it with the graph profile's
/// Cargo profile, and build.workspace's compile builds it in `validate`.
pub(crate) const TEST_GUESTS_ARGV: &[&str] = &["-p", "hermetic_infra_hermit_tests", "--bins"];
pub(crate) const TEST_GUESTS_VALIDATE: RecordedCompile = RecordedCompile {
    id: "test-guests",
    env: &[EnvSetting::CargoTimingsUnderE2eResultRoot],
    wrapper: Wrapper::RunWithCoreBuild,
    subcommand: Subcommand::Build,
    cargo_profile: Some("validate"),
    argv: TEST_GUESTS_ARGV,
};

/// The fixed text an authored step's command starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Preamble {
    None,
    /// The rust-script environment every rust-script-using step exports.
    RustScript,
    /// The rust-script environment, then clippy's own target directory.
    RustScriptClippyTarget,
    /// The rust-script environment, then the install-restage stamp, then
    /// ` && ` before the invocation.
    RustScriptRestage,
}

impl Preamble {
    fn text(self) -> String {
        let rust_script = crate::validation_dag_static::RUST_SCRIPT_ENVIRONMENT;
        match self {
            Self::None => String::new(),
            Self::RustScript => rust_script.to_owned(),
            Self::RustScriptClippyTarget => format!(
                "{rust_script}export CARGO_TARGET_DIR=\"${{CARGO_TARGET_DIR:-$PWD/target}}/clippy\"; "
            ),
            Self::RustScriptRestage => format!(
                "{rust_script}export HERMIT_INSTALL_FORCE_RESTAGE=\"${{DAGRUN_STEP_STARTED_MONOTONIC_NS:-$(date +%s%N)}}\" && "
            ),
        }
    }
}

/// An authored step's whole command: preamble, invocation, then the commands
/// that follow it, each after ` && `. Every part is typed: nothing in a bound
/// step's command is free text.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AuthoredStep {
    pub tag: &'static str,
    pub preamble: Preamble,
    pub compile: RecordedCompile,
    pub then: &'static [Continuation],
}

/// A command an authored step runs after its compile: a closed set, each
/// rendered from typed values. None renders a Cargo invocation other than the
/// profile's canonical unified build, which the producer's records carry from
/// the same selection (`nextest_build_selections::producer_build_records`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Continuation {
    /// `./ci/nextest-binaries.rs prepare PROFILE`.
    Prepare(PrepareProfile),
    /// Publish the linked debug Hermit as the E2E artifact.
    PublishE2eArtifact,
    /// Refuse a release Hermit that still embeds a source path under
    /// CARGO_HOME or the toolchain's rust-src
    /// (`scripts/release-path-remap.sh check`).
    ReleasePathCheck,
    /// The profile's unified workspace build, preparation and LiteInst
    /// staging, joined canonically
    /// ([`crate::nextest_binaries::unified_prebuild_command`]), under the
    /// guests' timing setting and wrapper.
    UnifiedPrebuild(UnifiedProfile),
    /// The full profile's unified workspace build alone
    /// ([`crate::nextest_binaries::unified_build_command`]), under the same
    /// setting and wrapper, reporting the hermit-bin artifact as it links: the
    /// pinned-root compile half (`validation_dag::split_workspace_payload`).
    UnifiedBuildReportingHermitBin,
}

/// A profile prepared by a bare `prepare` continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrepareProfile {
    Quick,
    Super,
    Privileged,
}

/// A unifying profile whose producer runs its unified workspace build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnifiedProfile {
    Full,
    HostedPortable,
}

impl UnifiedProfile {
    fn label(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::HostedPortable => crate::validation_dag::HOSTED_PORTABLE_LABEL,
        }
    }
}

impl Continuation {
    /// Whether rendering reads the graph (the profile's unified selection).
    fn needs_graph(self) -> bool {
        matches!(
            self,
            Self::UnifiedPrebuild(_) | Self::UnifiedBuildReportingHermitBin
        )
    }

    fn render(self, cfg: Option<&dagrun::model::DagConfig>) -> Result<String, String> {
        let graph = || cfg.ok_or_else(|| format!("{self:?} renders from the graph"));
        let unified = |command: String| {
            format!(
                "{} {} {command}",
                EnvSetting::CargoTimingsUnderE2eResultRoot.text(),
                Wrapper::RunWithCoreBuild
                    .text()
                    .expect("the core-build wrapper has a program")
            )
        };
        Ok(match self {
            Self::Prepare(profile) => format!(
                "./ci/nextest-binaries.rs prepare {}",
                match profile {
                    PrepareProfile::Quick => "quick",
                    PrepareProfile::Super => "super",
                    PrepareProfile::Privileged => "privileged",
                }
            ),
            Self::PublishE2eArtifact => "./ci/publish-hermit-e2e-artifact.sh target/debug/hermit target/ci/hermit-e2e-artifacts target/ci/hermit-e2e-artifact.path".to_owned(),
            Self::ReleasePathCheck => r#"scripts/release-path-remap.sh check "${CARGO_TARGET_DIR:-target}/release/hermit""#.to_owned(),
            Self::UnifiedPrebuild(profile) => unified(
                crate::nextest_binaries::unified_prebuild_command(graph()?, profile.label())?,
            ),
            Self::UnifiedBuildReportingHermitBin => unified(format!(
                "{}{}",
                crate::nextest_binaries::unified_build_command(graph()?, "full")?,
                crate::validation_dag::HERMIT_BIN_SIGNAL_SUFFIX
            )),
        })
    }
}

/// The whole authored text of a step whose command this module builds.
pub(crate) const AUTHORED_COMMAND: &str = "@@authored-cargo-step@@";

const PRIVILEGED_THEN: &[Continuation] = &[
    Continuation::PublishE2eArtifact,
    Continuation::Prepare(PrepareProfile::Privileged),
];

/// Every authored static step that runs an authored compile, as its whole
/// command.
pub(crate) const AUTHORED_STEPS: &[AuthoredStep] = &[
    AuthoredStep {
        tag: "setup.manifest_plan",
        preamble: Preamble::RustScript,
        compile: MANIFEST_PLAN_BINS,
        then: &[],
    },
    AuthoredStep {
        tag: "setup.manifest_plan_on_host",
        preamble: Preamble::RustScript,
        compile: MANIFEST_PLAN_BINS,
        then: &[],
    },
    AuthoredStep {
        tag: "build.workspace",
        preamble: Preamble::RustScriptRestage,
        compile: TEST_GUESTS_VALIDATE,
        then: &[Continuation::UnifiedPrebuild(UnifiedProfile::Full)],
    },
    AuthoredStep {
        tag: "lint.clippy",
        preamble: Preamble::RustScriptClippyTarget,
        compile: CLIPPY_ALL_FEATURES,
        then: &[],
    },
    AuthoredStep {
        tag: "quick.build",
        preamble: Preamble::RustScript,
        compile: WORKSPACE_LITEINST,
        then: &[Continuation::Prepare(PrepareProfile::Quick)],
    },
    AuthoredStep {
        tag: "super.build_workspace",
        preamble: Preamble::RustScript,
        compile: WORKSPACE_LITEINST,
        then: &[Continuation::Prepare(PrepareProfile::Super)],
    },
    AuthoredStep {
        tag: "envelope.build",
        preamble: Preamble::RustScript,
        compile: WORKSPACE_LITEINST,
        then: &[],
    },
    AuthoredStep {
        tag: "super.build_release_hermit",
        preamble: Preamble::RustScript,
        compile: HERMIT_RELEASE,
        then: &[Continuation::ReleasePathCheck],
    },
    AuthoredStep {
        tag: "compatprep.hermit_release",
        preamble: Preamble::None,
        compile: HERMIT_RELEASE,
        then: &[Continuation::ReleasePathCheck],
    },
    AuthoredStep {
        tag: "qemu.hermit_release",
        preamble: Preamble::RustScript,
        compile: HERMIT_RELEASE,
        then: &[Continuation::ReleasePathCheck],
    },
    AuthoredStep {
        tag: "privileged-only-build.privileged_tests",
        preamble: Preamble::RustScript,
        compile: HERMIT_LITEINST,
        then: PRIVILEGED_THEN,
    },
    AuthoredStep {
        tag: "privileged-only-build.privileged_tests_on_host",
        preamble: Preamble::RustScript,
        compile: HERMIT_LITEINST,
        then: PRIVILEGED_THEN,
    },
];

/// A graph step the generator derives from an authored step (a pinned-root or
/// hosted twin). It runs its source's preamble and compile, followed by its
/// source's continuations or its own typed ones, so it carries its source's
/// records.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DerivedStep {
    pub tag: &'static str,
    pub source: &'static str,
    pub then: DerivedThen,
}

/// The continuations a derived step runs after its source's compile.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DerivedThen {
    Source,
    Own(&'static [Continuation]),
}

const fn derived(tag: &'static str, source: &'static str) -> DerivedStep {
    DerivedStep {
        tag,
        source,
        then: DerivedThen::Source,
    }
}

pub(crate) const DERIVED_STEPS: &[DerivedStep] = &[
    derived("lint.clippy_on_host", "lint.clippy"),
    derived("setup.manifest_plan_in_pinned_root", "setup.manifest_plan"),
    derived("quick-super-setup.manifest_plan", "setup.manifest_plan"),
    derived(
        "quick-super-setup.manifest_plan_in_pinned_root",
        "setup.manifest_plan",
    ),
    derived(
        "privileged-only-build.privileged_tests_in_pinned_root",
        "privileged-only-build.privileged_tests",
    ),
    // The Cargo half of the pinned-root split: the full unified build,
    // reporting the hermit-bin artifact; preparation is its own node.
    DerivedStep {
        tag: "build.workspace_compile_in_pinned_root",
        source: "build.workspace",
        then: DerivedThen::Own(&[Continuation::UnifiedBuildReportingHermitBin]),
    },
    // The hosted twin: the hosted-portable profile's unified prebuild.
    DerivedStep {
        tag: "build.workspace_on_host",
        source: "build.workspace",
        then: DerivedThen::Own(&[Continuation::UnifiedPrebuild(
            UnifiedProfile::HostedPortable,
        )]),
    },
    derived(
        "compatprep.hermit_release_in_pinned_root",
        "compatprep.hermit_release",
    ),
];

/// The one renderer of a typed Cargo invocation: the environment settings and
/// the wrapper, then `cargo`, the subcommand, `--locked`, the profile, the
/// selection argv and clippy's lint levels, every Cargo word shell-quoted.
fn render_invocation(
    env: &[EnvSetting],
    wrapper: Wrapper,
    subcommand: Subcommand,
    cargo_profile: Option<&str>,
    argv: &[String],
) -> String {
    let mut words = vec![
        "cargo".to_owned(),
        match subcommand {
            Subcommand::Build => "build",
            Subcommand::Clippy { .. } => "clippy",
        }
        .to_owned(),
        "--locked".to_owned(),
    ];
    match cargo_profile {
        None => {}
        Some("release") => words.push("--release".into()),
        Some(profile) => words.extend(["--profile".to_owned(), profile.to_owned()]),
    }
    words.extend(argv.iter().cloned());
    if let Subcommand::Clippy { deny } = subcommand {
        if !deny.is_empty() {
            words.push("--".to_owned());
            for lint in deny {
                words.extend(["-D".to_owned(), lint.name().to_owned()]);
            }
        }
    }
    let mut parts = env
        .iter()
        .map(|setting| setting.text().to_owned())
        .collect::<Vec<_>>();
    parts.extend(wrapper.text().map(str::to_owned));
    parts.push(shell_words::join(words));
    parts.join(" ")
}

/// A cohort compile node's typed value: its cohort build of the declared
/// selection (`nextest_build_selections::for_step` of the cohort's consumer),
/// in the Cargo profile of the full graph profile it prepares for, under the
/// core-build wrapper; the LiteInst runtime staging when the cohort needs it;
/// then [`CPU_WRAPPER`]. The node's command ([`Self::command`]) and its build
/// record (`nextest_build_selections::cohort_compile_build_records`) both
/// come from this value: the argv and the Cargo profile have one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CohortCompile {
    pub selection: Vec<String>,
    pub stages_liteinst_runtime: bool,
}

/// The graph profile a cohort compile node prepares for.
pub(crate) const COHORT_GRAPH_PROFILE: &str = "full";

impl CohortCompile {
    /// The cohort build's Cargo profile: the full graph profile's.
    pub(crate) fn cargo_profile(&self) -> Option<&'static str> {
        crate::nextest_binaries::cargo_profile_for(COHORT_GRAPH_PROFILE)
    }

    /// The cohort build alone.
    fn build_command(&self) -> String {
        render_invocation(
            &[],
            Wrapper::RunWithCoreBuild,
            Subcommand::Build,
            self.cargo_profile(),
            &self.selection,
        )
    }

    /// The node's whole payload.
    pub(crate) fn command(&self) -> String {
        format!(
            "{}{} && {}{}",
            Preamble::RustScript.text(),
            self.build_command(),
            if self.stages_liteinst_runtime {
                crate::validation_dag::EXEC_STOP_LAUNCHER_RUNTIME_STAGING
            } else {
                ""
            },
            CPU_WRAPPER.command()
        )
    }
}

/// A cohort prepare node's typed value: the rust-script environment, then the
/// cohort's canonical prepare and assert
/// (`nextest_binaries::cohort_prepare_command` for the full graph profile).
/// The node is built from it, and [`assert_prepare_nodes`] compares the final
/// node with it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CohortPrepare {
    pub cohort: crate::nextest_binaries::PreparedCohort,
}

impl CohortPrepare {
    pub(crate) fn command(&self) -> Result<String, String> {
        Ok(format!(
            "{}{}",
            Preamble::RustScript.text(),
            crate::nextest_binaries::cohort_prepare_command(COHORT_GRAPH_PROFILE, self.cohort)?
        ))
    }
}

/// The pinned-root workspace prepare node's payload: the rust-script
/// environment, the full profile's canonical prepare and LiteInst staging
/// (`nextest_binaries::unified_prepare_command`), then the early E2E artifact
/// gate. The generator splits it from build.workspace's typed payload
/// (`validation_dag::split_workspace_payload`); [`assert_prepare_nodes`]
/// compares the final node with this construction.
pub(crate) fn workspace_prepare_command() -> String {
    format!(
        "{}{}{}",
        Preamble::RustScript.text(),
        crate::nextest_binaries::unified_prepare_command(COHORT_GRAPH_PROFILE),
        crate::validation_dag::EARLY_ARTIFACT_GATE_SUFFIX
    )
}

/// Every prepare node outside the authored and derived steps runs exactly its
/// typed payload, directly or as the pinned-root wrapper's payload
/// ([`runs_exactly`]): each cohort's prepare node ([`CohortPrepare`]) and the
/// pinned-root workspace prepare node ([`workspace_prepare_command`]). A
/// missing node is refused.
pub(crate) fn assert_prepare_nodes(cfg: &dagrun::model::DagConfig) -> Result<(), String> {
    let mut nodes = crate::validation_dag::cohort_prepares()?
        .into_iter()
        .map(|(tag, prepare)| Ok((tag, prepare.command()?)))
        .collect::<Result<Vec<_>, String>>()?;
    nodes.push((
        crate::validation_dag::PINNED_WORKSPACE_PREPARE_TAG.to_owned(),
        workspace_prepare_command(),
    ));
    for (tag, payload) in nodes {
        let step = cfg
            .steps
            .iter()
            .find(|step| step.tag() == tag)
            .ok_or_else(|| format!("{tag} is a prepare node missing from the graph"))?;
        if !runs_exactly(step, &payload) {
            return Err(format!(
                "{tag} must run exactly its typed prepare payload, directly or as the pinned-root wrapper's payload; its command is neither. Payload: {payload}"
            ));
        }
    }
    Ok(())
}

/// Every tag whose command is bound by exact equality to a typed payload: the
/// authored and derived steps, each cohort's compile and prepare nodes, and
/// the pinned-root workspace prepare node.
pub(crate) fn bound_tags() -> Result<std::collections::BTreeSet<String>, String> {
    let mut tags = AUTHORED_STEPS
        .iter()
        .map(|step| step.tag.to_owned())
        .chain(DERIVED_STEPS.iter().map(|derived| derived.tag.to_owned()))
        .collect::<std::collections::BTreeSet<_>>();
    for (tag, _) in crate::validation_dag::cohort_compiles()? {
        tags.insert(tag.to_owned());
    }
    for (tag, _) in crate::validation_dag::cohort_prepares()? {
        tags.insert(tag);
    }
    tags.insert(crate::validation_dag::PINNED_WORKSPACE_PREPARE_TAG.to_owned());
    Ok(tags)
}

/// Every step that carries build records is one whose command is bound
/// exactly ([`bound_tags`]): no producer is recognized from command text
/// alone.
pub(crate) fn assert_record_carriers_bound<'a>(
    carriers: impl IntoIterator<Item = &'a String>,
) -> Result<(), String> {
    let bound = bound_tags()?;
    for tag in carriers {
        if !bound.contains(tag) {
            return Err(format!(
                "{tag} carries build records but its command is not bound to a typed payload"
            ));
        }
    }
    Ok(())
}

impl RecordedCompile {
    /// The complete invocation ([`render_invocation`]).
    pub(crate) fn command(&self) -> String {
        render_invocation(
            self.env,
            self.wrapper,
            self.subcommand,
            self.cargo_profile,
            &self.argv(),
        )
    }

    /// The record operation: a clippy run's compile is recorded as clippy.
    pub(crate) fn operation(&self) -> &'static str {
        match self.subcommand {
            Subcommand::Clippy { .. } => CLIPPY_OPERATION,
            Subcommand::Build => crate::nextest_build_selections::BUILD_OPERATION,
        }
    }

    pub(crate) fn argv(&self) -> Vec<String> {
        self.argv.iter().map(|word| (*word).to_owned()).collect()
    }
}

impl AuthoredStep {
    /// The step's whole command. A continuation that renders from the graph
    /// needs `cfg`.
    pub(crate) fn command(&self, cfg: Option<&dagrun::model::DagConfig>) -> Result<String, String> {
        let mut command = self.preamble.text();
        command.push_str(&self.compile.command());
        for next in self.then {
            command.push_str(" && ");
            command.push_str(&next.render(cfg)?);
        }
        Ok(command)
    }

    fn needs_graph(&self) -> bool {
        self.then.iter().any(|next| next.needs_graph())
    }
}

/// Render the authored steps whose commands read the graph: each step still
/// carrying [`AUTHORED_COMMAND`] after [`materialize`] gets its typed command
/// from `cfg`. The generator runs this once the static and generated steps
/// are merged, before any later pass reads or derives from those commands.
pub(crate) fn render_authored_steps(cfg: &mut dagrun::model::DagConfig) -> Result<(), String> {
    let mut rendered = Vec::new();
    for (index, step) in cfg.steps.iter().enumerate() {
        if step.cmd == AUTHORED_COMMAND {
            let tag = step.tag();
            let authored_step =
                authored(&tag).ok_or_else(|| format!("{tag} kept the authored-command marker"))?;
            rendered.push((index, authored_step.command(Some(cfg))?));
        }
    }
    for (index, command) in rendered {
        cfg.steps[index].cmd = command;
    }
    Ok(())
}

fn authored(tag: &str) -> Option<&'static AuthoredStep> {
    AUTHORED_STEPS.iter().find(|step| step.tag == tag)
}

/// The command of a static step whose authored text is `text`: built from its
/// [`AuthoredStep`] when the text is exactly [`AUTHORED_COMMAND`], else the
/// text itself. A step whose command reads the graph keeps the marker for
/// [`render_authored_steps`]. Refused: the marker with any other text around
/// it, an authored step whose text is not the marker, and the marker on a step
/// with no authored command.
pub(crate) fn materialize(tag: &str, text: &str) -> Result<String, String> {
    match (text == AUTHORED_COMMAND, authored(tag)) {
        (true, Some(step)) if step.needs_graph() => Ok(AUTHORED_COMMAND.to_owned()),
        (true, Some(step)) => step.command(None),
        (true, None) => Err(format!(
            "{tag} carries the authored-command marker but has no authored command"
        )),
        (false, Some(_)) => Err(format!(
            "{tag} has an authored command, so its text must be exactly {AUTHORED_COMMAND}"
        )),
        (false, None) if text.contains("@@authored") || text.contains("@@cargo:") => Err(format!(
            "{tag} carries an authored-command marker inside other text"
        )),
        (false, None) => Ok(text.to_owned()),
    }
}

/// The typed whole command (payload) graph step `tag` runs: its authored
/// command, or a derived step's source preamble and compile followed by its
/// source's commands or its own.
fn payload_of(tag: &str) -> Option<AuthoredStep> {
    authored(tag).copied().or_else(|| {
        let derived = DERIVED_STEPS.iter().find(|derived| derived.tag == tag)?;
        let source = authored(derived.source)?;
        Some(match derived.then {
            DerivedThen::Source => *source,
            DerivedThen::Own(then) => AuthoredStep {
                tag: derived.tag,
                then,
                ..*source
            },
        })
    })
}

/// The typed whole command of authored step `tag`, rendered with `cfg` (the
/// unified workspace build reads the graph's selections). Tests compare
/// generated halves with it.
#[cfg(test)]
pub(crate) fn authored_command(
    tag: &str,
    cfg: &dagrun::model::DagConfig,
) -> Result<String, String> {
    authored(tag)
        .ok_or_else(|| format!("{tag} has no authored command"))?
        .command(Some(cfg))
}

/// The authored compile step `tag` of the generated graph runs.
fn compiles_of(tag: &str) -> Option<RecordedCompile> {
    payload_of(tag).map(|payload| payload.compile)
}

/// Whether graph step `step` runs exactly `payload`: its command EQUALS the
/// payload, or the generator's own pinned-root wrapper of it
/// ([`crate::validation_dag::pinned_root_command`] for this step with the
/// payload as its command, before the build records were attached; the
/// wrapper does not forward that key). Equality, not a text search: the
/// payload cannot appear as an argument of another command, in a comment or
/// a string, or beside another command.
pub(crate) fn runs_exactly(step: &dagrun::model::Step, payload: &str) -> bool {
    if step.cmd == payload {
        return true;
    }
    let mut wrapped = step.clone();
    wrapped.cmd = payload.to_owned();
    wrapped
        .env
        .remove(crate::nextest_build_selections::BUILD_RECORDS_ENV);
    step.cmd == crate::validation_dag::pinned_root_command(&wrapped)
}

/// Each cohort compile node runs exactly its payload, the typed
/// [`CohortCompile`] its records also come from
/// (`validation_dag::cohort_compiles`), directly or as the pinned-root
/// wrapper's payload ([`runs_exactly`]).
pub(crate) fn assert_cohort_compiles(cfg: &dagrun::model::DagConfig) -> Result<(), String> {
    for (tag, compile) in crate::validation_dag::cohort_compiles()? {
        let payload = compile.command();
        let step = cfg
            .steps
            .iter()
            .find(|step| step.tag() == tag)
            .ok_or_else(|| format!("{tag} is a cohort compile node missing from the graph"))?;
        if !runs_exactly(step, &payload) {
            return Err(format!(
                "{tag} must run exactly its cohort compile payload, directly or as the pinned-root wrapper's payload; its command is neither. Payload: {payload}"
            ));
        }
    }
    Ok(())
}

/// The structure holds: every authored and derived tag is listed once; every
/// derived step's source is authored; every listed step exists in the graph
/// (an authored step may be replaced by its derived twins); and every listed
/// step in the graph runs exactly its typed payload ([`runs_exactly`]).
pub(crate) fn assert_authored_steps(cfg: &dagrun::model::DagConfig) -> Result<(), String> {
    let mut tags = std::collections::BTreeSet::new();
    for tag in AUTHORED_STEPS
        .iter()
        .map(|step| step.tag)
        .chain(DERIVED_STEPS.iter().map(|derived| derived.tag))
    {
        if !tags.insert(tag) {
            return Err(format!("{tag} is listed twice among the authored steps"));
        }
    }
    let step = |tag: &str| cfg.steps.iter().find(|step| step.tag() == tag);
    let check = |tag: &str, found: &dagrun::model::Step| {
        let payload = payload_of(tag)
            .ok_or_else(|| format!("{tag} has no typed payload"))?
            .command(Some(cfg))?;
        if runs_exactly(found, &payload) {
            Ok(())
        } else {
            Err(format!(
                "{tag} must run exactly its typed payload, directly or as the pinned-root wrapper's payload; its command is neither. Payload: {payload}"
            ))
        }
    };
    for derived in DERIVED_STEPS {
        authored(derived.source).ok_or_else(|| {
            format!(
                "{} derives from {}, which has no authored command",
                derived.tag, derived.source
            )
        })?;
        let derived_step = step(derived.tag)
            .ok_or_else(|| format!("{} is an authored step missing from the graph", derived.tag))?;
        check(derived.tag, derived_step)?;
    }
    for authored_step in AUTHORED_STEPS {
        let derived = DERIVED_STEPS
            .iter()
            .any(|derived| derived.source == authored_step.tag);
        match step(authored_step.tag) {
            Some(found) => check(authored_step.tag, found)?,
            None if !derived => {
                return Err(format!(
                    "{} is an authored step missing from the graph",
                    authored_step.tag
                ));
            }
            None => {}
        }
    }
    Ok(())
}

/// The build records an authored or derived step carries for its compile.
pub(crate) fn records_of(tag: &str) -> Vec<serde_json::Value> {
    compiles_of(tag)
        .into_iter()
        .map(|compile| {
            serde_json::json!({
                "schema": crate::nextest_build_selections::BUILD_RECORD_SCHEMA,
                "name": format!("{tag}:{}", compile.id),
                "operation": compile.operation(),
                "profile": "authored",
                "cohort": "default",
                "cargo_profile": compile.cargo_profile,
                "argv": compile.argv(),
            })
        })
        .collect()
}

/// Every graph step that carries authored-compile records.
pub(crate) fn recorded_tags(cfg: &dagrun::model::DagConfig) -> Vec<String> {
    cfg.steps
        .iter()
        .map(|step| step.tag())
        .filter(|tag| compiles_of(tag).is_some())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authored_steps_build_their_whole_commands_from_typed_values() {
        assert_eq!(
            CLIPPY_ALL_FEATURES.command(),
            "./ci/run-with-core-build.sh cargo clippy --locked --workspace --all-targets --all-features -- -D warnings"
        );
        assert_eq!(
            HERMIT_RELEASE.command(),
            "scripts/release-path-remap.sh run cargo build --locked --release -p hermit-run --features liteinst"
        );
        // scripts/lib/validate_plan.rs (shared with scripts/validate.rs, which
        // checks the pinned manifest producer's command against it) names the
        // same command.
        assert_eq!(
            MANIFEST_PLAN_BINS.command(),
            crate::validate_plan::MANIFEST_PLAN_BUILD_COMMAND
        );
        for compile in AUTHORED_STEPS
            .iter()
            .map(|step| step.compile)
            .chain([CPU_WRAPPER])
        {
            // The pinned-root wrapper's single quoting leaves it verbatim.
            assert!(!compile.command().contains('\''), "{}", compile.id);
            let words = shell_words::split(&compile.command()).unwrap();
            let cargo = words.iter().position(|word| word == "cargo").unwrap();
            // Before `cargo`: exactly the fixed environment and wrapper
            // renderings.
            let fixed = compile
                .env
                .iter()
                .map(|setting| setting.text())
                .chain(compile.wrapper.text())
                .flat_map(|text| shell_words::split(text).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(words[..cargo], fixed[..], "{}", compile.id);
            assert_eq!(words[cargo + 2], "--locked", "{}", compile.id);
            let mut rest = &words[cargo + 3..];
            match compile.cargo_profile {
                None => {}
                Some("release") => {
                    assert_eq!(rest[0], "--release");
                    rest = &rest[1..];
                }
                Some(profile) => {
                    assert_eq!(rest[..2], ["--profile", profile]);
                    rest = &rest[2..];
                }
            }
            // Every Cargo word after the profile is the recorded argv; only
            // clippy lint levels follow Cargo's `--`.
            let (cargo_words, after) = match rest.iter().position(|word| word == "--") {
                Some(at) => (&rest[..at], &rest[at..]),
                None => (rest, &rest[rest.len()..]),
            };
            assert_eq!(cargo_words, compile.argv(), "{}", compile.id);
            match compile.subcommand {
                Subcommand::Build => assert!(after.is_empty(), "{}", compile.id),
                Subcommand::Clippy { deny } => assert_eq!(
                    after,
                    std::iter::once("--".to_owned())
                        .chain(
                            deny.iter()
                                .flat_map(|lint| ["-D".to_owned(), lint.name().to_owned()])
                        )
                        .collect::<Vec<_>>(),
                    "{}",
                    compile.id
                ),
            }
        }
        // A valid typed change moves the command and the record together.
        let changed = AuthoredStep {
            compile: RecordedCompile {
                argv: &["--workspace", "--features", "liteinst,native-exec"],
                ..WORKSPACE_LITEINST
            },
            ..AUTHORED_STEPS[4]
        };
        assert!(
            changed
                .command(None)
                .unwrap()
                .contains("cargo build --locked --workspace --features liteinst,native-exec && ")
        );
        // A continuation that renders the unified build needs the graph.
        assert!(AUTHORED_STEPS[2].command(None).is_err());
        assert_eq!(
            materialize("build.workspace", AUTHORED_COMMAND).unwrap(),
            AUTHORED_COMMAND
        );
        assert_eq!(
            changed.compile.argv(),
            ["--workspace", "--features", "liteinst,native-exec"]
        );
    }

    #[test]
    fn a_listed_step_runs_exactly_its_typed_payload() {
        let graph = dagrun::io::dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_authored_steps(&graph).unwrap();
        let find = |tag: &str| {
            graph
                .steps
                .iter()
                .find(|step| step.tag() == tag)
                .unwrap()
                .clone()
        };
        let with = |step: &dagrun::model::Step, cmd: String| {
            let mut changed = step.clone();
            changed.cmd = cmd;
            changed
        };
        let quote = |text: &str| shell_words::quote(text).into_owned();
        let unrecorded = "cargo build --locked -p hermit-run --features loader-rcb-observation";
        // A direct (hosted) derived step and a pinned-root wrapped one.
        for tag in ["lint.clippy_on_host", "setup.manifest_plan_in_pinned_root"] {
            let step = find(tag);
            let payload = payload_of(tag).unwrap().command(Some(&graph)).unwrap();
            assert!(runs_exactly(&step, &payload), "{tag}");
            let invocation = payload_of(tag).unwrap().compile.command();
            let wrapped = |cmd: String| {
                let mut inner = with(&step, cmd);
                inner
                    .env
                    .remove(crate::nextest_build_selections::BUILD_RECORDS_ENV);
                crate::validation_dag::pinned_root_command(&inner)
            };
            for (case, cmd) in [
                // The review's exact cases: the invocation printed, then
                // printed beside a different, unrecorded build.
                (
                    "print-only",
                    format!("printf '%s\\n' {}", quote(&invocation)),
                ),
                (
                    "print-plus-unrecorded-build",
                    format!("printf '%s\\n' {} && {unrecorded}", quote(&invocation)),
                ),
                ("comment", format!("true # {payload}")),
                ("string", format!("echo {}", quote(&payload))),
                (
                    "appended-argument",
                    format!("{payload} --features loader-rcb-observation"),
                ),
                (
                    "followed-by-unrecorded-build",
                    format!("{payload} && {unrecorded}"),
                ),
                (
                    "preceded-by-unrecorded-build",
                    format!("{unrecorded} && {payload}"),
                ),
            ] {
                assert!(
                    !runs_exactly(&with(&step, cmd.clone()), &payload),
                    "{tag} {case} direct"
                );
                // The same text as the pinned-root wrapper's payload.
                assert!(
                    !runs_exactly(&with(&step, wrapped(cmd)), &payload),
                    "{tag} {case} wrapped"
                );
            }
            // The exact wrapper of the exact payload is the other accepted form.
            assert!(
                runs_exactly(&with(&step, wrapped(payload.clone())), &payload),
                "{tag}"
            );
        }
        // Through the structural check: a listed step whose command prints
        // its payload is refused by name.
        let mut altered = graph.clone();
        let step = altered
            .steps
            .iter_mut()
            .find(|step| step.tag() == "lint.clippy_on_host")
            .unwrap();
        step.cmd = format!("printf '%s\\n' {}", quote(&step.cmd));
        let error = assert_authored_steps(&altered).unwrap_err();
        assert!(
            error.starts_with("lint.clippy_on_host must run exactly its typed payload"),
            "{error}"
        );
    }

    #[test]
    fn the_workspace_twins_run_their_profiles_unified_builds_exactly() {
        let graph = dagrun::io::dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let unified =
            |profile| crate::nextest_binaries::unified_build_command(&graph, profile).unwrap();
        let full = unified("full");
        let hosted = unified(crate::validation_dag::HOSTED_PORTABLE_LABEL);
        assert_ne!(full, hosted);
        let payload = |tag| payload_of(tag).unwrap().command(Some(&graph)).unwrap();
        // The compile half: the full union with the hermit-bin report, and
        // no preparation; the hosted twin: the hosted union and its prepare.
        let compile = payload("build.workspace_compile_in_pinned_root");
        assert!(compile.ends_with(&format!(
            "{full}{}",
            crate::validation_dag::HERMIT_BIN_SIGNAL_SUFFIX
        )));
        assert!(!compile.contains("nextest-binaries.rs prepare"));
        let on_host = payload("build.workspace_on_host");
        assert!(on_host.contains(&format!(
            "{hosted} && ./ci/nextest-binaries.rs prepare hosted-portable && "
        )));
        assert!(!on_host.contains(&full));
        // A twin given the other profile's union is refused by name.
        for (tag, from, to) in [
            ("build.workspace_on_host", &hosted, &full),
            ("build.workspace_compile_in_pinned_root", &full, &hosted),
        ] {
            let mut altered = graph.clone();
            let step = altered
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .unwrap();
            assert_eq!(step.cmd.matches(from.as_str()).count(), 1, "{tag}");
            step.cmd = step.cmd.replace(from.as_str(), to);
            let error = assert_authored_steps(&altered).unwrap_err();
            assert!(
                error.starts_with(&format!("{tag} must run exactly its typed payload")),
                "{error}"
            );
        }
    }

    #[test]
    fn each_cohort_compile_node_runs_exactly_its_typed_compile() {
        let graph = dagrun::io::dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_cohort_compiles(&graph).unwrap();
        let invocation = CPU_WRAPPER.command();
        let compiles = crate::validation_dag::cohort_compiles().unwrap();
        assert_eq!(
            compiles.iter().map(|(tag, _)| *tag).collect::<Vec<_>>(),
            [
                "build.hermit_native_exec_compile_in_pinned_root",
                "build.hermit_exec_stop_launcher_compile_in_pinned_root",
                "build.hermit_skid_refusal_compile_in_pinned_root",
            ]
        );
        // One cohort stages the runtime and the others do not: both joins are
        // exercised below.
        assert_eq!(
            compiles
                .iter()
                .filter(|(_, compile)| compile.stages_liteinst_runtime)
                .count(),
            1
        );
        for (tag, compile) in compiles {
            // The build renders exactly the declared selection in the full
            // profile's Cargo profile: before `cargo`, only the wrapper; then
            // the subcommand, --locked, the profile and the argv, nothing else.
            assert_eq!(compile.cargo_profile(), Some("validate"));
            let words = shell_words::split(&compile.build_command()).unwrap();
            assert_eq!(
                words[..2],
                ["./ci/run-with-core-build.sh", "cargo"],
                "{tag}"
            );
            assert_eq!(
                words[2..6],
                ["build", "--locked", "--profile", "validate"],
                "{tag}"
            );
            assert_eq!(words[6..], compile.selection[..], "{tag}");
            let payload = compile.command();
            assert_eq!(payload.matches(&invocation).count(), 1, "{tag}");
            // The payload's joins, from the typed parts and independent of
            // `command()`'s format: the preamble with the build, the runtime
            // staging when the cohort stages it, then the cpu-wrapper build.
            // A word added at a join fails here.
            let mut segments = vec![format!(
                "{}{}",
                Preamble::RustScript.text(),
                compile.build_command()
            )];
            if compile.stages_liteinst_runtime {
                segments.push(
                    crate::validation_dag::EXEC_STOP_LAUNCHER_RUNTIME_STAGING
                        .strip_suffix(" && ")
                        .unwrap()
                        .to_owned(),
                );
            }
            segments.push(invocation.clone());
            assert_eq!(
                payload.split(" && ").map(str::to_owned).collect::<Vec<_>>(),
                segments,
                "{tag}"
            );
            // Repeated, dropped, commented out: each refused by name.
            for replacement in [
                format!("{invocation} && {invocation}"),
                "true".to_owned(),
                format!("true # {invocation}"),
            ] {
                let mut altered = graph.clone();
                let step = altered
                    .steps
                    .iter_mut()
                    .find(|step| step.tag() == tag)
                    .unwrap();
                assert_eq!(step.cmd.matches(&invocation).count(), 1, "{tag}");
                step.cmd = step.cmd.replace(&invocation, &replacement);
                let error = assert_cohort_compiles(&altered).unwrap_err();
                assert!(
                    error.starts_with(&format!(
                        "{tag} must run exactly its cohort compile payload"
                    )),
                    "{error}"
                );
            }
            // A Cargo word beside the typed build (outside its argv) is refused.
            let build = compile.build_command();
            let mut altered = graph.clone();
            let step = altered
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .unwrap();
            assert_eq!(step.cmd.matches(&build).count(), 1, "{tag}");
            step.cmd = step.cmd.replace(&build, &format!("{build} --all-features"));
            assert!(assert_cohort_compiles(&altered).is_err(), "{tag}");
            // A typed selection change moves the payload; the record reads
            // the same value (nextest_build_selections' cohort record test).
            let changed = CohortCompile {
                selection: [compile.selection.clone(), vec!["--all-features".to_owned()]].concat(),
                ..compile.clone()
            };
            assert!(
                changed
                    .command()
                    .contains(&format!("{build} --all-features && "))
            );
        }
    }

    #[test]
    fn each_prepare_node_runs_exactly_its_typed_payload() {
        let graph = dagrun::io::dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_prepare_nodes(&graph).unwrap();
        let env = Preamble::RustScript.text();
        // Each payload's ` && ` segments, built from the typed parts (the
        // cohort's slug and build mode; the full profile's prepare, the
        // staging and the gate) independently of the renderers' formats.
        let mut nodes = Vec::new();
        for (tag, prepare) in crate::validation_dag::cohort_prepares().unwrap() {
            let slug = prepare.cohort.env_value().unwrap();
            let mode = prepare
                .cohort
                .pinned_build_mode()
                .map(str::to_owned)
                .unwrap_or_else(|| "\"${HERMIT_VALIDATE_BUILD_MODE:-cargo}\"".to_owned());
            let payload = prepare.command().unwrap();
            assert_eq!(
                payload.split(" && ").map(str::to_owned).collect::<Vec<_>>(),
                [
                    format!(
                        "{env}./ci/nextest-binaries.rs prepare full --build-mode {mode} --cohort {slug}"
                    ),
                    format!("./ci/nextest-binaries.rs assert full --cohort {slug}"),
                ],
                "{tag}"
            );
            nodes.push((tag, payload));
        }
        assert_eq!(
            nodes
                .iter()
                .map(|(tag, _)| tag.as_str())
                .collect::<Vec<_>>(),
            [
                "build.hermit_native_exec_in_pinned_root",
                "build.hermit_exec_stop_launcher_in_pinned_root",
                "build.hermit_skid_refusal_in_pinned_root",
            ]
        );
        let workspace = workspace_prepare_command();
        assert_eq!(
            workspace
                .split(" && ")
                .map(str::to_owned)
                .collect::<Vec<_>>(),
            [
                format!(
                    "{env}./ci/nextest-binaries.rs prepare full --build-mode \"${{HERMIT_VALIDATE_BUILD_MODE:-cargo}}\""
                ),
                "target/validate/stage-detcore-liteinst --source-copy target".to_owned(),
                "./ci/verify-early-hermit-e2e-artifact.sh".to_owned(),
            ]
        );
        nodes.push((
            crate::validation_dag::PINNED_WORKSPACE_PREPARE_TAG.to_owned(),
            workspace,
        ));
        // Whole-payload mutations inside the generator's own pinned-root
        // wrapper: commented out, quoted, an unrecorded build before prepare,
        // an export after the environment, a command appended: each refused
        // by name.
        for (tag, payload) in nodes {
            let rest = payload.strip_prefix(env.as_str()).unwrap();
            for mutated in [
                format!("{env}true # {rest}"),
                format!("{env}echo '{rest}'"),
                format!(
                    "{env}cargo build --locked -p hermit-run --features loader-rcb-observation && {rest}"
                ),
                format!("{env}export RUSTFLAGS=--cfg=x; {rest}"),
                format!("{payload} && true"),
            ] {
                let mut altered = graph.clone();
                let step = altered
                    .steps
                    .iter_mut()
                    .find(|step| step.tag() == tag)
                    .unwrap();
                let mut inner = step.clone();
                inner.cmd = mutated;
                inner
                    .env
                    .remove(crate::nextest_build_selections::BUILD_RECORDS_ENV);
                step.cmd = crate::validation_dag::pinned_root_command(&inner);
                let error = assert_prepare_nodes(&altered).unwrap_err();
                assert!(
                    error.starts_with(&format!("{tag} must run exactly its typed prepare payload")),
                    "{error}"
                );
            }
        }
        // A missing prepare node is refused by name.
        let mut altered = graph.clone();
        altered
            .steps
            .retain(|step| step.tag() != crate::validation_dag::PINNED_WORKSPACE_PREPARE_TAG);
        assert!(
            assert_prepare_nodes(&altered)
                .unwrap_err()
                .contains("is a prepare node missing from the graph")
        );
    }

    #[test]
    fn every_record_carrier_is_bound() {
        let graph = dagrun::io::dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let carriers = graph
            .steps
            .iter()
            .filter(|step| {
                step.env
                    .contains_key(crate::nextest_build_selections::BUILD_RECORDS_ENV)
            })
            .map(|step| step.tag())
            .collect::<Vec<_>>();
        // The skid-refusal compile and prepare nodes joined the earlier 22.
        assert_eq!(carriers.len(), 24);
        for tag in [
            "build.hermit_skid_refusal_compile_in_pinned_root",
            "build.hermit_skid_refusal_in_pinned_root",
        ] {
            assert!(carriers.iter().any(|carrier| carrier == tag), "{tag}");
        }
        assert_record_carriers_bound(&carriers).unwrap();
        let error = assert_record_carriers_bound(&["pre.submodules".to_owned()]).unwrap_err();
        assert!(
            error.starts_with("pre.submodules carries build records but its command is not bound"),
            "{error}"
        );
    }

    #[test]
    fn the_authored_marker_admits_no_surrounding_text() {
        let quick = AUTHORED_STEPS[4].command(None).unwrap();
        assert_eq!(materialize("quick.build", AUTHORED_COMMAND).unwrap(), quick);
        // Appended Cargo arguments, a comment, a string, a duplicate, the
        // marker on an unauthored step, and an authored step whose marker
        // was replaced by literal text: all refused.
        for (tag, text) in [
            (
                "quick.build",
                "@@authored-cargo-step@@ --features loader-rcb-observation",
            ),
            ("quick.build", "true # @@authored-cargo-step@@"),
            ("quick.build", "printf '%s' '@@authored-cargo-step@@'"),
            (
                "quick.build",
                "@@authored-cargo-step@@ && @@authored-cargo-step@@",
            ),
            ("other.step", AUTHORED_COMMAND),
            ("other.step", "echo @@authored-cargo-step@@"),
            ("other.step", "echo @@cargo:workspace-liteinst@@"),
            (
                "quick.build",
                "cargo build --locked --workspace --features liteinst && ./ci/nextest-binaries.rs prepare quick",
            ),
        ] {
            assert!(materialize(tag, text).is_err(), "{tag}: {text}");
        }
        assert_eq!(
            materialize("other.step", "cargo build").unwrap(),
            "cargo build"
        );
    }
}
