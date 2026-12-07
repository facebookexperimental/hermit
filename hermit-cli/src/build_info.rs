/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Producer values for the shared machine-readable build record, and the
//! source revision this binary's build embedded.

#![allow(
    unexpected_cfgs,
    reason = "`fbcode_build` is supplied by the internal Buck build"
)]

pub use detcore_model::build_info::BuildFeatures;
pub use detcore_model::build_info::BuildInfo;
use serde::Deserialize;
use serde::Serialize;

#[cfg(feature = "buck-release-provenance")]
const fn is_ascii_hex(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

#[cfg(feature = "buck-release-provenance")]
const fn valid_release_sha(value: &str) -> bool {
    let bytes = value.as_bytes();
    let valid_length = bytes.len() == 12
        || (bytes.len() == 18
            && bytes[12] == b'-'
            && bytes[13] == b'd'
            && bytes[14] == b'i'
            && bytes[15] == b'r'
            && bytes[16] == b't'
            && bytes[17] == b'y');
    if !valid_length {
        return false;
    }
    let mut index = 0;
    while index < 12 {
        if !is_ascii_hex(bytes[index]) {
            return false;
        }
        index += 1;
    }
    true
}

#[cfg(feature = "buck-release-provenance")]
const fn valid_release_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let mut index = 0;
    while index < bytes.len() {
        if index != 4 && index != 7 && !bytes[index].is_ascii_digit() {
            return false;
        }
        index += 1;
    }
    true
}

#[cfg(feature = "buck-release-provenance")]
const fn valid_release_version(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || (bytes.len() == 7
            && bytes[0] == b'u'
            && bytes[1] == b'n'
            && bytes[2] == b'k'
            && bytes[3] == b'n'
            && bytes[4] == b'o'
            && bytes[5] == b'w'
            && bytes[6] == b'n')
    {
        return false;
    }
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if !(byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-' || byte == b'+') {
            return false;
        }
        index += 1;
    }
    true
}

#[cfg(feature = "buck-release-provenance")]
const fn valid_reverie_pin(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 40 {
        return false;
    }
    let mut index = 0;
    while index < bytes.len() {
        if !is_ascii_hex(bytes[index]) {
            return false;
        }
        index += 1;
    }
    true
}

// A release target is unsafe when invoked without the provenance wrapper. Keep
// this assertion in the Rust compilation itself so a direct Buck invocation
// cannot silently emit an empty/unknown release identity.
#[cfg(feature = "buck-release-provenance")]
const _: () = {
    assert!(valid_release_version(env!("CARGO_PKG_VERSION")));
    assert!(valid_release_date(env!("HERMIT_BUILD_DATE")));
    assert!(valid_release_sha(env!("HERMIT_BUILD_GIT_SHA")));
    assert!(valid_reverie_pin(env!("HERMIT_REVERIE_PIN")));
};

/// Construct the record from values embedded in this binary.
///
/// `hermit --version` remains presentation text and must not be parsed for
/// provenance or feature decisions.
pub fn current() -> BuildInfo {
    #[cfg(fbcode_build)]
    let (version, build_date, git_sha) = {
        use build_info::BuildInfo as FbBuildInfo;

        let revision = Some(FbBuildInfo::get_revision().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        let package = Some(FbBuildInfo::get_package_version().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        (package, None, revision)
    };

    #[cfg(not(fbcode_build))]
    let (version, build_date, git_sha) = (
        env!("CARGO_PKG_VERSION").to_owned(),
        Some(env!("HERMIT_BUILD_DATE").to_owned()),
        env!("HERMIT_BUILD_GIT_SHA").to_owned(),
    );

    BuildInfo {
        schema: BuildInfo::SCHEMA,
        version,
        build_date,
        git_sha,
        features: BuildFeatures {
            dbt: false,
            e9patch: false,
            sabre: false,
        },
    }
}

/// The source revision this binary was built from, exactly as its build
/// embedded it. Nothing here is derived at run time.
///
/// A field is `None` when the build embedded nothing for it:
///
/// - a Cargo build stamped with `HERMIT_STAMP_GIT_SHA=1` (every release, see
///   `make release-core`) embeds `commit` and `dirty`; a regular Cargo build
///   and an open-source Buck build embed neither;
/// - an fbcode build embeds `fbsource_revision` when Buck stamps BuildInfo,
///   as for a package build, and has an empty revision otherwise. It never
///   has a Git commit.
///
/// Every value depends only on the source (the commit, the dirty flag and
/// the fbsource revision), never on the time, the host or the build's path,
/// so two clean builds of one commit embed the same values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRevision {
    /// The Git commit a stamped Cargo build was built from: 40 lowercase hex
    /// digits.
    pub commit: Option<String>,
    /// Whether tracked files or the index differed from `commit` when it was
    /// built. A stamped Cargo build reruns its build script on every build,
    /// so this is recomputed each time, and an unstaged edit to a tracked
    /// file reads `true`. Present exactly when `commit` is.
    pub dirty: Option<bool>,
    /// The fbsource revision an fbcode build was built from, as BuildInfo
    /// names it: 40 lowercase hex digits.
    pub fbsource_revision: Option<String>,
}

impl SourceRevision {
    /// Reads the embedded values: `git_commit` as the build script writes
    /// `HERMIT_BUILD_GIT_COMMIT` (`<40 hex>`, `<40 hex>-dirty`, or `unknown`
    /// for an unstamped build; `None` where nothing set it), and
    /// `fbsource_revision` as BuildInfo returns it (empty when the build was
    /// not stamped). Anything else is an error: a malformed stamp is a build
    /// defect, and is never recorded or repaired.
    pub fn from_embedded(
        git_commit: Option<&str>,
        fbsource_revision: Option<&str>,
    ) -> Result<Self, String> {
        let (commit, dirty) = match git_commit {
            None | Some("unknown") => (None, None),
            Some(value) => match value.strip_suffix("-dirty") {
                Some(commit) => (Some(commit.to_owned()), Some(true)),
                None => (Some(value.to_owned()), Some(false)),
            },
        };
        let revision = SourceRevision {
            commit,
            dirty,
            fbsource_revision: fbsource_revision
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
        };
        revision.validate()?;
        Ok(revision)
    }

    /// Checks the shape every writer produces and every reader accepts: each
    /// revision is 40 lowercase hex digits, and `dirty` is present exactly
    /// when `commit` is.
    pub fn validate(&self) -> Result<(), String> {
        for (field, value) in [
            ("commit", &self.commit),
            ("fbsource_revision", &self.fbsource_revision),
        ] {
            if let Some(value) = value
                && !is_full_revision(value)
            {
                return Err(format!(
                    "the source revision's {field} {value:?} is not 40 lowercase hex digits"
                ));
            }
        }
        if self.commit.is_some() != self.dirty.is_some() {
            return Err(format!(
                "the source revision's dirty flag ({:?}) must be present exactly when its \
                 commit ({:?}) is",
                self.dirty, self.commit
            ));
        }
        Ok(())
    }
}

fn is_full_revision(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The source revision embedded in this binary ([`SourceRevision`]). It
/// errs, naming the value, only when an embedded value is malformed.
pub fn source_revision() -> Result<SourceRevision, String> {
    #[cfg(fbcode_build)]
    {
        use build_info::BuildInfo as FbBuildInfo;

        SourceRevision::from_embedded(None, Some(FbBuildInfo::get_revision()))
    }

    #[cfg(not(fbcode_build))]
    {
        // `option_env!`: an open-source Buck build does not run the build
        // script, so nothing sets the variable, and nothing is recorded.
        SourceRevision::from_embedded(option_env!("HERMIT_BUILD_GIT_COMMIT"), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn an_embedded_commit_is_read_with_its_dirty_flag() {
        assert_eq!(
            SourceRevision::from_embedded(Some(COMMIT), None),
            Ok(SourceRevision {
                commit: Some(COMMIT.to_owned()),
                dirty: Some(false),
                fbsource_revision: None,
            })
        );
        assert_eq!(
            SourceRevision::from_embedded(Some(&format!("{COMMIT}-dirty")), None),
            Ok(SourceRevision {
                commit: Some(COMMIT.to_owned()),
                dirty: Some(true),
                fbsource_revision: None,
            })
        );
        assert_eq!(
            SourceRevision::from_embedded(None, Some(COMMIT)),
            Ok(SourceRevision {
                commit: None,
                dirty: None,
                fbsource_revision: Some(COMMIT.to_owned()),
            })
        );
    }

    #[test]
    fn a_build_that_embedded_nothing_records_nothing() {
        let nothing = SourceRevision {
            commit: None,
            dirty: None,
            fbsource_revision: None,
        };
        for (git_commit, fbsource_revision) in [
            (None, None),
            (Some("unknown"), None),
            (None, Some("")),
            (Some("unknown"), Some("")),
        ] {
            assert_eq!(
                SourceRevision::from_embedded(git_commit, fbsource_revision).as_ref(),
                Ok(&nothing),
                "{git_commit:?} {fbsource_revision:?}"
            );
        }
        assert_eq!(
            serde_json::to_string(&nothing).unwrap(),
            r#"{"commit":null,"dirty":null,"fbsource_revision":null}"#
        );
    }

    #[test]
    fn a_malformed_embedded_value_is_refused_by_name() {
        let short = &COMMIT[..12];
        let upper = COMMIT.to_uppercase();
        let sha256 = "0".repeat(64);
        for bad in ["", short, upper.as_str(), sha256.as_str(), "unknown-dirty"] {
            let error = SourceRevision::from_embedded(Some(bad), None).unwrap_err();
            assert!(error.contains("commit"), "{bad:?}: {error}");
            let error = SourceRevision::from_embedded(None, Some(bad));
            if bad.is_empty() {
                assert!(error.is_ok(), "an empty BuildInfo revision is no revision");
            } else {
                let error = error.unwrap_err();
                assert!(error.contains("fbsource_revision"), "{bad:?}: {error}");
            }
        }
        let error = SourceRevision {
            commit: Some(COMMIT.to_owned()),
            dirty: None,
            fbsource_revision: None,
        }
        .validate()
        .unwrap_err();
        assert!(error.contains("dirty flag"), "{error}");
        let error = SourceRevision {
            commit: None,
            dirty: Some(false),
            fbsource_revision: None,
        }
        .validate()
        .unwrap_err();
        assert!(error.contains("dirty flag"), "{error}");
    }

    /// This binary's own source revision agrees with the build record
    /// `hermit version --json` prints: both come from the same build.
    #[test]
    fn this_builds_source_revision_agrees_with_its_build_record() {
        let source = source_revision().expect("this build embedded a malformed revision");
        let info = current();
        if cfg!(fbcode_build) {
            assert_eq!(source.commit, None);
            assert_eq!(
                source.fbsource_revision.as_deref().unwrap_or("unknown"),
                info.git_sha
            );
        } else if option_env!("HERMIT_BUILD_GIT_COMMIT").is_none() {
            // An open-source Buck build runs no build script, so it embeds no
            // commit, whatever presentation text its version carries.
            assert_eq!(
                source,
                SourceRevision {
                    commit: None,
                    dirty: None,
                    fbsource_revision: None,
                }
            );
        } else {
            assert_eq!(source.fbsource_revision, None);
            match (&source.commit, source.dirty) {
                (Some(commit), Some(dirty)) => {
                    let short = &commit[..12];
                    let expected = if dirty {
                        format!("{short}-dirty")
                    } else {
                        short.to_owned()
                    };
                    assert_eq!(info.git_sha, expected);
                }
                (None, None) => assert_eq!(info.git_sha, "unknown"),
                other => panic!("validate admits no {other:?}"),
            }
        }
    }

    #[test]
    fn current_build_info_round_trips_through_the_closed_schema() {
        let expected = current();
        let bytes = serde_json::to_vec(&expected).unwrap();
        let observed: BuildInfo = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(observed, expected);
        assert_eq!(observed.schema, BuildInfo::SCHEMA);
    }
}
