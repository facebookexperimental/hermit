#!/usr/bin/env -S rust-script --force
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Tier 2 of the two-tier `Cargo.lock` gate (Reverie pin-flow design,
//! Finding 4): the omission lint. A lockfile is required in a change
//! when the fingerprint shows it no longer matches the manifests
//! it records, and
//! every lock here is judged that way, the owning lock included.
//! That second half matters as much as the first: an edit a lock
//! can't record — a comment, a license, an unused workspace entry, a
//! fixture outside the resolution — regenerates to a byte-identical
//! lock, so demanding a lock touch for it would be a refusal no
//! remedy satisfies. There is still no attach-a-signal escape, and
//! Tier 1 (`scripts/check-cargo-lock-freshness.rs`, the
//! `pre.cargo_lock` DAG node) independently proves freshness on every
//! run regardless. This catches "bumped the manifest, forgot the
//! lock" at diff time, in milliseconds, with no Cargo run — which is
//! the only place an fbsource-first edit can be caught, because the
//! exported lockfiles cannot be certified in place inside fbsource
//! (the internal workspace swaps roots and legitimately resolves
//! differently; see the design).
//!
//! Root ownership, in either tree shape (GitHub/export paths like
//! `reverie/reverie/Cargo.toml`, or fbsource paths like
//! `fbcode/hermetic_infra/reverie/reverie/Cargo.toml`): a manifest under
//! `reverie/reverie-liteinst/extract-harness/` (a standalone workspace)
//! is owned by its own `Cargo.lock`; any other manifest under
//! `reverie/` by `reverie/Cargo.lock`; under
//! `liteinst-runtime-build/` by `liteinst-runtime-build/Cargo.lock`;
//! any other Hermit manifest by the Hermit root `Cargo.lock`. The
//! owning lock is then judged by resolved-edge fingerprint, the same
//! comparison the nested locks below use: a member must be recorded
//! under its current name and match, dev edges included, since its
//! own lock records them; a root edit re-judges every member, the
//! root's patches and the lock's reachability, so a new member, a
//! moved inherited declaration and an orphaned path package all
//! fire; and a manifest that's neither root nor member is judged
//! only when the lock records its package, because one it doesn't
//! record isn't an input of that resolution. Membership comes from
//! the root's own `[workspace] members`. Anything unreadable fails
//! closed, and so does a lock the caller didn't supply. One
//! co-owner rule sits on top for each nested workspace
//! (`liteinst-runtime-build`, `extract-harness`): it resolves Hermit
//! and Reverie packages by path, so its lockfile records those
//! packages' resolved dependencies. A changed manifest also requires
//! a nested lockfile when its package is in that resolution AND the
//! manifest no longer matches what the lock records for it (package
//! version, resolved dependency edges, version requirements, sources —
//! dev-dependencies and dependencies behind features the nested
//! workspace does not enable are not in the lock and never trigger
//! it, so every refusal here has a regeneration that satisfies it).
//! Without it, adding a dependency to such a package updates its
//! owning root lock while the nested lock silently goes stale (the
//! 2026-11-16 trunk break: `reverie-procfs` gained a
//! `reverie-proc-grammar` dependency, both root locks moved, the
//! nested lock did not, and every later `cargo metadata --locked`
//! on it exited 101). A `[workspace.dependencies]` edit is judged
//! the same way, by re-checking every member package in each nested
//! resolution against its lock.
//!
//! Which Reverie a lock records decides which manifests it is judged
//! against. Cargo resolves Hermit's root lock and
//! `liteinst-runtime-build/Cargo.lock` only in a Hermit checkout, where
//! `reverie/` is the submodule at Hermit's pin; `extract-harness` lives
//! inside Reverie and resolves the Reverie beside it. In fbsource,
//! `reverie/` is the in-tree Reverie, which the pin follows only at the
//! next repin, and Buck never reads Hermit's locks. So with
//! `--reverie-in-tree` (the fbsource contract gate) a Reverie manifest
//! does not oblige `liteinst-runtime-build/Cargo.lock`, and
//! `--check-tree` judges the pinned Reverie's packages in both of those
//! locks against the pinned manifests the pin record carries
//! (`fb-only/reverie-pin-record.json`, part of the snapshot, which must
//! name the pin `reverie.submodule.txt` names). Only
//! `fb-only/check-pinned-reverie-crates.py --write-record` writes that
//! record, from the pinned tree it archives out of this repository's
//! history, and its check mode (run by `fb-only/open_source_build.sh`)
//! verifies the stored texts byte for byte against that tree. In Hermit's root lock,
//! every path package that is not a Hermit workspace member must be a
//! package of the pinned Reverie whose pinned manifest the lock still
//! fits, and the members' own entries must match their manifests. In
//! `liteinst-runtime-build/Cargo.lock`, every path package without a
//! Hermit manifest in the snapshot must be one too. Between a Reverie
//! dependency change and the repin, no lock could match both Reverie
//! trees, and neither judgement belongs on a diff: judged against the
//! in-tree one, a change that no regeneration could satisfy was
//! refused, while judged against the pin, a diff that needs a newer
//! Reverie was refused for a bump it can't make (the 2026-12-10 break
//! is the shape: a Reverie change gave `reverie-kvm-core` a `tracing`
//! dependency and moved Hermit's root lock with it while the pin lacked
//! it, so every locked open-source build failed until the pin moved).
//! So in fbsource the pinned findings are a bump note, printed and
//! never blocking: this diff can't make the bump, and
//! `fb-only/open_source_build.sh` judges the pinned shape for real.
//! That covers a Hermit package's own edges to Reverie packages too.
//! What still blocks is the rest of the tree's own manifests,
//! the locks' reachability and membership, and a pin record that
//! doesn't describe the pin. Every member of a nested workspace must
//! be recorded under its current name, so a renamed Hermit member
//! still refuses. The record is only as true as the pin check keeps it:
//! `fb-only/open_source_build.sh` runs that check and also runs
//! `cargo metadata --locked` on liteinst-runtime-build against the
//! pinned tree. Tier 1's `pre.cargo_lock` probe on the export-shaped
//! tree judges every lock with the real submodule. Without the flag
//! (the export checkout), `reverie/` is the pin and every rule here
//! applies to it. Callers: the Makefile target in
//! either tree, changed files fed via `--files-from-stdin` where a
//! diff system supplies them, and the fbsource contract gate
//! (`fb-only/contract_checks`, `--check-tree` over a declared
//! snapshot), which is the diff-time refusal in fbsource.
//! Registration as an `arc lint` needs a DotSlash release through
//! Configerator before the engine entry can land, so it remains a
//! tracked follow-up; the rule lives here so both trees run one
//! implementation and one test suite.
//!
//! Changed files come from `--changed-from-git <base>` (`git diff
//! --name-only <base>` plus uncommitted changes when the base is a
//! commit) or from stdin with `--files-from-stdin`, one path per line.
//!
//! Scope limit, stated plainly: CI passes the change's parent
//! (`HEAD^`), so on a multi-commit branch this lint judges only the
//! last commit plus uncommitted work — a manifest-only commit buried
//! earlier in the branch is not re-judged here. That is acceptable
//! because Tier 1 (full `cargo metadata --locked` on every root, the
//! `pre.cargo_lock` DAG node) is the backstop: it refuses the stale
//! lock itself on every run, whichever commit introduced it. The
//! backstop has a hole of its own, stated here so nobody relies on
//! it silently: `pre.cargo_lock` carries the full/portable/
//! hosted-portable labels only, so it does not run in the quick or
//! super lanes — a buried manifest-only commit judged only by a
//! quick/super run is caught by neither tier until a full/portable
//! run (or its own last-commit lint) sees it. The fingerprint has
//! limits of the same kind, stated plainly, and they now apply to
//! the owning lock as well as the nested ones: nested membership is
//! read from the tree's nested lockfiles, so that arm judges
//! packages already in those resolutions; a member removed from a
//! workspace while another member still depends on it by path stays
//! reachable, so only Tier 1 sees its dev edges go; and lockfiles
//! record no feature sets,
//! so over a changed set an edit that only rewires which optional
//! dependencies a feature enables is left to Tier 1 and to
//! `--check-tree`, which works the feature sets out (below); and on
//! the GitHub export a
//! Reverie manifest change arrives as a submodule gitlink this
//! checker never sees — Tier 1's `pre.cargo_lock` probe on the
//! export-shaped tree (which covers both nested roots) is the
//! cover there. The static comparison is deliberately narrower than Cargo
//! resolution: it proves a lock still matches its
//! manifests' versions, edges and requirements, not that Cargo
//! would resolve to the same versions — Tier 1 remains the proof.
//!
//! `--check-tree` judges every lock more fully than the changed-set
//! rule. It works out the features each lock's resolution switches on,
//! as Cargo does: every feature of each workspace member, then along
//! each switched-on edge that edge's `features`, `default` unless the
//! edge turns default features off, and what the dependent's features
//! ask of it, closed through each package's `[features]` (`dep:x`,
//! implicit features, `x/f`, weak `x?/f`). A lock entry must then record
//! exactly the required dependencies plus the switched-on optional
//! ones; a feature asked for but not declared is refused. Every path
//! package a lock records must be reachable from that lock's workspace
//! members through its recorded edges, since Cargo records nothing
//! else. A value the judge cannot read (a TOML literal string in a
//! field it judges) is refused by name, and a missing package version
//! is Cargo's 0.0.0.

#[path = "lib/rust_script_prelude.rs"]
mod rust_script_prelude;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::env;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

/// The owning lockfiles, as Hermit-checkout-relative paths.
const HERMIT_LOCK: &str = "Cargo.lock";
const REVERIE_LOCK: &str = "reverie/Cargo.lock";
const LITEINST_LOCK: &str = "liteinst-runtime-build/Cargo.lock";
const EXTRACT_LOCK: &str = "reverie/reverie-liteinst/extract-harness/Cargo.lock";

/// Every lockfile the changed-set rule judges: each manifest's
/// owning lock, plus the nested co-owners below.
const ALL_LOCKS: &[&str] = &[HERMIT_LOCK, REVERIE_LOCK, LITEINST_LOCK, EXTRACT_LOCK];

/// Nested workspaces whose resolutions reach into the other roots by
/// path, so a manifest edit outside them can stale their lockfiles.
const NESTED_LOCKS: &[&str] = &[LITEINST_LOCK, EXTRACT_LOCK];

/// The pin record, in fbsource only (the export has no fb-only/).
/// `fb-only/check-pinned-reverie-crates.py --write-record` writes it,
/// with the pinned Reverie's manifests verbatim under `manifests` (path
/// in Reverie -> text), and that script's check mode verifies those
/// texts byte for byte against the pinned tree it materializes.
/// `--check-tree --reverie-in-tree` judges the pinned Reverie's packages
/// in Hermit's locks against them, as a bump note.
const PIN_RECORD: &str = "fb-only/reverie-pin-record.json";

/// The marker that defines Hermit's Reverie pin in fbsource (the export
/// carries a submodule gitlink instead). The pin record must name it.
const PIN_MARKER: &str = "reverie.submodule.txt";

/// What the tree's `reverie/` is, which decides whether Reverie's
/// manifests are inputs of `liteinst-runtime-build/Cargo.lock`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ReverieSource {
    /// A Hermit checkout: `reverie/` is the submodule at Hermit's pin,
    /// the Reverie Cargo resolves Hermit's nested lock against.
    #[default]
    Pinned,
    /// fbsource: `reverie/` is the in-tree Reverie, which Hermit's pin
    /// follows only at the next repin.
    InTree,
}

/// Whether the nested lock `lock_path` records a different Reverie
/// from the tree's `reverie/`: only `liteinst-runtime-build/Cargo.lock`
/// in fbsource, where it records Hermit's pin (see the module docs).
fn records_pinned_reverie(reverie: ReverieSource, lock_path: &str) -> bool {
    reverie == ReverieSource::InTree && lock_path == LITEINST_LOCK
}

/// Whether the manifest at `normalized` is an input of the nested lock
/// `lock_path`: every manifest is, except a Reverie manifest for a lock
/// that records a different Reverie from this tree's.
fn is_nested_input(reverie: ReverieSource, lock_path: &str, normalized: &str) -> bool {
    let path = normalized.strip_prefix("hermit/").unwrap_or(normalized);
    !(records_pinned_reverie(reverie, lock_path) && path.starts_with("reverie/"))
}

#[derive(Default)]
struct Config {
    repo: Option<PathBuf>,
    base: Option<String>,
    files_from_stdin: bool,
    check_tree: bool,
    reverie: ReverieSource,
}

fn usage() -> &'static str {
    "Usage: check-cargo-lock-cochange.rs [OPTIONS]\n\
     \n\
     Refuse a change whose Cargo.toml edits leave a lockfile stale\n\
     without that lockfile. Remedy: regenerate and include it. CI passes\n\
     the change's parent as BASE (HEAD^ at the commit under test) so a\n\
     clean checkout still sees the change itself. With --check-tree,\n\
     refuse a tree whose lockfiles no longer match the manifests they\n\
     record (the fbsource contract gate; no changed set needed).\n\
     \n\
     Options:\n\
       --changed-from-git BASE   Changed files via `git diff --name-only BASE`\n\
       --files-from-stdin        Read changed paths from stdin, one per line\n\
       --check-tree              Judge the whole tree at --repo instead\n\
       --reverie-in-tree         reverie/ is fbsource's in-tree Reverie, not\n\
                                 Hermit's pin: Reverie manifests then do not\n\
                                 oblige liteinst-runtime-build/Cargo.lock,\n\
                                 and --check-tree reports what the locks\n\
                                 don't fit about the pinned Reverie as a\n\
                                 non-blocking bump note, judged against\n\
                                 fb-only/reverie-pin-record.json, which\n\
                                 must name reverie.submodule.txt's pin\n\
       --repo PATH               Hermit checkout (default: git root)\n\
       -h, --help                Show this help"
}

fn take_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_args() -> Result<Config, String> {
    let args: Vec<String> = env::args().collect();
    let mut config = Config::default();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => config.repo = Some(PathBuf::from(take_value(&args, &mut i, "--repo")?)),
            "--changed-from-git" => {
                config.base = Some(take_value(&args, &mut i, "--changed-from-git")?)
            }
            "--files-from-stdin" => config.files_from_stdin = true,
            "--check-tree" => config.check_tree = true,
            "--reverie-in-tree" => config.reverie = ReverieSource::InTree,
            "-h" | "--help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other:?}\n{}", usage())),
        }
        i += 1;
    }
    let modes =
        config.base.is_some() as u32 + config.files_from_stdin as u32 + config.check_tree as u32;
    if modes != 1 {
        return Err(format!(
            "exactly one of --changed-from-git, --files-from-stdin or --check-tree is required\n{}",
            usage()
        ));
    }
    Ok(config)
}

/// Normalize a changed path from either tree shape to a
/// Hermit-checkout-relative path: strip everything through
/// `hermetic_infra/hermit/` or `hermetic_infra/` (the latter keeps the
/// `hermit/`/`reverie/` project segment, mapped below), and backslashes
/// never occur in these trees.
fn normalize_path(raw: &str) -> String {
    let path = raw.trim().trim_start_matches("./");
    if let Some(rest) = path.split("hermetic_infra/hermit/").nth(1) {
        if path.contains("hermetic_infra/hermit/") {
            return rest.to_string();
        }
    }
    if let Some(rest) = path.strip_prefix("hermetic_infra/") {
        // fbcode/hermetic_infra/reverie/... with the fbcode/ prefix
        // already stripped by the hermit/ arm's split fallback below.
        return rest.to_string();
    }
    if let Some(idx) = path.find("hermetic_infra/") {
        return path[idx + "hermetic_infra/".len()..].to_string();
    }
    path.to_string()
}

/// The owning root lockfile for a normalized manifest path, or `None`
/// when the path is not a manifest this lint owns. Paths here may still
/// carry the fbsource project segment (`hermit/...`, `reverie/...`)
/// after normalization; `hermit/` is peeled for the Hermit-owned cases.
fn owning_lock(normalized: &str) -> Option<&'static str> {
    if !normalized.ends_with("Cargo.toml") {
        return None;
    }
    let path = normalized.strip_prefix("hermit/").unwrap_or(normalized);
    if path.starts_with("reverie/reverie-liteinst/extract-harness/") {
        Some(EXTRACT_LOCK)
    } else if path.starts_with("reverie/") || path == "reverie/Cargo.toml" {
        Some(REVERIE_LOCK)
    } else if path.starts_with("liteinst-runtime-build/") {
        Some(LITEINST_LOCK)
    } else {
        Some(HERMIT_LOCK)
    }
}

/// Package name for a normalized manifest path, derived from its
/// directory: crate directories are named for their package in both
/// trees, with the one long-standing exception below. Workspace-root
/// manifests return `None`: they name no single package, and the
/// liteinst co-owner rule judges member packages only (see the scope
/// limit in the module docs). A future directory whose package name
/// differs under-fires this rule for that package until it is listed
/// here; it never over-fires.
fn manifest_package(normalized: &str) -> Option<String> {
    if !normalized.ends_with("/Cargo.toml") {
        return None;
    }
    let path = normalized.strip_prefix("hermit/").unwrap_or(normalized);
    let dir = path.strip_suffix("/Cargo.toml")?;
    match dir {
        // The `reverie` core crate: directory `reverie/reverie`,
        // package `reverie-core`.
        "reverie/reverie" => Some("reverie-core".to_string()),
        // The standalone harness workspace root is its one package.
        "reverie/reverie-liteinst/extract-harness" => Some("s5b-extract-harness".to_string()),
        "reverie" | "liteinst-runtime-build" => None,
        _ => dir.rsplit('/').next().map(str::to_string),
    }
}

/// Strip a `#` comment outside double quotes (TOML basics only;
/// lockfiles and these manifests need no more).
fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' && in_string {
            escaped = true;
        } else if ch == '"' {
            in_string = !in_string;
        } else if ch == '#' && !in_string {
            return &line[..idx];
        }
    }
    line
}

/// Net bracket depth of a fragment, outside double quotes.
fn bracket_delta(text: &str) -> i32 {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
        } else if ch == '\\' && in_string {
            escaped = true;
        } else if ch == '"' {
            in_string = !in_string;
        } else if !in_string {
            match ch {
                '{' | '[' => depth += 1,
                '}' | ']' => depth -= 1,
                _ => {}
            }
        }
    }
    depth
}

/// Logical TOML entries: physical lines joined until brackets
/// balance, comments stripped. Section headers are their own entry.
fn logical_entries(text: &str) -> Vec<String> {
    let mut entries = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if current.is_empty() && line.is_empty() {
            continue;
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(line);
        depth += bracket_delta(line);
        if depth <= 0 {
            entries.push(std::mem::take(&mut current));
            depth = 0;
        }
    }
    if !current.trim().is_empty() {
        entries.push(current);
    }
    entries
}

/// Unquote a `"..."` token, if it is one.
fn unquote(token: &str) -> Option<String> {
    token
        .trim()
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .map(str::to_string)
}

/// Every quoted string in a fragment (array elements, in order).
fn quoted_strings(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '"' {
            continue;
        }
        let mut value = String::new();
        let mut escaped = false;
        for inner in chars.by_ref() {
            if escaped {
                value.push(inner);
                escaped = false;
            } else if inner == '\\' {
                escaped = true;
            } else if inner == '"' {
                break;
            } else {
                value.push(inner);
            }
        }
        out.push(value);
    }
    out
}

/// Split on commas at bracket depth zero, outside quotes.
fn split_top_level(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (idx, ch) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' && in_string {
            escaped = true;
        } else if ch == '"' {
            in_string = !in_string;
        } else if !in_string {
            match ch {
                '{' | '[' => depth += 1,
                '}' | ']' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(text[start..idx].to_string());
                    start = idx + 1;
                }
                _ => {}
            }
        }
    }
    parts.push(text[start..].to_string());
    parts
}

/// One resolved edge in a lockfile: `name`, with the locked version
/// when the lock annotates it (it does whenever a name resolves to
/// more than one version).
#[derive(Clone, Debug, PartialEq, Eq)]
struct LockedDep {
    name: String,
    version: Option<String>,
}

/// One `[[package]]` in a lockfile. `source` is `None` for path
/// packages — the Hermit/Reverie packages this lint judges — and
/// the recorded registry/git source otherwise.
#[derive(Clone, Debug)]
struct LockedPackage {
    name: String,
    version: String,
    source: Option<String>,
    deps: Vec<LockedDep>,
}

impl LockedPackage {
    fn is_path(&self) -> bool {
        self.source.is_none()
    }
}

/// A parsed `Cargo.lock`: every package, in file order.
#[derive(Clone, Debug)]
struct Lockfile {
    packages: Vec<LockedPackage>,
}

impl Lockfile {
    /// The path (sourceless) package with this name, if recorded.
    fn path_package(&self, name: &str) -> Option<&LockedPackage> {
        self.packages
            .iter()
            .find(|pkg| pkg.is_path() && pkg.name == name)
    }
}

/// Parse a lock dependency string: `name`, `name version`, or
/// `name version (source)`.
fn parse_locked_dep(text: &str) -> LockedDep {
    let mut parts = text.split_whitespace();
    let name = parts.next().unwrap_or_default().to_string();
    let version = parts
        .next()
        .filter(|part| !part.starts_with('('))
        .map(str::to_string);
    LockedDep { name, version }
}

/// Parse a `Cargo.lock` text. Line-based on purpose: this lint stays
/// dependency-free and never runs Cargo, and lockfiles are
/// machine-written in this exact shape.
fn parse_lockfile(lock_text: &str) -> Lockfile {
    let mut packages: Vec<LockedPackage> = Vec::new();
    let mut current: Option<LockedPackage> = None;
    for entry in logical_entries(lock_text) {
        let entry = entry.trim();
        if entry.starts_with('[') {
            if let Some(pkg) = current.take() {
                packages.push(pkg);
            }
            if entry == "[[package]]" {
                current = Some(LockedPackage {
                    name: String::new(),
                    version: String::new(),
                    source: None,
                    deps: Vec::new(),
                });
            }
            continue;
        }
        let Some(pkg) = current.as_mut() else {
            continue;
        };
        let Some((key, value)) = entry.split_once('=') else {
            continue;
        };
        match key.trim() {
            "name" if pkg.name.is_empty() => {
                if let Some(name) = unquote(value) {
                    pkg.name = name;
                }
            }
            "version" if pkg.version.is_empty() => {
                if let Some(version) = unquote(value) {
                    pkg.version = version;
                }
            }
            "source" => pkg.source = unquote(value),
            "dependencies" => {
                pkg.deps = quoted_strings(value)
                    .iter()
                    .map(|dep| parse_locked_dep(dep))
                    .collect();
            }
            _ => {}
        }
    }
    if let Some(pkg) = current.take() {
        packages.push(pkg);
    }
    packages.retain(|pkg| !pkg.name.is_empty());
    Lockfile { packages }
}

/// Package names recorded in a `Cargo.lock` text.
#[cfg(test)]
fn lockfile_packages(lock_text: &str) -> BTreeSet<String> {
    parse_lockfile(lock_text)
        .packages
        .iter()
        .map(|pkg| pkg.name.clone())
        .collect()
}

/// Where a declared dependency comes from. Compared against the
/// lock's recorded source: a re-vendor that only moves a git `rev`
/// changes no name or version, so source is part of the fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DepSource {
    Registry,
    Path,
    Git {
        url: String,
        rev: Option<String>,
        branch: Option<String>,
        tag: Option<String>,
    },
}

/// One declared dependency in a manifest. Dev-dependencies are
/// collected separately: a nested lock holds dev edges of its own
/// workspace members, but never of the path packages it resolves
/// from other roots, so callers choose per workspace.
#[derive(Clone, Debug)]
struct ManifestDep {
    /// Table key the dependency is declared under.
    key: String,
    /// Resolved package name (`package =` rename, else the key).
    package: String,
    req: Option<String>,
    optional: bool,
    inherited: bool,
    source: DepSource,
    /// Features this declaration switches on in the dependency.
    features: Vec<String>,
    /// `default-features`, when written.
    default_features: Option<bool>,
}

impl ManifestDep {
    fn new(key: &str) -> Self {
        let key = key.trim().trim_matches('"').to_string();
        ManifestDep {
            package: key.clone(),
            key,
            req: None,
            optional: false,
            inherited: false,
            source: DepSource::Registry,
            features: Vec::new(),
            default_features: None,
        }
    }

    /// Apply one `field = value` of an inline table, a
    /// `[dependencies.<name>]` table, or a dotted key.
    fn apply(&mut self, field: &str, value: &str) {
        match field {
            "version" => self.req = unquote(value),
            "package" => {
                if let Some(package) = unquote(value) {
                    self.package = package;
                }
            }
            "optional" => self.optional = value.trim() == "true",
            "workspace" => self.inherited = value.trim() == "true",
            "features" => self.features = quoted_strings(value),
            "default-features" | "default_features" => {
                self.default_features = Some(value.trim() == "true");
            }
            "path" => self.source = DepSource::Path,
            "git" => {
                if let Some(url) = unquote(value) {
                    let (rev, branch, tag) = match &self.source {
                        DepSource::Git {
                            rev, branch, tag, ..
                        } => (rev.clone(), branch.clone(), tag.clone()),
                        _ => (None, None, None),
                    };
                    self.source = DepSource::Git {
                        url,
                        rev,
                        branch,
                        tag,
                    };
                }
            }
            "rev" | "branch" | "tag" => {
                if let DepSource::Git {
                    rev, branch, tag, ..
                } = &mut self.source
                {
                    match field {
                        "rev" => *rev = unquote(value),
                        "branch" => *branch = unquote(value),
                        _ => *tag = unquote(value),
                    }
                } else if let Some(pin) = unquote(value) {
                    // Pin written before the git URL (dotted keys in
                    // any order): keep it on a placeholder URL the
                    // following `git` field overwrites.
                    self.source = DepSource::Git {
                        url: String::new(),
                        rev: (field == "rev").then_some(pin.clone()),
                        branch: (field == "branch").then_some(pin.clone()),
                        tag: (field == "tag").then_some(pin),
                    };
                }
            }
            _ => {}
        }
    }
}

/// The parts of a `Cargo.toml` this lint judges.
#[derive(Clone, Debug, Default)]
struct Manifest {
    name: Option<String>,
    version: Option<String>,
    version_inherited: bool,
    deps: Vec<ManifestDep>,
    dev_deps: Vec<ManifestDep>,
    workspace_deps: Vec<ManifestDep>,
    patches: Vec<ManifestDep>,
    workspace_version: Option<String>,
    members: Vec<String>,
    /// `[features]`: feature name -> what it switches on.
    features: BTreeMap<String, Vec<String>>,
    /// Entries this lint reads whose value it cannot: a TOML literal
    /// string (single quotes) in a field it judges. Refused by name.
    unreadable: Vec<String>,
}

/// Parse one dependency entry value: a version string, or an inline
/// table with `version`/`package`/`optional`/`workspace`/`path`/
/// `git`/`rev` keys.
fn parse_dep(key: &str, value: &str) -> ManifestDep {
    let value = value.trim();
    let mut dep = ManifestDep::new(key);
    if let Some(req) = unquote(value) {
        dep.req = Some(req);
        return dep;
    }
    let inner = value
        .strip_prefix('{')
        .and_then(|v| v.strip_suffix('}'))
        .unwrap_or(value);
    for part in split_top_level(inner) {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        dep.apply(k.trim(), v);
    }
    dep
}

/// Whether a section holds dependencies the nested locks resolve
/// (normal), dev-dependencies, or workspace-shared declarations.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DepKind {
    Normal,
    Dev,
    Workspace,
    Ignore,
}

/// Section path segments, split on dots outside single quotes
/// (`target.'cfg(...)'` keeps its quoted segment whole).
fn section_parts(section: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    for ch in section.chars() {
        if ch == '\'' {
            in_quote = !in_quote;
        } else if ch == '.' && !in_quote {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    parts.push(current);
    parts
}

/// Classify a section: its dependency kind, plus the dependency
/// name when the section is a `[dependencies.<name>]` table (also
/// under `workspace.` and `target.'cfg(...)'.` prefixes).
fn dep_section(section: &str) -> (DepKind, Option<String>) {
    let parts = section_parts(section);
    let pos = parts.iter().position(|part| {
        matches!(
            part.as_str(),
            "dependencies" | "build-dependencies" | "dev-dependencies"
        )
    });
    let Some(pos) = pos else {
        return (DepKind::Ignore, None);
    };
    if parts.len() > pos + 2 {
        return (DepKind::Ignore, None);
    }
    let kind = if parts[..pos].iter().any(|part| part == "workspace") {
        DepKind::Workspace
    } else if parts[pos] == "dev-dependencies" {
        DepKind::Dev
    } else {
        DepKind::Normal
    };
    let table_dep = (parts.len() == pos + 2).then(|| parts[pos + 1].clone());
    (kind, table_dep)
}

/// Whether a fragment holds a TOML literal string: a single quote
/// outside double quotes. This lint reads basic strings only.
fn has_literal_string(text: &str) -> bool {
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
        } else if ch == '\\' && in_string {
            escaped = true;
        } else if ch == '"' {
            in_string = !in_string;
        } else if ch == '\'' && !in_string {
            return true;
        }
    }
    false
}

/// Whether the judge reads the entry `key` of `section`: the package's
/// name and version, workspace members and version, features, and
/// every dependency or patch declaration. A value it cannot read there
/// is refused by name, never skipped.
fn judged_entry(section: &str, key: &str) -> bool {
    let parts = section_parts(section);
    match section {
        "package" => key == "name" || key.split('.').next().map(str::trim) == Some("version"),
        "workspace" => key == "members",
        "workspace.package" => key.split('.').next().map(str::trim) == Some("version"),
        "features" => true,
        _ => {
            parts.first().map(String::as_str) == Some("patch")
                || dep_section(section).0 != DepKind::Ignore
        }
    }
}

/// Parse a manifest text (same line-based TOML subset as the lock
/// parser; these manifests are hand- and machine-written in it).
/// Dependency declarations in every spelling Cargo allows here —
/// string, inline table, `[dependencies.<name>]` table, and dotted
/// keys — merge into one entry per declared key.
fn parse_manifest(text: &str) -> Manifest {
    let mut manifest = Manifest::default();
    let mut section = String::new();
    // Keyed by (section, declared key): the same dependency declared
    // for several targets stays several declarations (their
    // requirements all bind), while fragments of one declaration
    // (inline table, [dependencies.<name>] table, dotted keys in one
    // section) merge into one entry.
    let mut deps: BTreeMap<String, ManifestDep> = BTreeMap::new();
    let mut dev_deps: BTreeMap<String, ManifestDep> = BTreeMap::new();
    let mut workspace_deps: BTreeMap<String, ManifestDep> = BTreeMap::new();
    let mut patches: BTreeMap<String, ManifestDep> = BTreeMap::new();
    for entry in logical_entries(text) {
        let entry = entry.trim();
        if entry.starts_with('[') {
            section = entry
                .trim_matches(|c| c == '[' || c == ']')
                .trim()
                .to_string();
            continue;
        }
        let Some((key, value)) = entry.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if judged_entry(&section, key) && has_literal_string(entry) {
            manifest
                .unreadable
                .push(format!("[{section}] {}", entry.replace('\n', " ")));
            continue;
        }
        match section.as_str() {
            "features" => {
                manifest
                    .features
                    .insert(key.trim_matches('"').to_string(), quoted_strings(value));
            }
            "package" => match key {
                "name" => manifest.name = unquote(value),
                "version" => {
                    if value.trim().starts_with('{') {
                        manifest.version_inherited = parse_dep("version", value).inherited;
                    } else {
                        manifest.version = unquote(value);
                    }
                }
                // The dotted spelling of `version = { workspace = true }`.
                _ if key.split('.').map(str::trim).eq(["version", "workspace"]) => {
                    manifest.version_inherited = value.trim() == "true";
                }
                _ => {}
            },
            "workspace" if key == "members" => {
                manifest.members = quoted_strings(value);
            }
            "workspace.package" if key == "version" => {
                manifest.workspace_version = unquote(value);
            }
            _ => {
                // [patch.<registry>] / [patch.<registry>.<name>]:
                // source replacements a nested root may declare.
                let parts = section_parts(&section);
                if parts.first().map(String::as_str) == Some("patch") {
                    if let Some(dep_key) = parts.get(2) {
                        patches
                            .entry(format!("{section}\0{dep_key}"))
                            .or_insert_with(|| ManifestDep::new(dep_key))
                            .apply(key, value);
                    } else if let Some((dep_key, field)) = key.split_once('.') {
                        patches
                            .entry(format!("{section}\0{dep_key}"))
                            .or_insert_with(|| ManifestDep::new(dep_key))
                            .apply(field.trim(), value);
                    } else {
                        let parsed = parse_dep(key, value);
                        patches.insert(format!("{section}\0{}", parsed.key), parsed);
                    }
                    continue;
                }
                let (kind, table_dep) = dep_section(&section);
                let map = match kind {
                    DepKind::Normal => &mut deps,
                    DepKind::Dev => &mut dev_deps,
                    DepKind::Workspace => &mut workspace_deps,
                    DepKind::Ignore => continue,
                };
                if let Some(dep_key) = table_dep {
                    map.entry(format!("{section}\0{dep_key}"))
                        .or_insert_with(|| ManifestDep::new(&dep_key))
                        .apply(key, value);
                } else if let Some((dep_key, field)) = key.split_once('.') {
                    map.entry(format!("{section}\0{dep_key}"))
                        .or_insert_with(|| ManifestDep::new(dep_key))
                        .apply(field.trim(), value);
                } else {
                    let parsed = parse_dep(key, value);
                    map.insert(format!("{section}\0{}", parsed.key), parsed);
                }
            }
        }
    }
    manifest.deps = deps.into_values().collect();
    manifest.dev_deps = dev_deps.into_values().collect();
    manifest.workspace_deps = workspace_deps.into_values().collect();
    manifest.patches = patches.into_values().collect();
    manifest
}

/// `(major, minor, patch)` plus how many components were written.
fn parse_version(text: &str) -> Option<(u64, u64, u64, usize)> {
    let core = text.trim().split(['-', '+']).next()?;
    let mut nums = [0u64; 3];
    let mut specified = 0usize;
    for (idx, part) in core.split('.').enumerate() {
        if idx >= 3 || part == "*" || part.eq_ignore_ascii_case("x") {
            break;
        }
        nums[idx] = part.parse().ok()?;
        specified += 1;
    }
    if specified == 0 {
        return None;
    }
    Some((nums[0], nums[1], nums[2], specified))
}

/// Whether `version` satisfies a Cargo version requirement, or
/// `None` when the requirement is outside the supported grammar
/// (callers fail closed). Supports caret (the default), tilde,
/// exact, comparisons, wildcards, and comma conjunctions — every
/// form the judged manifests use, unit-tested below.
fn req_satisfied(req: &str, version: &str) -> Option<bool> {
    let v = parse_version(version)?;
    let vt = (v.0, v.1, v.2);
    for clause in req.split(',') {
        let clause = clause.trim();
        if clause.is_empty() || clause == "*" {
            continue;
        }
        let (op, rest) = ["^", "~", ">=", "<=", "=", ">", "<"]
            .iter()
            .find_map(|op| clause.strip_prefix(op).map(|rest| (*op, rest.trim())))
            .unwrap_or(("^", clause));
        if rest == "*" {
            continue;
        }
        let (major, minor, patch, specified) = parse_version(rest)?;
        let base = (major, minor, patch);
        // A trailing wildcard component behaves like the exact
        // range at the precision before it (1.* == =1, 1.0.* == =1.0).
        let wildcard = rest.split(['-', '+']).next().is_some_and(|core| {
            core.split('.')
                .any(|c| c == "*" || c.eq_ignore_ascii_case("x"))
        });
        let ok = match (op, wildcard) {
            ("=", _) | (_, true) => match specified {
                1 => vt >= base && vt < (major + 1, 0, 0),
                2 => vt >= base && vt < (major, minor + 1, 0),
                _ => vt == base,
            },
            (">=", _) => vt >= base,
            ("<=", _) => vt <= base,
            (">", _) => vt > base,
            ("<", _) => vt < base,
            ("~", _) => {
                vt >= base
                    && vt
                        < if specified <= 1 {
                            (major + 1, 0, 0)
                        } else {
                            (major, minor + 1, 0)
                        }
            }
            _ => {
                // Caret: the first non-zero component may not move.
                let upper = if major > 0 {
                    (major + 1, 0, 0)
                } else if specified >= 2 && minor > 0 {
                    (0, minor + 1, 0)
                } else if specified >= 3 {
                    (0, 0, patch + 1)
                } else if specified == 2 {
                    (0, 1, 0)
                } else {
                    (1, 0, 0)
                };
                vt >= base && vt < upper
            }
        };
        if !ok {
            return Some(false);
        }
    }
    Some(true)
}

/// A dependency after workspace inheritance is applied. The same
/// package declared for several targets keeps every requirement
/// (the locked version must satisfy all of them) and every
/// distinct declared source.
struct ResolvedDep {
    reqs: Vec<String>,
    optional: bool,
    sources: Vec<DepSource>,
}

/// Resolve a manifest's dependencies to `package -> ResolvedDep`,
/// applying workspace inheritance from `workspace` (the parsed
/// workspace-root manifest, when read). Dev-dependencies join only
/// with `include_dev` (the package is a member of the nested
/// workspace being judged, whose lock records member dev edges).
/// An inherited name the workspace does not declare resolves to a
/// sentinel requirement that satisfies nothing, so the fingerprint
/// below reports it instead of passing silently.
fn resolved_deps(
    manifest: &Manifest,
    workspace: Option<&Manifest>,
    include_dev: bool,
) -> BTreeMap<String, ResolvedDep> {
    let mut resolved: BTreeMap<String, ResolvedDep> = BTreeMap::new();
    let declared = manifest.deps.iter().chain(
        include_dev
            .then_some(manifest.dev_deps.iter())
            .into_iter()
            .flatten(),
    );
    for dep in declared {
        let shared = if dep.inherited {
            workspace.and_then(|ws| {
                ws.workspace_deps
                    .iter()
                    .find(|ws_dep| ws_dep.key == dep.key)
            })
        } else {
            None
        };
        let package = shared
            .map(|s| s.package.clone())
            .unwrap_or_else(|| dep.package.clone());
        let resolved_dep = match (dep.inherited, shared) {
            (true, Some(shared)) => ResolvedDep {
                reqs: dep
                    .req
                    .clone()
                    .or_else(|| shared.req.clone())
                    .into_iter()
                    .collect(),
                optional: dep.optional || shared.optional,
                sources: vec![if dep.source == DepSource::Registry {
                    shared.source.clone()
                } else {
                    dep.source.clone()
                }],
            },
            (true, None) => ResolvedDep {
                reqs: vec!["=0.0.0".to_string()],
                optional: dep.optional,
                sources: vec![dep.source.clone()],
            },
            _ => ResolvedDep {
                reqs: dep.req.clone().into_iter().collect(),
                optional: dep.optional,
                sources: vec![dep.source.clone()],
            },
        };
        let entry = resolved.entry(package).or_insert_with(|| ResolvedDep {
            reqs: Vec::new(),
            optional: true,
            sources: Vec::new(),
        });
        // A package declared for several targets is required if any
        // declaration is, and the locked version must satisfy every
        // declaration's requirement from one of its declared sources.
        entry.optional = entry.optional && resolved_dep.optional;
        for req in resolved_dep.reqs {
            if !entry.reqs.contains(&req) {
                entry.reqs.push(req);
            }
        }
        for source in resolved_dep.sources {
            if !entry.sources.contains(&source) {
                entry.sources.push(source);
            }
        }
    }
    resolved
}

/// One dependency declaration after workspace inheritance, as feature
/// resolution needs it: the key features name it by, the package it
/// resolves to, and what it switches on in that package.
struct DeclEdge {
    key: String,
    package: String,
    optional: bool,
    features: Vec<String>,
    default_features: bool,
}

/// Every declaration of a manifest (dev-dependencies with
/// `include_dev`), with workspace inheritance applied. An inherited
/// declaration takes the shared package and features plus its own
/// features; it keeps default features unless the shared declaration
/// turns them off and it does not turn them back on.
fn declared_edges(
    manifest: &Manifest,
    workspace: Option<&Manifest>,
    include_dev: bool,
) -> Vec<DeclEdge> {
    let declared = manifest.deps.iter().chain(
        include_dev
            .then_some(manifest.dev_deps.iter())
            .into_iter()
            .flatten(),
    );
    declared
        .map(|dep| {
            let shared = dep
                .inherited
                .then(|| {
                    workspace.and_then(|ws| ws.workspace_deps.iter().find(|s| s.key == dep.key))
                })
                .flatten();
            match shared {
                Some(shared) => DeclEdge {
                    key: dep.key.clone(),
                    package: shared.package.clone(),
                    optional: dep.optional || shared.optional,
                    features: shared
                        .features
                        .iter()
                        .chain(dep.features.iter())
                        .cloned()
                        .collect(),
                    default_features: shared.default_features.unwrap_or(true)
                        || dep.default_features == Some(true),
                },
                None => DeclEdge {
                    key: dep.key.clone(),
                    package: dep.package.clone(),
                    optional: dep.optional,
                    features: dep.features.clone(),
                    default_features: dep.default_features.unwrap_or(true),
                },
            }
        })
        .collect()
}

/// What switching features on in one package does: its enabled
/// features, the optional dependency keys they switch on, the features
/// they ask for in each dependency (by key), and any feature asked of
/// it that it does not declare.
#[derive(Default)]
struct Switched {
    features: BTreeSet<String>,
    keys: BTreeSet<String>,
    requests: BTreeMap<String, BTreeSet<String>>,
    unknown: BTreeSet<String>,
}

/// Close `requested` (or, for a workspace member, every feature: the
/// lockfile resolution switches all of a member's features on) through
/// the package's `[features]`: `dep:x` switches on optional `x`; `x/f`
/// switches on `x` when optional and asks `x` for `f`; a bare name is a
/// feature, or the implicit feature of an optional dependency no `dep:`
/// entry names. A weak `x?/f` keeps `x` off in a build, but Cargo's
/// dependency resolution, which writes the lock, still records `x` and
/// asks it for `f`, so here it counts like `x/f` (measured against
/// `cargo metadata --locked`). `default` is switched on only if
/// declared.
fn switch_on(
    manifest: &Manifest,
    edges: &[DeclEdge],
    requested: &BTreeSet<String>,
    all: bool,
) -> Switched {
    let optional: BTreeSet<&str> = edges
        .iter()
        .filter(|edge| edge.optional)
        .map(|edge| edge.key.as_str())
        .collect();
    let keys: BTreeSet<&str> = manifest
        .deps
        .iter()
        .chain(manifest.dev_deps.iter())
        .map(|dep| dep.key.as_str())
        .collect();
    let namespaced: BTreeSet<&str> = manifest
        .features
        .values()
        .flatten()
        .filter_map(|item| item.strip_prefix("dep:"))
        .collect();
    let mut out = Switched::default();
    let mut queue: Vec<String> = if all {
        out.keys.extend(optional.iter().map(|key| key.to_string()));
        manifest.features.keys().cloned().collect()
    } else {
        requested.iter().cloned().collect()
    };
    while let Some(feature) = queue.pop() {
        if out.features.contains(&feature) {
            continue;
        }
        if let Some(items) = manifest.features.get(&feature) {
            out.features.insert(feature);
            for item in items {
                if let Some(key) = item.strip_prefix("dep:") {
                    if optional.contains(key) {
                        out.keys.insert(key.to_string());
                    } else if !keys.contains(key) {
                        out.unknown.insert(item.clone());
                    }
                } else if let Some((key, wanted)) = item.split_once('/') {
                    let key = key.strip_suffix('?').unwrap_or(key);
                    if keys.contains(key) {
                        if optional.contains(key) {
                            out.keys.insert(key.to_string());
                        }
                        out.requests
                            .entry(key.to_string())
                            .or_default()
                            .insert(wanted.to_string());
                    } else {
                        out.unknown.insert(item.clone());
                    }
                } else {
                    queue.push(item.clone());
                }
            }
        } else if optional.contains(feature.as_str()) && !namespaced.contains(feature.as_str()) {
            out.keys.insert(feature.clone());
            out.features.insert(feature);
        } else if feature != "default" {
            out.unknown.insert(feature);
        }
    }
    out
}

/// Where a lock's path package is described: its manifest and tree
/// path, that manifest's workspace root (for inheritance), whether it
/// is a member of the lock's workspace (all features on, dev edges
/// recorded), and whether it is the pinned Reverie's.
struct PackageSource<'a> {
    path: String,
    manifest: &'a Manifest,
    workspace: Option<&'a Manifest>,
    member: bool,
    pinned: bool,
}

/// The features the lock's resolution switches on for each path
/// package, as Cargo's resolver unifies them: every feature of each
/// workspace member, plus, along every switched-on edge, the edge's
/// `features`, `default` unless the edge turns default features off,
/// and what the dependent's features ask of it; closed through each
/// package's `[features]` until nothing more switches on. Only path
/// packages can depend on path packages, so every input is a manifest
/// in `sources`.
fn switched_on_by_features(
    sources: &BTreeMap<String, PackageSource>,
) -> BTreeMap<String, (Switched, Vec<DeclEdge>)> {
    let mut requested: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let empty = BTreeSet::new();
    loop {
        let mut grew = false;
        let mut result = BTreeMap::new();
        for (name, source) in sources {
            let edges = declared_edges(source.manifest, source.workspace, source.member);
            let switched = switch_on(
                source.manifest,
                &edges,
                requested.get(name).unwrap_or(&empty),
                source.member,
            );
            for edge in &edges {
                if edge.optional && !switched.keys.contains(&edge.key) {
                    continue;
                }
                if !sources.contains_key(&edge.package) {
                    continue;
                }
                let mut wanted: BTreeSet<String> = edge.features.iter().cloned().collect();
                if edge.default_features {
                    wanted.insert("default".to_string());
                }
                if let Some(asked) = switched.requests.get(&edge.key) {
                    wanted.extend(asked.iter().cloned());
                }
                let entry = requested.entry(edge.package.clone()).or_default();
                for feature in wanted {
                    grew |= entry.insert(feature);
                }
            }
            result.insert(name.clone(), (switched, edges));
        }
        if !grew {
            return result;
        }
    }
}

/// The first entry a package's manifest, or the workspace root it
/// inherits from, holds that the judge cannot read.
fn unreadable_entry<'a>(source: &PackageSource<'a>) -> Option<&'a String> {
    source.manifest.unreadable.first().or_else(|| {
        source
            .workspace
            .and_then(|workspace| workspace.unreadable.first())
    })
}

/// The packages of the optional dependencies switched on for one
/// package.
fn switched_packages(switched: &Switched, edges: &[DeclEdge]) -> BTreeSet<String> {
    edges
        .iter()
        .filter(|edge| edge.optional && switched.keys.contains(&edge.key))
        .map(|edge| edge.package.clone())
        .collect()
}

/// Path packages of a lock that no workspace member reaches through the
/// lock's recorded edges: Cargo records only what the members' graph
/// reaches, so each is an entry no regeneration would keep.
fn unreachable_path_packages<'a>(
    lock: &'a Lockfile,
    members: &BTreeSet<&str>,
) -> Vec<&'a LockedPackage> {
    let mut seen = vec![false; lock.packages.len()];
    let mut stack: Vec<usize> = lock
        .packages
        .iter()
        .enumerate()
        .filter(|(_, pkg)| pkg.is_path() && members.contains(pkg.name.as_str()))
        .map(|(idx, _)| idx)
        .collect();
    while let Some(idx) = stack.pop() {
        if std::mem::replace(&mut seen[idx], true) {
            continue;
        }
        for dep in &lock.packages[idx].deps {
            for (next, pkg) in lock.packages.iter().enumerate() {
                let version_ok = dep.version.as_ref().is_none_or(|v| v == &pkg.version);
                if pkg.name == dep.name && version_ok && !seen[next] {
                    stack.push(next);
                }
            }
        }
    }
    lock.packages
        .iter()
        .enumerate()
        .filter(|(idx, pkg)| pkg.is_path() && !seen[*idx])
        .map(|(_, pkg)| pkg)
        .collect()
}

/// Whether a declared source matches the lock's recorded source.
/// Git identity is URL plus pin exactly as written: Cargo records
/// the declared rev/branch/tag verbatim in the lock source query
/// (`?rev=<declared>#<commit>`), so each must EQUAL the lock's
/// parameter, absent matching only absent. Prefix agreement is not
/// identity (a short rev and the full commit it abbreviates are
/// different spellings the next regeneration rewrites), and the
/// resolved commit fragment is never a substitute for a pin.
fn source_matches(declared: &DepSource, locked: Option<&str>) -> bool {
    match (declared, locked) {
        (DepSource::Path, None) => true,
        (DepSource::Registry, Some(source)) => {
            source.starts_with("registry+") || source.starts_with("sparse+")
        }
        (
            DepSource::Git {
                url,
                rev,
                branch,
                tag,
            },
            Some(source),
        ) => {
            let Some(rest) = source.strip_prefix("git+") else {
                return false;
            };
            let (before_fragment, _commit) = match rest.split_once('#') {
                Some((head, frag)) => (head, Some(frag)),
                None => (rest, None),
            };
            let (locked_url, query) = match before_fragment.split_once('?') {
                Some((url, query)) => (url, Some(query)),
                None => (before_fragment, None),
            };
            let normalize = |u: &str| {
                u.trim()
                    .trim_end_matches('/')
                    .strip_suffix(".git")
                    .map(str::to_string)
                    .unwrap_or_else(|| u.trim().trim_end_matches('/').to_string())
            };
            if normalize(url) != normalize(locked_url) {
                return false;
            }
            let param = |name: &str| {
                query.and_then(|query| {
                    query
                        .split('&')
                        .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                })
            };
            if param("rev") != rev.as_deref() {
                return false;
            }
            if param("branch") != branch.as_deref() {
                return false;
            }
            if param("tag") != tag.as_deref() {
                return false;
            }
            true
        }
        _ => false,
    }
}

/// Compare one manifest against what a lock records for its package.
/// `Some(reason)` means regeneration would move that lock for this
/// package (or the comparison itself could not be made and fails
/// closed); `None` means the lock already matches. Dev-dependencies
/// count only with `include_dev`, set for members of the workspace the
/// lock belongs to, whose dev edges the lock does record.
///
/// Optional dependencies: with `switched_on`, the packages of the
/// optional dependencies the lock's resolution switches on for this
/// package (`switched_on_by_features`), the lock must record exactly
/// those besides the required ones. Without it (the co-change rule over
/// a changed set, which works out no feature set), a locked optional
/// edge is accepted and an unlocked one is not required; Tier 1 and
/// `--check-tree` judge those.
///
/// A missing package version is Cargo's 0.0.0, and a value this lint
/// cannot read (a TOML literal string in a judged field) is refused by
/// name.
fn fingerprint_mismatch(
    manifest: &Manifest,
    workspace: Option<&Manifest>,
    locked: &LockedPackage,
    lock: &Lockfile,
    include_dev: bool,
    patches: &[ManifestDep],
    switched_on: Option<&BTreeSet<String>>,
) -> Option<String> {
    fingerprint_mismatch_except(
        manifest,
        workspace,
        locked,
        lock,
        include_dev,
        patches,
        switched_on,
        &BTreeSet::new(),
    )
}

/// `fingerprint_mismatch`, leaving out the dependencies on the packages
/// in `except`, whether the manifest or the lock names them.
#[allow(clippy::too_many_arguments)]
fn fingerprint_mismatch_except(
    manifest: &Manifest,
    workspace: Option<&Manifest>,
    locked: &LockedPackage,
    lock: &Lockfile,
    include_dev: bool,
    patches: &[ManifestDep],
    switched_on: Option<&BTreeSet<String>>,
    except: &BTreeSet<String>,
) -> Option<String> {
    let unreadable = manifest
        .unreadable
        .first()
        .or_else(|| workspace.and_then(|ws| ws.unreadable.first()));
    if let Some(entry) = unreadable {
        return Some(format!(
            "cannot read `{entry}`: this lint reads basic (double-quoted) TOML strings only"
        ));
    }
    let version = if manifest.version_inherited {
        match workspace.and_then(|ws| ws.workspace_version.clone()) {
            Some(version) => version,
            None => {
                return Some(
                    "the package inherits its version, but its workspace root declares no \
                     [workspace.package] version"
                        .to_string(),
                );
            }
        }
    } else {
        manifest
            .version
            .clone()
            .unwrap_or_else(|| "0.0.0".to_string())
    };
    if version != locked.version {
        return Some(format!(
            "package version {version} != locked {}",
            locked.version
        ));
    }
    let mut resolved = resolved_deps(manifest, workspace, include_dev);
    resolved.retain(|package, _| !except.contains(package));
    let mut edges: Vec<&LockedDep> = locked
        .deps
        .iter()
        .filter(|dep| !except.contains(&dep.name))
        .collect();
    edges.sort_by(|a, b| a.name.cmp(&b.name));
    for edge in edges {
        let Some(declared) = resolved.get(&edge.name) else {
            return Some(format!(
                "locked dependency {} is no longer declared",
                edge.name
            ));
        };
        if declared.optional && switched_on.is_some_and(|on| !on.contains(&edge.name)) {
            return Some(format!(
                "locked dependency {} is optional, and no feature the lock's resolution \
                 switches on enables it",
                edge.name
            ));
        }
        // A [patch] in the nested root replaces this dependency's
        // source (and requirement, when it carries one) wholesale.
        let patch = patches.iter().find(|patch| patch.package == edge.name);
        let sources: Vec<DepSource> = match patch {
            Some(patch) => vec![patch.source.clone()],
            None => declared.sources.clone(),
        };
        let reqs: Vec<String> = match patch.and_then(|patch| patch.req.clone()) {
            Some(req) => vec![req],
            None if patch.is_some() => Vec::new(),
            None => declared.reqs.clone(),
        };
        // The edge passes when some locked candidate for it (the
        // annotated version, or any recorded version when the edge
        // carries none) matches a declared source and satisfies
        // every requirement. Cargo annotates the version whenever a
        // name resolves twice, so multi-candidate edges are a
        // robustness case, not an ambiguity to refuse.
        let candidates: Vec<&LockedPackage> = lock
            .packages
            .iter()
            .filter(|pkg| pkg.name == edge.name)
            .filter(|pkg| {
                edge.version
                    .as_ref()
                    .is_none_or(|version| version == &pkg.version)
            })
            .collect();
        if candidates.is_empty() {
            return Some(format!(
                "locked dependency {} has no package in the lock",
                edge.name
            ));
        }
        let mut first_reason: Option<String> = None;
        let mut edge_ok = false;
        for candidate in candidates {
            if !sources
                .iter()
                .any(|source| source_matches(source, candidate.source.as_deref()))
            {
                first_reason.get_or_insert_with(|| {
                    format!(
                        "source of {} no longer matches the lock ({:?})",
                        edge.name, candidate.source
                    )
                });
                continue;
            }
            let mut candidate_ok = true;
            for req in &reqs {
                match req_satisfied(req, &candidate.version) {
                    Some(true) => {}
                    Some(false) => {
                        first_reason.get_or_insert_with(|| {
                            format!(
                                "requirement {req:?} on {} excludes locked {}",
                                edge.name, candidate.version
                            )
                        });
                        candidate_ok = false;
                        break;
                    }
                    None => {
                        first_reason.get_or_insert_with(|| {
                            format!(
                                "requirement {req:?} on {} is outside the supported grammar",
                                edge.name
                            )
                        });
                        candidate_ok = false;
                        break;
                    }
                }
            }
            if candidate_ok {
                edge_ok = true;
                break;
            }
        }
        if !edge_ok {
            return first_reason
                .or_else(|| Some(format!("locked dependency {} does not match", edge.name)));
        }
    }
    let edge_names: BTreeSet<&str> = locked.deps.iter().map(|dep| dep.name.as_str()).collect();
    for (package, declared) in &resolved {
        if edge_names.contains(package.as_str()) {
            continue;
        }
        if !declared.optional {
            return Some(format!("new dependency {package} is not in the lock"));
        }
        if switched_on.is_some_and(|on| on.contains(package)) {
            return Some(format!(
                "optional dependency {package} is switched on by an enabled feature, but is \
                 not in the lock"
            ));
        }
    }
    None
}

/// Candidate on-disk paths for a normalized tree path, in either
/// tree shape (export checkout root, or fbsource root).
fn tree_candidates(repo: &Path, normalized: &str) -> Vec<PathBuf> {
    let fbsource = if normalized.starts_with("reverie/") || normalized == "reverie/Cargo.toml" {
        repo.join("fbcode/hermetic_infra").join(normalized)
    } else {
        repo.join("fbcode/hermetic_infra/hermit").join(normalized)
    };
    vec![repo.join(normalized), fbsource]
}

/// Read a normalized tree path from the checkout, if present.
fn read_tree_file(repo: &Path, normalized: &str) -> Option<String> {
    tree_candidates(repo, normalized)
        .iter()
        .find_map(|candidate| std::fs::read_to_string(candidate).ok())
}

/// Load one lockfile from the checkout, in either tree shape. A
/// missing or unreadable lockfile is a checker error, never an
/// empty resolution: judging co-ownership without the resolution it
/// is derived from would silently restore the hole this rule closes.
fn load_lock(repo: &Path, lock: &str) -> Result<Lockfile, String> {
    let candidates = tree_candidates(repo, lock);
    for candidate in &candidates {
        match std::fs::read_to_string(candidate) {
            Ok(text) => return Ok(parse_lockfile(&text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!("could not read {}: {error}", candidate.display()));
            }
        }
    }
    Err(format!(
        "lockfile {lock} not found (tried {} and {}); the lockfile \
         rules read its resolution from that lock",
        candidates[0].display(),
        candidates[1].display()
    ))
}

/// A JSON value of the two kinds the pin record holds.
#[derive(Debug, PartialEq, Eq)]
enum Json {
    Str(String),
    Obj(Vec<(String, Json)>),
}

/// Parse a JSON text made only of objects and strings: the pin record,
/// which Python's `json.dumps` writes. Any other value, a duplicate key,
/// a malformed escape, an unpaired surrogate, a raw control character or
/// trailing text fails closed, naming the byte offset. This lint stays
/// dependency-free, so this is its one JSON reader.
fn parse_json(text: &str) -> Result<Json, String> {
    let mut cursor = JsonCursor { text, pos: 0 };
    let value = cursor.value(0)?;
    cursor.skip_ws();
    if cursor.pos != text.len() {
        return Err(cursor.error("trailing text after the top-level value"));
    }
    Ok(value)
}

struct JsonCursor<'a> {
    text: &'a str,
    pos: usize,
}

impl JsonCursor<'_> {
    /// Objects nested deeper than this are refused, not recursed into.
    const MAX_DEPTH: usize = 16;

    fn error(&self, what: &str) -> String {
        format!(
            "not JSON of objects and strings: {what} at byte {}",
            self.pos
        )
    }

    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        self.skip_ws();
        match self.peek() {
            Some('"') => self.string().map(Json::Str),
            Some('{') if depth < Self::MAX_DEPTH => self.object(depth),
            Some('{') => Err(self.error("objects nested too deeply")),
            Some(_) => Err(self.error("a value other than an object or a string")),
            None => Err(self.error("unexpected end of text")),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, String> {
        self.bump();
        let mut entries: Vec<(String, Json)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some('}') {
            self.bump();
            return Ok(Json::Obj(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some('"') {
                return Err(self.error("expected a string key"));
            }
            let key = self.string()?;
            if entries.iter().any(|(seen, _)| *seen == key) {
                return Err(self.error(&format!("duplicate key {key:?}")));
            }
            self.skip_ws();
            if self.bump() != Some(':') {
                return Err(self.error("expected ':'"));
            }
            let value = self.value(depth + 1)?;
            entries.push((key, value));
            self.skip_ws();
            match self.bump() {
                Some(',') => {}
                Some('}') => return Ok(Json::Obj(entries)),
                _ => return Err(self.error("expected ',' or '}'")),
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self
            .text
            .get(self.pos..self.pos + 4)
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| self.error("malformed \\u escape"))?;
        self.pos += 4;
        u32::from_str_radix(digits, 16).map_err(|_| self.error("malformed \\u escape"))
    }

    fn string(&mut self) -> Result<String, String> {
        self.bump();
        let mut out = String::new();
        loop {
            let ch = match self.bump() {
                None => return Err(self.error("unterminated string")),
                Some('"') => return Ok(out),
                Some('\\') => match self.bump() {
                    Some('"') => '"',
                    Some('\\') => '\\',
                    Some('/') => '/',
                    Some('b') => '\u{8}',
                    Some('f') => '\u{c}',
                    Some('n') => '\n',
                    Some('r') => '\r',
                    Some('t') => '\t',
                    Some('u') => {
                        let unit = self.hex4()?;
                        let code = match unit {
                            0xD800..=0xDBFF => {
                                if !self.text[self.pos..].starts_with("\\u") {
                                    return Err(self.error("unpaired surrogate"));
                                }
                                self.pos += 2;
                                let low = self.hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(self.error("unpaired surrogate"));
                                }
                                0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00)
                            }
                            0xDC00..=0xDFFF => return Err(self.error("unpaired surrogate")),
                            _ => unit,
                        };
                        char::from_u32(code).ok_or_else(|| self.error("invalid code point"))?
                    }
                    _ => return Err(self.error("malformed escape")),
                },
                Some(ch) if (ch as u32) < 0x20 => {
                    return Err(self.error("raw control character in a string"));
                }
                Some(ch) => ch,
            };
            out.push(ch);
        }
    }
}

/// The manifests of the Reverie that Hermit's root lock and
/// `liteinst-runtime-build/Cargo.lock` record, keyed by tree path
/// (`reverie/<path in Reverie>`): the pin record's in fbsource, and the
/// tree's own `reverie/` in a Hermit checkout, where that is the pin.
struct PinnedReverie {
    /// Where the manifests came from, for messages.
    source: String,
    /// The pin the record names (`None` for the tree's own reverie/).
    pin: Option<String>,
    manifests: BTreeMap<String, Manifest>,
}

impl PinnedReverie {
    /// From the pin record's `manifests` object (path in Reverie ->
    /// verbatim text). A record without it, an empty one, a text that
    /// is not a string, or a key that is not a relative `Cargo.toml`
    /// path fails closed: the record is generated, never edited, so any
    /// of these means it is stale or damaged.
    fn from_record(text: &str) -> Result<Self, String> {
        let Json::Obj(fields) = parse_json(text)? else {
            return Err("its top-level value is not an object".to_string());
        };
        let Some((_, manifests)) = fields.iter().find(|(key, _)| key == "manifests") else {
            return Err("it has no \"manifests\" field; regenerate it with \
                 `fb-only/check-pinned-reverie-crates.py --write-record <pin>`"
                .to_string());
        };
        let Json::Obj(entries) = manifests else {
            return Err("its \"manifests\" field is not an object".to_string());
        };
        if entries.is_empty() {
            return Err("its \"manifests\" field is empty".to_string());
        }
        let mut parsed = BTreeMap::new();
        let mut named: BTreeMap<String, String> = BTreeMap::new();
        for (rel, text) in entries {
            let Json::Str(text) = text else {
                return Err(format!("manifests entry {rel:?} is not a string"));
            };
            let relative = (rel == "Cargo.toml" || rel.ends_with("/Cargo.toml"))
                && !rel
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..");
            if !relative {
                return Err(format!(
                    "manifests key {rel:?} is not a relative Cargo.toml path"
                ));
            }
            let manifest = parse_manifest(text);
            let first = manifest
                .name
                .clone()
                .and_then(|name| named.insert(name, rel.clone()));
            if let Some(first) = first {
                return Err(format!(
                    "package {} is named by more than one manifest ({first}, {rel})",
                    manifest.name.as_deref().unwrap_or_default()
                ));
            }
            parsed.insert(format!("reverie/{rel}"), manifest);
        }
        let pin = fields
            .iter()
            .find_map(|(key, value)| match (key.as_str(), value) {
                ("pin", Json::Str(pin)) => Some(pin.clone()),
                _ => None,
            });
        let Some(pin) = pin.filter(|pin| is_commit(pin)) else {
            return Err("its \"pin\" field is missing or not a 40-hex commit".to_string());
        };
        Ok(PinnedReverie {
            source: format!("the pin record {PIN_RECORD}"),
            pin: Some(pin),
            manifests: parsed,
        })
    }

    /// From the tree's own `reverie/` manifests (a Hermit checkout).
    fn from_tree(
        manifests: &[(String, Manifest, String)],
        roots: &BTreeMap<String, Manifest>,
    ) -> Self {
        let tree = manifests
            .iter()
            .map(|(path, manifest, _root)| (path, manifest))
            .chain(roots.iter());
        let mut parsed = BTreeMap::new();
        for (path, manifest) in tree {
            if path.starts_with("reverie/") {
                parsed
                    .entry(path.clone())
                    .or_insert_with(|| manifest.clone());
            }
        }
        PinnedReverie {
            source: "the tree's reverie/".to_string(),
            pin: None,
            manifests: parsed,
        }
    }

    /// The one manifest whose `[package]` is `name`, with its tree path.
    fn package(&self, name: &str) -> Result<(&str, &Manifest), String> {
        let mut named = self
            .manifests
            .iter()
            .filter(|(_path, manifest)| manifest.name.as_deref() == Some(name));
        match (named.next(), named.next()) {
            (Some((path, manifest)), None) => Ok((path.as_str(), manifest)),
            (None, _) => Err(format!(
                "is not a package of the pinned Reverie ({})",
                self.source
            )),
            (Some((first, _)), Some((second, _))) => Err(format!(
                "is named by more than one manifest of the pinned Reverie ({first}, {second}; {})",
                self.source
            )),
        }
    }
}

/// The workspace-root manifest (normalized path) a manifest inherits
/// shared declarations from.
fn workspace_root_of(normalized: &str) -> &'static str {
    let path = normalized.strip_prefix("hermit/").unwrap_or(normalized);
    if path.starts_with("liteinst-runtime-build/") {
        "liteinst-runtime-build/Cargo.toml"
    } else if path.starts_with("reverie/reverie-liteinst/extract-harness/") {
        "reverie/reverie-liteinst/extract-harness/Cargo.toml"
    } else if path.starts_with("reverie/") || path == "reverie/Cargo.toml" {
        "reverie/Cargo.toml"
    } else {
        "Cargo.toml"
    }
}

/// Package name for a manifest: the parsed `[package] name` when the
/// file can be read, else the directory convention (a deleted
/// manifest still names its package this way).
fn package_of(normalized: &str, text: Option<&str>) -> Option<String> {
    text.and_then(|text| parse_manifest(text).name)
        .or_else(|| manifest_package(normalized))
}

/// True when the changed set contains the given owning lockfile, in
/// either tree shape.
fn lock_changed(changed: &BTreeSet<String>, lock: &str) -> bool {
    changed.iter().any(|path| {
        let normalized = normalize_path(path);
        let peeled = normalized.strip_prefix("hermit/").unwrap_or(&normalized);
        peeled == lock
    })
}

/// The workspace-root manifest of a lock, normalized.
fn lock_root_manifest(lock: &str) -> &'static str {
    match lock {
        REVERIE_LOCK => "reverie/Cargo.toml",
        LITEINST_LOCK => "liteinst-runtime-build/Cargo.toml",
        EXTRACT_LOCK => "reverie/reverie-liteinst/extract-harness/Cargo.toml",
        _ => "Cargo.toml",
    }
}

/// Whether the manifest at `normalized` is a member of the nested
/// workspace `lock_path` belongs to (its dev edges are recorded).
fn is_nested_member(normalized: &str, lock_path: &str) -> bool {
    workspace_root_of(normalized) == lock_root_manifest(lock_path)
}

/// `[patch]` declarations of a nested workspace root (empty when
/// its manifest cannot be read; the judged manifest comparison
/// then proceeds unpatched, as before patches were judged).
fn nested_patches(lock_path: &str, read: &dyn Fn(&str) -> Option<String>) -> Vec<ManifestDep> {
    read(lock_root_manifest(lock_path))
        .map(|text| parse_manifest(&text).patches)
        .unwrap_or_default()
}

/// Whether one manifest (changed, at `normalized`) stales a nested
/// lock: its package is in that resolution and the manifest no
/// longer matches what the lock records for it. An unreadable
/// (deleted) manifest for a recorded package counts as stale.
fn nested_stale_for_manifest(
    normalized: &str,
    lock_path: &str,
    lock: &Lockfile,
    read: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let text = read(normalized);
    let Some(package) = package_of(normalized, text.as_deref()) else {
        return false;
    };
    let Some(locked) = lock.path_package(&package) else {
        return false;
    };
    let Some(text) = text else {
        return true;
    };
    let manifest = parse_manifest(&text);
    let workspace = read(workspace_root_of(normalized)).map(|t| parse_manifest(&t));
    fingerprint_mismatch(
        &manifest,
        workspace.as_ref(),
        locked,
        lock,
        is_nested_member(normalized, lock_path),
        &nested_patches(lock_path, read),
        None,
    )
    .is_some()
}

/// Normalized member manifest paths of a workspace root, from its
/// `[workspace] members` (literal entries only; `None` when a glob
/// member cannot be enumerated without the filesystem listing this
/// lint does not do — callers fail closed).
fn member_manifests(root: &str, root_manifest: &Manifest) -> Option<Vec<String>> {
    let prefix = match root.rfind('/') {
        Some(idx) => &root[..idx + 1],
        None => "",
    };
    let mut paths = Vec::new();
    if root_manifest.name.is_some() {
        paths.push(root.to_string());
    }
    for member in &root_manifest.members {
        if member.contains('*') {
            return None;
        }
        if member == "." {
            paths.push(root.to_string());
        } else {
            paths.push(format!("{prefix}{member}/Cargo.toml"));
        }
    }
    paths.sort();
    paths.dedup();
    Some(paths)
}

/// Whether a workspace-root edit stales a nested lock: re-check
/// every member package in that resolution, since members inherit
/// the shared declarations the root edit may have moved.
fn root_stales_nested(
    root: &str,
    lock_path: &str,
    lock: &Lockfile,
    read: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let Some(root_text) = read(root) else {
        return true;
    };
    let root_manifest = parse_manifest(&root_text);
    let Some(members) = member_manifests(root, &root_manifest) else {
        return true;
    };
    for member in members {
        let text = read(&member);
        let Some(package) = package_of(&member, text.as_deref()) else {
            continue;
        };
        let Some(locked) = lock.path_package(&package) else {
            continue;
        };
        let Some(text) = text else {
            return true;
        };
        let manifest = parse_manifest(&text);
        if fingerprint_mismatch(
            &manifest,
            Some(&root_manifest),
            locked,
            lock,
            is_nested_member(&member, lock_path),
            &nested_patches(lock_path, read),
            None,
        )
        .is_some()
        {
            return true;
        }
    }
    false
}

/// Whether a `[patch]` table stales a lock that records one of its
/// packages. Member fingerprints already judge patched direct
/// dependencies; this covers a patched transitive package, which no
/// member edge names. A patch for a package the lock doesn't record
/// changes no resolution, so it requires nothing.
fn patch_stales_lock(patches: &[ManifestDep], lock: &Lockfile) -> bool {
    patches.iter().any(|patch| {
        let candidates: Vec<&LockedPackage> = lock
            .packages
            .iter()
            .filter(|pkg| pkg.name == patch.package)
            .collect();
        !candidates.is_empty()
            && !candidates.iter().any(|candidate| {
                source_matches(&patch.source, candidate.source.as_deref())
                    && patch
                        .req
                        .as_deref()
                        .is_none_or(|req| req_satisfied(req, &candidate.version) == Some(true))
            })
    })
}

/// Whether one changed manifest stales its owning lock, judged by the
/// same resolved-edge fingerprint as the nested locks. The invariant
/// doesn't care which edit arrived: a lock is required when the
/// fingerprint shows
/// it no longer matches the manifests it records, so an edit the lock
/// can't record (a comment, a license, an unused workspace entry, a
/// fixture outside the resolution) requires nothing, and every
/// refusal has a regeneration that moves the lock.
///
/// Membership comes from the root's own `[workspace] members`, never
/// from a list here. A member must be recorded under its current
/// name and match its fingerprint, dev edges included, since the
/// owning lock records them. A root edit re-judges every member the
/// same way, plus the root's patches and the lock's reachability, so
/// a new member, a moved inherited declaration and an orphaned path
/// package all fire. A manifest that's neither the root nor a member
/// is judged only when the lock records its package as a path
/// package; one the lock doesn't record isn't an input of that
/// resolution at all.
///
/// Anything the judge can't read fails closed: a missing root, glob
/// members it can't enumerate, a deleted member manifest, and the
/// unreadable entries `fingerprint_mismatch` already refuses by name.
fn owning_stale_for_manifest(
    normalized: &str,
    lock_path: &str,
    lock: &Lockfile,
    read: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let normalized = normalized.strip_prefix("hermit/").unwrap_or(normalized);
    let root = lock_root_manifest(lock_path);
    let Some(root_text) = read(root) else {
        return true;
    };
    let root_manifest = parse_manifest(&root_text);
    let Some(members) = member_manifests(root, &root_manifest) else {
        return true;
    };
    let matched_member = |member: &str| -> Option<String> {
        // `None` names no package at all, which the caller treats as
        // stale: a member the judge can't name can't be matched.
        let text = read(member)?;
        let package = package_of(member, Some(&text))?;
        let locked = lock.path_package(&package)?;
        fingerprint_mismatch(
            &parse_manifest(&text),
            Some(&root_manifest),
            locked,
            lock,
            true,
            &root_manifest.patches,
            None,
        )
        .is_none()
        .then_some(package)
    };
    if normalized == root {
        let mut names = BTreeSet::new();
        for member in &members {
            let Some(package) = matched_member(member) else {
                return true;
            };
            names.insert(package);
        }
        let member_names: BTreeSet<&str> = names.iter().map(String::as_str).collect();
        return patch_stales_lock(&root_manifest.patches, lock)
            || !unreachable_path_packages(lock, &member_names).is_empty();
    }
    if members.iter().any(|member| member == normalized) {
        return matched_member(normalized).is_none();
    }
    let text = read(normalized);
    let Some(package) = package_of(normalized, text.as_deref()) else {
        return false;
    };
    let Some(locked) = lock.path_package(&package) else {
        return false;
    };
    let Some(text) = text else {
        return true;
    };
    let workspace = read(workspace_root_of(normalized)).map(|t| parse_manifest(&t));
    fingerprint_mismatch(
        &parse_manifest(&text),
        workspace.as_ref(),
        locked,
        lock,
        false,
        &root_manifest.patches,
        None,
    )
    .is_some()
}

/// Apply the co-change rule to a changed-path set. Returns the list of
/// `(manifest, required lock)` violations, sorted for stable output.
/// A manifest missing two required locks appears twice, once per lock,
/// so the remedy names every lockfile to regenerate.
fn violations(
    reverie: ReverieSource,
    changed: &BTreeSet<String>,
    locks: &[(&'static str, &Lockfile)],
    read: &dyn Fn(&str) -> Option<String>,
) -> Vec<(String, &'static str)> {
    let nested: Vec<(&'static str, &Lockfile)> = locks
        .iter()
        .copied()
        .filter(|(lock_path, _)| NESTED_LOCKS.contains(lock_path))
        .collect();
    let nested = nested.as_slice();
    let mut found = Vec::new();
    for path in changed {
        let normalized = normalize_path(path);
        let Some(owner) = owning_lock(&normalized) else {
            continue;
        };
        // The owning lock gets the fingerprint the nested locks
        // already had. A lock the caller didn't supply can't be
        // judged, so it stays required: a missing input never
        // reads as a matching one.
        if !lock_changed(changed, owner)
            && locks
                .iter()
                .find(|(lock_path, _)| *lock_path == owner)
                .is_none_or(|(_, lock)| owning_stale_for_manifest(&normalized, owner, lock, read))
        {
            found.push((normalized.clone(), owner));
        }
        for (lock_path, lock) in nested {
            if *lock_path == owner
                || lock_changed(changed, lock_path)
                || !is_nested_input(reverie, lock_path, &normalized)
            {
                continue;
            }
            if nested_stale_for_manifest(&normalized, lock_path, lock, read) {
                found.push((normalized.clone(), lock_path));
            }
        }
    }
    for root in ["Cargo.toml", "reverie/Cargo.toml"] {
        let root_changed = changed.iter().any(|path| normalize_path(path) == root);
        if !root_changed {
            continue;
        }
        for (lock_path, lock) in nested {
            if !lock_changed(changed, lock_path)
                && is_nested_input(reverie, lock_path, root)
                && root_stales_nested(root, lock_path, lock, read)
            {
                found.push((root.to_string(), lock_path));
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// Every manifest in the tree a nested lock can resolve, as
/// `(normalized path, parsed manifest, workspace root)` — the
/// enumeration `--check-tree` fingerprints. Missing member
/// manifests and glob members are checker errors: a snapshot that
/// cannot name its inputs must fail loud, not scan less.
fn tree_manifests(
    read: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<(String, Manifest, String)>, String> {
    let roots = [
        "Cargo.toml",
        "reverie/Cargo.toml",
        "liteinst-runtime-build/Cargo.toml",
        "reverie/reverie-liteinst/extract-harness/Cargo.toml",
    ];
    let mut out = Vec::new();
    for root in roots {
        let Some(text) = read(root) else {
            return Err(format!("workspace root manifest not found: {root}"));
        };
        let root_manifest = parse_manifest(&text);
        let Some(members) = member_manifests(root, &root_manifest) else {
            return Err(format!(
                "workspace root {root} declares glob members this lint cannot enumerate"
            ));
        };
        for member in members {
            if member == root {
                out.push((member, root_manifest.clone(), root.to_string()));
                continue;
            }
            let Some(member_text) = read(&member) else {
                return Err(format!(
                    "workspace member manifest not found: {member} (from {root})"
                ));
            };
            out.push((member, parse_manifest(&member_text), root.to_string()));
        }
    }
    Ok(out)
}

/// Whether `text` is a full 40-hex commit id.
fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The pin `reverie.submodule.txt` names: its `Subproject commit <40 hex>`.
fn marker_pin(text: &str) -> Option<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("Subproject commit "))
        .map(str::trim)
        .find(|pin| is_commit(pin))
        .map(str::to_string)
}

/// Read a tree file that must exist, in either tree shape: a missing
/// file and an unreadable one (permissions, not UTF-8) fail closed, each
/// under its own name.
fn read_required(repo: &Path, normalized: &str) -> Result<String, String> {
    for candidate in tree_candidates(repo, normalized) {
        match std::fs::read_to_string(&candidate) {
            Ok(text) => return Ok(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "{normalized} unreadable at {}: {error}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!("{normalized} not found in the tree"))
}

/// The pinned Reverie for `--check-tree`. In a Hermit checkout it is the
/// tree's reverie/. With an in-tree Reverie it is the pin record, which
/// must name the pin `reverie.submodule.txt` names: the marker defines
/// the pin, and a record for another pin judges the locks against the
/// wrong manifests.
fn pinned_reverie(
    repo: &Path,
    reverie: ReverieSource,
    manifests: &[(String, Manifest, String)],
    roots: &BTreeMap<String, Manifest>,
) -> Result<PinnedReverie, String> {
    if reverie == ReverieSource::Pinned {
        return Ok(PinnedReverie::from_tree(manifests, roots));
    }
    let text = read_required(repo, PIN_RECORD).map_err(|error| {
        format!(
            "pin record: {error}; with --reverie-in-tree, the pinned Reverie's packages in \
             {HERMIT_LOCK} and {LITEINST_LOCK} are judged against the manifests it records"
        )
    })?;
    let record = PinnedReverie::from_record(&text)
        .map_err(|error| format!("pin record {PIN_RECORD} is unusable: {error}"))?;
    let marker_text = read_required(repo, PIN_MARKER)?;
    let marker = marker_pin(&marker_text)
        .ok_or_else(|| format!("{PIN_MARKER} has no `Subproject commit <40 hex>` line"))?;
    let recorded = record.pin.clone().unwrap_or_default();
    if recorded != marker {
        return Err(format!(
            "pin record {PIN_RECORD} names pin {recorded}, but {PIN_MARKER} names {marker}: \
             the record does not describe the pin. Regenerate it in the change that moves the \
             marker: `fb-only/check-pinned-reverie-crates.py --write-record {marker}`"
        ));
    }
    Ok(record)
}

/// What `--check-tree` found: every refusal, in judging order, and how
/// many path packages it judged against the tree's manifests and
/// against the pinned Reverie's.
struct TreeVerdict {
    /// Refusals that block: the tree's own manifests, and in a Hermit
    /// checkout the pinned Reverie too, since `reverie/` is the pin
    /// there and the locks must fit it.
    stale: Vec<String>,
    /// With an in-tree Reverie, what the locks don't fit about the pin.
    /// A note, never a refusal: a tree that needs a newer Reverie
    /// needs a pin bump, and blocking the diff that noticed doesn't
    /// get the bump done. `fb-only/open_source_build.sh` judges the
    /// pinned shape for real. A finding about the pin record itself
    /// isn't one of these: it blocks, because only the diff that moves
    /// the pin can cause it.
    bump_notes: Vec<String>,
    judged: usize,
    judged_pinned: usize,
    pinned_source: String,
}

impl TreeVerdict {
    /// File one finding: pinned findings in fbsource are the bump
    /// note, everything else blocks.
    fn record(&mut self, reverie: ReverieSource, pinned: bool, line: String) {
        if pinned && reverie == ReverieSource::InTree {
            self.bump_notes.push(line);
        } else {
            self.stale.push(line);
        }
    }
}

/// Judge every lockfile of the tree against the manifests of the
/// Reverie it records, with the fingerprint the co-change rule uses.
/// For each lock: every member of its workspace is recorded under its
/// current name (nested locks); every path package is reachable from
/// those members through the lock's edges; every path package has a
/// manifest (Hermit's root lock and `liteinst-runtime-build/Cargo.lock`
/// record the pinned Reverie, so each of their path packages that is
/// not a Hermit package must be one of the pin's); the features the
/// lock's resolution switches on are worked out over those manifests;
/// and each package's lock entry must match its manifest exactly, the
/// switched-on optional dependencies included. Every package is judged,
/// Hermit's own members in the root lock too, because `fb-only/ci.sh`
/// lets its copies of the locks follow the in-tree Reverie and so no
/// longer refuses a stale one. One refusal never hides another.
fn judge_tree(repo: &Path, reverie: ReverieSource) -> Result<TreeVerdict, String> {
    let read = |path: &str| read_tree_file(repo, path);
    let root_lock = load_lock(repo, HERMIT_LOCK)?;
    let nested: Vec<(&str, Lockfile)> = NESTED_LOCKS
        .iter()
        .map(|lock| Ok((*lock, load_lock(repo, lock)?)))
        .collect::<Result<_, String>>()?;
    let manifests = tree_manifests(&read)?;
    // Virtual workspace roots carry no [package], so they are not in
    // the manifest list; read them directly for inheritance.
    let roots: BTreeMap<String, Manifest> = [
        "Cargo.toml",
        "reverie/Cargo.toml",
        "liteinst-runtime-build/Cargo.toml",
        "reverie/reverie-liteinst/extract-harness/Cargo.toml",
    ]
    .iter()
    .filter_map(|root| read(root).map(|text| (root.to_string(), parse_manifest(&text))))
    .collect();
    let pinned = pinned_reverie(repo, reverie, &manifests, &roots)?;
    let by_package: BTreeMap<String, usize> = manifests
        .iter()
        .enumerate()
        .filter_map(|(idx, (_path, manifest, _root))| manifest.name.clone().map(|name| (name, idx)))
        .collect();
    let none = BTreeSet::new();
    // Every package name of either Reverie, the tree's and the pin's.
    let reverie_packages: BTreeSet<String> = manifests
        .iter()
        .map(|(path, manifest, _root)| (path, manifest))
        .chain(pinned.manifests.iter())
        .filter(|(path, _manifest)| path.starts_with("reverie/"))
        .filter_map(|(_path, manifest)| manifest.name.clone())
        .collect();
    eprintln!(
        "Scope: checking {} manifest(s) and {} pinned Reverie manifest(s) from {} against {} \
         lockfile(s).",
        manifests.len(),
        pinned.manifests.len(),
        pinned.source,
        nested.len() + 1
    );
    let mut verdict = TreeVerdict {
        stale: Vec::new(),
        bump_notes: Vec::new(),
        judged: 0,
        judged_pinned: 0,
        pinned_source: pinned.source.clone(),
    };
    let locks = std::iter::once((HERMIT_LOCK, &root_lock))
        .chain(nested.iter().map(|(path, lock)| (*path, lock)));
    for (lock_path, lock) in locks {
        let ws_root = lock_root_manifest(lock_path);
        let follows_pin = lock_path == HERMIT_LOCK || records_pinned_reverie(reverie, lock_path);
        let members: BTreeSet<&str> = manifests
            .iter()
            .filter(|(_path, _manifest, root)| root == ws_root)
            .filter_map(|(_path, manifest, _root)| manifest.name.as_deref())
            .collect();
        if lock_path != HERMIT_LOCK {
            // A fresh lock records every member of its workspace by its
            // current name; a renamed member is caught only here, since
            // the loops below walk the lock's names.
            for (path, manifest, root) in &manifests {
                let Some(name) = &manifest.name else {
                    continue;
                };
                if root == ws_root && lock.path_package(name).is_none() {
                    verdict.stale.push(format!(
                        "  {path}: workspace member {name} is not in {lock_path}"
                    ));
                }
            }
        }
        for pkg in unreachable_path_packages(lock, &members) {
            verdict.stale.push(format!(
                "  {} {} (in {lock_path}) is reachable from no workspace member through the \
                 lock's dependency edges, so Cargo would not record it",
                pkg.name, pkg.version
            ));
        }
        // Each path package's manifest.
        let mut sources: BTreeMap<String, PackageSource> = BTreeMap::new();
        for pkg in lock.packages.iter().filter(|pkg| pkg.is_path()) {
            let entry = by_package.get(&pkg.name).map(|idx| &manifests[*idx]);
            let from_pin = if lock_path == HERMIT_LOCK {
                !members.contains(pkg.name.as_str())
            } else {
                records_pinned_reverie(reverie, lock_path)
                    && entry.is_none_or(|(path, _, _)| !is_nested_input(reverie, lock_path, path))
            };
            let source = if from_pin {
                match pinned.package(&pkg.name) {
                    Ok((path, manifest)) => PackageSource {
                        path: path.to_string(),
                        manifest,
                        workspace: pinned.manifests.get(workspace_root_of(path)),
                        member: false,
                        pinned: true,
                    },
                    Err(reason) => {
                        verdict.record(
                            reverie,
                            true,
                            format!("  {} (in {lock_path}) {reason}", pkg.name),
                        );
                        continue;
                    }
                }
            } else {
                let Some((path, manifest, root)) = entry else {
                    verdict.stale.push(format!(
                        "  {} (in {lock_path}) has no manifest in the tree",
                        pkg.name
                    ));
                    continue;
                };
                PackageSource {
                    path: path.clone(),
                    manifest,
                    workspace: roots.get(root),
                    member: root == ws_root,
                    pinned: false,
                }
            };
            sources.insert(pkg.name.clone(), source);
        }
        let switched = switched_on_by_features(&sources);
        // A declaration the judge cannot read is dropped with its
        // features, so the feature sets worked out above may be short.
        // Each unreadable entry is refused by name below; while any
        // remains, this lock's optional edges are not judged, so no other
        // package is blamed for what the unreadable entry would switch on.
        let complete = !sources
            .values()
            .any(|source| unreadable_entry(source).is_some());
        let patches = roots
            .get(ws_root)
            .map(|root_manifest| root_manifest.patches.clone())
            .unwrap_or_default();
        for pkg in lock.packages.iter().filter(|pkg| pkg.is_path()) {
            let (Some(source), Some((on, edges))) =
                (sources.get(&pkg.name), switched.get(&pkg.name))
            else {
                continue;
            };
            let label = if source.pinned {
                format!("{} (in {lock_path}) vs pinned {}", pkg.name, source.path)
            } else {
                format!("{} vs {lock_path}", source.path)
            };
            // Every package that feeds the resolution, root members
            // included, is refused by name for a value it cannot read.
            if let Some(entry) = unreadable_entry(source) {
                verdict.stale.push(format!(
                    "  {label}: cannot read `{entry}`: this lint reads basic (double-quoted) \
                     TOML strings only"
                ));
                continue;
            }
            if !on.unknown.is_empty() {
                let unknown: Vec<&str> = on.unknown.iter().map(String::as_str).collect();
                verdict.record(
                    reverie,
                    source.pinned,
                    format!(
                        "  {label}: switches on or is asked for feature(s) it does not \
                         declare: {}",
                        unknown.join(", ")
                    ),
                );
            }
            if source.pinned {
                verdict.judged_pinned += 1;
            } else {
                verdict.judged += 1;
            }
            let enabled = complete.then(|| switched_packages(on, edges));
            let mismatch = |except: &BTreeSet<String>| {
                fingerprint_mismatch_except(
                    source.manifest,
                    source.workspace,
                    pkg,
                    lock,
                    source.member,
                    &patches,
                    enabled.as_ref(),
                    except,
                )
            };
            // A Hermit package's own edges to Reverie follow the pin too,
            // so they are judged apart: nothing else it gets wrong can
            // hide behind them, and they alone never block in fbsource.
            let apart = if follows_pin && !source.pinned {
                &reverie_packages
            } else {
                &none
            };
            if let Some(reason) = mismatch(apart) {
                verdict.record(reverie, source.pinned, format!("  {label}: {reason}"));
            } else if let Some(reason) = mismatch(&none) {
                verdict.record(reverie, true, format!("  {label}: {reason}"));
            }
        }
    }
    Ok(verdict)
}

/// `--check-tree`: refuse a tree whose lockfiles no longer match the
/// manifests they record (`judge_tree`). This is the fbsource contract
/// gate's mode: Buck supplies a declared snapshot instead of a changed
/// set. With an in-tree Reverie, the snapshot carries the pin record,
/// whose pinned manifests judge the pinned Reverie's packages as a
/// bump note only (`TreeVerdict::bump_notes`); the record itself must
/// still describe the pin, since a damaged record isn't a lagging
/// pin and nothing downstream can judge the pinned shape without it.
fn check_tree(repo: &Path, reverie: ReverieSource) -> Result<i32, String> {
    let verdict = judge_tree(repo, reverie)?;
    if !verdict.bump_notes.is_empty() {
        eprintln!(
            "NEEDS A PIN BUMP (not blocking): {} pinned-Reverie finding(s) in Hermit's \
             locks. This diff doesn't wait for the bump, but the open-source build stays \
             broken until the pin moves. fb-only/open_source_build.sh judges the pinned \
             shape:",
            verdict.bump_notes.len()
        );
        for line in &verdict.bump_notes {
            eprintln!("{line}");
        }
        eprintln!();
    }
    if verdict.stale.is_empty() {
        println!(
            "OK: {} ({} path packages judged against the tree's manifests, {} against the \
             pinned Reverie's from {}).",
            if verdict.bump_notes.is_empty() {
                "every lockfile matches its manifests"
            } else {
                "nothing blocks this diff, but the pin needs the bump named above"
            },
            verdict.judged,
            verdict.judged_pinned,
            verdict.pinned_source
        );
        return Ok(0);
    }
    loud_header("LOCKFILE STALE VS MANIFESTS - BLOCKED");
    for line in &verdict.stale {
        eprintln!("{line}");
    }
    eprintln!();
    eprintln!(
        "Regenerate the named lockfile(s) (`cargo metadata --format-version 1` \
         at that root) and include them. Tier 1 \
         (`cargo metadata --locked`) remains the full freshness proof."
    );
    if reverie == ReverieSource::Pinned {
        eprintln!(
            "A package judged against the pinned Reverie is resolved by the export from the \
             reverie submodule at the pin, so {HERMIT_LOCK} and {LITEINST_LOCK} are regenerated \
             on the export-shaped tree at the pin (docs/updating-reverie.md)."
        );
    }
    Ok(1)
}

/// A git command whose repository comes only from `-C`/discovery, never
/// from inherited GIT_DIR-style variables (hooks and rebase steps export
/// them, and they would silently point this lint at another repository).
fn git_command() -> Command {
    let mut command = Command::new("git");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    command
}

fn git_root() -> Result<PathBuf, String> {
    let output = git_command()
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|error| format!("could not run git rev-parse: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim(),
    ))
}

fn changed_from_git(repo: &PathBuf, base: &str) -> Result<BTreeSet<String>, String> {
    let output = git_command()
        .arg("-C")
        .arg(repo)
        .args(["diff", "--name-only", base])
        .output()
        .map_err(|error| format!("could not run git diff: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git diff --name-only {base} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn loud_header(title: &str) {
    eprintln!("======================================================================");
    eprintln!("CARGO LOCK CO-CHANGE LINT: {title}");
    eprintln!("======================================================================");
}

fn run_with_config(config: Config) -> Result<i32, String> {
    let repo = config.repo.clone().map_or_else(git_root, Ok)?;
    if config.check_tree {
        return check_tree(&repo, config.reverie);
    }
    let changed = if config.files_from_stdin {
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .map_err(|error| format!("could not read changed paths from stdin: {error}"))?;
        input
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        changed_from_git(&repo, config.base.as_deref().unwrap_or("HEAD"))?
    };
    let locks: Vec<(&str, Lockfile)> = ALL_LOCKS
        .iter()
        .map(|lock| Ok((*lock, load_lock(&repo, lock)?)))
        .collect::<Result<_, String>>()?;
    let locks: Vec<(&str, &Lockfile)> = locks.iter().map(|(path, lock)| (*path, lock)).collect();
    let read = |path: &str| read_tree_file(&repo, path);
    eprintln!(
        "Scope: checking {} changed path(s) for Cargo.toml/Cargo.lock co-change \
         ({} lockfile(s) judged by resolved-edge fingerprint).",
        changed.len(),
        locks.len()
    );

    let found = violations(config.reverie, &changed, &locks, &read);
    if found.is_empty() {
        println!("OK: no changed Cargo.toml leaves a lockfile stale without it.");
        return Ok(0);
    }
    loud_header("MANIFEST CHANGED WITHOUT ITS LOCKFILE - BLOCKED");
    for (manifest, lock) in &found {
        eprintln!("  {manifest} changed without {lock}");
    }
    eprintln!();
    eprintln!(
        "Regenerate and include the lockfile(s) above \
         (`cargo metadata --format-version 1` at that root). There is no \
         signal to attach instead: Tier 1 (pre.cargo_lock) proves freshness \
         on every run. Every lock above was judged by resolved-edge \
         fingerprint, so each named regeneration moves that lock."
    );
    Ok(1)
}

fn run() -> Result<i32, String> {
    run_with_config(parse_args()?)
}

fn main() {
    rust_script_prelude::init();
    match run() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            loud_header("CHECKER ERROR - BLOCKED");
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    fn packages(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn no_files(_path: &str) -> Option<String> {
        None
    }

    fn reader(files: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'static {
        let map: BTreeMap<String, String> = files
            .iter()
            .map(|(path, text)| (path.to_string(), text.to_string()))
            .collect();
        move |path: &str| map.get(path).cloned()
    }

    /// The co-change rule as a Hermit checkout runs it, where
    /// `reverie/` is the submodule at Hermit's pin. Tests that judge
    /// an fbsource tree call `super::violations` with
    /// `ReverieSource::InTree`.
    fn violations(
        changed: &BTreeSet<String>,
        nested: &[(&'static str, &Lockfile)],
        read: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<(String, &'static str)> {
        super::violations(ReverieSource::Pinned, changed, nested, read)
    }

    /// A nested resolution containing none of the changed packages,
    /// so only the single-owner rule can fire: the pre-co-owner
    /// behavior, kept as the baseline the co-owner tests extend.
    fn no_overlap() -> Lockfile {
        parse_lockfile(
            "version = 4\n\n[[package]]\nname = \"some-unrelated-crate\"\nversion = \"0.0.0\"\n",
        )
    }

    #[test]
    fn manifest_only_change_is_refused_for_each_root() {
        let lock = no_overlap();
        let nested = [(LITEINST_LOCK, &lock)];
        assert_eq!(
            violations(&changed(&["detcore/Cargo.toml"]), &nested, &no_files),
            [("detcore/Cargo.toml".to_string(), HERMIT_LOCK)]
        );
        assert_eq!(
            violations(
                &changed(&["reverie/reverie/Cargo.toml"]),
                &nested,
                &no_files
            ),
            [("reverie/reverie/Cargo.toml".to_string(), REVERIE_LOCK)]
        );
        assert_eq!(
            violations(
                &changed(&["liteinst-runtime-build/runtime/Cargo.toml"]),
                &nested,
                &no_files
            ),
            [(
                "liteinst-runtime-build/runtime/Cargo.toml".to_string(),
                LITEINST_LOCK
            )]
        );
        assert_eq!(
            violations(
                &changed(&["reverie/reverie-liteinst/extract-harness/Cargo.toml"]),
                &nested,
                &no_files
            ),
            [(
                "reverie/reverie-liteinst/extract-harness/Cargo.toml".to_string(),
                EXTRACT_LOCK
            )]
        );
    }

    #[test]
    fn manifest_with_owning_lock_passes_and_lock_only_passes() {
        let lock = no_overlap();
        let nested = [(LITEINST_LOCK, &lock)];
        assert!(
            violations(
                &changed(&["detcore/Cargo.toml", "Cargo.lock"]),
                &nested,
                &no_files
            )
            .is_empty()
        );
        assert!(
            violations(
                &changed(&["reverie/reverie/Cargo.toml", "reverie/Cargo.lock"]),
                &nested,
                &no_files
            )
            .is_empty()
        );
        assert!(
            violations(
                &changed(&[
                    "liteinst-runtime-build/Cargo.toml",
                    "liteinst-runtime-build/Cargo.lock",
                ]),
                &nested,
                &no_files
            )
            .is_empty()
        );
        assert!(violations(&changed(&["Cargo.lock"]), &nested, &no_files).is_empty());
        assert!(violations(&changed(&["docs/Users.md"]), &nested, &no_files).is_empty());
        assert!(violations(&changed(&[]), &nested, &no_files).is_empty());
    }

    #[test]
    fn wrong_roots_lock_does_not_satisfy_the_rule() {
        // The Hermit root lock moving does not cover a Reverie manifest:
        // each root's lock is resolved independently.
        let lock = no_overlap();
        let nested = [(LITEINST_LOCK, &lock)];
        assert_eq!(
            violations(
                &changed(&["reverie/reverie-ptrace/Cargo.toml", "Cargo.lock"]),
                &nested,
                &no_files
            )
            .len(),
            1
        );
    }

    #[test]
    fn fbsource_path_shapes_map_to_the_same_roots() {
        let lock = no_overlap();
        let nested = [(LITEINST_LOCK, &lock)];
        assert_eq!(
            violations(
                &changed(&["fbcode/hermetic_infra/hermit/detcore/Cargo.toml"]),
                &nested,
                &no_files
            ),
            [("detcore/Cargo.toml".to_string(), HERMIT_LOCK)]
        );
        assert!(
            violations(
                &changed(&[
                    "fbcode/hermetic_infra/reverie/reverie/Cargo.toml",
                    "fbcode/hermetic_infra/reverie/Cargo.lock",
                ]),
                &nested,
                &no_files
            )
            .is_empty()
        );
        assert!(
            violations(
                &changed(&[
                    "fbcode/hermetic_infra/hermit/liteinst-runtime-build/Cargo.toml",
                    "fbcode/hermetic_infra/hermit/liteinst-runtime-build/Cargo.lock",
                ]),
                &nested,
                &no_files
            )
            .is_empty()
        );
    }

    /// The nested resolution before the 2026-11-16 break, reduced to
    /// the packages these tests judge.
    const NESTED_LOCK_TEXT: &str = "\
version = 4\n\
\n\
[[package]]\n\
name = \"detcore-model\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"libc\",\n\
 \"reverie-core\",\n\
 \"reverie-procfs\",\n\
 \"reverie-syscalls\",\n\
 \"serde\",\n\
]\n\
\n\
[[package]]\n\
name = \"libc\"\n\
version = \"0.2.186\"\n\
source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
\n\
[[package]]\n\
name = \"reverie-core\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"libc\",\n\
 \"reverie-syscalls\",\n\
]\n\
\n\
[[package]]\n\
name = \"reverie-inguest\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"libc\",\n\
 \"reverie-syscalls\",\n\
 \"syscalls\",\n\
]\n\
\n\
[[package]]\n\
name = \"reverie-procfs\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"libc\",\n\
 \"serde\",\n\
]\n\
\n\
[[package]]\n\
name = \"reverie-syscalls\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"libc\",\n\
]\n\
\n\
[[package]]\n\
name = \"serde\"\n\
version = \"1.0.219\"\n\
source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
\n\
[[package]]\n\
name = \"syscalls\"\n\
version = \"0.8.1\"\n\
source = \"registry+https://github.com/rust-lang/crates.io-index\"\n";

    const HERMIT_ROOT_TEXT: &str = "\
[workspace]\n\
members = [\"detcore-model\"]\n\
\n\
[workspace.dependencies]\n\
reverie-core = { path = \"reverie/reverie\", version = \"0.5.7\" }\n\
reverie-proc-grammar = { path = \"reverie/reverie-proc-grammar\", version = \"0.5.7\" }\n\
reverie-procfs = { path = \"reverie/reverie-procfs\", version = \"0.5.7\" }\n\
reverie-syscalls = { path = \"reverie/reverie-syscalls\", version = \"0.5.7\" }\n";

    /// Red twin replaying the 2026-11-16 trunk break: reverie-procfs
    /// gained a reverie-proc-grammar dependency, both root locks
    /// moved, the nested lock did not. The single-owner rule passes
    /// that set; the fingerprint rule must refuse it by name, and
    /// pass it once the nested lock is included.
    #[test]
    fn liteinst_closure_manifest_also_requires_nested_lock() {
        let lock = parse_lockfile(NESTED_LOCK_TEXT);
        let nested = [(LITEINST_LOCK, &lock)];
        let read = reader(&[
            (
                "reverie/reverie-procfs/Cargo.toml",
                "[package]\nname = \"reverie-procfs\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n\
                 reverie-proc-grammar = { version = \"0.5.7\", path = \"../reverie-proc-grammar\" }\n\
                 serde = { version = \"1.0.219\", features = [\"derive\"] }\n",
            ),
            (
                "detcore-model/Cargo.toml",
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n\
                 reverie-core = { workspace = true }\n\
                 reverie-proc-grammar = { workspace = true }\n\
                 reverie-syscalls = { workspace = true }\n\
                 serde = { version = \"1.0.219\", features = [\"derive\"] }\n",
            ),
            ("Cargo.toml", HERMIT_ROOT_TEXT),
            (
                "reverie/reverie/Cargo.toml",
                "[package]\nname = \"reverie-core\"\nversion = \"0.5.8\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n\
                 reverie-syscalls = { version = \"0.5.7\", path = \"../reverie-syscalls\" }\n",
            ),
        ]);
        let break_shape = changed(&[
            "fbcode/hermetic_infra/hermit/Cargo.lock",
            "fbcode/hermetic_infra/reverie/Cargo.lock",
            "fbcode/hermetic_infra/reverie/reverie-procfs/Cargo.toml",
        ]);
        assert_eq!(
            violations(&break_shape, &nested, &read),
            [(
                "reverie/reverie-procfs/Cargo.toml".to_string(),
                LITEINST_LOCK
            )]
        );
        let mut fixed = break_shape.clone();
        fixed.insert("fbcode/hermetic_infra/hermit/liteinst-runtime-build/Cargo.lock".to_string());
        assert!(
            violations(&fixed, &nested, &read).is_empty(),
            "nested lock included must satisfy the co-owner rule"
        );
        // Same shape from the Hermit side: detcore-model swapped its
        // procfs edge for grammar, which the nested lock lacks.
        assert_eq!(
            violations(
                &changed(&["detcore-model/Cargo.toml", "Cargo.lock"]),
                &nested,
                &read
            ),
            [("detcore-model/Cargo.toml".to_string(), LITEINST_LOCK)]
        );
        // The directory/package exception still maps into the closure
        // (here by a version bump the lock does not record).
        assert_eq!(
            violations(
                &changed(&["reverie/reverie/Cargo.toml", "reverie/Cargo.lock"]),
                &nested,
                &read
            ),
            [("reverie/reverie/Cargo.toml".to_string(), LITEINST_LOCK)]
        );
        // A Reverie package outside the nested resolution does not
        // pull the nested lock in: no false positive.
        assert!(
            violations(
                &changed(&["reverie/reverie-kvm/Cargo.toml", "reverie/Cargo.lock"]),
                &nested,
                &read
            )
            .is_empty()
        );
    }

    /// fbsource's in-tree Reverie is not the Reverie Hermit's nested
    /// lock resolves (that is Hermit's pin), so a Reverie manifest
    /// change there must not oblige liteinst-runtime-build/Cargo.lock:
    /// between the change and the repin no lock satisfies both trees.
    /// The same sets refuse in a Hermit checkout (the red half), and
    /// with an in-tree Reverie the rule still holds for Hermit's own
    /// manifests and for extract-harness, which resolves the Reverie
    /// beside it.
    #[test]
    fn in_tree_reverie_does_not_oblige_hermits_nested_lock() {
        let lock = parse_lockfile(NESTED_LOCK_TEXT);
        let liteinst = [(LITEINST_LOCK, &lock)];
        let staled_procfs = "[package]\nname = \"reverie-procfs\"\nversion = \"0.5.7\"\n\
             \n[dependencies]\nlibc = \"0.2.186\"\n\
             reverie-proc-grammar = { version = \"0.5.7\", path = \"../reverie-proc-grammar\" }\n\
             serde = { version = \"1.0.219\", features = [\"derive\"] }\n";
        let read = reader(&[
            ("reverie/reverie-procfs/Cargo.toml", staled_procfs),
            (
                "reverie/Cargo.toml",
                "[workspace]\nmembers = [\"reverie-procfs\"]\n",
            ),
            (
                "detcore-model/Cargo.toml",
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n\
                 reverie-core = { workspace = true }\n\
                 reverie-proc-grammar = { workspace = true }\n\
                 reverie-syscalls = { workspace = true }\n\
                 serde = { version = \"1.0.219\", features = [\"derive\"] }\n",
            ),
            ("Cargo.toml", HERMIT_ROOT_TEXT),
        ]);
        let reverie_change = changed(&[
            "fbcode/hermetic_infra/reverie/Cargo.lock",
            "fbcode/hermetic_infra/reverie/reverie-procfs/Cargo.toml",
        ]);
        let reverie_root_edit = changed(&["reverie/Cargo.toml", "reverie/Cargo.lock"]);

        // Red half: a Hermit checkout, where reverie/ is the pin.
        assert_eq!(
            super::violations(ReverieSource::Pinned, &reverie_change, &liteinst, &read),
            [(
                "reverie/reverie-procfs/Cargo.toml".to_string(),
                LITEINST_LOCK
            )]
        );
        assert_eq!(
            super::violations(ReverieSource::Pinned, &reverie_root_edit, &liteinst, &read),
            [("reverie/Cargo.toml".to_string(), LITEINST_LOCK)]
        );

        // Green half: fbsource, where reverie/ is the in-tree Reverie.
        assert!(
            super::violations(ReverieSource::InTree, &reverie_change, &liteinst, &read).is_empty(),
            "an in-tree Reverie manifest must not oblige Hermit's nested lock"
        );
        assert!(
            super::violations(ReverieSource::InTree, &reverie_root_edit, &liteinst, &read)
                .is_empty(),
            "an in-tree Reverie root edit must not oblige Hermit's nested lock"
        );

        // Kept: Hermit's own manifest still obliges its nested lock.
        assert_eq!(
            super::violations(
                ReverieSource::InTree,
                &changed(&[
                    "fbcode/hermetic_infra/hermit/detcore-model/Cargo.toml",
                    "fbcode/hermetic_infra/hermit/Cargo.lock"
                ]),
                &liteinst,
                &read
            ),
            [("detcore-model/Cargo.toml".to_string(), LITEINST_LOCK)]
        );

        // Kept: extract-harness lives inside Reverie, so the in-tree
        // Reverie is its input (the same resolution stands in for it).
        let extract = [(EXTRACT_LOCK, &lock)];
        assert_eq!(
            super::violations(ReverieSource::InTree, &reverie_change, &extract, &read),
            [(
                "reverie/reverie-procfs/Cargo.toml".to_string(),
                EXTRACT_LOCK
            )]
        );
    }

    /// The seat's false fires, as green twins: edits the nested lock
    /// cannot record must not require it, because regenerating that
    /// lock is byte-identical and the refusal would be unsatisfiable.
    /// (The pre-fingerprint rule refused both sets below; the
    /// detcore-model one was also observed live against the real
    /// tree with a no-op regeneration.)
    #[test]
    fn dev_and_disabled_feature_edits_do_not_require_nested_lock() {
        let lock = parse_lockfile(NESTED_LOCK_TEXT);
        let nested = [(LITEINST_LOCK, &lock)];
        let read = reader(&[
            // detcore-model exactly as locked, plus a dev-dependency
            // the nested lock never records (pretty_assertions shape).
            (
                "detcore-model/Cargo.toml",
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n\
                 reverie-core = { workspace = true }\n\
                 reverie-procfs = { workspace = true }\n\
                 reverie-syscalls = { workspace = true }\n\
                 serde = { version = \"1.0.219\", features = [\"derive\"] }\n\
                 \n[dev-dependencies]\n\
                 pretty_assertions = { version = \"1.4\", features = [\"alloc\"], default-features = false }\n",
            ),
            ("Cargo.toml", HERMIT_ROOT_TEXT),
            // reverie-inguest with a bumped optional dependency behind
            // features the nested workspace does not enable.
            (
                "reverie/reverie-inguest/Cargo.toml",
                "[package]\nname = \"reverie-inguest\"\nversion = \"0.5.7\"\n\
                 \n[features]\ndefault = [\"preload-constructor\"]\npreload-constructor = []\n\
                 exec-stop = [\"dep:nix\", \"dep:reverie-loader\"]\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\nsyscalls = \"0.8.1\"\n\
                 nix = { version = \"0.31\", optional = true }\n\
                 reverie-loader = { version = \"0.5.7\", path = \"../reverie-loader\", optional = true }\n\
                 reverie-syscalls = { version = \"0.5.7\", path = \"../reverie-syscalls\" }\n",
            ),
        ]);
        assert!(
            violations(
                &changed(&["detcore-model/Cargo.toml", "Cargo.lock"]),
                &nested,
                &read
            )
            .is_empty(),
            "dev-dependency edit must not require the nested lock"
        );
        assert!(
            violations(
                &changed(&["reverie/reverie-inguest/Cargo.toml", "reverie/Cargo.lock"]),
                &nested,
                &read
            )
            .is_empty(),
            "disabled-feature dependency edit must not require the nested lock"
        );
        // Control: bumping a resolved requirement past the locked
        // version still fires on the same manifest.
        let bumped = reader(&[(
            "reverie/reverie-inguest/Cargo.toml",
            "[package]\nname = \"reverie-inguest\"\nversion = \"0.5.7\"\n\
             \n[dependencies]\nlibc = \"0.2.186\"\nsyscalls = \"0.9\"\n\
             reverie-syscalls = { version = \"0.5.7\", path = \"../reverie-syscalls\" }\n",
        )]);
        assert_eq!(
            violations(
                &changed(&["reverie/reverie-inguest/Cargo.toml", "reverie/Cargo.lock"]),
                &nested,
                &bumped
            ),
            [(
                "reverie/reverie-inguest/Cargo.toml".to_string(),
                LITEINST_LOCK
            )]
        );
    }

    #[test]
    fn workspace_dependencies_edit_is_judged_through_members() {
        let lock = parse_lockfile(NESTED_LOCK_TEXT);
        let nested = [(LITEINST_LOCK, &lock)];
        let detcore = (
            "detcore-model/Cargo.toml",
            "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
             \n[dependencies]\nlibc = \"0.2.186\"\n\
             reverie-core = { workspace = true }\n\
             reverie-procfs = { workspace = true }\n\
             reverie-syscalls = { workspace = true }\n\
             serde = { version = \"1.0.219\", features = [\"derive\"] }\n",
        );
        // Root-only edit that keeps every member fingerprint: green.
        let clean = reader(&[detcore, ("Cargo.toml", HERMIT_ROOT_TEXT)]);
        assert!(violations(&changed(&["Cargo.toml", "Cargo.lock"]), &nested, &clean).is_empty());
        // Root-only edit moving an inherited requirement past the
        // locked version: refused through the member it stales.
        let stale_root = HERMIT_ROOT_TEXT.replacen(
            "reverie-core = { path = \"reverie/reverie\", version = \"0.5.7\" }",
            "reverie-core = { path = \"reverie/reverie\", version = \"0.6\" }",
            1,
        );
        let stale = reader(&[detcore, ("Cargo.toml", &stale_root)]);
        assert_eq!(
            violations(&changed(&["Cargo.toml", "Cargo.lock"]), &nested, &stale),
            [("Cargo.toml".to_string(), LITEINST_LOCK)]
        );
    }

    /// An owning resolution: one member with a dev edge and a path
    /// helper no workspace lists, plus a transitive package only a
    /// patch can name.
    const OWNING_LOCK_TEXT: &str = "\
version = 4\n\
\n\
[[package]]\n\
name = \"detcore-model\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"helper\",\n\
 \"libc\",\n\
 \"pretty_assertions\",\n\
 \"serde\",\n\
]\n\
\n\
[[package]]\n\
name = \"helper\"\n\
version = \"0.1.0\"\n\
dependencies = [\n\
 \"libc\",\n\
]\n\
\n\
[[package]]\n\
name = \"itoa\"\n\
version = \"1.0.18\"\n\
source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
\n\
[[package]]\n\
name = \"libc\"\n\
version = \"0.2.186\"\n\
source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
\n\
[[package]]\n\
name = \"pretty_assertions\"\n\
version = \"1.4.1\"\n\
source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
\n\
[[package]]\n\
name = \"serde\"\n\
version = \"1.0.219\"\n\
source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
dependencies = [\n\
 \"itoa\",\n\
]\n";

    const OWNING_ROOT_TEXT: &str = "\
[workspace]\n\
members = [\"detcore-model\"]\n\
\n\
[workspace.dependencies]\n\
serde = \"1.0.219\"\n";

    const OWNING_MEMBER_TEXT: &str = "\
[package]\n\
name = \"detcore-model\"\n\
version = \"0.5.7\"\n\
license = \"BSD-3-Clause\"\n\
\n\
[dependencies]\n\
helper = { path = \"../helper\" }\n\
libc = \"0.2.186\"\n\
serde = { workspace = true }\n\
\n\
[dev-dependencies]\n\
pretty_assertions = \"1.4\"\n";

    /// Green half of the owning-lock fingerprint. The checker sees
    /// only the tree after the edit, so each case is a manifest the
    /// lock already matches: regenerating that lock is byte-identical
    /// and requiring a touch would be unsatisfiable. The root case is
    /// the one that blocked a real export, where the root lost an
    /// unused workspace dependency and two unused package fields.
    #[test]
    fn edits_the_owning_lock_cannot_record_do_not_require_it() {
        let lock = parse_lockfile(OWNING_LOCK_TEXT);
        let locks = [(HERMIT_LOCK, &lock)];
        let cases: &[(&str, &str, &str)] = &[
            (
                "Cargo.toml",
                "# a comment\n[workspace]\nmembers = [\"detcore-model\"]\n\
                 \n[workspace.package]\nlicense = \"BSD-3-Clause\"\n\
                 repository = \"https://example.invalid/hermit\"\n\
                 \n[workspace.dependencies]\nserde = \"1.0.219\"\n\
                 unused-extension = { path = \"reverie/unused\", version = \"0.5.7\" }\n",
                OWNING_MEMBER_TEXT,
            ),
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"detcore-model\"]\n\
                 \n[patch.crates-io]\nnever-resolved = { path = \"vendor/never\" }\n\
                 \n[workspace.dependencies]\nserde = \"1.0.219\"\n",
                OWNING_MEMBER_TEXT,
            ),
            (
                "detcore-model/Cargo.toml",
                OWNING_ROOT_TEXT,
                "# reworded\n[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
                 license = \"MIT\"\ndescription = \"new words\"\n\
                 \n[dependencies]\nhelper = { path = \"../helper\" }\n\
                 libc = \"0.2.186\"\nserde = { workspace = true }\n\
                 \n[dev-dependencies]\npretty_assertions = \"1.4\"\n",
            ),
        ];
        for (changed_path, root, member) in cases {
            let read = reader(&[("Cargo.toml", root), ("detcore-model/Cargo.toml", member)]);
            assert!(
                violations(&changed(&[changed_path]), &locks, &read).is_empty(),
                "{changed_path} as locked must not require its owning lock"
            );
        }
        // A fixture no workspace lists and no lock records isn't an
        // input of this resolution, whatever its dependencies say.
        let fixture = reader(&[
            ("Cargo.toml", OWNING_ROOT_TEXT),
            ("detcore-model/Cargo.toml", OWNING_MEMBER_TEXT),
            (
                "tests/fixture/Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"9.9.9\"\n\
                 \n[workspace]\n\n[dependencies]\nlibc = \"0.3\"\n",
            ),
        ]);
        assert!(
            violations(&changed(&["tests/fixture/Cargo.toml"]), &locks, &fixture).is_empty(),
            "an unrecorded fixture must not require the root lock"
        );
        // The recorded helper, exactly as locked.
        let helper = reader(&[
            ("Cargo.toml", OWNING_ROOT_TEXT),
            (
                "helper/Cargo.toml",
                "[package]\nname = \"helper\"\nversion = \"0.1.0\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n",
            ),
        ]);
        assert!(
            violations(&changed(&["helper/Cargo.toml"]), &locks, &helper).is_empty(),
            "a recorded path package as locked must pass"
        );
    }

    /// Red half: the ways a changed manifest can leave its owning
    /// lock stale that the fingerprint sees still refuse by name, and including the lock
    /// satisfies each one. Nothing here names a particular crate or
    /// key; the fingerprint decides.
    #[test]
    fn a_stale_owning_lock_is_still_required() {
        let lock = parse_lockfile(OWNING_LOCK_TEXT);
        let locks = [(HERMIT_LOCK, &lock)];
        let member_cases: &[(&str, &str)] = &[
            (
                "a new dependency",
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nhelper = { path = \"../helper\" }\n\
                 libc = \"0.2.186\"\nserde = { workspace = true }\ntracing = \"0.1\"\n\
                 \n[dev-dependencies]\npretty_assertions = \"1.4\"\n",
            ),
            (
                "a dev requirement past the lock, which its own lock records",
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nhelper = { path = \"../helper\" }\n\
                 libc = \"0.2.186\"\nserde = { workspace = true }\n\
                 \n[dev-dependencies]\npretty_assertions = \"1.5\"\n",
            ),
            (
                "a requirement past the lock",
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nhelper = { path = \"../helper\" }\n\
                 libc = \"0.3\"\nserde = { workspace = true }\n\
                 \n[dev-dependencies]\npretty_assertions = \"1.4\"\n",
            ),
            (
                "a version bump",
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.8\"\n\
                 \n[dependencies]\nhelper = { path = \"../helper\" }\n\
                 libc = \"0.2.186\"\nserde = { workspace = true }\n\
                 \n[dev-dependencies]\npretty_assertions = \"1.4\"\n",
            ),
            (
                "a rename the lock doesn't record",
                "[package]\nname = \"detcore-model-renamed\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nhelper = { path = \"../helper\" }\n\
                 libc = \"0.2.186\"\nserde = { workspace = true }\n\
                 \n[dev-dependencies]\npretty_assertions = \"1.4\"\n",
            ),
        ];
        for (what, member) in member_cases {
            let read = reader(&[
                ("Cargo.toml", OWNING_ROOT_TEXT),
                ("detcore-model/Cargo.toml", member),
            ]);
            assert_eq!(
                violations(&changed(&["detcore-model/Cargo.toml"]), &locks, &read),
                [("detcore-model/Cargo.toml".to_string(), HERMIT_LOCK)],
                "{what} must require the owning lock"
            );
            assert!(
                violations(
                    &changed(&["detcore-model/Cargo.toml", "Cargo.lock"]),
                    &locks,
                    &read
                )
                .is_empty(),
                "including the owning lock must satisfy {what}"
            );
        }

        let root_cases: &[(&str, &str, &[(&str, &str)])] = &[
            (
                "an inherited requirement moved past the lock",
                "[workspace]\nmembers = [\"detcore-model\"]\n\
                 \n[workspace.dependencies]\nserde = \"1.1\"\n",
                &[],
            ),
            (
                "a new member the lock doesn't record",
                "[workspace]\nmembers = [\"detcore-model\", \"fresh\"]\n\
                 \n[workspace.dependencies]\nserde = \"1.0.219\"\n",
                &[(
                    "fresh/Cargo.toml",
                    "[package]\nname = \"fresh\"\nversion = \"0.1.0\"\n",
                )],
            ),
            (
                "a member removed, orphaning its path packages",
                "[workspace]\nmembers = []\n\n[workspace.dependencies]\nserde = \"1.0.219\"\n",
                &[],
            ),
            (
                "a patch on a transitive package no member names",
                "[workspace]\nmembers = [\"detcore-model\"]\n\
                 \n[patch.crates-io]\nitoa = { path = \"vendor/itoa\" }\n\
                 \n[workspace.dependencies]\nserde = \"1.0.219\"\n",
                &[],
            ),
            (
                "glob members the judge can't enumerate",
                "[workspace]\nmembers = [\"detcore*\"]\n",
                &[],
            ),
        ];
        for (what, root, extra) in root_cases {
            let mut files = vec![
                ("Cargo.toml", *root),
                ("detcore-model/Cargo.toml", OWNING_MEMBER_TEXT),
            ];
            files.extend(extra.iter().copied());
            let read = reader(&files);
            assert_eq!(
                violations(&changed(&["Cargo.toml"]), &locks, &read),
                [("Cargo.toml".to_string(), HERMIT_LOCK)],
                "{what} must require the owning lock"
            );
        }

        // Deleted and missing inputs fail closed, and a recorded
        // non-member is judged like any other recorded package.
        let root_only = reader(&[("Cargo.toml", OWNING_ROOT_TEXT)]);
        assert_eq!(
            violations(&changed(&["detcore-model/Cargo.toml"]), &locks, &root_only),
            [("detcore-model/Cargo.toml".to_string(), HERMIT_LOCK)],
            "a deleted member manifest must require the owning lock"
        );
        assert_eq!(
            violations(&changed(&["detcore-model/Cargo.toml"]), &locks, &no_files),
            [("detcore-model/Cargo.toml".to_string(), HERMIT_LOCK)],
            "an unreadable workspace root must fail closed"
        );
        let helper_bumped = reader(&[
            ("Cargo.toml", OWNING_ROOT_TEXT),
            (
                "helper/Cargo.toml",
                "[package]\nname = \"helper\"\nversion = \"0.2.0\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n",
            ),
        ]);
        assert_eq!(
            violations(&changed(&["helper/Cargo.toml"]), &locks, &helper_bumped),
            [("helper/Cargo.toml".to_string(), HERMIT_LOCK)],
            "a recorded non-member past the lock must fire"
        );
        // A lock nobody supplied can't be judged, so it stays required.
        assert_eq!(
            violations(&changed(&["detcore-model/Cargo.toml"]), &[], &root_only),
            [("detcore-model/Cargo.toml".to_string(), HERMIT_LOCK)],
            "a missing lock input must fail closed"
        );
    }

    #[test]
    fn extract_harness_lock_is_owned_and_co_owned() {
        let extract = parse_lockfile(NESTED_LOCK_TEXT);
        let nested = [(EXTRACT_LOCK, &extract)];
        let read = reader(&[(
            "reverie/reverie-inguest/Cargo.toml",
            "[package]\nname = \"reverie-inguest\"\nversion = \"0.5.7\"\n\
             \n[dependencies]\nlibc = \"0.2.186\"\nsyscalls = \"0.9\"\n\
             reverie-syscalls = { version = \"0.5.7\", path = \"../reverie-syscalls\" }\n",
        )]);
        assert_eq!(
            violations(
                &changed(&["reverie/reverie-inguest/Cargo.toml", "reverie/Cargo.lock"]),
                &nested,
                &read
            ),
            [(
                "reverie/reverie-inguest/Cargo.toml".to_string(),
                EXTRACT_LOCK
            )]
        );
    }

    /// N1 red/green twins: a git re-vendor moves only the pin.
    /// Names and versions are unchanged, so a fingerprint without
    /// source passes it (the V3 hole); with exact pin equality it
    /// must refuse each spelling change below, and pass once the
    /// lock records the declared spelling verbatim. Prefix
    /// agreement and the resolved-commit fallback (V4) passed the
    /// first four reds.
    #[test]
    fn git_rev_bump_requires_nested_lock() {
        const REV_A: &str = "4a6092fe5207866b35eb50c152cabcdc0bda0371";
        const REV_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        const SHORT: &str = "4a6092fe";
        const REV_C: &str = "4a6092fecccccccccccccccccccccccccccccccc";
        let lock_with_source = |suffix: &str| {
            parse_lockfile(&format!(
                "version = 4\n\
                 \n\
                 [[package]]\n\
                 name = \"liteinst-aarch64\"\n\
                 version = \"0.2.0\"\n\
                 source = \"git+https://github.com/rrnewton/liteinst2{suffix}\"\n\
                 \n\
                 [[package]]\n\
                 name = \"reverie-liteinst\"\n\
                 version = \"0.5.7\"\n\
                 dependencies = [\n\
                  \"liteinst-aarch64\",\n\
                 ]\n"
            ))
        };
        let manifest_with_pin = |pin: &str| {
            format!(
                "[package]\nname = \"reverie-liteinst\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\n\
                 liteinst-aarch64 = {{ version = \"0.2.0\", git = \"https://github.com/rrnewton/liteinst2\"{pin} }}\n"
            )
        };
        let changed_set = changed(&["reverie/reverie-liteinst/Cargo.toml", "reverie/Cargo.lock"]);
        let expect_blocked = [(
            "reverie/reverie-liteinst/Cargo.toml".to_string(),
            LITEINST_LOCK,
        )];
        // Full rev bump (the original re-vendor shape).
        let bumped = reader(&[(
            "reverie/reverie-liteinst/Cargo.toml",
            &manifest_with_pin(&format!(", rev = \"{REV_B}\"")),
        )]);
        assert_eq!(
            violations(
                &changed_set,
                &[(
                    LITEINST_LOCK,
                    &lock_with_source(&format!("?rev={REV_A}#{REV_A}"))
                )],
                &bumped
            ),
            expect_blocked,
            "rev bump must require the nested lock"
        );
        assert!(
            violations(
                &changed_set,
                &[(
                    LITEINST_LOCK,
                    &lock_with_source(&format!("?rev={REV_B}#{REV_B}"))
                )],
                &bumped
            )
            .is_empty(),
            "lock recording the new rev must satisfy the rule"
        );
        // (1) Short vs full spelling of the same commit: declared
        // short, lock records full. Regeneration rewrites the lock
        // query to the declared spelling, so this must fire.
        let short_declared = reader(&[(
            "reverie/reverie-liteinst/Cargo.toml",
            &manifest_with_pin(&format!(", rev = \"{SHORT}\"")),
        )]);
        assert_eq!(
            violations(
                &changed_set,
                &[(
                    LITEINST_LOCK,
                    &lock_with_source(&format!("?rev={REV_A}#{REV_A}"))
                )],
                &short_declared
            ),
            expect_blocked,
            "short declared rev vs full locked rev must fire"
        );
        assert!(
            violations(
                &changed_set,
                &[(
                    LITEINST_LOCK,
                    &lock_with_source(&format!("?rev={SHORT}#{REV_A}"))
                )],
                &short_declared
            )
            .is_empty(),
            "lock recording the short spelling verbatim must pass"
        );
        // (2) New commit sharing the short prefix: declared full C,
        // lock records the short spelling resolving to A. Prefix
        // matching in either direction passed this.
        let c_declared = reader(&[(
            "reverie/reverie-liteinst/Cargo.toml",
            &manifest_with_pin(&format!(", rev = \"{REV_C}\"")),
        )]);
        assert_eq!(
            violations(
                &changed_set,
                &[(
                    LITEINST_LOCK,
                    &lock_with_source(&format!("?rev={SHORT}#{REV_A}"))
                )],
                &c_declared
            ),
            expect_blocked,
            "full rev sharing the locked short prefix must fire"
        );
        // (3) Adding a pin to an unpinned lock: the commit fragment
        // is not a substitute for the declared rev.
        assert_eq!(
            violations(
                &changed_set,
                &[(LITEINST_LOCK, &lock_with_source(&format!("#{REV_B}")))],
                &bumped
            ),
            expect_blocked,
            "pin added against an unpinned lock must fire"
        );
        // (4) Removing a pin: declared plain git, lock still pinned.
        let unpinned = reader(&[(
            "reverie/reverie-liteinst/Cargo.toml",
            &manifest_with_pin(""),
        )]);
        assert_eq!(
            violations(
                &changed_set,
                &[(
                    LITEINST_LOCK,
                    &lock_with_source(&format!("?rev={REV_A}#{REV_A}"))
                )],
                &unpinned
            ),
            expect_blocked,
            "pin removed against a pinned lock must fire"
        );
        assert!(
            violations(
                &changed_set,
                &[(LITEINST_LOCK, &lock_with_source(&format!("#{REV_A}")))],
                &unpinned
            )
            .is_empty(),
            "unpinned lock recording no pin must pass the unpinned manifest"
        );
        // Branch/tag pins are exact too, absent matching only absent.
        let git = |rev: Option<&str>, branch: Option<&str>, tag: Option<&str>| DepSource::Git {
            url: "https://github.com/rrnewton/liteinst2".to_string(),
            rev: rev.map(str::to_string),
            branch: branch.map(str::to_string),
            tag: tag.map(str::to_string),
        };
        assert!(source_matches(
            &git(Some(REV_A), None, None),
            Some(&format!(
                "git+https://github.com/rrnewton/liteinst2?rev={REV_A}#{REV_A}"
            )),
        ));
        assert!(!source_matches(
            &git(None, Some("main"), None),
            Some(&format!(
                "git+https://github.com/rrnewton/liteinst2?branch=dev#{REV_A}"
            )),
        ));
        assert!(!source_matches(
            &git(None, None, None),
            Some(&format!(
                "git+https://github.com/rrnewton/liteinst2?tag=v1#{REV_A}"
            )),
        ));
        assert!(source_matches(
            &git(None, None, Some("v1")),
            Some(&format!(
                "git+https://github.com/rrnewton/liteinst2?tag=v1#{REV_A}"
            )),
        ));
    }

    /// N2 green twin at fingerprint level: a nested workspace
    /// member's dev edges ARE in its lock, so a correctly
    /// regenerated dev-dependency addition must pass; without
    /// member dev reading it refused forever. A dev requirement
    /// moved past the locked version still fires.
    #[test]
    fn member_dev_dependencies_are_judged_from_lock_edges() {
        let lock = parse_lockfile(
            "version = 4\n\
             \n\
             [[package]]\n\
             name = \"hermit-liteinst-runtime-artifact\"\n\
             version = \"0.5.7\"\n\
             dependencies = [\n\
              \"pretty_assertions\",\n\
             ]\n\
             \n\
             [[package]]\n\
             name = \"pretty_assertions\"\n\
             version = \"1.4.1\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        );
        let locked = lock
            .path_package("hermit-liteinst-runtime-artifact")
            .expect("fixture package")
            .clone();
        let matching = parse_manifest(
            "[package]\nname = \"hermit-liteinst-runtime-artifact\"\nversion = \"0.5.7\"\n\
             \n[dev-dependencies]\npretty_assertions = \"1.4\"\n",
        );
        assert_eq!(
            fingerprint_mismatch(&matching, None, &locked, &lock, true, &[], None),
            None,
            "member dev edge as locked must pass"
        );
        assert!(
            fingerprint_mismatch(&matching, None, &locked, &lock, false, &[], None).is_some(),
            "without member dev reading the same tree refused forever"
        );
        let bumped = parse_manifest(
            "[package]\nname = \"hermit-liteinst-runtime-artifact\"\nversion = \"0.5.7\"\n\
             \n[dev-dependencies]\npretty_assertions = \"1.5\"\n",
        );
        assert!(
            fingerprint_mismatch(&bumped, None, &locked, &lock, true, &[], None).is_some(),
            "member dev requirement past the lock must fire"
        );
    }

    /// P3/P4 twins: a `[patch]` in the nested root replaces the
    /// source the lock records (without it, the patched tree refused
    /// forever); an edge naming a package locked at two versions
    /// passes when any candidate satisfies it; and a target-specific
    /// duplicate declaration keeps its own requirement.
    #[test]
    fn patch_ambiguous_and_target_duplicates_are_judged() {
        // [patch]: registry-declared serde, lock records the patched
        // path package (sourceless). Unpatched judging mismatches
        // forever; patched judging passes.
        let patched_lock = parse_lockfile(
            "version = 4\n\
             \n\
             [[package]]\n\
             name = \"detcore-model\"\n\
             version = \"0.5.7\"\n\
             dependencies = [\n\
              \"serde\",\n\
             ]\n\
             \n\
             [[package]]\n\
             name = \"serde\"\n\
             version = \"1.0.219\"\n",
        );
        let detcore = parse_manifest(
            "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
             \n[dependencies]\nserde = \"1.0.219\"\n",
        );
        let locked = patched_lock
            .path_package("detcore-model")
            .expect("fixture package")
            .clone();
        assert!(
            fingerprint_mismatch(&detcore, None, &locked, &patched_lock, false, &[], None)
                .is_some(),
            "patched source without patch awareness must mismatch"
        );
        let root_with_patch = parse_manifest(
            "[workspace]\nmembers = [\"runtime\"]\n\
             \n[package]\nname = \"hermit-liteinst-runtime-build\"\nversion = \"0.5.7\"\n\
             \n[patch.crates-io]\nserde = { path = \"vendor/serde\" }\n",
        );
        assert_eq!(
            fingerprint_mismatch(
                &detcore,
                None,
                &locked,
                &patched_lock,
                false,
                &root_with_patch.patches,
                None
            ),
            None,
            "patched source as locked must pass"
        );
        // Ambiguous edge: two locked versions, edge unannotated (a
        // shape Cargo does not emit, kept robust): any satisfying
        // candidate passes, none satisfying fires.
        let ambiguous_lock = parse_lockfile(
            "version = 4\n\
             \n\
             [[package]]\n\
             name = \"detcore-model\"\n\
             version = \"0.5.7\"\n\
             dependencies = [\n\
              \"serde\",\n\
             ]\n\
             \n\
             [[package]]\n\
             name = \"serde\"\n\
             version = \"1.0.100\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
             \n\
             [[package]]\n\
             name = \"serde\"\n\
             version = \"1.0.219\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        );
        let locked = ambiguous_lock
            .path_package("detcore-model")
            .expect("fixture package")
            .clone();
        assert_eq!(
            fingerprint_mismatch(&detcore, None, &locked, &ambiguous_lock, false, &[], None),
            None,
            "a satisfying candidate must pass an unannotated edge"
        );
        // Target-specific duplicate: the stricter target requirement
        // binds even though the base declaration matches the lock.
        let lock = parse_lockfile(NESTED_LOCK_TEXT);
        let nested = [(LITEINST_LOCK, &lock)];
        let target_bump = reader(&[
            (
                "detcore-model/Cargo.toml",
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n\
                 reverie-core = { workspace = true }\n\
                 reverie-procfs = { workspace = true }\n\
                 reverie-syscalls = { workspace = true }\n\
                 serde = { version = \"1.0.219\", features = [\"derive\"] }\n\
                 \n[target.'cfg(unix)'.dependencies]\nserde = \"1.1\"\n",
            ),
            ("Cargo.toml", HERMIT_ROOT_TEXT),
        ]);
        assert_eq!(
            violations(
                &changed(&["detcore-model/Cargo.toml", "Cargo.lock"]),
                &nested,
                &target_bump
            ),
            [("detcore-model/Cargo.toml".to_string(), LITEINST_LOCK)],
            "target-specific stricter requirement must fire"
        );
    }

    /// N3 twins: `[dependencies.<name>]` tables are judged like
    /// inline tables (red), and dotted keys — `foo.workspace = true`
    /// above all — parse as the dependency they declare (green),
    /// with a dotted version bump still firing (red control).
    #[test]
    fn table_and_dotted_dependency_spellings_are_judged() {
        let lock = parse_lockfile(NESTED_LOCK_TEXT);
        let nested = [(LITEINST_LOCK, &lock)];
        let table_form = reader(&[(
            "reverie/reverie-procfs/Cargo.toml",
            "[package]\nname = \"reverie-procfs\"\nversion = \"0.5.7\"\n\
             \n[dependencies]\nlibc = \"0.2.186\"\n\
             serde = { version = \"1.0.219\", features = [\"derive\"] }\n\
             \n[dependencies.reverie-proc-grammar]\n\
             version = \"0.5.7\"\npath = \"../reverie-proc-grammar\"\n",
        )]);
        assert_eq!(
            violations(
                &changed(&["reverie/reverie-procfs/Cargo.toml", "reverie/Cargo.lock"]),
                &nested,
                &table_form
            ),
            [(
                "reverie/reverie-procfs/Cargo.toml".to_string(),
                LITEINST_LOCK
            )],
            "table-form new dependency must require the nested lock"
        );
        let dotted = reader(&[
            (
                "detcore-model/Cargo.toml",
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n\
                 reverie-core.workspace = true\n\
                 reverie-procfs.workspace = true\n\
                 reverie-syscalls.workspace = true\n\
                 serde.version = \"1.0.219\"\nserde.features = [\"derive\"]\n",
            ),
            ("Cargo.toml", HERMIT_ROOT_TEXT),
        ]);
        assert!(
            violations(
                &changed(&["detcore-model/Cargo.toml", "Cargo.lock"]),
                &nested,
                &dotted
            )
            .is_empty(),
            "dotted workspace keys matching the lock must pass"
        );
        let dotted_bump = reader(&[
            (
                "detcore-model/Cargo.toml",
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n\
                 reverie-core.workspace = true\n\
                 reverie-procfs.workspace = true\n\
                 reverie-syscalls.workspace = true\n\
                 serde.version = \"1.1\"\n",
            ),
            ("Cargo.toml", HERMIT_ROOT_TEXT),
        ]);
        assert_eq!(
            violations(
                &changed(&["detcore-model/Cargo.toml", "Cargo.lock"]),
                &nested,
                &dotted_bump
            ),
            [("detcore-model/Cargo.toml".to_string(), LITEINST_LOCK)],
            "dotted version bump past the lock must fire"
        );
    }

    #[test]
    fn req_satisfied_covers_cargo_forms() {
        for (req, version, want) in [
            ("0.5.7", "0.5.7", true),
            ("0.5.7", "0.5.8", true),
            ("0.5.7", "0.6.0", false),
            ("1.0.219", "1.0.229", true),
            ("1", "1.54.1", true),
            ("2", "2.0.1", true),
            ("2", "3.0.0", false),
            ("=0.10.7", "0.10.7", true),
            ("=0.10.7", "0.10.9", false),
            ("~1.2.3", "1.2.9", true),
            ("~1.2.3", "1.3.0", false),
            (">=0.8.1, <1", "0.8.1", true),
            ("1.*", "1.9.0", true),
            ("*", "9.9.9", true),
        ] {
            assert_eq!(
                req_satisfied(req, version),
                Some(want),
                "{req} vs {version}"
            );
        }
        assert_eq!(req_satisfied("not-a-requirement", "1.0.0"), None);
    }

    #[test]
    fn missing_nested_lock_fails_closed() {
        use std::fs;
        use std::sync::atomic::AtomicU64;
        use std::sync::atomic::Ordering;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let repo = env::temp_dir().join(format!(
            "cargo-lock-cochange-missing-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(&repo).expect("fixture dir");
        let error = load_lock(&repo, LITEINST_LOCK).expect_err("must refuse");
        assert!(
            error.contains("not found"),
            "missing lock must fail closed, got: {error}"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn check_tree_judges_a_snapshot_without_a_changed_set() {
        use std::fs;
        use std::sync::atomic::AtomicU64;
        use std::sync::atomic::Ordering;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let repo = env::temp_dir().join(format!(
            "cargo-lock-cochange-tree-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&repo);
        let write = |rel: &str, text: &str| {
            let path = repo.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).unwrap();
            fs::write(path, text).unwrap();
        };
        write("Cargo.toml", "[workspace]\nmembers = [\"detcore-model\"]\n");
        write(
            "detcore-model/Cargo.toml",
            "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
             \n[dependencies]\nlibc = \"0.2.186\"\n",
        );
        write("reverie/Cargo.toml", "[workspace]\nmembers = []\n");
        write(
            "liteinst-runtime-build/Cargo.toml",
            "[workspace]\nmembers = [\"runtime\"]\n\
             \n[package]\nname = \"hermit-liteinst-runtime-build\"\nversion = \"0.5.7\"\n",
        );
        write(
            "liteinst-runtime-build/runtime/Cargo.toml",
            "[package]\nname = \"hermit-liteinst-runtime-artifact\"\nversion = \"0.5.7\"\n\n\
             [dependencies]\ndetcore-model = { version = \"0.5.7\", path = \"../../detcore-model\" }\n",
        );
        write(
            "reverie/reverie-liteinst/extract-harness/Cargo.toml",
            "[package]\nname = \"s5b-extract-harness\"\nversion = \"0.0.0\"\n\
             \n[workspace]\n\n[dependencies]\nlibc = \"0.2.186\"\n",
        );
        let liteinst_lock = "\
version = 4\n\
\n\
[[package]]\n\
name = \"detcore-model\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"libc\",\n\
]\n\
\n\
[[package]]\n\
name = \"hermit-liteinst-runtime-artifact\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"detcore-model\",\n\
]\n\
\n\
[[package]]\n\
name = \"hermit-liteinst-runtime-build\"\n\
version = \"0.5.7\"\n\
\n\
[[package]]\n\
name = \"libc\"\n\
version = \"0.2.186\"\n\
source = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
        write("liteinst-runtime-build/Cargo.lock", liteinst_lock);
        write(
            "reverie/reverie-liteinst/extract-harness/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"libc\"\nversion = \"0.2.186\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
             \n[[package]]\nname = \"s5b-extract-harness\"\nversion = \"0.0.0\"\n\
             dependencies = [\n \"libc\",\n]\n",
        );
        // Hermit's root lock is read too; its one path package is a
        // Hermit member, which this mode leaves to Tier 1.
        write(
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
             dependencies = [\n \"libc\",\n]\n\n[[package]]\nname = \"libc\"\n\
             version = \"0.2.186\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        );
        assert_eq!(
            check_tree(&repo, ReverieSource::Pinned).expect("tree check runs"),
            0,
            "matching snapshot must pass"
        );
        write(
            "detcore-model/Cargo.toml",
            "[package]\nname = \"detcore-model\"\nversion = \"0.5.8\"\n\
             \n[dependencies]\nlibc = \"0.2.186\"\n",
        );
        assert_eq!(
            check_tree(&repo, ReverieSource::Pinned).expect("tree check runs"),
            1,
            "stale snapshot must refuse"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    /// The fbsource gate's shape of the reverie-memory zerocopy
    /// change: the in-tree Reverie gains a dependency that Hermit's
    /// pin does not have yet, so Hermit's locks (which record the pin)
    /// lack it. A Hermit checkout refuses that tree (red); fbsource
    /// judges only Hermit's packages against the in-tree manifests and
    /// the pin's against the pin record, so it passes (green), still
    /// refuses a stale Hermit package, refuses a lock that no longer
    /// fits the pinned manifests, and still judges extract-harness
    /// against the in-tree Reverie.
    #[test]
    fn check_tree_with_in_tree_reverie_judges_only_hermit_packages() {
        use std::fs;
        use std::sync::atomic::AtomicU64;
        use std::sync::atomic::Ordering;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let repo = env::temp_dir().join(format!(
            "cargo-lock-cochange-in-tree-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&repo);
        let write = |rel: &str, text: &str| {
            let path = repo.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).unwrap();
            fs::write(path, text).unwrap();
        };
        let detcore_model = |version: &str| {
            format!(
                "[package]\nname = \"detcore-model\"\nversion = \"{version}\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n\
                 reverie-memory = {{ version = \"0.5.7\", path = \"reverie/reverie-memory\" }}\n"
            )
        };
        let reverie_memory = |extra: &str| {
            format!(
                "[package]\nname = \"reverie-memory\"\nversion = \"0.5.7\"\n\
                 \n[dependencies]\nlibc = \"0.2.186\"\n{extra}"
            )
        };
        let pinned_memory_lock = "\
[[package]]\n\
name = \"reverie-memory\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"libc\",\n\
 \"reverie-renamed-in-tree\",\n\
]\n";
        let members_lock = "\
[[package]]\n\
name = \"hermit-liteinst-runtime-artifact\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"detcore-model\",\n\
]\n\
\n\
[[package]]\n\
name = \"hermit-liteinst-runtime-build\"\n\
version = \"0.5.7\"\n\
\n";
        let libc_lock = "\
version = 4\n\
\n\
[[package]]\n\
name = \"libc\"\n\
version = \"0.2.186\"\n\
source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
\n";
        write("Cargo.toml", "[workspace]\nmembers = [\"detcore-model\"]\n");
        write("detcore-model/Cargo.toml", &detcore_model("0.5.7"));
        write(
            "reverie/Cargo.toml",
            "[workspace]\nmembers = [\"reverie-memory\"]\n",
        );
        // The in-tree Reverie is past the pin: it gained zerocopy.
        write(
            "reverie/reverie-memory/Cargo.toml",
            &reverie_memory("zerocopy = { version = \"0.8.63\", features = [\"derive\"] }\n"),
        );
        write(
            "liteinst-runtime-build/Cargo.toml",
            "[workspace]\nmembers = [\"runtime\"]\n\
             \n[package]\nname = \"hermit-liteinst-runtime-build\"\nversion = \"0.5.7\"\n",
        );
        write(
            "liteinst-runtime-build/runtime/Cargo.toml",
            "[package]\nname = \"hermit-liteinst-runtime-artifact\"\nversion = \"0.5.7\"\n\n\
             [dependencies]\ndetcore-model = { version = \"0.5.7\", path = \"../../detcore-model\" }\n",
        );
        write(
            "reverie/reverie-liteinst/extract-harness/Cargo.toml",
            "[package]\nname = \"s5b-extract-harness\"\nversion = \"0.0.0\"\n\
             \n[workspace]\n\n[dependencies]\nlibc = \"0.2.186\"\n",
        );
        // Hermit's nested lock records its two members, the pin's
        // reverie-memory (no zerocopy) and a package reverie-memory
        // depends on at the pin that the in-tree Reverie has since
        // renamed away.
        let liteinst_lock = format!(
            "{libc_lock}[[package]]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
             dependencies = [\n \"libc\",\n \"reverie-memory\",\n]\n\
             \n{members_lock}{pinned_memory_lock}\n\
             [[package]]\nname = \"reverie-renamed-in-tree\"\nversion = \"0.5.7\"\n"
        );
        write("liteinst-runtime-build/Cargo.lock", &liteinst_lock);
        let extract_lock = format!(
            "{libc_lock}[[package]]\nname = \"s5b-extract-harness\"\nversion = \"0.0.0\"\n\
             dependencies = [\n \"libc\",\n]\n"
        );
        write(
            "reverie/reverie-liteinst/extract-harness/Cargo.lock",
            &extract_lock,
        );
        // Hermit's root lock records the same pinned packages.
        let root_lock = format!(
            "{libc_lock}[[package]]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
             dependencies = [\n \"libc\",\n \"reverie-memory\",\n]\n\
             \n{pinned_memory_lock}\n\
             [[package]]\nname = \"reverie-renamed-in-tree\"\nversion = \"0.5.7\"\n"
        );
        write("Cargo.lock", &root_lock);
        // The pin record: the pinned Reverie's manifests, where
        // reverie-memory has no zerocopy and still depends on the
        // package the in-tree Reverie renamed away.
        let pinned_root = "[workspace]\nmembers = [\"reverie-memory\", \"reverie-renamed\"]\n";
        let pinned_renamed = "[package]\nname = \"reverie-renamed-in-tree\"\nversion = \"0.5.7\"\n";
        let pinned_record = |memory_extra: &str| {
            let memory = reverie_memory(&format!(
                "reverie-renamed-in-tree = {{ version = \"0.5.7\", path = \"../reverie-renamed\" }}\n\
                 {memory_extra}"
            ));
            pin_record(&[
                ("Cargo.toml", pinned_root),
                ("reverie-memory/Cargo.toml", &memory),
                ("reverie-renamed/Cargo.toml", pinned_renamed),
            ])
        };
        write("fb-only/reverie-pin-record.json", &pinned_record(""));
        write("reverie.submodule.txt", &pin_marker());

        // Red half: a Hermit checkout judges both locks against
        // reverie/ and refuses both Reverie packages.
        assert_eq!(
            check_tree(&repo, ReverieSource::Pinned).expect("tree check runs"),
            1,
            "a Hermit checkout must refuse the nested lock against its reverie/"
        );

        // Green half: fbsource judges only Hermit's packages against the
        // in-tree manifests, and the pin's (two in each lock) against the
        // pin record.
        assert_eq!(
            check_tree(&repo, ReverieSource::InTree).expect("tree check runs"),
            0,
            "the in-tree Reverie must not judge Hermit's nested lock"
        );
        let verdict = judge_tree(&repo, ReverieSource::InTree).expect("tree check runs");
        assert_eq!(
            (verdict.judged, verdict.judged_pinned),
            (5, 4),
            "five Hermit-side and four pinned path packages are judged"
        );

        // The pinned packages are judged, not excused, but they don't
        // block: a pin record whose reverie-memory declares zerocopy
        // names both locks in the bump note.
        write(
            "fb-only/reverie-pin-record.json",
            &pinned_record("zerocopy = { version = \"0.8.63\", features = [\"derive\"] }\n"),
        );
        let verdict = judge_tree(&repo, ReverieSource::InTree).expect("tree check runs");
        assert_eq!(
            verdict.bump_notes,
            [
                "  reverie-memory (in Cargo.lock) vs pinned reverie/reverie-memory/Cargo.toml: \
                 new dependency zerocopy is not in the lock",
                "  reverie-memory (in liteinst-runtime-build/Cargo.lock) vs pinned \
                 reverie/reverie-memory/Cargo.toml: new dependency zerocopy is not in the lock",
            ],
            "a lock that no longer fits the pinned manifest must be named"
        );
        assert_eq!(
            check_tree(&repo, ReverieSource::InTree).expect("tree check runs"),
            0,
            "pinned findings need a bump, not a blocked diff"
        );
        write("fb-only/reverie-pin-record.json", &pinned_record(""));

        // Kept: a stale Hermit package still refuses in fbsource.
        write("detcore-model/Cargo.toml", &detcore_model("0.5.8"));
        assert_eq!(
            check_tree(&repo, ReverieSource::InTree).expect("tree check runs"),
            1,
            "a stale Hermit package must still refuse"
        );
        write("detcore-model/Cargo.toml", &detcore_model("0.5.7"));

        // Kept: a Hermit workspace member renamed without regenerating
        // the lock refuses in both trees. Its old name is no package of
        // the pinned Reverie, and its new name is not in the lock.
        let runtime = "liteinst-runtime-build/runtime/Cargo.toml";
        write(
            runtime,
            "[package]\nname = \"hermit-liteinst-runtime-renamed\"\nversion = \"0.5.7\"\n",
        );
        for source in [ReverieSource::InTree, ReverieSource::Pinned] {
            assert_eq!(
                check_tree(&repo, source).expect("tree check runs"),
                1,
                "a renamed workspace member must refuse ({source:?})"
            );
        }
        write(
            runtime,
            "[package]\nname = \"hermit-liteinst-runtime-artifact\"\nversion = \"0.5.7\"\n\n\
             [dependencies]\ndetcore-model = { version = \"0.5.7\", path = \"../../detcore-model\" }\n",
        );

        // Kept: a member added without regenerating the lock refuses in
        // both trees. Nothing in the lock names it, so only the member
        // rule sees it.
        let liteinst_root = "liteinst-runtime-build/Cargo.toml";
        write(
            liteinst_root,
            "[workspace]\nmembers = [\"runtime\", \"runtime2\"]\n\
             \n[package]\nname = \"hermit-liteinst-runtime-build\"\nversion = \"0.5.7\"\n",
        );
        write(
            "liteinst-runtime-build/runtime2/Cargo.toml",
            "[package]\nname = \"hermit-liteinst-runtime-added\"\nversion = \"0.5.7\"\n",
        );
        for source in [ReverieSource::InTree, ReverieSource::Pinned] {
            assert_eq!(
                check_tree(&repo, source).expect("tree check runs"),
                1,
                "a member missing from the lock must refuse ({source:?})"
            );
        }
        write(
            liteinst_root,
            "[workspace]\nmembers = [\"runtime\"]\n\
             \n[package]\nname = \"hermit-liteinst-runtime-build\"\nversion = \"0.5.7\"\n",
        );

        // A recorded path package that no manifest names and nothing
        // depends on is not the pin's either: it refuses in fbsource.
        write(
            "liteinst-runtime-build/Cargo.lock",
            &format!(
                "{liteinst_lock}\n[[package]]\nname = \"hermit-removed-crate\"\nversion = \"0.5.7\"\n"
            ),
        );
        assert_eq!(
            check_tree(&repo, ReverieSource::InTree).expect("tree check runs"),
            1,
            "an unreferenced package with no manifest must refuse"
        );
        let verdict = judge_tree(&repo, ReverieSource::InTree).expect("tree check runs");
        assert!(
            verdict.stale.iter().any(|line| line
                == "  hermit-removed-crate 0.5.7 (in liteinst-runtime-build/Cargo.lock) is \
                    reachable from no workspace member through the lock's dependency edges, so \
                    Cargo would not record it"),
            "nothing depends on it, so it is refused as unreachable: {:?}",
            verdict.stale
        );
        write("liteinst-runtime-build/Cargo.lock", &liteinst_lock);
        assert_eq!(
            check_tree(&repo, ReverieSource::InTree).expect("tree check runs"),
            0,
            "the restored tree passes again"
        );

        // Kept: extract-harness is judged against the in-tree Reverie.
        write(
            "reverie/reverie-liteinst/extract-harness/Cargo.lock",
            &format!("{extract_lock}\n{pinned_memory_lock}"),
        );
        assert_eq!(
            check_tree(&repo, ReverieSource::InTree).expect("tree check runs"),
            1,
            "extract-harness must still be judged against the in-tree Reverie"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn lockfile_packages_reads_each_package_name_once() {
        let text = "\
version = 4\n\
\n\
[[package]]\n\
name = \"detcore-model\"\n\
version = \"0.5.7\"\n\
dependencies = [\n\
 \"reverie-procfs\",\n\
]\n\
\n\
[[package]]\n\
name = \"reverie-procfs\"\n\
version = \"0.5.7\"\n\
\n\
[metadata]\n\
name = \"not-a-package\"\n";
        assert_eq!(
            lockfile_packages(text),
            packages(&["detcore-model", "reverie-procfs"])
        );
    }

    /// The CI shape that must be able to fail: a CLEAN checkout whose HEAD
    /// commit touched a manifest without its lock, judged against HEAD^
    /// (the change's parent). Against HEAD itself the diff is empty and
    /// the lint could never fire — the seat-review defect this test pins.
    /// Real git, no network: two commits in a scratch repository.
    #[test]
    fn parent_base_refuses_committed_manifest_only_change_in_clean_tree() {
        use std::fs;
        use std::sync::atomic::AtomicU64;
        use std::sync::atomic::Ordering;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let repo =
            env::temp_dir().join(format!("cargo-lock-cochange-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(repo.join("detcore")).expect("fixture dir");
        fs::create_dir_all(repo.join("liteinst-runtime-build")).expect("fixture dir");
        fs::create_dir_all(repo.join("reverie/reverie-liteinst/extract-harness"))
            .expect("fixture dir");
        let git = |args: &[&str]| {
            let out = git_command()
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("fixture git (git on PATH)");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "cochange test"]);
        git(&["config", "user.email", "cochange-test@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        fs::write(
            repo.join("Cargo.toml"),
            "[workspace]\nmembers = [\"detcore\"]\n\
             \n[workspace.package]\nlicense = \"BSD-3-Clause\"\n\
             \n[workspace.dependencies]\n\
             unused = { path = \"reverie/unused\", version = \"0.1.0\" }\n",
        )
        .unwrap();
        fs::write(
            repo.join("detcore/Cargo.toml"),
            "[package]\nname = \"d\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            repo.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"d\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        // Every lock is judged now, so the fixture carries all of
        // them. The other resolutions hold one unrelated package, so
        // the verdicts below stay the owning-lock ones under test.
        for lock in [
            "reverie/Cargo.lock",
            "liteinst-runtime-build/Cargo.lock",
            "reverie/reverie-liteinst/extract-harness/Cargo.lock",
        ] {
            fs::write(
                repo.join(lock),
                "version = 4\n\n[[package]]\nname = \"unrelated-fixture-crate\"\nversion = \"0.0.0\"\n",
            )
            .unwrap();
        }
        git(&["add", "--all"]);
        git(&["commit", "-qm", "base"]);
        fs::write(
            repo.join("detcore/Cargo.toml"),
            "[package]\nname = \"d2\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        git(&["add", "--all"]);
        git(&["commit", "-qm", "manifest only"]);

        let judge = |base: &str| {
            run_with_config(Config {
                repo: Some(repo.clone()),
                base: Some(base.to_string()),
                files_from_stdin: false,
                check_tree: false,
                reverie: ReverieSource::Pinned,
            })
            .expect("lint runs")
        };
        // Clean tree vs HEAD: nothing changed (the old, vacuous wiring).
        assert_eq!(judge("HEAD"), 0, "HEAD base sees no change in a clean tree");
        // Vs the change's parent: the committed omission refuses.
        assert_eq!(
            judge("HEAD^"),
            1,
            "parent base must refuse manifest-only commit"
        );
        // Including the lock (even uncommitted) satisfies the same base.
        fs::write(repo.join("Cargo.lock"), "version = 4\n# regenerated\n").unwrap();
        assert_eq!(judge("HEAD^"), 0, "lock included must pass at parent base");
        git(&["checkout", "-q", "--", "Cargo.lock"]);
        git(&["reset", "-q", "--hard", "HEAD^"]);
        // The export shape that used to refuse forever: a committed
        // root edit removing only entries the lock can't record, in a
        // clean tree at its own head. Regeneration is byte-identical,
        // so there's no lock touch to ask for.
        fs::write(
            repo.join("Cargo.toml"),
            "[workspace]\nmembers = [\"detcore\"]\n",
        )
        .unwrap();
        git(&["add", "--all"]);
        git(&["commit", "-qm", "drop unused workspace entries"]);
        assert_eq!(
            judge("HEAD^"),
            0,
            "unused-entry removal must pass at parent base"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    /// A `--check-tree` snapshot directory, removed when dropped.
    struct Snapshot {
        root: PathBuf,
    }

    impl Snapshot {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::AtomicU64;
            use std::sync::atomic::Ordering;
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = env::temp_dir().join(format!(
                "cargo-lock-cochange-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("fixture dir");
            Snapshot { root }
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.root.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    impl Drop for Snapshot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A JSON string literal as Python's `json.dumps` writes it
    /// (`ensure_ascii`: non-ASCII and control characters as `\uXXXX`).
    fn json_string(text: &str) -> String {
        let mut out = String::from("\"");
        for ch in text.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 || !c.is_ascii() => {
                    let mut units = [0u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    /// The pin record in the shape `fb-only/check-pinned-reverie-crates.py
    /// --write-record` writes (`json.dumps(record, indent=2)`), with the
    /// pinned Reverie's manifests keyed by their path in that tree.
    fn pin_record(manifests: &[(&str, &str)]) -> String {
        let entries: Vec<String> = manifests
            .iter()
            .map(|(path, text)| format!("    {}: {}", json_string(path), json_string(text)))
            .collect();
        format!(
            "{{\n  \"pin\": \"{}\",\n  \"fbsource_rev\": \"{}\",\n  \"tree_digest\": \"{}\",\n  \
             \"manifests\": {{\n{}\n  }}\n}}\n",
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(64),
            entries.join(",\n")
        )
    }

    const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

    /// The pinned Reverie of the KVM fixtures: a workspace root with
    /// shared declarations, reverie-core (renamed dependency target,
    /// inherited, target-specific, optional, build and dev
    /// dependencies) and reverie-kvm-core, which declares tracing only
    /// when `tracing` is set.
    fn pinned_kvm_manifests(tracing: bool) -> Vec<(&'static str, String)> {
        let root = "[workspace]\nresolver = \"2\"\nmembers = [\n    \"reverie\",\n    \
                    \"reverie-kvm-core\",\n]\n\n[workspace.package]\nversion = \"0.5.7\"\n\n\
                    [workspace.dependencies]\nlibc = \"0.2.186\"\n";
        let core = "[package]\nname = \"reverie-core\"\nversion.workspace = true\n\n\
                    [features]\nserde = [\"dep:serde\"]\n\n[dependencies]\n\
                    libc.workspace = true\nserde = { version = \"1.0\", optional = true }\n\n\
                    [target.'cfg(target_arch = \"x86_64\")'.dependencies]\nraw-cpuid = \"11.0\"\n\n\
                    [build-dependencies]\ncc = \"1.2\"\n\n[dev-dependencies]\ntempfile = \"3\"\n";
        let kvm = format!(
            "[package]\nname = \"reverie-kvm-core\"\nversion = \"0.5.7\"\n\n[dependencies]\n\
             libc = \"0.2.186\"\n\
             reverie = {{ version = \"0.5.7\", path = \"../reverie\", package = \"reverie-core\" }}\n{}",
            if tracing {
                "tracing = \"0.1.41\"\n"
            } else {
                ""
            }
        );
        vec![
            ("Cargo.toml", root.to_string()),
            ("reverie/Cargo.toml", core.to_string()),
            ("reverie-kvm-core/Cargo.toml", kvm),
        ]
    }

    /// Hermit's root lock for the KVM fixtures: one Hermit member and the
    /// pinned Reverie's two packages, with tracing under reverie-kvm-core
    /// when `tracing` is set.
    fn kvm_root_lock(tracing: bool) -> String {
        let registry = |name: &str, version: &str| {
            format!(
                "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"{REGISTRY}\"\n\n"
            )
        };
        format!(
            "version = 4\n\n{}{}\
             [[package]]\nname = \"hermit-run-kvm\"\nversion = \"0.5.8\"\n\
             dependencies = [\n \"reverie-kvm-core\",\n]\n\n\
             {}{}\
             [[package]]\nname = \"reverie-core\"\nversion = \"0.5.7\"\n\
             dependencies = [\n \"cc\",\n \"libc\",\n \"raw-cpuid\",\n]\n\n\
             [[package]]\nname = \"reverie-kvm-core\"\nversion = \"0.5.7\"\n\
             dependencies = [\n \"libc\",\n \"reverie-core\",\n{}]\n\n{}",
            registry("cc", "1.2.30"),
            registry("cpufeatures", "0.2.17"),
            registry("libc", "0.2.186"),
            registry("raw-cpuid", "11.5.0"),
            if tracing { " \"tracing\",\n" } else { "" },
            if tracing {
                registry("tracing", "0.1.41")
            } else {
                String::new()
            },
        )
    }

    /// An fbsource-shaped snapshot for the KVM fixtures. Its in-tree
    /// Reverie is past the pin (its reverie-kvm-core declares tracing
    /// either way); the pin record holds the pinned manifests
    /// (`pin_tracing`), and Hermit's root lock records tracing under
    /// reverie-kvm-core when `lock_tracing` is set.
    fn kvm_snapshot(tag: &str, lock_tracing: bool, pin_tracing: bool) -> Snapshot {
        let tree = Snapshot::new(tag);
        tree.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"hermit-run-kvm\"]\n\n[workspace.dependencies]\n\
             reverie-kvm-core = { version = \"0.5.7\", path = \"reverie/reverie-kvm-core\" }\n",
        );
        tree.write(
            "hermit-run-kvm/Cargo.toml",
            "[package]\nname = \"hermit-run-kvm\"\nversion = \"0.5.8\"\n\n[dependencies]\n\
             reverie-kvm-core.workspace = true\n",
        );
        tree.write("Cargo.lock", &kvm_root_lock(lock_tracing));
        for (rel, text) in pinned_kvm_manifests(true) {
            tree.write(&format!("reverie/{rel}"), &text);
        }
        tree.write(
            "liteinst-runtime-build/Cargo.toml",
            "[workspace]\nmembers = [\"runtime\"]\n\
             \n[package]\nname = \"hermit-liteinst-runtime-build\"\nversion = \"0.5.7\"\n",
        );
        tree.write(
            "liteinst-runtime-build/runtime/Cargo.toml",
            "[package]\nname = \"hermit-liteinst-runtime-artifact\"\nversion = \"0.5.7\"\n",
        );
        tree.write(
            "liteinst-runtime-build/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"hermit-liteinst-runtime-artifact\"\n\
             version = \"0.5.7\"\n\n[[package]]\nname = \"hermit-liteinst-runtime-build\"\n\
             version = \"0.5.7\"\n",
        );
        tree.write(
            "reverie/reverie-liteinst/extract-harness/Cargo.toml",
            "[package]\nname = \"s5b-extract-harness\"\nversion = \"0.0.0\"\n\
             \n[workspace]\n\n[dependencies]\nlibc = \"0.2.186\"\n",
        );
        tree.write(
            "reverie/reverie-liteinst/extract-harness/Cargo.lock",
            &format!(
                "version = 4\n\n[[package]]\nname = \"libc\"\nversion = \"0.2.186\"\n\
                 source = \"{REGISTRY}\"\n\n[[package]]\nname = \"s5b-extract-harness\"\n\
                 version = \"0.0.0\"\ndependencies = [\n \"libc\",\n]\n"
            ),
        );
        let pinned = pinned_kvm_manifests(pin_tracing);
        let entries: Vec<(&str, &str)> = pinned
            .iter()
            .map(|(rel, text)| (*rel, text.as_str()))
            .collect();
        tree.write("fb-only/reverie-pin-record.json", &pin_record(&entries));
        tree.write("reverie.submodule.txt", &pin_marker());
        tree
    }

    /// The bump-note case. Hermit's root lock records tracing under
    /// reverie-kvm-core, which the in-tree Reverie declares but the
    /// pinned Reverie (the one the export builds against) does not, so
    /// locked open-source builds fail until the pin moves. The in-tree
    /// mode names it against the pin record and doesn't block, because
    /// this diff can't make the bump.
    #[test]
    fn in_tree_root_lock_is_judged_against_the_pin_record() {
        let tree = kvm_snapshot("kvm-red", true, false);
        assert_eq!(
            check_tree(&tree.root, ReverieSource::InTree).expect("tree check runs"),
            0,
            "a root-lock edge the pinned manifest lacks needs a bump"
        );
        let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
        assert_eq!(
            verdict.bump_notes,
            [
                "  reverie-kvm-core (in Cargo.lock) vs pinned reverie/reverie-kvm-core/Cargo.toml: \
                 locked dependency tracing is no longer declared"
            ],
            "the note names the package and the dependency"
        );
        assert_eq!(verdict.judged_pinned, 2, "both pinned packages are judged");
    }

    /// The green cases next to the red one: the lock before the change
    /// (no tracing anywhere) and after the repin (tracing at the pin and
    /// in the lock) pass. Neither needs reverie-core's optional serde
    /// (not locked), dev-only tempfile (never locked for a package
    /// outside the lock's workspace), or a locked serde that some feature
    /// enables; the target-specific raw-cpuid and the build-time cc are
    /// locked and must stay declared.
    #[test]
    fn in_tree_root_lock_green_before_the_change_and_after_the_repin() {
        for (tag, lock_tracing, pin_tracing) in
            [("kvm-before", false, false), ("kvm-repin", true, true)]
        {
            let tree = kvm_snapshot(tag, lock_tracing, pin_tracing);
            let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
            assert!(verdict.stale.is_empty(), "{tag}: {:?}", verdict.stale);
            assert_eq!(
                verdict.judged_pinned, 2,
                "{tag}: both pinned packages are judged"
            );
            assert_eq!(
                check_tree(&tree.root, ReverieSource::InTree).expect("tree check runs"),
                0,
                "{tag} must pass"
            );
        }
        // reverie-core's optional serde, locked although no feature the
        // resolution switches on enables it: noted. With the member
        // switching reverie-core's serde feature on, the same lock passes.
        let tree = kvm_snapshot("kvm-serde", false, false);
        let lock = kvm_root_lock(false)
            .replace(
                "dependencies = [\n \"cc\",\n \"libc\",\n \"raw-cpuid\",\n]",
                "dependencies = [\n \"cc\",\n \"libc\",\n \"raw-cpuid\",\n \"serde\",\n]",
            )
            .replace(
                "version = 4\n\n",
                &format!(
                    "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.219\"\n\
                     source = \"{REGISTRY}\"\n\n"
                ),
            );
        tree.write("Cargo.lock", &lock);
        let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
        assert_eq!(
            verdict.bump_notes,
            [
                "  reverie-core (in Cargo.lock) vs pinned reverie/reverie/Cargo.toml: locked \
              dependency serde is optional, and no feature the lock's resolution switches on \
              enables it"
            ]
        );
        tree.write(
            "hermit-run-kvm/Cargo.toml",
            "[package]\nname = \"hermit-run-kvm\"\nversion = \"0.5.8\"\n\n[dependencies]\n\
             reverie-core = { version = \"0.5.7\", path = \"../reverie/reverie\", features = [\"serde\"] }\n\
             reverie-kvm-core.workspace = true\n",
        );
        tree.write(
            "Cargo.lock",
            &lock.replace(
                "dependencies = [\n \"reverie-kvm-core\",\n]",
                "dependencies = [\n \"reverie-core\",\n \"reverie-kvm-core\",\n]",
            ),
        );
        assert_eq!(
            check_tree(&tree.root, ReverieSource::InTree).expect("tree check runs"),
            0,
            "a locked optional dependency a member's feature switches on passes"
        );
        // Dropping the target-specific raw-cpuid from the lock is noted:
        // the lock records every target's dependencies. This lock also
        // lacks the member's own edge to reverie-core.
        tree.write(
            "Cargo.lock",
            &kvm_root_lock(false).replace(" \"raw-cpuid\",\n]", "]"),
        );
        let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
        assert_eq!(
            verdict.bump_notes,
            [
                "  hermit-run-kvm/Cargo.toml vs Cargo.lock: new dependency reverie-core is not in the \
              lock",
                "  reverie-core (in Cargo.lock) vs pinned reverie/reverie/Cargo.toml: \
              new dependency raw-cpuid is not in the lock"
            ]
        );
    }

    /// One bad entry never hides another: two pinned packages that no
    /// longer fit the pin are both named.
    #[test]
    fn two_pinned_packages_out_of_step_are_both_reported() {
        // Two independent faults: tracing under reverie-kvm-core (the pin
        // lacks it) and reverie-core's target-specific raw-cpuid missing.
        let tree = kvm_snapshot("kvm-two", true, false);
        tree.write(
            "Cargo.lock",
            &kvm_root_lock(true).replace(" \"raw-cpuid\",\n]", "]"),
        );
        let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
        assert_eq!(
            verdict.bump_notes,
            [
                "  reverie-core (in Cargo.lock) vs pinned reverie/reverie/Cargo.toml: \
                 new dependency raw-cpuid is not in the lock",
                "  reverie-kvm-core (in Cargo.lock) vs pinned reverie/reverie-kvm-core/Cargo.toml: \
                 locked dependency tracing is no longer declared",
            ]
        );
        assert!(verdict.stale.is_empty(), "the bump note doesn't block");
        assert_eq!(
            check_tree(&tree.root, ReverieSource::InTree).expect("tree check runs"),
            0
        );
        // One fault seen from two packages: reverie-core takes its
        // version from the pinned workspace root (`version.workspace =
        // true`, 0.5.7) and the lock says 0.5.6, which reverie-kvm-core's
        // requirement also excludes. Both are named.
        let tree = kvm_snapshot("kvm-version", false, false);
        tree.write(
            "Cargo.lock",
            &kvm_root_lock(false).replace(
                "name = \"reverie-core\"\nversion = \"0.5.7\"",
                "name = \"reverie-core\"\nversion = \"0.5.6\"",
            ),
        );
        let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
        assert_eq!(
            verdict.bump_notes,
            [
                "  reverie-core (in Cargo.lock) vs pinned reverie/reverie/Cargo.toml: \
                 package version 0.5.7 != locked 0.5.6",
                "  reverie-kvm-core (in Cargo.lock) vs pinned reverie/reverie-kvm-core/Cargo.toml: \
                 requirement \"0.5.7\" on reverie-core excludes locked 0.5.6",
            ]
        );
    }

    #[test]
    fn dotted_version_inheritance_is_parsed() {
        for text in [
            "[package]\nname = \"x\"\nversion.workspace = true\n",
            "[package]\nname = \"x\"\nversion . workspace = true\n",
            "[package]\nname = \"x\"\nversion = { workspace = true }\n",
        ] {
            let manifest = parse_manifest(text);
            assert!(manifest.version_inherited, "{text:?}");
            assert_eq!(manifest.version, None, "{text:?}");
        }
    }

    /// A Hermit checkout's reverie/ is the pin, so the same root-lock
    /// judgement runs against the tree's manifests there, in both
    /// directions: an edge the pin lacks and a pinned dependency the
    /// lock lacks.
    #[test]
    fn hermit_checkout_root_lock_is_judged_against_its_reverie() {
        // The tree's reverie/ declares tracing under reverie-kvm-core.
        let tree = kvm_snapshot("kvm-checkout", true, false);
        assert_eq!(
            check_tree(&tree.root, ReverieSource::Pinned).expect("tree check runs"),
            0,
            "lock and reverie/ agree"
        );
        tree.write("Cargo.lock", &kvm_root_lock(false));
        let verdict = judge_tree(&tree.root, ReverieSource::Pinned).expect("tree check runs");
        assert_eq!(
            verdict.stale,
            [
                "  reverie-kvm-core (in Cargo.lock) vs pinned reverie/reverie-kvm-core/Cargo.toml: \
              new dependency tracing is not in the lock"
            ]
        );
        assert_eq!(verdict.pinned_source, "the tree's reverie/");
    }

    /// liteinst-runtime-build/Cargo.lock records the pin too: in fbsource
    /// its Reverie packages are judged against the pin record, not
    /// excused, and not against the in-tree Reverie.
    #[test]
    fn in_tree_nested_lock_reverie_packages_are_judged_against_the_pin_record() {
        let tree = kvm_snapshot("kvm-nested", false, false);
        tree.write(
            "liteinst-runtime-build/runtime/Cargo.toml",
            "[package]\nname = \"hermit-liteinst-runtime-artifact\"\nversion = \"0.5.7\"\n\n\
             [dependencies]\n\
             reverie-kvm-core = { version = \"0.5.7\", path = \"../../reverie/reverie-kvm-core\" }\n",
        );
        let nested_lock = |tracing: bool| {
            kvm_root_lock(tracing).replace(
                "[[package]]\nname = \"hermit-run-kvm\"\nversion = \"0.5.8\"\n\
                     dependencies = [\n \"reverie-kvm-core\",\n]\n\n",
                "[[package]]\nname = \"hermit-liteinst-runtime-artifact\"\n\
                     version = \"0.5.7\"\ndependencies = [\n \"reverie-kvm-core\",\n]\n\n\
                     [[package]]\nname = \"hermit-liteinst-runtime-build\"\n\
                     version = \"0.5.7\"\n\n",
            )
        };
        tree.write("liteinst-runtime-build/Cargo.lock", &nested_lock(false));
        let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
        assert!(verdict.stale.is_empty(), "{:?}", verdict.stale);
        // Two pinned packages in each of the two locks.
        assert_eq!(verdict.judged_pinned, 4);
        // The in-tree Reverie declares tracing; the pin does not. A nested
        // lock that followed the in-tree Reverie is noted by name.
        tree.write("liteinst-runtime-build/Cargo.lock", &nested_lock(true));
        let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
        assert_eq!(
            verdict.bump_notes,
            [
                "  reverie-kvm-core (in liteinst-runtime-build/Cargo.lock) vs pinned \
              reverie/reverie-kvm-core/Cargo.toml: locked dependency tracing is no longer declared"
            ]
        );
    }

    /// A Hermit member's manifest edit needs its root lock entry in the
    /// same diff, in both modes: a dependency, and a version.
    #[test]
    fn hermit_root_members_are_judged_against_the_root_lock() {
        for mode in BOTH {
            for (edit, reason) in [
                (
                    "version = \"0.5.8\"\n\n[dependencies]\nserde_yaml = \"0.9\"\n",
                    "new dependency serde_yaml is not in the lock",
                ),
                (
                    "version = \"0.5.9\"\n\n[dependencies]\n",
                    "package version 0.5.9 != locked 0.5.8",
                ),
            ] {
                let tree = kvm_snapshot("member-stale", false, false);
                if mode == ReverieSource::Pinned {
                    for (rel, text) in pinned_kvm_manifests(false) {
                        tree.write(&format!("reverie/{rel}"), &text);
                    }
                }
                tree.write(
                    "hermit-run-kvm/Cargo.toml",
                    &format!(
                        "[package]\nname = \"hermit-run-kvm\"\n{edit}\
                         reverie-kvm-core.workspace = true\n"
                    ),
                );
                let verdict = judge_tree(&tree.root, mode).expect("tree check runs");
                assert_eq!(
                    verdict.stale,
                    [format!(
                        "  hermit-run-kvm/Cargo.toml vs Cargo.lock: {reason}"
                    )],
                    "{mode:?}"
                );
                assert_eq!(check_tree(&tree.root, mode).expect("tree check runs"), 1);
            }
        }
    }

    /// A Hermit member that starts using a Reverie crate the pin lacks
    /// needs a bump, whether or not its lock already names the crate. A
    /// second, unrelated stale edge of the same member still blocks.
    #[test]
    fn a_reverie_crate_newer_than_the_pin_is_a_note() {
        let tree = kvm_snapshot("member-new-crate", false, false);
        let member = |extra: &str| {
            format!(
                "[package]\nname = \"hermit-run-kvm\"\nversion = \"0.5.8\"\n\n[dependencies]\n\
                 reverie-kvm-core.workspace = true\n\
                 reverie-new = {{ version = \"0.5.7\", path = \"../reverie/reverie-new\" }}\n{extra}"
            )
        };
        let root = pinned_kvm_manifests(true)[0]
            .1
            .replace("members = [\n", "members = [\n    \"reverie-new\",\n");
        tree.write("reverie/Cargo.toml", &root);
        tree.write(
            "reverie/reverie-new/Cargo.toml",
            "[package]\nname = \"reverie-new\"\nversion = \"0.5.7\"\n",
        );
        tree.write("hermit-run-kvm/Cargo.toml", &member(""));
        let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
        assert!(verdict.stale.is_empty(), "{:?}", verdict.stale);
        assert_eq!(
            verdict.bump_notes,
            [
                "  hermit-run-kvm/Cargo.toml vs Cargo.lock: new dependency reverie-new is not in \
              the lock"
            ]
        );
        tree.write(
            "hermit-run-kvm/Cargo.toml",
            &member("serde_yaml = \"0.9\"\n"),
        );
        let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
        assert_eq!(
            verdict.stale,
            [
                "  hermit-run-kvm/Cargo.toml vs Cargo.lock: new dependency serde_yaml is not in \
              the lock"
            ]
        );
    }

    /// The in-tree mode reads the pin record and fails closed on a
    /// missing, damaged or incomplete one; a pinned package the record
    /// lacks is noted by name, and a record that names one twice is refused.
    #[test]
    fn pin_record_problems_fail_closed_by_name() {
        let tree = kvm_snapshot("kvm-record", false, false);
        let record = tree.root.join("fb-only/reverie-pin-record.json");
        let good = std::fs::read_to_string(&record).unwrap();
        std::fs::remove_file(&record).unwrap();
        let error = check_tree(&tree.root, ReverieSource::InTree).expect_err("must refuse");
        assert!(
            error.contains("fb-only/reverie-pin-record.json not found in the tree"),
            "{error}"
        );
        for (bad, why) in [
            ("{\"pin\": \"x\"}\n", "no \"manifests\" field"),
            (
                "{\"manifests\": {\"Cargo.toml\": \"\"}}\n",
                "\"pin\" field is missing",
            ),
            ("{\"manifests\": {}}\n", "\"manifests\" field is empty"),
            (
                "{\"manifests\": {\"Cargo.toml\": 3}}\n",
                "a value other than an object or a string",
            ),
            ("{\"manifests\": {\"Cargo.toml\": {}}}\n", "is not a string"),
            (
                "{\"manifests\": {\"../Cargo.toml\": \"\"}}\n",
                "not a relative Cargo.toml path",
            ),
            (
                "{\"manifests\": {\"src/lib.rs\": \"\"}}\n",
                "not a relative Cargo.toml path",
            ),
            ("[]", "a value other than an object or a string"),
        ] {
            tree.write("fb-only/reverie-pin-record.json", bad);
            let error = check_tree(&tree.root, ReverieSource::InTree).expect_err("must refuse");
            assert!(
                error.contains("is unusable") && error.contains(why),
                "{bad}: {error}"
            );
        }
        // The record lacks reverie-core.
        let pinned = pinned_kvm_manifests(false);
        tree.write(
            "fb-only/reverie-pin-record.json",
            &pin_record(&[
                ("Cargo.toml", &pinned[0].1),
                ("reverie-kvm-core/Cargo.toml", &pinned[2].1),
            ]),
        );
        let verdict = judge_tree(&tree.root, ReverieSource::InTree).expect("tree check runs");
        assert_eq!(
            verdict.bump_notes,
            [
                "  reverie-core (in Cargo.lock) is not a package of the pinned Reverie \
              (the pin record fb-only/reverie-pin-record.json)"
            ]
        );
        // Two pinned manifests name reverie-core.
        tree.write(
            "fb-only/reverie-pin-record.json",
            &pin_record(&[
                ("Cargo.toml", &pinned[0].1),
                ("reverie/Cargo.toml", &pinned[1].1),
                ("reverie-copy/Cargo.toml", &pinned[1].1),
                ("reverie-kvm-core/Cargo.toml", &pinned[2].1),
            ]),
        );
        let error = check_tree(&tree.root, ReverieSource::InTree).expect_err("must refuse");
        assert!(
            error.contains("is unusable")
                && error.contains("package reverie-core is named by more than one manifest"),
            "{error}"
        );
        tree.write("fb-only/reverie-pin-record.json", &good);
        assert_eq!(
            check_tree(&tree.root, ReverieSource::InTree).expect("tree check runs"),
            0
        );
    }

    #[test]
    fn json_reader_takes_the_records_shape_and_refuses_the_rest() {
        // As `json.dumps(record, indent=2)` writes it (ensure_ascii).
        let text = "{\n  \"pin\": \"p\",\n  \"manifests\": {\n    \"Cargo.toml\": \
                    \"[package]\\nname = \\\"a\\\"\\t\\u00e9\\ud83d\\ude00 \\\\ \\/\"\n  }\n}\n";
        assert_eq!(
            parse_json(text),
            Ok(Json::Obj(vec![
                ("pin".to_string(), Json::Str("p".to_string())),
                (
                    "manifests".to_string(),
                    Json::Obj(vec![(
                        "Cargo.toml".to_string(),
                        Json::Str("[package]\nname = \"a\"\t\u{e9}\u{1f600} \\ /".to_string())
                    )])
                ),
            ]))
        );
        // The test encoder mirrors json.dumps for every character class.
        let tricky = "q\"b\\s/\u{1}\u{7f}\u{e9}\u{1f600}\r\n\t";
        assert_eq!(
            parse_json(&json_string(tricky)),
            Ok(Json::Str(tricky.to_string()))
        );
        for bad in [
            "",
            "{",
            "{\"a\": \"b\",}",
            "{\"a\": \"b\" \"c\": \"d\"}",
            "{\"a\": \"b\", \"a\": \"c\"}",
            "{\"a\": 1}",
            "{\"a\": true}",
            "{\"a\": null}",
            "{\"a\": [\"b\"]}",
            "\"\\ud83d\"",
            "\"\\ude00\"",
            "\"\\ud83dx\"",
            "\"\\u12\"",
            "\"\\x\"",
            "\"tab\there\"",
            "\"unterminated",
            "{} {}",
            "{a: \"b\"}",
        ] {
            assert!(parse_json(bad).is_err(), "must refuse {bad:?}");
        }
        let deep = format!("{}\"x\"{}", "{\"k\": ".repeat(20), "}".repeat(20));
        assert!(parse_json(&deep).unwrap_err().contains("nested too deeply"));
    }

    /// The pin for the feature fixtures: the pin record's (`pin_record`).
    fn pin_marker() -> String {
        format!("Subproject commit {}\n", "a".repeat(40))
    }

    /// Pinned reverie-b of the feature fixtures: feature `f` is `f_value`
    /// and reverie-c is an optional dependency.
    fn pinned_b(f_value: &str) -> String {
        format!(
            "[package]\nname = \"reverie-b\"\nversion = \"0.5.7\"\n\n[features]\nf = {f_value}\n\n\
             [dependencies]\n\
             reverie-c = {{ version = \"0.5.7\", path = \"../reverie-c\", optional = true }}\n"
        )
    }

    /// Hermit's root lock for the feature fixtures: the member, reverie-b
    /// (listing reverie-c when `b_has_c`), and a reverie-c entry when
    /// `c_entry`.
    fn feature_lock(b_has_c: bool, c_entry: bool) -> String {
        format!(
            "version = 4\n\n[[package]]\nname = \"hermit-m\"\nversion = \"0.5.8\"\n\
             dependencies = [\n \"reverie-b\",\n]\n\n\
             [[package]]\nname = \"reverie-b\"\nversion = \"0.5.7\"\n{}{}",
            if b_has_c {
                "dependencies = [\n \"reverie-c\",\n]\n"
            } else {
                ""
            },
            if c_entry {
                "\n[[package]]\nname = \"reverie-c\"\nversion = \"0.5.7\"\n"
            } else {
                ""
            }
        )
    }

    /// A Hermit-shaped tree whose one member depends on the pinned
    /// reverie-b with `features = ["f"]`. reverie/ and the pin record hold
    /// the same pinned manifests, so both modes judge the same pin.
    fn feature_snapshot(tag: &str, b_manifest: &str, root_lock: &str) -> Snapshot {
        let tree = Snapshot::new(tag);
        tree.write("Cargo.toml", "[workspace]\nmembers = [\"hermit-m\"]\n");
        tree.write(
            "hermit-m/Cargo.toml",
            "[package]\nname = \"hermit-m\"\nversion = \"0.5.8\"\n\n[dependencies]\n\
             reverie-b = { version = \"0.5.7\", path = \"../reverie/reverie-b\", features = [\"f\"] }\n",
        );
        tree.write("Cargo.lock", root_lock);
        let root = "[workspace]\nmembers = [\"reverie-b\", \"reverie-c\"]\n";
        let c = "[package]\nname = \"reverie-c\"\nversion = \"0.5.7\"\n";
        for (rel, text) in [
            ("Cargo.toml", root),
            ("reverie-b/Cargo.toml", b_manifest),
            ("reverie-c/Cargo.toml", c),
        ] {
            tree.write(&format!("reverie/{rel}"), text);
        }
        tree.write(
            "fb-only/reverie-pin-record.json",
            &pin_record(&[
                ("Cargo.toml", root),
                ("reverie-b/Cargo.toml", b_manifest),
                ("reverie-c/Cargo.toml", c),
            ]),
        );
        tree.write("reverie.submodule.txt", &pin_marker());
        tree.write(
            "liteinst-runtime-build/Cargo.toml",
            "[workspace]\nmembers = [\"runtime\"]\n\
             \n[package]\nname = \"hermit-liteinst-runtime-build\"\nversion = \"0.5.7\"\n",
        );
        tree.write(
            "liteinst-runtime-build/runtime/Cargo.toml",
            "[package]\nname = \"hermit-liteinst-runtime-artifact\"\nversion = \"0.5.7\"\n",
        );
        tree.write(
            "liteinst-runtime-build/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"hermit-liteinst-runtime-artifact\"\n\
             version = \"0.5.7\"\n\n[[package]]\nname = \"hermit-liteinst-runtime-build\"\n\
             version = \"0.5.7\"\n",
        );
        tree.write(
            "reverie/reverie-liteinst/extract-harness/Cargo.toml",
            "[package]\nname = \"s5b-extract-harness\"\nversion = \"0.0.0\"\n\n[workspace]\n",
        );
        tree.write(
            "reverie/reverie-liteinst/extract-harness/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"s5b-extract-harness\"\nversion = \"0.0.0\"\n",
        );
        tree
    }

    const BOTH: [ReverieSource; 2] = [ReverieSource::InTree, ReverieSource::Pinned];

    /// R1 red, the seat's reproduction: a feature the member switches on
    /// turns on reverie-c at the pin, but the lock lacks it (and the
    /// reverse). Cargo refuses both locks; a Hermit checkout refuses
    /// them here too, while fbsource puts them in the bump note.
    #[test]
    fn feature_switched_optional_edges_are_judged_both_ways() {
        let tree = feature_snapshot(
            "feat-missing",
            &pinned_b("[\"dep:reverie-c\"]"),
            &feature_lock(false, false),
        );
        for mode in BOTH {
            assert_eq!(
                check_tree(&tree.root, mode).expect("tree check runs"),
                i32::from(mode == ReverieSource::Pinned),
                "a switched-on optional edge missing from the lock must block only in a Hermit checkout ({mode:?})"
            );
        }
        let tree = feature_snapshot(
            "feat-unswitched",
            &pinned_b("[]"),
            &feature_lock(true, true),
        );
        for mode in BOTH {
            assert_eq!(
                check_tree(&tree.root, mode).expect("tree check runs"),
                i32::from(mode == ReverieSource::Pinned),
                "a locked optional edge no enabled feature switches on must block only in a Hermit checkout ({mode:?})"
            );
        }
    }

    /// R2 red: the marker moved and the record did not; the record no
    /// longer describes the pin, so the in-tree mode must refuse.
    #[test]
    fn pin_record_must_name_the_marker_pin() {
        let tree = feature_snapshot("pin-moved", &pinned_b("[]"), &feature_lock(false, false));
        tree.write(
            "reverie.submodule.txt",
            &format!("Subproject commit {}\n", "e".repeat(40)),
        );
        let error = check_tree(&tree.root, ReverieSource::InTree).expect_err("must refuse");
        assert!(
            error.contains(&"e".repeat(40)) && error.contains(&"a".repeat(40)),
            "{error}"
        );
    }

    /// R3 red: a lock entry nothing depends on is one Cargo would not
    /// record, in the root lock and in the nested lock, even when the pin
    /// has its package.
    #[test]
    fn lock_entries_nothing_depends_on_are_refused() {
        let tree = feature_snapshot("orphan-root", &pinned_b("[]"), &feature_lock(false, true));
        for mode in BOTH {
            assert_eq!(
                check_tree(&tree.root, mode).expect("tree check runs"),
                1,
                "an unreachable root-lock entry must refuse ({mode:?})"
            );
        }
        let tree = feature_snapshot(
            "orphan-nested",
            &pinned_b("[]"),
            &feature_lock(false, false),
        );
        // The in-tree Reverie no longer has reverie-c; the pin does.
        tree.write(
            "reverie/Cargo.toml",
            "[workspace]\nmembers = [\"reverie-b\"]\n",
        );
        tree.write(
            "liteinst-runtime-build/runtime/Cargo.toml",
            "[package]\nname = \"hermit-liteinst-runtime-artifact\"\nversion = \"0.5.7\"\n\n\
             [dependencies]\nreverie-b = { version = \"0.5.7\", path = \"../../reverie/reverie-b\" }\n",
        );
        tree.write(
            "liteinst-runtime-build/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"hermit-liteinst-runtime-artifact\"\n\
             version = \"0.5.7\"\ndependencies = [\n \"reverie-b\",\n]\n\n\
             [[package]]\nname = \"hermit-liteinst-runtime-build\"\nversion = \"0.5.7\"\n\n\
             [[package]]\nname = \"reverie-b\"\nversion = \"0.5.7\"\n\n\
             [[package]]\nname = \"reverie-c\"\nversion = \"0.5.7\"\n",
        );
        assert_eq!(
            check_tree(&tree.root, ReverieSource::InTree).expect("tree check runs"),
            1,
            "an unreachable nested-lock entry the pin has must refuse"
        );
    }

    /// R4 red: a TOML literal string the judge cannot read is refused by
    /// name, never skipped: a package version, and a requirement.
    #[test]
    fn unreadable_literal_strings_are_refused() {
        let literal_version = pinned_b("[]").replace(
            "version = \"0.5.7\"\n\n[features]",
            "version = '0.5.8'\n\n[features]",
        );
        let tree = feature_snapshot(
            "literal-version",
            &literal_version,
            &feature_lock(false, false),
        );
        for mode in BOTH {
            assert_eq!(
                check_tree(&tree.root, mode).expect("tree check runs"),
                1,
                "a literal-string package version must refuse ({mode:?})"
            );
        }
        let literal_req = pinned_b("[\"dep:reverie-c\"]")
            .replace("version = \"0.5.7\", path", "version = '0.6', path");
        let tree = feature_snapshot("literal-req", &literal_req, &feature_lock(true, true));
        for mode in BOTH {
            assert_eq!(
                check_tree(&tree.root, mode).expect("tree check runs"),
                1,
                "a literal-string requirement must refuse ({mode:?})"
            );
        }
    }

    /// Every finding of both modes for a feature fixture, blocking and
    /// bump note together: these cases test the judgement, while the
    /// exit-code cases test which half blocks.
    fn stale_both(tree: &Snapshot) -> [Vec<String>; 2] {
        BOTH.map(|mode| {
            let verdict = judge_tree(&tree.root, mode).expect("tree check runs");
            let mut lines = verdict.stale;
            lines.extend(verdict.bump_notes);
            lines
        })
    }

    const B_LABEL: &str = "  reverie-b (in Cargo.lock) vs pinned reverie/reverie-b/Cargo.toml";

    /// R1 by name, and the green on each side.
    #[test]
    fn feature_switched_optional_edges_are_named() {
        let on = pinned_b("[\"dep:reverie-c\"]");
        let off = pinned_b("[]");
        let missing = format!(
            "{B_LABEL}: optional dependency reverie-c is switched on by an enabled feature, but \
             is not in the lock"
        );
        let unswitched = format!(
            "{B_LABEL}: locked dependency reverie-c is optional, and no feature the lock's \
             resolution switches on enables it"
        );
        let tree = feature_snapshot("feat-missing-named", &on, &feature_lock(false, false));
        assert_eq!(stale_both(&tree), [vec![missing.clone()], vec![missing]]);
        let tree = feature_snapshot("feat-unswitched-named", &off, &feature_lock(true, true));
        assert_eq!(
            stale_both(&tree),
            [vec![unswitched.clone()], vec![unswitched]]
        );
        for (tag, b, lock) in [
            ("feat-green-on", &on, feature_lock(true, true)),
            ("feat-green-off", &off, feature_lock(false, false)),
        ] {
            let tree = feature_snapshot(tag, b, &lock);
            assert_eq!(
                stale_both(&tree),
                [Vec::<String>::new(), Vec::new()],
                "{tag}"
            );
        }
    }

    /// How Cargo's resolution switches features on, case by case, in both
    /// directions: every member feature is on; an edge's `features` and
    /// `default-features`; implicit features and `dep:` namespacing; weak
    /// `x?/f`; renamed keys; and a feature asked for that is not declared.
    #[test]
    fn feature_resolution_follows_cargo() {
        let member = |edge: &str, features: &str| {
            format!(
                "[package]\nname = \"hermit-m\"\nversion = \"0.5.8\"\n\n{features}[dependencies]\n\
                 reverie-b = {{ version = \"0.5.7\", path = \"../reverie/reverie-b\"{edge} }}\n"
            )
        };
        let with_b = |b: String, lock: String, m: String| {
            move |tag: &str| {
                let tree = feature_snapshot(tag, &b, &lock);
                tree.write("hermit-m/Cargo.toml", &m);
                stale_both(&tree)
            }
        };
        let clean = [Vec::<String>::new(), Vec::new()];
        let missing = format!(
            "{B_LABEL}: optional dependency reverie-c is switched on by an enabled feature, but \
             is not in the lock"
        );
        let unswitched = format!(
            "{B_LABEL}: locked dependency reverie-c is optional, and no feature the lock's \
             resolution switches on enables it"
        );
        let both = |line: &String| [vec![line.clone()], vec![line.clone()]];
        // A member's own features are all on, even non-default ones.
        let m = member("", "[features]\ng = [\"reverie-b/f\"]\n\n");
        let b = pinned_b("[\"dep:reverie-c\"]");
        assert_eq!(
            with_b(b.clone(), feature_lock(true, true), m.clone())("feat-member"),
            clean
        );
        assert_eq!(
            with_b(b, feature_lock(false, false), m)("feat-member-missing"),
            both(&missing)
        );
        // `default-features = false` keeps `default` off; leaving it on switches it on.
        let b = pinned_b("[]").replace("f = []", "default = [\"dep:reverie-c\"]\nf = []");
        let no_default = member(", default-features = false, features = [\"f\"]", "");
        assert_eq!(
            with_b(b.clone(), feature_lock(false, false), no_default.clone())("feat-nodefault"),
            clean
        );
        assert_eq!(
            with_b(b.clone(), feature_lock(true, true), no_default)("feat-nodefault-locked"),
            both(&unswitched)
        );
        let default = member(", features = [\"f\"]", "");
        assert_eq!(
            with_b(b.clone(), feature_lock(true, true), default.clone())("feat-default"),
            clean
        );
        assert_eq!(
            with_b(b, feature_lock(false, false), default)("feat-default-missing"),
            both(&missing)
        );
        // The implicit feature of an optional dependency switches it on...
        let implicit = member(", features = [\"reverie-c\"]", "");
        assert_eq!(
            with_b(pinned_b("[]"), feature_lock(true, true), implicit.clone())("feat-implicit"),
            clean
        );
        // ...unless a `dep:` entry names the dependency: then it is no feature.
        let b = pinned_b("[]").replace("f = []", "f = []\ng = [\"dep:reverie-c\"]");
        let undeclared = format!(
            "{B_LABEL}: switches on or is asked for feature(s) it does not declare: reverie-c"
        );
        assert_eq!(
            with_b(b, feature_lock(false, false), implicit)("feat-namespaced"),
            both(&undeclared)
        );
        // A weak `x?/f` still records x in the lock: Cargo's resolution
        // (not its build) counts it like `x/f`.
        let b = pinned_b("[\"reverie-c?/x\"]");
        let m = member(", features = [\"f\"]", "");
        let c_with_x =
            "[package]\nname = \"reverie-c\"\nversion = \"0.5.7\"\n\n[features]\nx = []\n";
        let weak = |tag: &str, lock: String| {
            let tree = feature_snapshot(tag, &b, &lock);
            tree.write("hermit-m/Cargo.toml", &m);
            tree.write("reverie/reverie-c/Cargo.toml", c_with_x);
            tree.write(
                "fb-only/reverie-pin-record.json",
                &pin_record(&[
                    (
                        "Cargo.toml",
                        "[workspace]\nmembers = [\"reverie-b\", \"reverie-c\"]\n",
                    ),
                    ("reverie-b/Cargo.toml", &b),
                    ("reverie-c/Cargo.toml", c_with_x),
                ]),
            );
            stale_both(&tree)
        };
        assert_eq!(weak("feat-weak", feature_lock(true, true)), clean);
        assert_eq!(
            weak("feat-weak-missing", feature_lock(false, false)),
            both(&missing)
        );
        // Asking a dependency for a feature it does not declare is refused,
        // as Cargo's resolution refuses it.
        let undeclared_x = "  reverie-c (in Cargo.lock) vs pinned reverie/reverie-c/Cargo.toml: \
                            switches on or is asked for feature(s) it does not declare: x";
        assert_eq!(
            with_b(b.clone(), feature_lock(true, true), m.clone())("feat-weak-undeclared"),
            [
                vec![undeclared_x.to_string()],
                vec![undeclared_x.to_string()]
            ]
        );
        // Features name a renamed dependency by its key; the lock by its package.
        let b = pinned_b("[\"dep:cee\"]").replace(
            "reverie-c = { version",
            "cee = { package = \"reverie-c\", version",
        );
        assert_eq!(
            with_b(b.clone(), feature_lock(true, true), m.clone())("feat-renamed"),
            clean
        );
        assert_eq!(
            with_b(b, feature_lock(false, false), m.clone())("feat-renamed-missing"),
            both(&missing)
        );
        // Through two packages: f asks reverie-c for x, which switches on reverie-d.
        let tree = feature_snapshot(
            "feat-transitive",
            &pinned_b("[\"reverie-c/x\"]"),
            &format!(
                "{}dependencies = [\n \"reverie-d\",\n]\n\n[[package]]\nname = \"reverie-d\"\n\
                 version = \"0.5.7\"\n",
                feature_lock(true, true)
            ),
        );
        tree.write("hermit-m/Cargo.toml", &m);
        let c = "[package]\nname = \"reverie-c\"\nversion = \"0.5.7\"\n\n[features]\n\
                 x = [\"dep:reverie-d\"]\n\n[dependencies]\n\
                 reverie-d = { version = \"0.5.7\", path = \"../reverie-d\", optional = true }\n";
        let d = "[package]\nname = \"reverie-d\"\nversion = \"0.5.7\"\n";
        let root = "[workspace]\nmembers = [\"reverie-b\", \"reverie-c\", \"reverie-d\"]\n";
        let b = pinned_b("[\"reverie-c/x\"]");
        for (rel, text) in [
            ("Cargo.toml", root),
            ("reverie-c/Cargo.toml", c),
            ("reverie-d/Cargo.toml", d),
        ] {
            tree.write(&format!("reverie/{rel}"), text);
        }
        tree.write(
            "fb-only/reverie-pin-record.json",
            &pin_record(&[
                ("Cargo.toml", root),
                ("reverie-b/Cargo.toml", &b),
                ("reverie-c/Cargo.toml", c),
                ("reverie-d/Cargo.toml", d),
            ]),
        );
        assert_eq!(
            stale_both(&tree),
            clean,
            "a feature switched on two packages down"
        );
        let lock = std::fs::read_to_string(tree.root.join("Cargo.lock")).unwrap();
        tree.write(
            "Cargo.lock",
            &lock.replace("dependencies = [\n \"reverie-d\",\n]\n", ""),
        );
        let c_missing = "  reverie-c (in Cargo.lock) vs pinned reverie/reverie-c/Cargo.toml: optional \
                         dependency reverie-d is switched on by an enabled feature, but is not in \
                         the lock";
        let orphan = "  reverie-d 0.5.7 (in Cargo.lock) is reachable from no workspace member through \
                      the lock's dependency edges, so Cargo would not record it";
        assert_eq!(
            stale_both(&tree),
            [
                vec![orphan.to_string(), c_missing.to_string()],
                vec![orphan.to_string(), c_missing.to_string()]
            ]
        );
    }

    /// R2 by name, and the marker's own failures.
    #[test]
    fn pin_marker_failures_are_named() {
        let tree = feature_snapshot("marker-named", &pinned_b("[]"), &feature_lock(false, false));
        tree.write(
            "reverie.submodule.txt",
            &format!("Subproject commit {}\n", "e".repeat(40)),
        );
        let error = check_tree(&tree.root, ReverieSource::InTree).expect_err("must refuse");
        assert_eq!(
            error,
            format!(
                "pin record fb-only/reverie-pin-record.json names pin {}, but \
                 reverie.submodule.txt names {}: the record does not describe the pin. \
                 Regenerate it in the change that moves the marker: \
                 `fb-only/check-pinned-reverie-crates.py --write-record {}`",
                "a".repeat(40),
                "e".repeat(40),
                "e".repeat(40)
            )
        );
        // The checkout mode reads no marker: reverie/ is the pin there.
        assert_eq!(
            check_tree(&tree.root, ReverieSource::Pinned).expect("tree check runs"),
            0
        );
        tree.write("reverie.submodule.txt", "no commit here\n");
        let error = check_tree(&tree.root, ReverieSource::InTree).expect_err("must refuse");
        assert!(
            error.contains("has no `Subproject commit <40 hex>` line"),
            "{error}"
        );
        std::fs::remove_file(tree.root.join("reverie.submodule.txt")).unwrap();
        let error = check_tree(&tree.root, ReverieSource::InTree).expect_err("must refuse");
        assert!(
            error.contains("reverie.submodule.txt not found in the tree"),
            "{error}"
        );
        tree.write("reverie.submodule.txt", &pin_marker());
        assert_eq!(
            check_tree(&tree.root, ReverieSource::InTree).expect("tree check runs"),
            0
        );
    }

    /// R3 by name: the unreachable entries, root and nested.
    #[test]
    fn unreachable_lock_entries_are_named() {
        let tree = feature_snapshot(
            "orphan-root-named",
            &pinned_b("[]"),
            &feature_lock(false, true),
        );
        let orphan = "  reverie-c 0.5.7 (in Cargo.lock) is reachable from no workspace member through \
                      the lock's dependency edges, so Cargo would not record it";
        assert_eq!(
            stale_both(&tree),
            [vec![orphan.to_string()], vec![orphan.to_string()]]
        );
    }

    /// R4 by name; a missing version is 0.0.0; literal strings outside the
    /// judged fields are not refused.
    #[test]
    fn unreadable_values_are_named_and_unjudged_fields_are_not() {
        let literal = pinned_b("[]").replace(
            "version = \"0.5.7\"\n\n[features]",
            "version = '0.5.8'\n\n[features]",
        );
        let tree = feature_snapshot("literal-named", &literal, &feature_lock(false, false));
        let line = format!(
            "{B_LABEL}: cannot read `[package] version = '0.5.8'`: this lint reads basic \
             (double-quoted) TOML strings only"
        );
        assert_eq!(stale_both(&tree), [vec![line.clone()], vec![line]]);
        let literal = pinned_b("[\"dep:reverie-c\"]")
            .replace("version = \"0.5.7\", path", "version = '0.6', path");
        let tree = feature_snapshot("literal-req-named", &literal, &feature_lock(true, true));
        let line = format!(
            "{B_LABEL}: cannot read `[dependencies] reverie-c = {{ version = '0.6', path = \
             \"../reverie-c\", optional = true }}`: this lint reads basic (double-quoted) TOML \
             strings only"
        );
        assert_eq!(stale_both(&tree), [vec![line.clone()], vec![line]]);
        let unversioned =
            pinned_b("[]").replace("version = \"0.5.7\"\n\n[features]", "\n[features]");
        let tree = feature_snapshot("unversioned", &unversioned, &feature_lock(false, false));
        let line = format!("{B_LABEL}: package version 0.0.0 != locked 0.5.7");
        assert_eq!(stale_both(&tree), [vec![line.clone()], vec![line]]);
        let inherits = pinned_b("[]").replace(
            "version = \"0.5.7\"\n\n[features]",
            "version.workspace = true\n\n[features]",
        );
        let tree = feature_snapshot("inherits-nothing", &inherits, &feature_lock(false, false));
        let line = format!(
            "{B_LABEL}: the package inherits its version, but its workspace root declares no \
             [workspace.package] version"
        );
        assert_eq!(stale_both(&tree), [vec![line.clone()], vec![line]]);
        let lints = format!(
            "{}\n[lints.rust]\nunexpected_cfgs = {{ level = \"warn\", check-cfg = ['cfg(x)'] }}\n",
            pinned_b("[]").replace(
                "version = \"0.5.7\"\n",
                "version = \"0.5.7\"\ndescription = 'not judged'\n"
            )
        );
        let tree = feature_snapshot("literal-unjudged", &lints, &feature_lock(false, false));
        assert_eq!(stale_both(&tree), [Vec::<String>::new(), Vec::new()]);
    }

    /// Replace the feature fixture's pinned Reverie (reverie/ and the pin
    /// record alike) with these manifests, under a workspace root listing
    /// them.
    fn set_pinned(tree: &Snapshot, manifests: &[(&str, &str)]) {
        let members: Vec<String> = manifests
            .iter()
            .map(|(rel, _)| format!("\"{}\"", rel.trim_end_matches("/Cargo.toml")))
            .collect();
        let root = format!("[workspace]\nmembers = [{}]\n", members.join(", "));
        let mut entries: Vec<(&str, &str)> = vec![("Cargo.toml", root.as_str())];
        entries.extend_from_slice(manifests);
        for (rel, text) in &entries {
            tree.write(&format!("reverie/{rel}"), text);
        }
        tree.write("fb-only/reverie-pin-record.json", &pin_record(&entries));
    }

    /// C1, the reviewer's T15: a Hermit root member's declaration the judge
    /// cannot read still feeds the resolution, so it is refused by name
    /// whichever lock is given: one lacking reverie-c (Cargo refuses it)
    /// and Cargo's own lock (the judge cannot tell them apart, so it fails
    /// closed, and blames no other package). The double-quoted control is
    /// judged normally, both ways.
    #[test]
    fn unreadable_member_declarations_are_refused() {
        let literal = "[package]\nname = \"hermit-m\"\nversion = \"0.5.8\"\n\n[dependencies]\n\
                       reverie-b = { version = \"0.5.7\", path = '../reverie/reverie-b', features = \
                       [\"f\"] }\n";
        let line = "  hermit-m/Cargo.toml vs Cargo.lock: cannot read `[dependencies] reverie-b = { \
                    version = \"0.5.7\", path = '../reverie/reverie-b', features = [\"f\"] }`: this \
                    lint reads basic (double-quoted) TOML strings only";
        let on = pinned_b("[\"dep:reverie-c\"]");
        for (tag, lock) in [
            ("t15-missing", feature_lock(false, false)),
            ("t15-cargo", feature_lock(true, true)),
        ] {
            let tree = feature_snapshot(tag, &on, &lock);
            tree.write("hermit-m/Cargo.toml", literal);
            assert_eq!(
                stale_both(&tree),
                [vec![line.to_string()], vec![line.to_string()]],
                "{tag}"
            );
        }
        let missing = format!(
            "{B_LABEL}: optional dependency reverie-c is switched on by an enabled feature, but \
             is not in the lock"
        );
        let tree = feature_snapshot("t15-control-missing", &on, &feature_lock(false, false));
        assert_eq!(stale_both(&tree), [vec![missing.clone()], vec![missing]]);
        let tree = feature_snapshot("t15-control-cargo", &on, &feature_lock(true, true));
        assert_eq!(stale_both(&tree), [Vec::<String>::new(), Vec::new()]);
    }

    /// C2 (a), the reviewer's T7: Cargo ignores a member's
    /// `default-features = false` on an inherited dependency whose workspace
    /// declaration keeps default features, so reverie-b's `default` stays on
    /// and switches reverie-c on.
    #[test]
    fn member_default_features_false_is_ignored_while_the_workspace_keeps_defaults() {
        let b = pinned_b("[]").replace("f = []", "default = [\"dep:reverie-c\"]\nf = []");
        let missing = format!(
            "{B_LABEL}: optional dependency reverie-c is switched on by an enabled feature, but \
             is not in the lock"
        );
        for (tag, lock, want) in [
            ("t7-cargo", feature_lock(true, true), Vec::new()),
            ("t7-defaults-off", feature_lock(false, false), vec![missing]),
        ] {
            let tree = feature_snapshot(tag, &b, &lock);
            tree.write(
                "Cargo.toml",
                "[workspace]\nmembers = [\"hermit-m\"]\n\n[workspace.dependencies]\n\
                 reverie-b = { version = \"0.5.7\", path = \"reverie/reverie-b\" }\n",
            );
            tree.write(
                "hermit-m/Cargo.toml",
                "[package]\nname = \"hermit-m\"\nversion = \"0.5.8\"\n\n[dependencies]\n\
                 reverie-b = { workspace = true, default-features = false }\n",
            );
            assert_eq!(stale_both(&tree), [want.clone(), want], "{tag}");
        }
    }

    /// C2 (b), the reviewer's T5: the dev-dependencies of a package outside
    /// the lock's workspace are resolved by nobody, so the features they ask
    /// for switch nothing on: reverie-b's dev edge asks reverie-c for `x`,
    /// which would switch on reverie-d.
    #[test]
    fn non_member_dev_dependencies_switch_no_features_on() {
        let b = "[package]\nname = \"reverie-b\"\nversion = \"0.5.7\"\n\n[dependencies]\n\
                 reverie-c = { version = \"0.5.7\", path = \"../reverie-c\" }\n\n\
                 [dev-dependencies]\n\
                 reverie-c = { version = \"0.5.7\", path = \"../reverie-c\", features = [\"x\"] }\n";
        let c = "[package]\nname = \"reverie-c\"\nversion = \"0.5.7\"\n\n[features]\n\
                 x = [\"dep:reverie-d\"]\n\n[dependencies]\n\
                 reverie-d = { version = \"0.5.7\", path = \"../reverie-d\", optional = true }\n";
        let d = "[package]\nname = \"reverie-d\"\nversion = \"0.5.7\"\n";
        let cargo_lock = feature_lock(true, true);
        let wrong_lock = format!(
            "{}dependencies = [\n \"reverie-d\",\n]\n\n[[package]]\nname = \"reverie-d\"\n\
             version = \"0.5.7\"\n",
            feature_lock(true, true)
        );
        let unswitched = "  reverie-c (in Cargo.lock) vs pinned reverie/reverie-c/Cargo.toml: \
                          locked dependency reverie-d is optional, and no feature the lock's \
                          resolution switches on enables it";
        for (tag, lock, want) in [
            ("t5-cargo", cargo_lock, Vec::new()),
            ("t5-dev-counted", wrong_lock, vec![unswitched.to_string()]),
        ] {
            let tree = feature_snapshot(tag, b, &lock);
            tree.write(
                "hermit-m/Cargo.toml",
                "[package]\nname = \"hermit-m\"\nversion = \"0.5.8\"\n\n[dependencies]\n\
                 reverie-b = { version = \"0.5.7\", path = \"../reverie/reverie-b\" }\n",
            );
            set_pinned(
                &tree,
                &[
                    ("reverie-b/Cargo.toml", b),
                    ("reverie-c/Cargo.toml", c),
                    ("reverie-d/Cargo.toml", d),
                ],
            );
            assert_eq!(stale_both(&tree), [want.clone(), want], "{tag}");
        }
    }

    /// The changed-set rule reads manifests with the same judge, which
    /// refuses a value it cannot read rather than skip it: a literal-string
    /// optional dependency, which the lock would not record either way, still
    /// obliges the nested lock instead of passing as unchanged.
    #[test]
    fn changed_set_rule_fails_closed_on_unreadable_values() {
        let lock = parse_lockfile(
            "version = 4\n\n[[package]]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\
             dependencies = [\n \"libc\",\n]\n\n[[package]]\nname = \"libc\"\n\
             version = \"0.2.186\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        );
        let nested = [(LITEINST_LOCK, &lock)];
        let manifest = |serde: &str| {
            format!(
                "[package]\nname = \"detcore-model\"\nversion = \"0.5.7\"\n\n[dependencies]\n\
                 libc = \"0.2.186\"\nserde = {{ version = {serde}, optional = true }}\n"
            )
        };
        let change = changed(&["detcore-model/Cargo.toml", "Cargo.lock"]);
        let readable = manifest("\"1.0\"");
        let read = reader(&[("detcore-model/Cargo.toml", readable.as_str())]);
        assert_eq!(
            violations(&change, &nested, &read),
            Vec::<(String, &str)>::new(),
            "an unlocked optional dependency leaves the nested lock as it is"
        );
        let literal = manifest("'1.0'");
        let read = reader(&[("detcore-model/Cargo.toml", literal.as_str())]);
        assert_eq!(
            violations(&change, &nested, &read),
            [("detcore-model/Cargo.toml".to_string(), LITEINST_LOCK)],
            "a value the judge cannot read must not pass as unchanged"
        );
    }
}
