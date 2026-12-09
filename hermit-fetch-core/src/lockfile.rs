/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The fetch lockfile (`fetch.lock.toml`, format version 1): named
//! entries binding fetch hints to fat hashes. Unknown keys refuse the
//! file; writes are canonical so pin changes review cleanly in diffs.

use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;

use serde::Deserialize;

use crate::error::FetchError;
use crate::error::Result;
use crate::fathash::Blake3Digest;
use crate::fathash::CidV1;
use crate::fathash::DigestSet;
use crate::fathash::FatHash;
use crate::fathash::Sha1Digest;
use crate::fathash::Sha256Digest;
use crate::fathash::Sha512Digest;

/// Fetch hints: only the named source reads each hint, and no hint ever
/// admits bytes (digests alone do).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Hints {
    pub urls: Vec<String>,
    pub oci: Option<String>,
    pub manifold_key: Option<String>,
}

/// One lockfile entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub name: String,
    pub fat_hash: FatHash,
    pub hints: Hints,
}

/// A parsed lockfile, entries ordered by name with a sha256 index.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Lockfile {
    entries: BTreeMap<String, Entry>,
    by_sha256: BTreeMap<Sha256Digest, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLockfile {
    version: u32,
    #[serde(default)]
    entry: Vec<RawEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    name: String,
    size: u64,
    digests: RawDigests,
    hints: Option<RawHints>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDigests {
    sha256: String,
    cidv1: Option<String>,
    sha512: Option<String>,
    blake3: Option<String>,
    sha1: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHints {
    urls: Option<Vec<String>>,
    oci: Option<String>,
    manifold_key: Option<String>,
}

fn invalid(path: &Path, detail: impl Into<String>) -> FetchError {
    FetchError::lockfile(path, detail)
}

/// Escape a string for a TOML basic string. Defense in depth: the
/// entry validators refuse quotes, backslashes and control
/// characters, so validated values pass through unchanged.
fn toml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn parse_digest<T>(path: &Path, entry: &str, text: &str) -> Result<T>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    T::from_str(text).map_err(|e| invalid(path, format!("entry {entry}: {e}")))
}

fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

fn valid_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if url
        .chars()
        .any(|c| c.is_control() || c == ' ' || c == '"' || c == '\\' || c == '#')
    {
        return false;
    }
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = authority.rsplit(':').next().unwrap_or(authority);
    let host = if authority.contains(':') {
        let (host, port) = authority.rsplit_once(':').unwrap_or((authority, ""));
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        host
    } else {
        host
    };
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

fn valid_oci(oci: &str) -> bool {
    if oci
        .chars()
        .any(|c| c.is_control() || c == ' ' || c == '"' || c == '\\' || c == '@')
    {
        return false;
    }
    let Some((host, repo)) = oci.split_once('/') else {
        return false;
    };
    if repo.is_empty() || repo.contains(':') {
        return false;
    }
    let host_name = host.rsplit(':').next().unwrap_or(host);
    let host_name = if host.contains(':') {
        let (name, port) = host.rsplit_once(':').unwrap_or((host, ""));
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        name
    } else {
        host_name
    };
    !host_name.is_empty()
        && host_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
}

fn valid_manifold_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('/')
        && key.split('/').all(|seg| {
            !seg.is_empty()
                && seg != ".."
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
}

impl Lockfile {
    pub fn new() -> Self {
        Lockfile::default()
    }

    /// Parse lockfile text. `path` names the file in error messages.
    pub fn parse_str(text: &str, path: &Path) -> Result<Self> {
        let raw: RawLockfile = toml::from_str(text).map_err(|e| invalid(path, e.to_string()))?;
        if raw.version != 1 {
            return Err(invalid(
                path,
                format!(
                    "unsupported lockfile version {}; this build reads version 1",
                    raw.version
                ),
            ));
        }
        let mut lockfile = Lockfile::new();
        for raw_entry in raw.entry {
            let entry = convert_entry(raw_entry, path)?;
            lockfile.insert_checked(entry, path)?;
        }
        Ok(lockfile)
    }

    /// Read and parse the lockfile at `path`.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            invalid(
                path,
                format!(
                    "cannot read the lockfile: {e}. Give --lockfile a readable \
                     fetch.lock.toml, or publish a blob to create one"
                ),
            )
        })?;
        Lockfile::parse_str(&text, path)
    }

    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.entries.get(name)
    }

    pub fn entry_for_sha256(&self, digest: Sha256Digest) -> Option<&Entry> {
        self.by_sha256
            .get(&digest)
            .and_then(|name| self.entries.get(name))
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.values()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Insert an entry after validating the whole entry (the same
    /// validators the parser uses), refusing duplicate names/digests
    /// and any name already held with different bytes. No invalid
    /// entry can enter a lockfile through this path.
    pub fn insert_checked(&mut self, entry: Entry, path: &Path) -> Result<()> {
        validate_entry(&entry, path)?;
        if let Some(existing) = self.entries.get(&entry.name) {
            if existing.fat_hash != entry.fat_hash {
                return Err(FetchError::PublishConflict {
                    name: entry.name.clone(),
                });
            }
            return Err(invalid(
                path,
                format!("duplicate entry name {}", entry.name),
            ));
        }
        if let Some(other) = self.by_sha256.get(&entry.fat_hash.digests.sha256) {
            return Err(invalid(
                path,
                format!(
                    "entries {other} and {} share sha256 {}",
                    entry.name, entry.fat_hash.digests.sha256
                ),
            ));
        }
        self.by_sha256
            .insert(entry.fat_hash.digests.sha256, entry.name.clone());
        self.entries.insert(entry.name.clone(), entry);
        Ok(())
    }

    /// The canonical TOML form: known key order, entries by name.
    /// String values are TOML-escaped as defense in depth; entry
    /// validation already refuses every character that needs it.
    pub fn to_canonical_string(&self) -> String {
        let mut out = String::from("version = 1\n");
        for entry in self.entries.values() {
            out.push_str(&format!(
                "\n[[entry]]\nname = \"{}\"\nsize = {}\n\n[entry.digests]\n",
                toml_escape(&entry.name),
                entry.fat_hash.size
            ));
            out.push_str(&format!("sha256 = \"{}\"\n", entry.fat_hash.digests.sha256));
            if let Some(cid) = &entry.fat_hash.digests.cidv1 {
                out.push_str(&format!("cidv1 = \"{cid}\"\n"));
            }
            if let Some(sha512) = entry.fat_hash.digests.sha512 {
                out.push_str(&format!("sha512 = \"{sha512}\"\n"));
            }
            if let Some(blake3) = entry.fat_hash.digests.blake3 {
                out.push_str(&format!("blake3 = \"{blake3}\"\n"));
            }
            if let Some(sha1) = entry.fat_hash.digests.sha1 {
                out.push_str(&format!("sha1 = \"{sha1}\"\n"));
            }
            let hints = &entry.hints;
            if !hints.urls.is_empty() || hints.oci.is_some() || hints.manifold_key.is_some() {
                out.push_str("\n[entry.hints]\n");
                if !hints.urls.is_empty() {
                    let urls: Vec<String> = hints
                        .urls
                        .iter()
                        .map(|u| format!("\"{}\"", toml_escape(u)))
                        .collect();
                    out.push_str(&format!("urls = [{}]\n", urls.join(", ")));
                }
                if let Some(oci) = &hints.oci {
                    out.push_str(&format!("oci = \"{}\"\n", toml_escape(oci)));
                }
                if let Some(key) = &hints.manifold_key {
                    out.push_str(&format!("manifold_key = \"{}\"\n", toml_escape(key)));
                }
            }
        }
        out
    }
}

/// Validate a whole entry: name shape, fat-hash coherence and every
/// hint. This is the one source of truth both construction paths
/// (parsing and `insert_checked`) enforce.
fn validate_entry(entry: &Entry, path: &Path) -> Result<()> {
    if !valid_name(&entry.name) {
        return Err(invalid(
            path,
            format!(
                "entry name {:?} must match [a-z0-9][a-z0-9._-]{{0,127}}",
                entry.name
            ),
        ));
    }
    entry
        .fat_hash
        .validate()
        .map_err(|e| invalid(path, format!("entry {}: {e}", entry.name)))?;
    for url in &entry.hints.urls {
        if !valid_url(url) {
            return Err(invalid(
                path,
                format!(
                    "entry {}: hint URL {url:?} must be an absolute https:// URL without userinfo or fragment",
                    entry.name
                ),
            ));
        }
    }
    if let Some(oci) = &entry.hints.oci
        && !valid_oci(oci)
    {
        return Err(invalid(
            path,
            format!(
                "entry {}: oci hint {oci:?} must be host/repository with no tag or digest",
                entry.name
            ),
        ));
    }
    if let Some(key) = &entry.hints.manifold_key
        && !valid_manifold_key(key)
    {
        return Err(invalid(
            path,
            format!(
                "entry {}: manifold_key {key:?} must be a relative key with no .. segment",
                entry.name
            ),
        ));
    }
    Ok(())
}

fn convert_entry(raw: RawEntry, path: &Path) -> Result<Entry> {
    let digests = DigestSet {
        sha256: parse_digest::<Sha256Digest>(path, &raw.name, &raw.digests.sha256)?,
        cidv1: raw
            .digests
            .cidv1
            .as_deref()
            .map(|t| parse_digest::<CidV1>(path, &raw.name, t))
            .transpose()?,
        sha512: raw
            .digests
            .sha512
            .as_deref()
            .map(|t| parse_digest::<Sha512Digest>(path, &raw.name, t))
            .transpose()?,
        blake3: raw
            .digests
            .blake3
            .as_deref()
            .map(|t| parse_digest::<Blake3Digest>(path, &raw.name, t))
            .transpose()?,
        sha1: raw
            .digests
            .sha1
            .as_deref()
            .map(|t| parse_digest::<Sha1Digest>(path, &raw.name, t))
            .transpose()?,
    };
    let fat_hash = FatHash {
        size: raw.size,
        digests,
    };
    let hints = match raw.hints {
        Some(raw_hints) => Hints {
            urls: raw_hints.urls.unwrap_or_default(),
            oci: raw_hints.oci,
            manifold_key: raw_hints.manifold_key,
        },
        None => Hints::default(),
    };
    let entry = Entry {
        name: raw.name,
        fat_hash,
        hints,
    };
    validate_entry(&entry, path)?;
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hasher::compute_all;

    fn test_path() -> &'static Path {
        Path::new("fetch.lock.toml")
    }

    fn abc_lockfile_text() -> String {
        let computed = compute_all(b"abc");
        format!(
            "version = 1\n\n[[entry]]\nname = \"abc-blob\"\nsize = 3\n\n[entry.digests]\nsha256 = \"{}\"\nsha512 = \"{}\"\n\n[entry.hints]\nurls = [\"https://example.invalid/abc\"]\n",
            computed.sha256,
            computed.sha512.expect("sha512")
        )
    }

    #[test]
    fn canonical_round_trip_is_byte_equal() {
        let text = abc_lockfile_text();
        let lockfile = Lockfile::parse_str(&text, test_path()).expect("valid lockfile parses");
        assert_eq!(lockfile.to_canonical_string(), text);
        let entry = lockfile.get("abc-blob").expect("entry by name");
        assert_eq!(
            lockfile
                .entry_for_sha256(entry.fat_hash.digests.sha256)
                .map(|e| e.name.as_str()),
            Some("abc-blob")
        );
    }

    #[test]
    fn field_rules_refuse() {
        let good = abc_lockfile_text();
        let cases: Vec<(String, &str)> = vec![
            (good.replace("abc-blob", "Abc_Blob"), "bad name"),
            (good.replace("https://", "http://"), "http hint"),
            (good.replace("version = 1", "version = 2"), "bad version"),
            (good.replace("size = 3", "size = 0"), "size-0 pairing"),
            (format!("{good}\nextra = 1\n"), "unknown key"),
            (good.replace("sha512", "sha999"), "unknown digest"),
        ];
        for (text, why) in cases {
            assert!(
                Lockfile::parse_str(&text, test_path()).is_err(),
                "{why} must refuse"
            );
        }
        let second_entry = good
            .replace("version = 1\n\n", "")
            .replace("abc-blob", "abc-copy");
        let duplicated = format!("{good}\n{second_entry}");
        assert!(
            Lockfile::parse_str(&duplicated, test_path()).is_err(),
            "duplicate sha256 must refuse"
        );
    }

    #[test]
    fn insert_refuses_name_with_different_bytes() {
        let mut lockfile = Lockfile::parse_str(&abc_lockfile_text(), test_path()).expect("parses");
        let other = compute_all(b"xyz");
        let entry = Entry {
            name: "abc-blob".to_string(),
            fat_hash: FatHash {
                size: 3,
                digests: DigestSet::sha256_only(other.sha256),
            },
            hints: Hints::default(),
        };
        assert!(matches!(
            lockfile.insert_checked(entry, test_path()),
            Err(FetchError::PublishConflict { .. })
        ));
    }

    fn full_entry(name: &str, bytes: &[u8]) -> Entry {
        let computed = compute_all(bytes);
        Entry {
            name: name.to_string(),
            fat_hash: FatHash {
                size: computed.size,
                digests: DigestSet {
                    sha256: computed.sha256,
                    cidv1: Some(CidV1::raw(computed.sha256)),
                    sha512: computed.sha512,
                    blake3: computed.blake3,
                    sha1: computed.sha1,
                },
            },
            hints: Hints {
                urls: vec![
                    "https://example.invalid/blob".to_string(),
                    "https://mirror.example.invalid:8443/blob?x=1".to_string(),
                ],
                oci: Some("registry.example.invalid/hermit/blobs".to_string()),
                manifold_key: Some("fetch/sha256/blob".to_string()),
            },
        }
    }

    #[test]
    fn insert_refuses_invalid_entries() {
        let cases: Vec<(Entry, &str)> = vec![
            (
                Entry {
                    name: "Bad Name".to_string(),
                    ..full_entry("ok-name", b"abc")
                },
                "bad name",
            ),
            (
                Entry {
                    hints: Hints {
                        urls: vec!["https://example.invalid/a\"b".to_string()],
                        ..Hints::default()
                    },
                    ..full_entry("ok-name", b"abc")
                },
                "quoted URL",
            ),
            (
                Entry {
                    hints: Hints {
                        oci: Some("registry.example.invalid/hermit/blobs:latest".to_string()),
                        ..Hints::default()
                    },
                    ..full_entry("ok-name", b"abc")
                },
                "oci with tag",
            ),
            (
                Entry {
                    hints: Hints {
                        manifold_key: Some("../escape".to_string()),
                        ..Hints::default()
                    },
                    ..full_entry("ok-name", b"abc")
                },
                "manifold key escape",
            ),
        ];
        for (entry, why) in cases {
            let mut lockfile = Lockfile::new();
            assert!(
                matches!(
                    lockfile.insert_checked(entry, test_path()),
                    Err(FetchError::LockfileInvalid { .. })
                ),
                "{why} must refuse at insert"
            );
            assert!(lockfile.is_empty(), "{why} left the lockfile empty");
        }
    }

    #[test]
    fn full_entry_canonical_round_trip_is_byte_equal() {
        let mut lockfile = Lockfile::new();
        lockfile
            .insert_checked(full_entry("full-blob", b"abc"), test_path())
            .expect("full entry inserts");
        let canonical = lockfile.to_canonical_string();
        for needle in [
            "cidv1 = \"",
            "sha512 = \"",
            "blake3 = \"",
            "sha1 = \"",
            "oci = \"registry.example.invalid/hermit/blobs\"",
            "manifold_key = \"fetch/sha256/blob\"",
            "\"https://mirror.example.invalid:8443/blob?x=1\"",
        ] {
            assert!(canonical.contains(needle), "canonical form holds {needle}");
        }
        let reparsed = Lockfile::parse_str(&canonical, test_path()).expect("canonical reparses");
        assert_eq!(reparsed, lockfile);
        assert_eq!(reparsed.to_canonical_string(), canonical);
    }

    #[test]
    fn out_of_order_entries_canonicalize_sorted() {
        let mut lockfile = Lockfile::new();
        lockfile
            .insert_checked(full_entry("zeta-blob", b"xyz"), test_path())
            .expect("zeta inserts");
        lockfile
            .insert_checked(full_entry("alpha-blob", b"abc"), test_path())
            .expect("alpha inserts");
        let canonical = lockfile.to_canonical_string();
        let alpha_at = canonical.find("alpha-blob").expect("alpha present");
        let zeta_at = canonical.find("zeta-blob").expect("zeta present");
        assert!(alpha_at < zeta_at, "canonical form sorts by name");
        let reparsed = Lockfile::parse_str(&canonical, test_path()).expect("canonical reparses");
        assert_eq!(reparsed.to_canonical_string(), canonical);
    }

    #[test]
    fn raw_cid_mismatch_refuses_at_parse() {
        let computed = compute_all(b"abc");
        let other_cid = CidV1::raw(compute_all(b"xyz").sha256);
        let text = format!(
            "version = 1\n\n[[entry]]\nname = \"abc-blob\"\nsize = 3\n\n[entry.digests]\nsha256 = \"{}\"\ncidv1 = \"{other_cid}\"\n",
            computed.sha256
        );
        assert!(
            Lockfile::parse_str(&text, test_path()).is_err(),
            "a raw CID naming different bytes must refuse at parse"
        );
    }
}
