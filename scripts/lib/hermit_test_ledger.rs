/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Which hermit_test_ledger checkout is configured, and whether it is the
//! expected one: the rules shared by the scorecard
//! (ci/compat-envelope/scorecard.rs), which reads the scorecard history and its
//! self-test corpus from that checkout, and the validation driver
//! (scripts/validate.rs), which decides before any node runs whether that
//! checkout can serve the corpus. With one selection and one identity rule,
//! admission cannot accept a directory that the scorecard then refuses.

use std::ffi::OsString;
use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

/// The configured origin of the one valid hermit_test_ledger checkout.
pub const TEST_LEDGER_REPOSITORY: &str = "https://github.com/rrnewton/hermit_test_ledger.git";
/// An explicit ledger checkout. History writes require it.
pub const TEST_LEDGER_ROOT_ENV: &str = "DEV_HERMIT_TEST_LEDGER_ROOT";
/// The dev-hermit parent workspace, whose hermit_test_ledger is the ledger
/// when no explicit one is set.
pub const PARENT_ENV: &str = "DEV_HERMIT_PARENT";

/// The rule that chose a ledger candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerRule {
    /// $DEV_HERMIT_TEST_LEDGER_ROOT.
    Explicit,
    /// $DEV_HERMIT_PARENT/hermit_test_ledger.
    Parent,
    /// A hermit_test_ledger with a .git entry beside an ancestor of the
    /// checkout.
    Ancestor,
}

impl fmt::Display for LedgerRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Explicit => write!(f, "${TEST_LEDGER_ROOT_ENV}"),
            Self::Parent => write!(f, "${PARENT_ENV}/hermit_test_ledger"),
            Self::Ancestor => write!(
                f,
                "the hermit_test_ledger beside an ancestor of the checkout"
            ),
        }
    }
}

/// The configured ledger candidate for the checkout at `root`, in the one
/// order both readers use: $DEV_HERMIT_TEST_LEDGER_ROOT, then
/// $DEV_HERMIT_PARENT/hermit_test_ledger, then a hermit_test_ledger with a
/// .git entry beside an ancestor of `root`. Ok(None) when none applies.
///
/// A variable that is set but empty names no directory, and is refused by
/// name (Err names it). Reading it as unset would select a later candidate,
/// and reading it as a path would select the empty path; either way the
/// reader would not be using the checkout that was configured.
pub fn select_test_ledger(
    root: &Path,
    var: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<(PathBuf, LedgerRule)>, String> {
    let set = |name: &str| -> Result<Option<OsString>, String> {
        match var(name) {
            Some(value) if value.is_empty() => Err(format!(
                "{name} is set but empty, so it names no hermit_test_ledger checkout"
            )),
            other => Ok(other),
        }
    };
    if let Some(explicit) = set(TEST_LEDGER_ROOT_ENV)? {
        return Ok(Some((PathBuf::from(explicit), LedgerRule::Explicit)));
    }
    if let Some(parent) = set(PARENT_ENV)? {
        return Ok(Some((
            PathBuf::from(parent).join("hermit_test_ledger"),
            LedgerRule::Parent,
        )));
    }
    Ok(root
        .ancestors()
        .map(|parent| parent.join("hermit_test_ledger"))
        .find(|path| path.join(".git").exists())
        .map(|path| (path, LedgerRule::Ancestor)))
}

/// Why a directory is not the expected hermit_test_ledger checkout.
#[derive(Debug, PartialEq, Eq)]
pub enum LedgerIdentityError {
    /// git could not be started in the directory.
    Inspect(String),
    /// A git query in the directory failed: the directory is in no repository,
    /// or the repository has no origin configured. `query` names the query and
    /// `stderr` is git's last line.
    Unreadable { query: &'static str, stderr: String },
    /// git's answer could not be used: it was not UTF-8, or the top-level it
    /// named could not be resolved.
    Malformed(String),
    /// The directory belongs to a repository whose top-level is elsewhere, so
    /// it is a subdirectory of another checkout, not a ledger checkout.
    NotTopLevel { toplevel: PathBuf },
    /// The repository's configured origin is another URL.
    WrongOrigin { origin: String },
}

impl fmt::Display for LedgerIdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inspect(error) => write!(f, "git could not be run in it: {error}"),
            Self::Unreadable { query, stderr } => {
                write!(f, "its Git identity could not be read (git {query} failed")?;
                if stderr.is_empty() {
                    write!(f, ")")
                } else {
                    write!(f, ": {stderr})")
                }
            }
            Self::Malformed(error) => write!(f, "its Git identity could not be used: {error}"),
            Self::NotTopLevel { toplevel } => write!(
                f,
                "it is not a repository's top-level: Git places it in the repository at {}",
                toplevel.display()
            ),
            Self::WrongOrigin { origin } => write!(
                f,
                "its configured origin is {origin}, not {TEST_LEDGER_REPOSITORY}"
            ),
        }
    }
}

/// Whether `ledger`, a canonical path, is the expected checkout: it is its own
/// Git top-level, and its remote.origin.url is configured as exactly
/// TEST_LEDGER_REPOSITORY. The configured URL is the identity, because
/// `git remote get-url` expands transport-only insteadOf routing, including
/// normal proxy routes. The top-level is checked first, so the origin of a
/// directory inside another checkout is never consulted.
pub fn verify_test_ledger_identity(ledger: &Path) -> Result<(), LedgerIdentityError> {
    let git = |args: &[&str], query: &'static str| -> Result<String, LedgerIdentityError> {
        let output = Command::new("git")
            .args(args)
            .current_dir(ledger)
            .output()
            .map_err(|error| LedgerIdentityError::Inspect(error.to_string()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(LedgerIdentityError::Unreadable {
                query,
                stderr: stderr.lines().last().unwrap_or("").trim().to_string(),
            });
        }
        String::from_utf8(output.stdout)
            .map(|text| text.trim().to_string())
            .map_err(|error| LedgerIdentityError::Malformed(error.to_string()))
    };
    let toplevel = git(
        &["rev-parse", "--show-toplevel"],
        "rev-parse --show-toplevel",
    )?;
    let toplevel = std::fs::canonicalize(&toplevel)
        .map_err(|error| LedgerIdentityError::Malformed(error.to_string()))?;
    if toplevel != ledger {
        return Err(LedgerIdentityError::NotTopLevel { toplevel });
    }
    let origin = git(
        &["config", "--get", "remote.origin.url"],
        "config --get remote.origin.url",
    )?;
    if origin != TEST_LEDGER_REPOSITORY {
        return Err(LedgerIdentityError::WrongOrigin { origin });
    }
    Ok(())
}
