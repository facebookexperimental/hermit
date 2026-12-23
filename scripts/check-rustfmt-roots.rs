#!/usr/bin/env -S rust-script --force
//! Copyright (c) Meta Platforms, Inc. and affiliates.
//! All rights reserved.
//!
//! This source code is licensed under the BSD-style license found in the
//! LICENSE file in the root directory of this source tree.
//!
//! ```cargo
//! [dependencies]
//! toml = "0.8"
//! ```
//!
//! Check every Rust source the lint.rustfmt step checks, with the pinned
//! rustfmt alone, in a tree where Cargo cannot run.
//!
//! `scripts/cargo-fmt-pinned.rs --workspace-members -- --check` runs `cargo
//! fmt`, which needs `cargo metadata` on the root workspace (and so every path
//! dependency in place) and the pinned toolchain's `cargo-fmt`. This script
//! needs neither. Given the pinned rustfmt executable, it checks the same files
//! with the same configuration:
//!
//! 1. Identity first. The formatter's `rustfmt --version` line must be the
//!    `identity` that `ci/rustfmt-toolchain.toml` pins. Any other formatter is
//!    refused (exit 3) before anything is checked, with both lines: the remedy
//!    is to move the pin, never to skip the check.
//! 2. Crate roots come from the manifests. For each root `[workspace] members`
//!    entry, its manifest's targets as Cargo derives them, which are the
//!    targets `cargo metadata` lists and `cargo fmt -p` formats: `[lib]`,
//!    `[[bin]]`, `[[example]]`, `[[test]]` and `[[bench]]` at their paths or
//!    Cargo's default paths; the targets Cargo discovers (`src/lib.rs`,
//!    `src/main.rs`, `src/bin/`, `examples/`, `tests/`, `benches/`) unless
//!    `autolib`, `autobins`, `autoexamples`, `autotests` or `autobenches` is
//!    false; and the build script. Each root has its target's edition, else
//!    its package's, which may come from `[workspace.package]`. A kind's
//!    places are read only when Cargo reads them: with its switch false and
//!    every explicit target of that kind carrying a name and a path, Cargo
//!    never discovers that kind, and neither does this script.
//! 3. Each root gets its own `rustfmt --check --edition EDITION` run, which
//!    follows the root's module tree as `cargo fmt` does. Every root is
//!    checked; one failure does not stop the rest.
//! 4. Then, as `--workspace-members` does, every tracked `.rs` file those runs
//!    did not reach (rust-scripts, `include!` targets, sources outside every
//!    member's module tree) gets its own `rustfmt --check --unstable-features
//!    --skip-children` run, except the files the exclusion list names.
//! 5. Configuration and exclusions are those of `scripts/cargo-fmt-pinned.rs`:
//!    `rustfmt.toml` unchanged plus an `ignore` list of exactly the paths in
//!    `ci/rustfmt-exclusions.txt`, written into the repository root
//!    (`.tmp-rustfmt-roots-PID.toml`, removed afterwards) and passed to every
//!    run as `--config-path`. So every file is formatted with the root
//!    configuration, as the lint step formats it. The list is loaded with the
//!    same rules, and what that script refuses is refused here (exit 2): each
//!    entry a repository-relative `.rs` file, listed once, whose sha256 every
//!    file its reason names contains.
//!
//! The tracked files are `git ls-files -- '*.rs'`, or, in a tree that is not a
//! Git checkout, the paths in `--tracked-list FILE`, one per line.
//!
//! `--fix` formats instead of checking: the identical runs without rustfmt's
//! `--check`, so the pinned identity, the crate roots and their editions, the
//! configuration and the exclusions are the check's own rather than a second
//! copy of them. Refusals still stop it before anything formats, while plan
//! failures stay contained, as they are in the check: a missing root fails by
//! name and the other roots still format before the exit says 1. Each rewrite
//! succeeding isn't the check passing, either, since a child shared by roots
//! of different editions gets rewritten sequentially and the last run wins, so
//! a caller that wants the ok line to mean it reruns the check. It is for an
//! author formatting a tree before submitting it; no gate passes it, so every
//! gate run is check-only.
//!
//! A member without a manifest, a target Cargo could not resolve, or a crate
//! root missing from the tree fails by name, unless `--left-out FILE` covers
//! it. Any other filesystem error met while discovering the targets Cargo
//! discovers, or examining
//! a root (an unreadable directory, a symbolic-link loop, a name that is not
//! UTF-8) fails by name with its path and error: only absence counts as "no
//! targets here". A path that leaves the repository, at any depth, is refused. FILE is the import's list of upstream paths a tree leaves out by
//! design, read as the import reads it: each line holding a `"hermit/PATH":`
//! key, where a PATH ending `/**` covers everything below it and any other
//! PATH only itself. A covered member or root is named as left out, not
//! failed.
//!
//! Exit status: 0 every root's module tree and every other tracked `.rs` file
//! is formatted (with `--fix`, rustfmt rewrote what wasn't). 1 some file is
//! not (rustfmt's own output above names each one
//! with its lines, and the summary lists them), rustfmt failed on one, or a
//! member or root could not be found; each is named. 2 refused before
//! checking: the pin, the exclusion list, the manifests or the arguments. 3
//! the formatter is not the pinned one.
//!
//! Usage:
//!   scripts/check-rustfmt-roots.rs --rustfmt PATH [--fix] [--repo DIR]
//!       [--tracked-list FILE] [--left-out FILE]
//!                       check, or with --fix format in place; DIR defaults to
//!                       the nearest directory, from the working directory up,
//!                       that holds the pin file
//!   scripts/check-rustfmt-roots.rs --list-roots [--repo DIR] [--left-out FILE]
//!                       print each crate root (edition, path, member, kind,
//!                       name) and what cannot be mapped; no formatter runs
//!   scripts/check-rustfmt-roots.rs --help

#[path = "lib/rust_script_prelude.rs"]
mod rust_script_prelude;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitCode;
use std::process::ExitStatus;
use std::process::Stdio;

const PROG: &str = "check-rustfmt-roots";
/// The formatter pin, relative to the repository root.
const PIN_FILE: &str = "ci/rustfmt-toolchain.toml";
/// The files formatting leaves alone, relative to the repository root.
const EXCLUSIONS_FILE: &str = "ci/rustfmt-exclusions.txt";
/// The repository's rustfmt configuration, which the generated one extends.
const ROOT_CONFIG: &str = "rustfmt.toml";
/// The generated configuration's name in the repository root, before the PID.
const GATE_CONFIG_PREFIX: &str = ".tmp-rustfmt-roots-";
/// The one reason an exclusion may give, followed by `FILE[ and FILE...]`.
const PINNED_IN: &str = "sha256-pinned in ";
/// This repository's prefix in the import's excluded-path list.
const LEFT_OUT_PROJECT: &str = "hermit/";
/// The line rustfmt's `-v` prints for each file it formats.
const FORMATTING_PREFIX: &str = "Formatting ";
/// The header rustfmt's `--check` prints above each unformatted hunk.
const DIFF_PREFIX: &str = "Diff in ";

const USAGE: &str = "usage: check-rustfmt-roots.rs --rustfmt PATH [--fix] [--repo DIR] [--tracked-list FILE] [--left-out FILE]
       check-rustfmt-roots.rs --list-roots [--repo DIR] [--left-out FILE]
       check-rustfmt-roots.rs --help";

/// Why the check stopped before checking anything.
#[derive(Debug, PartialEq, Eq)]
enum Stop {
    /// An input it cannot use (exit 2).
    Refused(String),
    /// The formatter is not the pinned one (exit 3).
    Identity(String),
}

impl From<String> for Stop {
    fn from(message: String) -> Self {
        Stop::Refused(message)
    }
}

// ---------------------------------------------------------------------------
// The pin, as scripts/cargo-fmt-pinned.rs reads it.

/// What `ci/rustfmt-toolchain.toml` pins.
#[derive(Debug, PartialEq, Eq)]
struct Pin {
    /// The rustup channel, `nightly-YYYY-MM-DD`.
    channel: String,
    /// The exact `rustfmt --version` line of that channel's rustfmt.
    identity: String,
}

/// Reads the pin file's two keys, each exactly once, as `key = "value"`.
fn parse_pin(text: &str) -> Result<Pin, String> {
    let mut channel = None;
    let mut identity = None;
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parsed = line.split_once('=').and_then(|(key, value)| {
            let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
            (!value.contains('"')).then(|| (key.trim(), value.to_string()))
        });
        let Some((key, value)) = parsed else {
            return Err(format!(
                "{PIN_FILE}:{}: expected `key = \"value\"`, found `{line}`",
                number + 1
            ));
        };
        let slot = match key {
            "channel" => &mut channel,
            "identity" => &mut identity,
            other => return Err(format!("{PIN_FILE}:{}: unknown key `{other}`", number + 1)),
        };
        if slot.replace(value).is_some() {
            return Err(format!("{PIN_FILE}:{}: `{key}` is set twice", number + 1));
        }
    }
    match (channel, identity) {
        (Some(channel), Some(identity)) => Ok(Pin { channel, identity }),
        (None, _) => Err(format!("{PIN_FILE}: no `channel`")),
        (_, None) => Err(format!("{PIN_FILE}: no `identity`")),
    }
}

/// The formatter's `rustfmt --version` line.
fn rustfmt_version(rustfmt: &Path) -> Result<String, String> {
    let output = Command::new(rustfmt)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run {} --version: {error}", rustfmt.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} --version failed ({}): {}",
            rustfmt.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout)
        .map(|line| line.trim().to_string())
        .map_err(|_| format!("{} --version printed non-UTF-8 output", rustfmt.display()))
}

/// Refuses a formatter whose version line is not the pinned one, naming both.
fn check_identity(found: &str, rustfmt: &Path, pin: &Pin) -> Result<(), Stop> {
    if found == pin.identity {
        return Ok(());
    }
    Err(Stop::Identity(format!(
        "rustfmt identity differs from the pin:\n  formatter: `{found}` ({})\n  pinned:    \
         `{}` ({PIN_FILE}, channel {})\nMove the pin to a channel whose rustfmt is this \
         formatter's build, setting identity to its line; do not skip this check.",
        rustfmt.display(),
        pin.identity,
        pin.channel
    )))
}

// ---------------------------------------------------------------------------
// The exclusion list and the generated configuration, with the rules and
// messages of scripts/cargo-fmt-pinned.rs.

/// One `ci/rustfmt-exclusions.txt` entry.
#[derive(Debug, PartialEq, Eq)]
struct Exclusion {
    /// Its line in the list, from 1.
    line: usize,
    /// Repository-relative path of a `.rs` file.
    path: String,
    /// The repository-relative files its reason names, each of which must
    /// contain the file's sha256: that pin is why its bytes cannot change.
    pinned_in: Vec<String>,
}

/// Reads the exclusion list: `PATH REASON` lines, with `#` comment lines and
/// blank lines skipped. PATH is the first whitespace-delimited field and
/// REASON the rest of the line, trimmed. Each PATH is a repository-relative
/// `.rs` path, listed once, and REASON is exactly `sha256-pinned in FILE[ and
/// FILE...]`. No FILE may be the list itself or a listed file. A line with a
/// tab is refused, comment lines included.
fn parse_exclusions(text: &str) -> Result<Vec<Exclusion>, String> {
    let mut list: Vec<Exclusion> = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let at = format!("{EXCLUSIONS_FILE}:{}", number + 1);
        if line.contains('\t') {
            return Err(format!(
                "{at}: has a tab; separate PATH and REASON with spaces (the internal linter \
                 refuses tabs in text files)"
            ));
        }
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            return Err(format!(
                "{at}: starts with whitespace (expected `PATH REASON`)"
            ));
        }
        let (path, reason) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        if reason.trim().is_empty() {
            return Err(format!(
                "{at}: `{path}` has no reason (expected `PATH REASON`)"
            ));
        }
        if let Some(problem) = exclusion_path_problem(path) {
            return Err(format!("{at}: `{path}` {problem}"));
        }
        if list.iter().any(|seen| seen.path == path) {
            return Err(format!("{at}: `{path}` is listed twice"));
        }
        let pinned_in = pinning_files(reason.trim())
            .map_err(|problem| format!("{at}: `{path}`'s reason `{}` {problem}", reason.trim()))?;
        if pinned_in.iter().any(|file| file == EXCLUSIONS_FILE) {
            return Err(format!(
                "{at}: `{path}`'s reason names {EXCLUSIONS_FILE}, the list itself; the list \
                 cannot vouch for its own entries"
            ));
        }
        list.push(Exclusion {
            line: number + 1,
            path: path.to_string(),
            pinned_in,
        });
    }
    for entry in &list {
        if let Some(file) = entry
            .pinned_in
            .iter()
            .find(|file| list.iter().any(|other| other.path == **file))
        {
            return Err(format!(
                "{EXCLUSIONS_FILE}:{}: `{}`'s reason names `{file}`, which is itself listed; a \
                 listed file cannot pin an entry",
                entry.line, entry.path
            ));
        }
    }
    Ok(list)
}

/// The files a reason names: it must read `sha256-pinned in FILE[ and
/// FILE...]`, each FILE a repository-relative path.
fn pinning_files(reason: &str) -> Result<Vec<String>, &'static str> {
    let Some(files) = reason.strip_prefix(PINNED_IN) else {
        return Err("is not `sha256-pinned in FILE[ and FILE...]`");
    };
    files
        .split(" and ")
        .map(|file| {
            let relative = !file.is_empty()
                && !file.starts_with('/')
                && !file.contains(char::is_whitespace)
                && file
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != "..");
            if relative {
                Ok(file.to_string())
            } else {
                Err("names a FILE that is not a repository-relative path")
            }
        })
        .collect()
}

/// Why `path` cannot be an entry, if it cannot. rustfmt reads `ignore`
/// entries as gitignore patterns, so a pattern character, or a path with no
/// `/`, would exclude more than the one file.
fn exclusion_path_problem(path: &str) -> Option<&'static str> {
    if !path.ends_with(".rs") {
        Some("is not a .rs path")
    } else if !path.contains('/') {
        Some("has no `/`; rustfmt would read it as a pattern matching that name in every directory")
    } else if path.starts_with('/') {
        Some("is not relative to the repository root")
    } else if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        Some("has an empty, `.` or `..` component")
    } else if path
        .chars()
        .any(|c| c.is_whitespace() || "*?[]!\\#\"".contains(c))
    {
        Some("has whitespace or a gitignore pattern character")
    } else {
        None
    }
}

/// The list in the tree at `root`, every entry naming a regular file whose
/// sha256, as lowercase hex, every file its reason names contains; neither
/// the list nor a listed file may be such a file, by path or by inode.
fn load_exclusions(root: &Path) -> Result<Vec<Exclusion>, String> {
    let path = root.join(EXCLUSIONS_FILE);
    let text = fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let list = parse_exclusions(&text)?;
    let mut vouchers = vec![(EXCLUSIONS_FILE.to_string(), file_identity(&path))];
    for entry in &list {
        vouchers.push((entry.path.clone(), file_identity(&root.join(&entry.path))));
    }
    for entry in &list {
        let at = format!("{EXCLUSIONS_FILE}:{}", entry.line);
        let bytes = regular_file(root, &entry.path)
            .map_err(|problem| format!("{at}: `{}` {problem}", entry.path))?;
        let digest = sha256_hex(&bytes);
        for file in &entry.pinned_in {
            let pins = regular_file(root, file).map_err(|problem| {
                format!(
                    "{at}: `{}`'s reason names `{file}`, which {problem}",
                    entry.path
                )
            })?;
            let identity = file_identity(&root.join(file));
            if let Some((same, _)) = vouchers
                .iter()
                .find(|(_, other)| identity.is_some() && *other == identity)
            {
                return Err(format!(
                    "{at}: `{}`'s reason names `{file}`, which is the same file as `{same}`; \
                     neither the list nor a listed file can pin an entry",
                    entry.path
                ));
            }
            let found = pins
                .windows(digest.len())
                .any(|window| window == digest.as_bytes());
            if !found {
                return Err(format!(
                    "{at}: `{}`'s sha256 {digest} is not in `{file}`, so its reason does not \
                     hold; format the file and delete its entry instead",
                    entry.path
                ));
            }
        }
    }
    Ok(list)
}

/// The device and inode of the file at `path`, if it exists.
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

/// The bytes of the regular file at `relative` under `root`, or why not.
fn regular_file(root: &Path, relative: &str) -> Result<Vec<u8>, String> {
    let path = root.join(relative);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {
            fs::read(&path).map_err(|error| format!("cannot be read: {error}"))
        }
        Ok(_) => Err("is not a regular file".to_string()),
        Err(error) => Err(format!("is missing: {error}")),
    }
}

/// SHA-256 of `data` as lowercase hex (std only).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = Vec::with_capacity(data.len() + 72);
    message.extend_from_slice(data);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    let mut w = [0u32; 64];
    // Padding above makes the length a multiple of 64. chunks_exact would
    // drop a remainder without saying so, which is exactly the silent wrong
    // digest this assertion rules out.
    let (chunks, remainder) = message.as_chunks::<64>();
    assert!(
        remainder.is_empty(),
        "padded SHA-256 message is not whole blocks"
    );
    for chunk in chunks {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(value);
        }
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

/// The formatting configuration: `root_config` unchanged, plus an `ignore`
/// list of exactly the listed paths. A `root_config` that sets `ignore`
/// itself is refused: formatting would then skip files the list does not name.
fn gate_config(root_config: &str, list: &[Exclusion]) -> Result<String, String> {
    let sets_ignore = root_config.lines().any(|line| {
        line.trim_start()
            .strip_prefix("ignore")
            .is_some_and(|rest| rest.trim_start().starts_with('='))
    });
    if sets_ignore {
        return Err(format!(
            "{ROOT_CONFIG} sets `ignore`; the only files formatting may skip are \
             {EXCLUSIONS_FILE}'s"
        ));
    }
    let mut text = root_config.to_string();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!(
        "\n# Generated by scripts/{PROG}.rs from {EXCLUSIONS_FILE}.\nignore = [\n"
    ));
    for entry in list {
        text.push_str(&format!("    \"{}\",\n", entry.path));
    }
    text.push_str("]\n");
    Ok(text)
}

/// The `ignore` entries of a generated configuration, read back from its text.
fn config_ignore_entries(config: &str) -> Result<Vec<String>, String> {
    let mut entries: Option<Vec<String>> = None;
    let mut collecting = false;
    for line in config.lines().map(str::trim) {
        if collecting {
            if line == "]" {
                collecting = false;
                continue;
            }
            let entry = line
                .strip_suffix(',')
                .and_then(|line| line.strip_prefix('"'))
                .and_then(|line| line.strip_suffix('"'))
                .ok_or_else(|| format!("unexpected line in the `ignore` list: `{line}`"))?;
            if let Some(entries) = entries.as_mut() {
                entries.push(entry.to_string());
            }
            continue;
        }
        let Some(rest) = line.strip_prefix("ignore") else {
            continue;
        };
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        if entries.is_some() {
            return Err("`ignore` is set twice".to_string());
        }
        if value.trim() != "[" {
            return Err(format!("unexpected `ignore` line: `{line}`"));
        }
        entries = Some(Vec::new());
        collecting = true;
    }
    if collecting {
        return Err("the `ignore` list is not closed".to_string());
    }
    entries.ok_or_else(|| "no `ignore` list".to_string())
}

/// The generated configuration file, removed when dropped.
struct GateConfig {
    path: PathBuf,
    /// The listed paths, which formatting leaves alone.
    listed: Vec<String>,
}

impl Drop for GateConfig {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Writes the formatting configuration into the repository root (rustfmt
/// resolves `ignore` entries against the configuration file's directory) and
/// checks it: its `ignore` list, read back from the written file, must be
/// exactly the exclusion list, and the rest of it `rustfmt.toml` unchanged.
fn write_gate_config(root: &Path) -> Result<GateConfig, String> {
    let list = load_exclusions(root)?;
    let root_config_path = root.join(ROOT_CONFIG);
    let root_config = fs::read_to_string(&root_config_path)
        .map_err(|error| format!("{}: {error}", root_config_path.display()))?;
    let text = gate_config(&root_config, &list)?;
    let listed: Vec<String> = list.into_iter().map(|entry| entry.path).collect();
    let config = GateConfig {
        path: root.join(format!("{GATE_CONFIG_PREFIX}{}.toml", std::process::id())),
        listed,
    };
    fs::write(&config.path, &text)
        .map_err(|error| format!("{}: {error}", config.path.display()))?;
    let written = fs::read_to_string(&config.path)
        .map_err(|error| format!("{}: {error}", config.path.display()))?;
    let ignored = config_ignore_entries(&written)
        .map_err(|error| format!("{}: {error}", config.path.display()))?;
    if ignored != config.listed {
        return Err(format!(
            "{} ignores {ignored:?}, but {EXCLUSIONS_FILE} lists {:?}",
            config.path.display(),
            config.listed
        ));
    }
    if !written.starts_with(&root_config) {
        return Err(format!(
            "{} does not start with {ROOT_CONFIG} unchanged",
            config.path.display()
        ));
    }
    Ok(config)
}

// ---------------------------------------------------------------------------
// What a tree leaves out by design.

/// The `hermit/` entries of the import's excluded-path list, relative to the
/// repository root, read as the import's own preparation reads them: each line
/// that starts, after indentation, with `"hermit/`, up to `":`.
fn left_out_entries(text: &str) -> Vec<String> {
    let prefix = format!("\"{LEFT_OUT_PROJECT}");
    text.lines()
        .filter_map(|line| line.trim_start().strip_prefix(prefix.as_str()))
        .filter_map(|entry| entry.split_once("\":"))
        .map(|(path, _)| path.to_string())
        .collect()
}

/// The entry covering `path`, if any: a `DIR/**` entry covers every path below
/// DIR, any other entry only itself.
fn left_out_by<'a>(entries: &'a [String], path: &str) -> Option<&'a str> {
    entries
        .iter()
        .map(String::as_str)
        .find(|entry| match entry.strip_suffix("/**") {
            Some(dir) => path.starts_with(&format!("{dir}/")),
            None => path == *entry,
        })
}

// ---------------------------------------------------------------------------
// Crate roots from the manifests, as Cargo derives a package's targets.

/// One crate root: a target's source file and its edition.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Root {
    /// The member directory, relative to the repository root.
    member: String,
    /// Cargo's target kind: lib, bin, example, test, bench or custom-build.
    kind: &'static str,
    /// The target's name.
    name: String,
    /// The root file, relative to the repository root.
    path: String,
    /// The edition rustfmt parses it with.
    edition: String,
}

/// The crate roots of a workspace, and what could not be mapped.
#[derive(Debug, Default)]
struct Plan {
    /// Distinct roots, in member order.
    roots: Vec<Root>,
    /// Members and roots the tree leaves out by design, each with its entry.
    left_out: Vec<String>,
    /// Members and targets that could not be mapped, each named.
    failures: Vec<String>,
    /// How many members the root manifest names.
    members: usize,
}

/// A target table from a manifest: the keys that place it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TomlTarget {
    name: Option<String>,
    path: Option<String>,
    edition: Option<String>,
}

/// `path` with `.` and `..` components resolved lexically, as Git names files.
/// A `..` cancels only a preceding name; one with no name before it is kept
/// (or, after the root of an absolute path, dropped, as the root's parent is
/// the root), so unmatched parents accumulate instead of cancelling each
/// other: `../../x` stays `../../x`.
fn normalize(path: &Path) -> PathBuf {
    let mut normal: Vec<Component> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normal.last() {
                Some(Component::Normal(_)) => {
                    normal.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => normal.push(Component::ParentDir),
            },
            other => normal.push(other),
        }
    }
    normal.iter().collect()
}

/// `relative` (relative to `base`, itself relative to the repository root),
/// as a repository-relative path, or why it is not one.
fn repo_path(base: &str, relative: &str) -> Result<String, String> {
    if relative.starts_with('/') {
        return Err(format!("`{relative}` is absolute"));
    }
    let joined = normalize(&Path::new(base).join(relative));
    let text = joined.to_string_lossy().into_owned();
    if text.is_empty() || text == ".." || text.starts_with("../") {
        return Err(format!("`{relative}` leaves the repository"));
    }
    Ok(text)
}

fn table_string(table: &toml::Table, key: &str, at: &str) -> Result<Option<String>, String> {
    match table.get(key) {
        None => Ok(None),
        Some(toml::Value::String(value)) => Ok(Some(value.clone())),
        Some(other) => Err(format!("{at}: `{key}` is not a string: {other}")),
    }
}

fn table_bool(table: &toml::Table, key: &str, at: &str) -> Result<Option<bool>, String> {
    match table.get(key) {
        None => Ok(None),
        Some(toml::Value::Boolean(value)) => Ok(Some(*value)),
        Some(other) => Err(format!("{at}: `{key}` is not a boolean: {other}")),
    }
}

/// A manifest's `[[KEY]]` target tables (`[lib]`, a single table, for lib).
fn target_tables(
    manifest: &toml::Table,
    key: &str,
    at: &str,
) -> Result<Option<Vec<TomlTarget>>, String> {
    let entries: Vec<&toml::Value> = match manifest.get(key) {
        None => return Ok(None),
        Some(value @ toml::Value::Table(_)) if key == "lib" => vec![value],
        Some(toml::Value::Array(values)) if key != "lib" => values.iter().collect(),
        Some(other) => {
            return Err(format!(
                "{at}: `{key}` is not {}: {other}",
                if key == "lib" {
                    "a table"
                } else {
                    "an array of tables"
                }
            ));
        }
    };
    let mut targets = Vec::new();
    for entry in entries {
        let toml::Value::Table(table) = entry else {
            return Err(format!("{at}: a `{key}` entry is not a table: {entry}"));
        };
        let here = format!("{at} [{key}]");
        targets.push(TomlTarget {
            name: table_string(table, "name", &here)?,
            path: table_string(table, "path", &here)?,
            edition: table_string(table, "edition", &here)?,
        });
    }
    Ok(Some(targets))
}

/// Whether an error means the path is not there: not found, or a component
/// that is not a directory. Every other error (permission, a symbolic-link
/// loop, an I/O error) says nothing about what is there.
fn absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Whether `path` exists (with `regular`, is a regular file), following links,
/// as Cargo's discovery asks. An error other than absence is pushed onto
/// `failures` as `what` and its error, and answers false: it never passes for
/// "not there".
fn probe(path: &Path, what: &str, regular: bool, failures: &mut Vec<String>) -> bool {
    match fs::metadata(path) {
        Ok(meta) => !regular || meta.is_file(),
        Err(error) if absent(&error) => false,
        Err(error) => {
            failures.push(format!("{what} cannot be examined: {error}"));
            false
        }
    }
}

/// What Cargo discovers in `dir` of a package: each `NAME.rs` file and each
/// `NAME/main.rs`, skipping dot files, as `(NAME, package-relative path)`.
/// An absent `dir` holds nothing. Every other error, listing `dir`, reading
/// an entry, a name that is not UTF-8, or examining an entry, is pushed onto
/// `failures` with its path and error, and the other entries are still
/// discovered: an unreadable directory is not taken for one with no targets.
fn infer_from_directory(
    package: &Path,
    member: &str,
    dir: &str,
    failures: &mut Vec<String>,
) -> Vec<(String, String)> {
    let at = format!("member {member}: {member}/{dir}");
    let entries = match fs::read_dir(package.join(dir)) {
        Ok(entries) => entries,
        Err(error) if absent(&error) => return Vec::new(),
        Err(error) => {
            failures.push(format!(
                "{at} cannot be listed to discover targets: {error}"
            ));
            return Vec::new();
        }
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                failures.push(format!("{at}: an entry cannot be read: {error}"));
                continue;
            }
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            failures.push(format!(
                "{at} holds a name that is not UTF-8: {file_name:?}"
            ));
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) => {
                failures.push(format!("{at}/{name} cannot be examined: {error}"));
                continue;
            }
        };
        if kind.is_dir() {
            let main = format!("{at}/{name}/main.rs");
            if probe(&entry.path().join("main.rs"), &main, false, failures) {
                found.push((name.to_string(), format!("{dir}/{name}/main.rs")));
            }
        } else if let Some(stem) = name.strip_suffix(".rs") {
            found.push((stem.to_string(), format!("{dir}/{name}")));
        }
    }
    found.sort();
    found
}

/// Whether Cargo discovers a kind's targets for this manifest, that is,
/// computes the discovered list (listing the kind's directory and probing
/// its files): unless discovery is switched off and every explicit target
/// of the kind carries both a name and a path (Cargo's `are_normalized_`).
/// Where Cargo does not look, nothing is read, so nothing there can fail;
/// where it looks, every failure is kept by name.
fn discovers(explicit: Option<&[TomlTarget]>, autodiscover: Option<bool>) -> bool {
    autodiscover != Some(false)
        || explicit.is_some_and(|targets| {
            targets
                .iter()
                .any(|target| target.name.is_none() || target.path.is_none())
        })
}

/// Explicit targets merged with discovered ones, as Cargo merges them: the
/// discovered ones alone when there are no explicit ones (none if
/// `autodiscover` is false); otherwise the explicit ones, plus, when
/// discovery is on (by default from edition 2018), each discovered target
/// whose name and path no explicit one takes.
fn merge_targets(
    explicit: Option<Vec<TomlTarget>>,
    inferred: &[(String, String)],
    autodiscover: Option<bool>,
    edition: &str,
) -> Vec<TomlTarget> {
    let discovered = || {
        inferred.iter().map(|(name, path)| TomlTarget {
            name: Some(name.clone()),
            path: Some(path.clone()),
            edition: None,
        })
    };
    let Some(mut targets) = explicit else {
        return if autodiscover == Some(false) {
            Vec::new()
        } else {
            discovered().collect()
        };
    };
    let names: BTreeSet<Option<String>> = targets.iter().map(|t| t.name.clone()).collect();
    let paths: BTreeSet<Option<PathBuf>> = targets
        .iter()
        .map(|t| t.path.as_deref().map(|p| normalize(Path::new(p))))
        .collect();
    if autodiscover.unwrap_or(edition != "2015") {
        let rest: Vec<TomlTarget> = discovered()
            .filter(|t| {
                !names.contains(&t.name)
                    && !paths.contains(&t.path.as_deref().map(|p| normalize(Path::new(p))))
            })
            .collect();
        targets.extend(rest);
    }
    targets
}

/// A target's package-relative path: its own, else the one discovered target
/// of its name.
fn target_path(
    target: &TomlTarget,
    inferred: &[(String, String)],
    kind: &str,
) -> Result<String, String> {
    if let Some(path) = &target.path {
        return Ok(path.clone());
    }
    let name = target.name.as_deref().unwrap_or_default();
    let matching: Vec<&String> = inferred
        .iter()
        .filter(|(found, _)| found == name)
        .map(|(_, path)| path)
        .collect();
    match matching.as_slice() {
        [path] => Ok((*path).clone()),
        [] => Err(format!(
            "can't find `{name}` {kind}; it has no path and no discovered file of that name"
        )),
        several => Err(format!(
            "`{name}` {kind} has no path and several discovered files: {several:?}"
        )),
    }
}

/// The crate roots of one member package, or why a target cannot be mapped.
fn member_roots(
    repo: &Path,
    member: &str,
    manifest: &toml::Table,
    workspace_package: Option<&toml::Table>,
    failures: &mut Vec<String>,
) -> Result<Vec<Root>, String> {
    let at = format!("{member}/Cargo.toml");
    let package = match manifest.get("package") {
        Some(toml::Value::Table(package)) => package,
        _ => return Err(format!("{at} has no [package] table")),
    };
    let package_name =
        table_string(package, "name", &at)?.ok_or_else(|| format!("{at} has no [package] name"))?;
    let edition = match package.get("edition") {
        None => "2015".to_string(),
        Some(toml::Value::String(edition)) => edition.clone(),
        Some(toml::Value::Table(inherit))
            if inherit.len() == 1
                && inherit.get("workspace") == Some(&toml::Value::Boolean(true)) =>
        {
            workspace_package
                .and_then(|table| table.get("edition"))
                .and_then(toml::Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    format!(
                        "{at}: edition.workspace = true, but the root [workspace.package] has no \
                         edition"
                    )
                })?
        }
        Some(other) => {
            return Err(format!(
                "{at}: [package] edition is neither a string nor {{ workspace = true }}: {other}"
            ));
        }
    };
    let package_dir = repo.join(member);
    let mut roots = Vec::new();
    let mut push = |kind: &'static str, target: &TomlTarget, path: &str| -> Result<(), String> {
        let name = target.name.clone().unwrap_or_default();
        let path = repo_path(member, path)
            .map_err(|problem| format!("member {member}: {kind} `{name}`'s path {problem}"))?;
        roots.push(Root {
            member: member.to_string(),
            kind,
            name,
            path,
            edition: target.edition.clone().unwrap_or_else(|| edition.clone()),
        });
        Ok(())
    };

    // The library: [lib], else src/lib.rs unless autolib is false. src/lib.rs
    // is probed only when Cargo discovers the library.
    let autolib = table_bool(package, "autolib", &at)?;
    let lib_tables = target_tables(manifest, "lib", &at)?;
    let inferred_lib = if discovers(lib_tables.as_deref(), autolib) {
        probe(
            &package_dir.join("src/lib.rs"),
            &format!("member {member}: {member}/src/lib.rs"),
            false,
            failures,
        )
        .then(|| "src/lib.rs".to_string())
    } else {
        None
    };
    let lib = match lib_tables {
        Some(mut tables) => tables.pop(),
        None if autolib != Some(false) => inferred_lib.as_ref().map(|path| TomlTarget {
            path: Some(path.clone()),
            ..TomlTarget::default()
        }),
        None => None,
    };
    if let Some(mut lib) = lib {
        lib.name
            .get_or_insert_with(|| package_name.replace('-', "_"));
        let path = match (&lib.path, &inferred_lib) {
            (Some(path), _) => Ok(path.clone()),
            (None, Some(path)) => Ok(path.clone()),
            (None, None) => Err(format!(
                "member {member}: can't find library `{}`; it has no path and there is no \
                 src/lib.rs",
                lib.name.as_deref().unwrap_or_default()
            )),
        };
        match path {
            Ok(path) => {
                if let Err(problem) = push("lib", &lib, &path) {
                    failures.push(problem);
                }
            }
            Err(problem) => failures.push(problem),
        }
    }

    // Binaries, examples, tests and benches. A kind's directory (and, for
    // binaries, src/main.rs) is read only when Cargo discovers that kind.
    for (kind, dir, auto) in [
        ("bin", "src/bin", "autobins"),
        ("example", "examples", "autoexamples"),
        ("test", "tests", "autotests"),
        ("bench", "benches", "autobenches"),
    ] {
        let autodiscover = table_bool(package, auto, &at)?;
        let explicit = target_tables(manifest, kind, &at)?;
        let mut inferred = Vec::new();
        if discovers(explicit.as_deref(), autodiscover) {
            let main = format!("member {member}: {member}/src/main.rs");
            if kind == "bin" && probe(&package_dir.join("src/main.rs"), &main, false, failures) {
                inferred.push((package_name.clone(), "src/main.rs".to_string()));
            }
            inferred.extend(infer_from_directory(&package_dir, member, dir, failures));
        }
        for target in merge_targets(explicit, &inferred, autodiscover, &edition) {
            if target.name.as_deref().is_none_or(str::is_empty) {
                failures.push(format!(
                    "member {member}: a [[{kind}]] target has no name (Cargo requires one)"
                ));
                continue;
            }
            match target_path(&target, &inferred, kind) {
                Ok(path) => {
                    if let Err(problem) = push(kind, &target, &path) {
                        failures.push(problem);
                    }
                }
                Err(problem) => failures.push(format!("member {member}: {problem}")),
            }
        }
    }

    // The build script: `build`, else build.rs when it exists.
    let build = match package.get("build") {
        None => probe(
            &package_dir.join("build.rs"),
            &format!("member {member}: {member}/build.rs"),
            true,
            failures,
        )
        .then(|| "build.rs".to_string()),
        Some(toml::Value::Boolean(false)) => None,
        Some(toml::Value::Boolean(true)) => Some("build.rs".to_string()),
        Some(toml::Value::String(path)) => Some(path.clone()),
        Some(other) => {
            return Err(format!(
                "{at}: [package] build is neither a path nor a boolean: {other}"
            ));
        }
    };
    if let Some(path) = build {
        let script = TomlTarget {
            name: Some(format!("build-script-{package_name}")),
            path: None,
            edition: None,
        };
        if let Err(problem) = push("custom-build", &script, &path) {
            failures.push(problem);
        }
    }
    Ok(roots)
}

/// Every member's crate roots, distinct by path, each checked to be in the
/// tree; what cannot be mapped is named in the plan, not refused.
fn plan_roots(repo: &Path, left_out: &[String]) -> Result<Plan, String> {
    let path = repo.join("Cargo.toml");
    let text = fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let manifest: toml::Table =
        toml::from_str(&text).map_err(|error| format!("Cargo.toml: {error}"))?;
    let workspace = match manifest.get("workspace") {
        Some(toml::Value::Table(workspace)) => workspace,
        _ => return Err("Cargo.toml has no [workspace] table".to_string()),
    };
    let workspace_package = match workspace.get("package") {
        None => None,
        Some(toml::Value::Table(package)) => Some(package),
        Some(other) => {
            return Err(format!(
                "Cargo.toml: [workspace.package] is not a table: {other}"
            ));
        }
    };
    let members = match workspace.get("members") {
        Some(toml::Value::Array(members)) => members,
        _ => return Err("Cargo.toml has no [workspace] members array".to_string()),
    };
    let mut plan = Plan::default();
    let mut seen_members = BTreeSet::new();
    let mut by_path: BTreeMap<String, usize> = BTreeMap::new();
    for member in members {
        let Some(member) = member.as_str() else {
            return Err(format!(
                "Cargo.toml: a [workspace] member is not a string: {member}"
            ));
        };
        if member.contains(['*', '?', '[']) {
            return Err(format!(
                "workspace member {member:?} is a glob; refusing to guess its expansion rather \
                 than check a narrower scope than the workspace claims"
            ));
        }
        let member = repo_path("", member)
            .map_err(|problem| format!("Cargo.toml: workspace member {problem}"))?;
        if !seen_members.insert(member.clone()) {
            continue;
        }
        plan.members += 1;
        let manifest_path = format!("{member}/Cargo.toml");
        let text = match fs::read_to_string(repo.join(&manifest_path)) {
            Ok(text) => text,
            Err(error) => {
                // Only absence can be by design; any other error is named.
                match left_out_by(left_out, &manifest_path).filter(|_| absent(&error)) {
                    Some(entry) => plan
                        .left_out
                        .push(format!("member {member} (left-out entry `{entry}`)")),
                    None => plan.failures.push(format!(
                        "member {member}: {manifest_path} cannot be read ({error}), and no \
                         left-out entry covers it"
                    )),
                }
                continue;
            }
        };
        let manifest: toml::Table = match toml::from_str(&text) {
            Ok(manifest) => manifest,
            Err(error) => {
                plan.failures
                    .push(format!("member {member}: {manifest_path}: {error}"));
                continue;
            }
        };
        let roots = match member_roots(
            repo,
            &member,
            &manifest,
            workspace_package,
            &mut plan.failures,
        ) {
            Ok(roots) => roots,
            Err(problem) => {
                plan.failures.push(format!("member {member}: {problem}"));
                continue;
            }
        };
        for root in roots {
            match fs::metadata(repo.join(&root.path)) {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => {
                    plan.failures.push(format!(
                        "member {}: {} `{}`'s root {} is not a file",
                        root.member, root.kind, root.name, root.path
                    ));
                    continue;
                }
                Err(error) if absent(&error) => {
                    match left_out_by(left_out, &root.path) {
                        Some(entry) => plan.left_out.push(format!(
                            "{} ({} {} of member {}; left-out entry `{entry}`)",
                            root.path, root.kind, root.name, root.member
                        )),
                        None => plan.failures.push(format!(
                            "member {}: {} `{}`'s root {} is not in the tree, and no left-out \
                             entry covers it",
                            root.member, root.kind, root.name, root.path
                        )),
                    }
                    continue;
                }
                Err(error) => {
                    plan.failures.push(format!(
                        "member {}: {} `{}`'s root {} cannot be examined: {error}",
                        root.member, root.kind, root.name, root.path
                    ));
                    continue;
                }
            }
            match by_path.get(&root.path) {
                Some(&index) if plan.roots[index].edition != root.edition => {
                    let first = &plan.roots[index];
                    plan.failures.push(format!(
                        "{} is the root of {} `{}` (member {}, edition {}) and of {} `{}` \
                         (member {}, edition {}); refusing to pick an edition",
                        root.path,
                        first.kind,
                        first.name,
                        first.member,
                        first.edition,
                        root.kind,
                        root.name,
                        root.member,
                        root.edition
                    ));
                }
                Some(_) => {}
                None => {
                    by_path.insert(root.path.clone(), plan.roots.len());
                    plan.roots.push(root);
                }
            }
        }
    }
    if plan.members == 0 {
        return Err("Cargo.toml [workspace] members is empty".to_string());
    }
    Ok(plan)
}

// ---------------------------------------------------------------------------
// Tracked files.

/// The repository's tracked `.rs` files: `git ls-files`, or the list given.
fn tracked_files(repo: &Path, list: Option<&Path>) -> Result<Vec<String>, String> {
    let files: Vec<String> = match list {
        Some(list) => {
            let text =
                fs::read_to_string(list).map_err(|error| format!("{}: {error}", list.display()))?;
            let mut files = Vec::new();
            let mut seen = BTreeSet::new();
            for (number, line) in text.lines().enumerate() {
                let at = format!("{}:{}", list.display(), number + 1);
                let canonical = repo_path("", line).ok();
                if line.is_empty() || canonical.as_deref() != Some(line) || !line.ends_with(".rs") {
                    return Err(format!(
                        "{at}: `{line}` is not a normalized repository-relative .rs path"
                    ));
                }
                if !seen.insert(line.to_string()) {
                    return Err(format!("{at}: `{line}` is listed twice"));
                }
                if !repo.join(line).is_file() {
                    return Err(format!(
                        "{at}: `{line}` is not a file in {}",
                        repo.display()
                    ));
                }
                files.push(line.to_string());
            }
            files
        }
        None => {
            let output = Command::new("git")
                .args(["ls-files", "-z", "--", "*.rs"])
                .current_dir(repo)
                .output()
                .map_err(|error| format!("cannot run git ls-files: {error}"))?;
            if !output.status.success() {
                return Err(format!(
                    "`git ls-files -- '*.rs'` failed in {} ({}): {}; outside a Git checkout, \
                     pass --tracked-list FILE",
                    repo.display(),
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
                .map(|name| String::from_utf8_lossy(name).into_owned())
                .collect()
        }
    };
    if files.is_empty() {
        return Err(format!("no tracked .rs file in {}", repo.display()));
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// Running rustfmt.

/// What one rustfmt run printed, read as `-v` and `--check` print it.
#[derive(Debug, Default, PartialEq, Eq)]
struct RunOutput {
    /// The repository-relative files its `Formatting` lines name.
    reached: Vec<String>,
    /// Each unformatted file its `Diff in` headers name, with their lines.
    diffs: BTreeMap<String, Vec<u64>>,
    /// Its output without the `-v`-only lines and line-end markers.
    shown: String,
}

/// `path` as rustfmt printed it, relative to `repo` when inside it.
fn relative_to(repo: &Path, path: &str) -> String {
    let normal = normalize(&repo.join(path));
    normal
        .strip_prefix(normalize(repo))
        .map(|relative| relative.to_string_lossy().into_owned())
        .unwrap_or_else(|_| normal.to_string_lossy().into_owned())
}

/// Reads a run's stdout: the files `Formatting` lines name, the files and
/// lines `Diff in PATH:LINE:` headers name, and the output to show, which
/// drops the `-v`-only lines (`Formatting`, `Spent`, `Using rustfmt config
/// file`) and the `⏎` that `-v` puts at each diff line's end.
fn read_run_output(stdout: &str, repo: &Path) -> RunOutput {
    let mut out = RunOutput::default();
    for line in stdout.split_inclusive('\n') {
        let text = line.strip_suffix('\n').unwrap_or(line);
        if let Some(path) = text.strip_prefix(FORMATTING_PREFIX) {
            out.reached.push(relative_to(repo, path));
            continue;
        }
        if text.starts_with("Spent ") || text.starts_with("Using rustfmt config file ") {
            continue;
        }
        let header = text
            .strip_prefix(DIFF_PREFIX)
            .and_then(|rest| rest.strip_suffix(':'))
            .and_then(|rest| rest.rsplit_once(':'))
            .and_then(|(path, number)| Some((path, number.parse::<u64>().ok()?)));
        if let Some((path, number)) = header {
            out.diffs
                .entry(relative_to(repo, path))
                .or_default()
                .push(number);
        }
        out.shown.push_str(text.strip_suffix('⏎').unwrap_or(text));
        if line.ends_with('\n') {
            out.shown.push('\n');
        }
    }
    out
}

/// The exit code for a formatter process: its own, or for a death by signal,
/// 128 plus the signal number, named on stderr.
fn exit_code(status: ExitStatus, program: &Path) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    match status.signal() {
        Some(signal) => {
            eprintln!(
                "{PROG}: {} was killed by signal {signal}",
                program.display()
            );
            128 + signal
        }
        None => {
            eprintln!(
                "{PROG}: {} ended with neither an exit code nor a signal ({status})",
                program.display()
            );
            1
        }
    }
}

/// Runs rustfmt with `args` from `repo`, its stderr passed through; its exit
/// code and what it printed.
fn run_rustfmt(rustfmt: &Path, repo: &Path, args: &[&str]) -> Result<(i32, RunOutput), String> {
    let output = Command::new(rustfmt)
        .args(args)
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("cannot run {}: {error}", rustfmt.display()))?;
    let code = exit_code(output.status, rustfmt);
    let read = read_run_output(&String::from_utf8_lossy(&output.stdout), repo);
    print!("{}", read.shown);
    std::io::stdout()
        .flush()
        .map_err(|error| format!("writing the formatter's output: {error}"))?;
    Ok((code, read))
}

/// The tracked files the per-file pass checks: neither reached by a crate
/// root's run nor listed.
fn per_file_targets(
    tracked: &[String],
    reached: &BTreeSet<String>,
    listed: &[String],
) -> Vec<String> {
    tracked
        .iter()
        .filter(|path| !reached.contains(*path) && !listed.contains(path))
        .cloned()
        .collect()
}

/// What failed in one run, for the summary.
fn describe_failure(what: &str, code: i32, read: &RunOutput) -> Vec<String> {
    if read.diffs.is_empty() {
        return vec![format!(
            "{what}: rustfmt exited {code} without a diff (an error; its output is above)"
        )];
    }
    read.diffs
        .iter()
        .map(|(file, lines)| {
            let lines: Vec<String> = lines.iter().map(u64::to_string).collect();
            format!(
                "{file}: not formatted at line{} {} ({what})",
                if lines.len() == 1 { "" } else { "s" },
                lines.join(", ")
            )
        })
        .collect()
}

/// The whole check, or with `fix` the identical runs without rustfmt's
/// `--check`. Ok(true) when everything is formatted and mapped.
fn check(
    rustfmt: &Path,
    repo: &Path,
    tracked_list: Option<&Path>,
    left_out: &[String],
    fix: bool,
) -> Result<bool, Stop> {
    let pin_path = repo.join(PIN_FILE);
    let pin_text = fs::read_to_string(&pin_path)
        .map_err(|error| format!("{}: {error}", pin_path.display()))?;
    let pin = parse_pin(&pin_text)?;
    let found = rustfmt_version(rustfmt)?;
    check_identity(&found, rustfmt, &pin)?;
    println!(
        "{PROG}: formatter {} is `{found}`, the identity {PIN_FILE} pins",
        rustfmt.display()
    );

    let config = write_gate_config(repo)?;
    let config_path = config.path.to_string_lossy().into_owned();
    let plan = plan_roots(repo, left_out)?;
    let tracked = tracked_files(repo, tracked_list)?;
    for line in &plan.left_out {
        println!("{PROG}: left out of this tree by design: {line}");
    }

    let mut failures: Vec<String> = plan.failures.clone();
    let mut reached: BTreeSet<String> = BTreeSet::new();
    let mut editions: BTreeSet<&str> = BTreeSet::new();
    for root in &plan.roots {
        editions.insert(&root.edition);
        let mut args = vec![
            root.path.as_str(),
            "--edition",
            root.edition.as_str(),
            "--config-path",
            config_path.as_str(),
        ];
        if !fix {
            args.push("--check");
        }
        args.push("-v");
        let (code, read) = run_rustfmt(rustfmt, repo, &args)?;
        reached.extend(read.reached.iter().cloned());
        if code != 0 {
            let what = format!(
                "crate root {} of member {}, {} `{}`, edition {}",
                root.path, root.member, root.kind, root.name, root.edition
            );
            failures.extend(describe_failure(&what, code, &read));
        }
    }
    if !plan.roots.is_empty() && reached.is_empty() {
        return Err(Stop::Refused(
            "the crate roots' runs printed no `Formatting` line, so what they reached is \
             unknown; refusing rather than reporting the per-file pass"
                .to_string(),
        ));
    }

    let remaining = per_file_targets(&tracked, &reached, &config.listed);
    for file in &remaining {
        let mut args = Vec::new();
        if !fix {
            args.push("--check");
        }
        args.extend([
            "--config-path",
            config_path.as_str(),
            "--unstable-features",
            "--skip-children",
            file.as_str(),
        ]);
        let (code, read) = run_rustfmt(rustfmt, repo, &args)?;
        if code != 0 {
            failures.extend(describe_failure(
                &format!("tracked file {file}"),
                code,
                &read,
            ));
        }
    }

    let reached_tracked = tracked
        .iter()
        .filter(|path| reached.contains(*path))
        .count();
    let listed_tracked = tracked
        .iter()
        .filter(|path| config.listed.contains(path))
        .count();
    println!(
        "{PROG}: {} crate roots of {} members (edition{} {}) reached {} files, {} of them among the \
         {} tracked .rs files; per-file pass over the other {}; {} listed in {EXCLUSIONS_FILE}, \
         left alone",
        plan.roots.len(),
        plan.members,
        if editions.len() == 1 { "" } else { "s" },
        editions.iter().copied().collect::<Vec<_>>().join(", "),
        reached.len(),
        reached_tracked,
        tracked.len(),
        remaining.len(),
        listed_tracked
    );
    if failures.is_empty() {
        println!(
            "{PROG}: ok: every crate root's module tree and every other tracked .rs file is {}",
            if fix {
                "formatted in place"
            } else {
                "formatted"
            }
        );
        return Ok(true);
    }
    println!("{PROG}: FAILED, {} problem(s):", failures.len());
    for failure in &failures {
        println!("  {failure}");
    }
    Ok(false)
}

/// The repository root: the nearest directory, from the working directory up,
/// holding the pin file.
fn repository_root() -> Result<PathBuf, String> {
    let start = env::current_dir().map_err(|error| format!("working directory: {error}"))?;
    start
        .ancestors()
        .find(|dir| dir.join(PIN_FILE).is_file())
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("no {PIN_FILE} in {} or above it", start.display()))
}

/// The parsed arguments.
#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    rustfmt: Option<PathBuf>,
    repo: Option<PathBuf>,
    tracked_list: Option<PathBuf>,
    left_out: Option<PathBuf>,
    list_roots: bool,
    fix: bool,
    help: bool,
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let mut value = |flag: &str| {
            rest.next()
                .map(PathBuf::from)
                .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
        };
        let slot = match flag.as_str() {
            "--help" | "-h" => {
                options.help = true;
                continue;
            }
            "--list-roots" => {
                options.list_roots = true;
                continue;
            }
            "--fix" => {
                options.fix = true;
                continue;
            }
            "--rustfmt" => &mut options.rustfmt,
            "--repo" => &mut options.repo,
            "--tracked-list" => &mut options.tracked_list,
            "--left-out" => &mut options.left_out,
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        };
        if slot.replace(value(flag)?).is_some() {
            return Err(format!("{flag} is given twice\n{USAGE}"));
        }
    }
    if !options.help && !options.list_roots && options.rustfmt.is_none() {
        return Err(format!("--rustfmt PATH is required\n{USAGE}"));
    }
    if options.list_roots
        && (options.rustfmt.is_some() || options.tracked_list.is_some() || options.fix)
    {
        return Err(format!(
            "--list-roots takes only --repo and --left-out\n{USAGE}"
        ));
    }
    Ok(options)
}

/// `path` made absolute against the working directory, without resolving
/// symbolic links (a formatter may be a launcher that reads its own name).
fn absolute(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    env::current_dir()
        .map(|dir| dir.join(path))
        .map_err(|error| format!("working directory: {error}"))
}

fn run(args: &[String]) -> Result<bool, Stop> {
    let options = parse_args(args)?;
    if options.help {
        println!("{USAGE}");
        return Ok(true);
    }
    let repo = match &options.repo {
        Some(repo) => repo.clone(),
        None => repository_root()?,
    };
    let repo = fs::canonicalize(&repo).map_err(|error| format!("{}: {error}", repo.display()))?;
    let left_out = match &options.left_out {
        Some(file) => {
            let text =
                fs::read_to_string(file).map_err(|error| format!("{}: {error}", file.display()))?;
            left_out_entries(&text)
        }
        None => Vec::new(),
    };
    if options.list_roots {
        let plan = plan_roots(&repo, &left_out)?;
        for root in &plan.roots {
            println!(
                "{}\t{}\t{}\t{}\t{}",
                root.edition, root.path, root.member, root.kind, root.name
            );
        }
        for line in &plan.left_out {
            println!("left-out\t{line}");
        }
        for line in &plan.failures {
            println!("cannot-map\t{line}");
        }
        return Ok(plan.failures.is_empty());
    }
    let rustfmt = absolute(options.rustfmt.as_deref().unwrap_or(Path::new("")))?;
    let tracked_list = match &options.tracked_list {
        Some(list) => Some(absolute(list)?),
        None => None,
    };
    check(
        &rustfmt,
        &repo,
        tracked_list.as_deref(),
        &left_out,
        options.fix,
    )
}

fn main() -> ExitCode {
    rust_script_prelude::init();
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(Stop::Refused(message)) => {
            eprintln!("{PROG}: refused: {message}");
            ExitCode::from(2)
        }
        Err(Stop::Identity(message)) => {
            eprintln!("{PROG}: {message}");
            ExitCode::from(3)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;

    const IDENTITY: &str = "rustfmt 1.9.0-nightly (c397dae808 2026-07-02)";

    /// A fresh directory under the system temporary directory.
    fn scratch(label: &str) -> PathBuf {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let dir = env::temp_dir().join(format!(
            "{PROG}-test-{}-{}-{label}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Writes an executable fixture without this parallel test process ever
    /// holding the executed inode open for writing: a sibling test's spawn
    /// would inherit that descriptor and make the exec fail with ETXTBSY
    /// ("Text file busy"). The bytes go to a staging file that is never run,
    /// and an `install` child creates the executable inode.
    fn executable(path: &Path, text: &str) {
        let staging = path.with_file_name(format!(
            ".{}.staging",
            path.file_name().unwrap().to_string_lossy()
        ));
        fs::write(&staging, text).unwrap();
        let status = Command::new("install")
            .args(["-m", "755", "-T", "--"])
            .arg(&staging)
            .arg(path)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "install {} failed: {status}",
            path.display()
        );
        fs::remove_file(&staging).unwrap();
    }

    /// A repository with a pin, an empty exclusion list, a root configuration
    /// and the given root manifest.
    fn repo_with(manifest: &str) -> PathBuf {
        let root = scratch("repo");
        write(
            &root,
            PIN_FILE,
            &format!("# pin\nchannel = \"nightly-2026-07-03\"\nidentity = \"{IDENTITY}\"\n"),
        );
        write(&root, EXCLUSIONS_FILE, "# PATH REASON\n");
        write(&root, ROOT_CONFIG, "edition = \"2024\"\n");
        write(&root, "Cargo.toml", manifest);
        root
    }

    fn roots(plan: &Plan) -> Vec<(String, &'static str, String, String)> {
        plan.roots
            .iter()
            .map(|r| (r.path.clone(), r.kind, r.name.clone(), r.edition.clone()))
            .collect()
    }

    fn want(
        path: &str,
        kind: &'static str,
        name: &str,
        edition: &str,
    ) -> (String, &'static str, String, String) {
        (
            path.to_string(),
            kind,
            name.to_string(),
            edition.to_string(),
        )
    }

    #[test]
    fn the_pin_file_takes_each_key_exactly_once() {
        let good = format!("channel = \"nightly-2026-07-03\"\nidentity = \"{IDENTITY}\"\n");
        assert_eq!(parse_pin(&good).unwrap().identity, IDENTITY);
        for (text, problem) in [
            ("channel = \"x\"\n".to_string(), "no `identity`"),
            (format!("identity = \"{IDENTITY}\"\n"), "no `channel`"),
            (format!("{good}channel = \"y\"\n"), "set twice"),
            (format!("{good}extra = \"y\"\n"), "unknown key"),
            (
                format!("{good}channel nightly\n"),
                "expected `key = \"value\"`",
            ),
        ] {
            let error = parse_pin(&text).unwrap_err();
            assert!(error.contains(problem), "{text:?}: {error}");
        }
    }

    #[test]
    fn a_formatter_with_another_identity_is_refused_with_both_lines() {
        let pin = Pin {
            channel: "nightly-2026-07-03".to_string(),
            identity: IDENTITY.to_string(),
        };
        let other = "rustfmt 1.9.0-nightly (be8e82435e 2026-07-11)";
        let Err(Stop::Identity(message)) = check_identity(other, Path::new("/x/rustfmt"), &pin)
        else {
            panic!("another identity must stop the check as an identity failure");
        };
        assert!(
            message.starts_with("rustfmt identity differs from the pin"),
            "{message}"
        );
        assert!(
            message.contains(other) && message.contains(IDENTITY),
            "{message}"
        );
        assert!(message.contains("/x/rustfmt"), "{message}");
        assert_eq!(
            check_identity(IDENTITY, Path::new("/x/rustfmt"), &pin),
            Ok(())
        );
    }

    #[test]
    fn the_exclusion_list_refuses_malformed_entries() {
        let reason = "sha256-pinned in a/pins.json";
        assert_eq!(
            parse_exclusions(&format!("# c\n\na/b.rs  {reason}\n")).unwrap(),
            vec![Exclusion {
                line: 3,
                path: "a/b.rs".to_string(),
                pinned_in: vec!["a/pins.json".to_string()],
            }]
        );
        for (text, problem) in [
            (format!("a/b.rs\t{reason}\n"), "has a tab"),
            ("# c\twith tab\n".to_string(), "has a tab"),
            (format!(" a/b.rs {reason}\n"), "starts with whitespace"),
            ("a/b.rs\n".to_string(), "has no reason"),
            ("a/b.rs because\n".to_string(), "is not `sha256-pinned in"),
            (format!("b.rs {reason}\n"), "has no `/`"),
            (format!("a/b.txt {reason}\n"), "is not a .rs path"),
            (format!("/a/b.rs {reason}\n"), "is not relative"),
            (format!("a/../b.rs {reason}\n"), "`..` component"),
            (format!("a/*.rs {reason}\n"), "gitignore pattern character"),
            (
                format!("a/b.rs {reason}\na/b.rs {reason}\n"),
                "listed twice",
            ),
            (
                "a/b.rs sha256-pinned in /abs\n".to_string(),
                "not a repository-relative path",
            ),
            (
                format!("a/b.rs sha256-pinned in {EXCLUSIONS_FILE}\n"),
                "the list itself",
            ),
            (
                "a/b.rs sha256-pinned in a/c.rs\na/c.rs sha256-pinned in a/pins.json\n".to_string(),
                "which is itself listed",
            ),
        ] {
            let error = parse_exclusions(&text).unwrap_err();
            assert!(error.contains(problem), "{text:?}: {error}");
        }
    }

    #[test]
    fn an_exclusion_holds_only_while_its_files_pin_its_sha256() {
        let root = repo_with("[workspace]\nmembers = []\n");
        write(&root, "a/b.rs", "fn  f(){}\n");
        let digest = sha256_hex(b"fn  f(){}\n");
        write(
            &root,
            EXCLUSIONS_FILE,
            "a/b.rs sha256-pinned in a/pins.json\n",
        );
        let error = load_exclusions(&root).unwrap_err();
        assert!(error.contains("`a/pins.json`, which is missing"), "{error}");
        write(&root, "a/pins.json", "{\"a/b.rs\": \"0000\"}\n");
        let error = load_exclusions(&root).unwrap_err();
        assert!(error.contains("is not in `a/pins.json`"), "{error}");
        write(
            &root,
            "a/pins.json",
            &format!("{{\"a/b.rs\": \"{digest}\"}}\n"),
        );
        assert_eq!(load_exclusions(&root).unwrap().len(), 1);
        // A hard link to a listed file cannot pin it.
        fs::hard_link(root.join("a/b.rs"), root.join("a/link.txt")).unwrap();
        write(
            &root,
            EXCLUSIONS_FILE,
            "a/b.rs sha256-pinned in a/link.txt\n",
        );
        let error = load_exclusions(&root).unwrap_err();
        assert!(error.contains("the same file as `a/b.rs`"), "{error}");
        // A listed path that is not a regular file is refused.
        std::os::unix::fs::symlink("b.rs", root.join("a/sym.rs")).unwrap();
        write(
            &root,
            EXCLUSIONS_FILE,
            "a/sym.rs sha256-pinned in a/pins.json\n",
        );
        let error = load_exclusions(&root).unwrap_err();
        assert!(error.contains("is not a regular file"), "{error}");
    }

    #[test]
    fn the_sha256_is_the_standard_one() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_generated_configuration_ignores_exactly_the_list() {
        let list =
            parse_exclusions("a/b.rs sha256-pinned in p\nc/d.rs sha256-pinned in p\n").unwrap();
        let text = gate_config("edition = \"2024\"", &list).unwrap();
        assert!(text.starts_with("edition = \"2024\"\n"), "{text}");
        assert_eq!(config_ignore_entries(&text).unwrap(), ["a/b.rs", "c/d.rs"]);
        let error = gate_config("ignore = [\"x\"]\n", &list).unwrap_err();
        assert!(error.contains("sets `ignore`"), "{error}");
        assert!(config_ignore_entries("ignore = [\n\"a\",\n").is_err());
        assert!(config_ignore_entries("x = 1\n").is_err());
        assert!(config_ignore_entries("ignore = [\n]\nignore = [\n]\n").is_err());
    }

    #[test]
    fn the_configuration_is_written_into_the_root_and_removed() {
        let root = repo_with("[workspace]\nmembers = []\n");
        let path = {
            let config = write_gate_config(&root).unwrap();
            assert_eq!(config.path.parent(), Some(root.as_path()));
            let text = fs::read_to_string(&config.path).unwrap();
            assert!(
                text.starts_with("edition = \"2024\"\n") && text.contains("ignore = [\n]"),
                "{text}"
            );
            config.path.clone()
        };
        assert!(
            !path.exists(),
            "the generated configuration outlived the check"
        );
    }

    #[test]
    fn left_out_entries_are_read_as_the_import_reads_them() {
        let text = "\"\"\"doc \"hermit/not-a-key\": x\"\"\"\nEXCLUDED_PATHS = {\n    \
                    \"hermit/detcore-dbt/**\": \"DBT\",\n    \"hermit/demos/x/fixtures/**\": \"GPL\",\n    \
                    \"reverie/reverie-dbt/**\": \"DBT\",\n    \"hermit/exact.rs\": \"one file\",\n}\n";
        let entries = left_out_entries(text);
        assert_eq!(
            entries,
            ["detcore-dbt/**", "demos/x/fixtures/**", "exact.rs"]
        );
        assert_eq!(
            left_out_by(&entries, "detcore-dbt/Cargo.toml"),
            Some("detcore-dbt/**")
        );
        assert_eq!(left_out_by(&entries, "detcore-dbt-cdylib/Cargo.toml"), None);
        assert_eq!(left_out_by(&entries, "exact.rs"), Some("exact.rs"));
        assert_eq!(left_out_by(&entries, "exact.rs/x"), None);
        assert_eq!(
            left_out_by(&entries, "reverie/reverie-dbt/Cargo.toml"),
            None
        );
    }

    #[test]
    fn discovered_targets_follow_cargo() {
        let root = repo_with("[workspace]\nmembers = [\"a\"]\n");
        write(
            &root,
            "a/Cargo.toml",
            "[package]\nname = \"a-pkg\"\nedition = \"2024\"\n",
        );
        for file in [
            "a/src/lib.rs",
            "a/src/main.rs",
            "a/src/bin/tool.rs",
            "a/src/bin/multi/main.rs",
            "a/src/bin/nomain/helper.rs",
            "a/src/bin/.hidden.rs",
            "a/examples/ex.rs",
            "a/tests/it.rs",
            "a/tests/suite/main.rs",
            "a/tests/data/fixture.txt",
            "a/benches/b.rs",
            "a/build.rs",
        ] {
            write(&root, file, "\n");
        }
        let plan = plan_roots(&root, &[]).unwrap();
        assert!(plan.failures.is_empty(), "{:?}", plan.failures);
        assert_eq!(
            roots(&plan),
            [
                want24("a/src/lib.rs", "lib", "a_pkg"),
                want24("a/src/main.rs", "bin", "a-pkg"),
                want24("a/src/bin/multi/main.rs", "bin", "multi"),
                want24("a/src/bin/tool.rs", "bin", "tool"),
                want24("a/examples/ex.rs", "example", "ex"),
                want24("a/tests/it.rs", "test", "it"),
                want24("a/tests/suite/main.rs", "test", "suite"),
                want24("a/benches/b.rs", "bench", "b"),
                want24("a/build.rs", "custom-build", "build-script-a-pkg"),
            ]
        );
    }

    fn want24(
        path: &str,
        kind: &'static str,
        name: &str,
    ) -> (String, &'static str, String, String) {
        want(path, kind, name, "2024")
    }

    #[test]
    fn explicit_targets_merge_with_discovery_as_cargo_merges_them() {
        let root =
            repo_with("[workspace]\nmembers = [\"m\"]\n[workspace.package]\nedition = \"2021\"\n");
        write(
            &root,
            "m/Cargo.toml",
            "[package]\nname = \"m\"\nedition.workspace = true\nautotests = false\nbuild = \"gen.rs\"\n\n\
             [lib]\nname = \"mlib\"\n\n\
             [[bin]]\nname = \"tool\"\npath = \"scripts/tool.rs\"\nedition = \"2024\"\n\n\
             [[bin]]\nname = \"other\"\n\n\
             [[test]]\nname = \"kept\"\n\n\
             [[example]]\nname = \"ex\"\npath = \"examples/renamed.rs\"\n",
        );
        for file in [
            "m/src/lib.rs",
            "m/scripts/tool.rs",
            "m/src/bin/other.rs",
            "m/src/bin/tool.rs",
            "m/tests/kept.rs",
            "m/tests/dropped.rs",
            "m/examples/renamed.rs",
            "m/examples/extra.rs",
            "m/gen.rs",
            "m/build.rs",
        ] {
            write(&root, file, "\n");
        }
        let plan = plan_roots(&root, &[]).unwrap();
        assert!(plan.failures.is_empty(), "{:?}", plan.failures);
        assert_eq!(
            roots(&plan),
            [
                want("m/src/lib.rs", "lib", "mlib", "2021"),
                // The explicit `tool` takes the name, so the discovered
                // src/bin/tool.rs is not added.
                want("m/scripts/tool.rs", "bin", "tool", "2024"),
                want("m/src/bin/other.rs", "bin", "other", "2021"),
                // An explicit example's path shadows the discovered file of
                // that path; the other discovered example is added.
                want("m/examples/renamed.rs", "example", "ex", "2021"),
                want("m/examples/extra.rs", "example", "extra", "2021"),
                // autotests = false: only the explicit test, its path found
                // by name among the discovered files.
                want("m/tests/kept.rs", "test", "kept", "2021"),
                want("m/gen.rs", "custom-build", "build-script-m", "2021"),
            ]
        );
    }

    #[test]
    fn autodiscovery_switches_and_editions() {
        let root = repo_with("[workspace]\nmembers = [\"old\", \"off\"]\n");
        // Edition 2015 with explicit targets: discovery is off by default.
        write(
            &root,
            "old/Cargo.toml",
            "[package]\nname = \"old\"\n\n[[bin]]\nname = \"one\"\npath = \"one.rs\"\n",
        );
        for file in ["old/one.rs", "old/src/bin/two.rs", "old/src/main.rs"] {
            write(&root, file, "\n");
        }
        write(
            &root,
            "off/Cargo.toml",
            "[package]\nname = \"off\"\nedition = \"2024\"\nautolib = false\nautobins = false\n\
             autoexamples = false\nautobenches = false\nbuild = false\n",
        );
        for file in [
            "off/src/lib.rs",
            "off/src/main.rs",
            "off/examples/e.rs",
            "off/benches/b.rs",
            "off/tests/t.rs",
            "off/build.rs",
        ] {
            write(&root, file, "\n");
        }
        let plan = plan_roots(&root, &[]).unwrap();
        assert!(plan.failures.is_empty(), "{:?}", plan.failures);
        assert_eq!(
            roots(&plan),
            [
                want("old/one.rs", "bin", "one", "2015"),
                want("off/tests/t.rs", "test", "t", "2024"),
            ]
        );
    }

    #[test]
    fn what_cannot_be_mapped_is_named_and_the_rest_still_planned() {
        let root = repo_with(
            "[workspace]\nmembers = [\"gone\", \"dbt\", \"m\", \"ambiguous\", \"nolib\"]\n",
        );
        write(
            &root,
            "m/Cargo.toml",
            "[package]\nname = \"m\"\nedition = \"2024\"\n\n[[bin]]\nname = \"missing\"\npath = \"src/missing.rs\"\n\n\
             [[test]]\nname = \"nofile\"\n\n[[bench]]\npath = \"benches/x.rs\"\n\n[[bin]]\nname = \"far\"\npath = \"../../far.rs\"\n",
        );
        write(&root, "m/src/lib.rs", "\n");
        write(
            &root,
            "ambiguous/Cargo.toml",
            "[package]\nname = \"ambiguous\"\nedition = \"2024\"\n\n[[bin]]\nname = \"x\"\n",
        );
        write(&root, "ambiguous/src/bin/x.rs", "\n");
        write(&root, "ambiguous/src/bin/x/main.rs", "\n");
        write(
            &root,
            "nolib/Cargo.toml",
            "[package]\nname = \"nolib\"\nedition = \"2024\"\n\n[lib]\n",
        );
        let left_out = vec!["dbt/**".to_string()];
        let plan = plan_roots(&root, &left_out).unwrap();
        assert_eq!(roots(&plan), [want24("m/src/lib.rs", "lib", "m")]);
        assert_eq!(plan.left_out, ["member dbt (left-out entry `dbt/**`)"]);
        let failures = plan.failures.join("\n");
        for named in [
            "member gone: gone/Cargo.toml cannot be read",
            "member m: bin `missing`'s root m/src/missing.rs is not in the tree",
            "member m: can't find `nofile` test",
            "member m: a [[bench]] target has no name",
            "member m: bin `far`'s path `../../far.rs` leaves the repository",
            "member ambiguous: `x` bin has no path and several discovered files",
            "member nolib: can't find library `nolib`",
        ] {
            assert!(
                failures.contains(named),
                "missing {named:?} in:\n{failures}"
            );
        }
        assert_eq!(plan.failures.len(), 7, "{failures}");
        assert_eq!(plan.members, 5);
    }

    #[test]
    fn a_left_out_root_is_named_not_failed() {
        let root = repo_with("[workspace]\nmembers = [\"m\"]\n");
        write(
            &root,
            "m/Cargo.toml",
            "[package]\nname = \"m\"\nedition = \"2024\"\n\n[[bin]]\nname = \"x\"\npath = \"../dbt/x.rs\"\n",
        );
        let plan = plan_roots(&root, &["dbt/**".to_string()]).unwrap();
        assert!(
            plan.failures.is_empty() && plan.roots.is_empty(),
            "{plan:?}"
        );
        assert_eq!(
            plan.left_out,
            ["dbt/x.rs (bin x of member m; left-out entry `dbt/**`)"]
        );
    }

    #[test]
    fn escapes_are_refused_at_every_depth_and_siblings_resolve() {
        // Two unmatched `..` must not cancel each other: each escape below is
        // outside the repository, whatever its depth, and must be refused.
        for (base, relative) in [
            ("m", "../../far.rs"),
            ("m", "../../../far.rs"),
            ("", "../ghost"),
            ("", "../../ghost"),
            ("a/b", "../../../far.rs"),
            ("a/b", "../../../../far.rs"),
            ("m", "../x/../../far.rs"),
        ] {
            let got = repo_path(base, relative);
            assert!(
                got.as_ref()
                    .is_err_and(|problem| problem.contains("leaves the repository")),
                "{base:?} + {relative:?} must be refused, got {got:?}"
            );
        }
        for (base, relative, want) in [
            ("m", "../shared.rs", "shared.rs"),
            ("a/b", "../../far.rs", "far.rs"),
            (
                "detcore/tests/lit-guests",
                "../lit/x/main.rs",
                "detcore/tests/lit/x/main.rs",
            ),
            ("m", "./src/../src/lib.rs", "m/src/lib.rs"),
        ] {
            assert_eq!(
                repo_path(base, relative).as_deref(),
                Ok(want),
                "{base:?} + {relative:?}"
            );
        }
        assert_eq!(normalize(Path::new("../../x")), Path::new("../../x"));
        assert_eq!(normalize(Path::new("a/../../x")), Path::new("../x"));
        assert_eq!(normalize(Path::new("/r/a/../b")), Path::new("/r/b"));
    }

    /// The same escape as a workspace member and as a target path: refused by
    /// name, never resolved to an in-tree file of the same name.
    #[test]
    fn a_deep_escape_never_selects_an_in_tree_file() {
        let root = repo_with("[workspace]\nmembers = [\"m\"]\n");
        write(
            &root,
            "m/Cargo.toml",
            "[package]\nname = \"m\"\nedition = \"2024\"\n\n[[bin]]\nname = \"far\"\npath = \"../../../far.rs\"\n",
        );
        write(&root, "far.rs", "\n");
        let plan = plan_roots(&root, &[]).unwrap();
        assert!(plan.roots.is_empty(), "{:?}", plan.roots);
        assert_eq!(plan.failures.len(), 1, "{:?}", plan.failures);
        assert!(
            plan.failures[0].contains("`../../../far.rs` leaves the repository"),
            "{:?}",
            plan.failures
        );
        for member in ["../../m", "../../../m"] {
            write(
                &root,
                "Cargo.toml",
                &format!("[workspace]\nmembers = [\"{member}\"]\n"),
            );
            let error = plan_roots(&root, &[]).unwrap_err();
            assert!(error.contains("leaves the repository"), "{member}: {error}");
        }
    }

    /// Whether this process can list `dir` (a mode-000 directory is listable
    /// by root, which ignores permissions).
    fn listable(dir: &Path) -> bool {
        fs::read_dir(dir).is_ok()
    }

    /// Every directory Cargo discovers targets in, and every entry and probe
    /// in it, either reads or fails by name with its error; nothing unreadable
    /// is taken for "no targets here", and the rest is still planned.
    #[test]
    fn discovery_errors_fail_by_name_and_the_rest_is_planned() {
        use std::os::unix::ffi::OsStrExt;
        let root = repo_with("[workspace]\nmembers = [\"m\"]\n");
        write(
            &root,
            "m/Cargo.toml",
            "[package]\nname = \"m\"\nedition = \"2024\"\n",
        );
        write(&root, "m/src/lib.rs", "\n");
        // tests: a directory symlink to itself (ELOOP for everyone, root included).
        std::os::unix::fs::symlink("tests", root.join("m/tests")).unwrap();
        // examples: an unreadable directory holding one example.
        write(&root, "m/examples/e.rs", "\n");
        fs::set_permissions(root.join("m/examples"), fs::Permissions::from_mode(0o000)).unwrap();
        // src/bin/sub: an unreadable subdirectory whose main.rs cannot be probed.
        write(&root, "m/src/bin/sub/main.rs", "\n");
        fs::set_permissions(
            root.join("m/src/bin/sub"),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        // benches: a file whose name is not UTF-8, beside a good one.
        write(&root, "m/benches/good.rs", "\n");
        fs::write(
            root.join("m/benches")
                .join(std::ffi::OsStr::from_bytes(b"bad\xff.rs")),
            "\n",
        )
        .unwrap();
        let examples_listable = listable(&root.join("m/examples"));
        let sub_listable = listable(&root.join("m/src/bin/sub"));
        let plan = plan_roots(&root, &[]);
        fs::set_permissions(root.join("m/examples"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(
            root.join("m/src/bin/sub"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let plan = plan.unwrap();
        let failures = plan.failures.join("\n");
        let paths: Vec<&str> = plan.roots.iter().map(|r| r.path.as_str()).collect();
        assert!(paths.contains(&"m/src/lib.rs"), "{paths:?}");
        assert!(paths.contains(&"m/benches/good.rs"), "{paths:?}");
        assert!(
            failures.contains("m/tests") && failures.contains("os error 40"),
            "the symlink loop must fail by name and errno:\n{failures}"
        );
        assert!(
            failures.contains("m/benches") && failures.contains("not UTF-8"),
            "the non-UTF-8 name must fail by name:\n{failures}"
        );
        if examples_listable {
            assert!(paths.contains(&"m/examples/e.rs"), "{paths:?}");
        } else {
            assert!(
                failures.contains("m/examples") && failures.contains("os error 13"),
                "the unreadable directory must fail by name and errno:\n{failures}"
            );
        }
        if sub_listable {
            assert!(paths.contains(&"m/src/bin/sub/main.rs"), "{paths:?}");
        } else {
            assert!(
                failures.contains("m/src/bin/sub/main.rs") && failures.contains("os error 13"),
                "the unprobeable main.rs must fail by name and errno:\n{failures}"
            );
        }
        let expected = 2 + usize::from(!examples_listable) + usize::from(!sub_listable);
        assert_eq!(plan.failures.len(), expected, "{failures}");
    }

    /// An absent discovery directory is no targets, not a failure; a root that
    /// cannot be examined fails with its error, not as "missing".
    #[test]
    fn absent_directories_are_empty_and_unexaminable_roots_fail_with_their_error() {
        let root = repo_with("[workspace]\nmembers = [\"m\"]\n");
        write(
            &root,
            "m/Cargo.toml",
            "[package]\nname = \"m\"\nedition = \"2024\"\n\n[[bin]]\nname = \"x\"\npath = \"locked/x.rs\"\n",
        );
        write(&root, "m/src/lib.rs", "\n");
        let plan = plan_roots(&root, &[]).unwrap();
        assert_eq!(plan.failures.len(), 1, "{:?}", plan.failures);
        assert!(
            plan.failures[0].contains("m/locked/x.rs")
                && plan.failures[0].contains("is not in the tree")
        );
        write(&root, "m/locked/x.rs", "\n");
        std::os::unix::fs::symlink("loop.rs", root.join("m/locked/loop.rs")).unwrap();
        write(
            &root,
            "m/Cargo.toml",
            "[package]\nname = \"m\"\nedition = \"2024\"\n\n[[bin]]\nname = \"x\"\npath = \"locked/loop.rs\"\n",
        );
        let plan = plan_roots(&root, &[]).unwrap();
        assert_eq!(plan.failures.len(), 1, "{:?}", plan.failures);
        assert!(
            plan.failures[0].contains("m/locked/loop.rs")
                && plan.failures[0].contains("os error 40"),
            "{:?}",
            plan.failures
        );
    }

    /// A symbolic link at `relative` naming itself: listing, examining or
    /// reading it fails with ELOOP for everyone, root included.
    fn self_loop(root: &Path, relative: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(path.file_name().unwrap(), &path).unwrap();
    }

    /// The review's case: a formatted library package with autotests = false,
    /// no [[test]] and a tests directory that loops. Cargo never lists tests/
    /// there (its `are_normalized_` holds, so the discovery closure is never
    /// called), so nothing fails; with the switch on, or left at its default,
    /// the same loop is listed and fails by name.
    #[test]
    fn a_tests_loop_fails_only_where_cargo_discovers_tests() {
        let root = repo_with("[workspace]\nmembers = [\"m\"]\n");
        write(&root, "m/src/lib.rs", "\n");
        self_loop(&root, "m/tests");
        let manifest = "[package]\nname = \"m\"\nedition = \"2024\"\n";
        write(
            &root,
            "m/Cargo.toml",
            &format!("{manifest}autotests = false\n"),
        );
        let plan = plan_roots(&root, &[]).unwrap();
        assert!(plan.failures.is_empty(), "{:?}", plan.failures);
        assert_eq!(roots(&plan), [want24("m/src/lib.rs", "lib", "m")]);
        for switch in ["autotests = true\n", ""] {
            write(&root, "m/Cargo.toml", &format!("{manifest}{switch}"));
            let plan = plan_roots(&root, &[]).unwrap();
            assert_eq!(plan.failures.len(), 1, "{switch:?}: {:?}", plan.failures);
            assert!(
                plan.failures[0].contains("member m: m/tests cannot be listed to discover targets")
                    && plan.failures[0].contains("os error 40"),
                "{switch:?}: {:?}",
                plan.failures
            );
            assert_eq!(roots(&plan), [want24("m/src/lib.rs", "lib", "m")]);
        }
    }

    /// The members of the two tests below: one per target kind with its
    /// discovery switch, and one placing a target of every kind explicitly.
    /// Every place Cargo would discover in is a loop.
    fn discovery_loops(switch: &str) -> PathBuf {
        let root = repo_with(
            "[workspace]\nmembers = [\"tests-k\", \"bins-k\", \"examples-k\", \"benches-k\", \
             \"lib-k\", \"placed\"]\n",
        );
        for (member, key) in [
            ("tests-k", "autotests"),
            ("bins-k", "autobins"),
            ("examples-k", "autoexamples"),
            ("benches-k", "autobenches"),
            ("lib-k", "autolib"),
        ] {
            write(
                &root,
                &format!("{member}/Cargo.toml"),
                &format!("[package]\nname = \"{member}\"\nedition = \"2024\"\n{key} = {switch}\n"),
            );
        }
        for member in ["tests-k", "bins-k", "examples-k", "benches-k"] {
            write(&root, &format!("{member}/src/lib.rs"), "\n");
        }
        write(&root, "lib-k/src/main.rs", "\n");
        for place in [
            "tests-k/tests",
            "bins-k/src/main.rs",
            "bins-k/src/bin",
            "examples-k/examples",
            "benches-k/benches",
            "lib-k/src/lib.rs",
        ] {
            self_loop(&root, place);
        }
        write(
            &root,
            "placed/Cargo.toml",
            &format!(
                "[package]\nname = \"placed\"\nedition = \"2024\"\nautolib = {switch}\n\
                 autobins = {switch}\nautoexamples = {switch}\nautotests = {switch}\n\
                 autobenches = {switch}\n\n\
                 [lib]\nname = \"placed\"\npath = \"code/lib.rs\"\n\n\
                 [[bin]]\nname = \"tool\"\npath = \"code/tool.rs\"\n\n\
                 [[example]]\nname = \"ex\"\npath = \"code/ex.rs\"\n\n\
                 [[test]]\nname = \"t\"\npath = \"code/t.rs\"\n\n\
                 [[bench]]\nname = \"b\"\npath = \"code/b.rs\"\n"
            ),
        );
        for file in ["lib", "tool", "ex", "t", "b"] {
            write(&root, &format!("placed/code/{file}.rs"), "\n");
        }
        for place in [
            "placed/src/lib.rs",
            "placed/src/main.rs",
            "placed/src/bin",
            "placed/examples",
            "placed/tests",
            "placed/benches",
        ] {
            self_loop(&root, place);
        }
        root
    }

    /// The roots both switch settings plan from `discovery_loops`.
    fn discovery_loops_roots() -> Vec<(String, &'static str, String, String)> {
        vec![
            want24("tests-k/src/lib.rs", "lib", "tests_k"),
            want24("bins-k/src/lib.rs", "lib", "bins_k"),
            want24("examples-k/src/lib.rs", "lib", "examples_k"),
            want24("benches-k/src/lib.rs", "lib", "benches_k"),
            want24("lib-k/src/main.rs", "bin", "lib-k"),
            want24("placed/code/lib.rs", "lib", "placed"),
            want24("placed/code/tool.rs", "bin", "tool"),
            want24("placed/code/ex.rs", "example", "ex"),
            want24("placed/code/t.rs", "test", "t"),
            want24("placed/code/b.rs", "bench", "b"),
        ]
    }

    /// Every kind, as Cargo resolves it: with its switch off and no explicit
    /// target, or only targets that carry both a name and a path, Cargo never
    /// discovers that kind, so no loop is read and nothing fails.
    #[test]
    fn a_kind_cargo_does_not_discover_is_never_read() {
        let root = discovery_loops("false");
        let plan = plan_roots(&root, &[]).unwrap();
        assert!(plan.failures.is_empty(), "{:?}", plan.failures);
        assert_eq!(roots(&plan), discovery_loops_roots());
    }

    /// The same tree with every switch on: Cargo discovers every kind, so
    /// every loop is read and fails by name and errno, and the rest is still
    /// planned.
    #[test]
    fn a_kind_cargo_discovers_still_fails_by_name() {
        let root = discovery_loops("true");
        let plan = plan_roots(&root, &[]).unwrap();
        assert_eq!(roots(&plan), discovery_loops_roots());
        let failures = plan.failures.join("\n");
        for named in [
            "member tests-k: tests-k/tests cannot be listed to discover targets",
            "member bins-k: bins-k/src/main.rs cannot be examined",
            "member bins-k: bins-k/src/bin cannot be listed to discover targets",
            "member examples-k: examples-k/examples cannot be listed to discover targets",
            "member benches-k: benches-k/benches cannot be listed to discover targets",
            "member lib-k: lib-k/src/lib.rs cannot be examined",
            "member placed: placed/src/lib.rs cannot be examined",
            "member placed: placed/src/main.rs cannot be examined",
            "member placed: placed/src/bin cannot be listed to discover targets",
            "member placed: placed/examples cannot be listed to discover targets",
            "member placed: placed/tests cannot be listed to discover targets",
            "member placed: placed/benches cannot be listed to discover targets",
        ] {
            assert!(
                plan.failures
                    .iter()
                    .any(|failure| failure.contains(named) && failure.contains("os error 40")),
                "missing {named:?} with os error 40 in:\n{failures}"
            );
        }
        assert_eq!(plan.failures.len(), 12, "{failures}");
    }

    /// An explicit target without a path, or without a name, makes Cargo
    /// discover its kind even with the switch off (its path is looked up among
    /// the discovered files), so that discovery's failures still count; the
    /// switch still keeps every other discovered file out.
    #[test]
    fn explicit_targets_that_need_discovery_still_discover() {
        let root = repo_with("[workspace]\nmembers = [\"need\", \"need-loop\", \"nameless\"]\n");
        write(
            &root,
            "need/Cargo.toml",
            "[package]\nname = \"need\"\nedition = \"2024\"\nautolib = false\nautobins = false\n\
             autoexamples = false\nautotests = false\nautobenches = false\n\n\
             [lib]\nname = \"need\"\n\n\
             [[bin]]\nname = \"tool\"\n\n\
             [[bin]]\nname = \"placed\"\npath = \"code/placed.rs\"\n\n\
             [[example]]\nname = \"ex\"\n\n\
             [[test]]\nname = \"x\"\n\n\
             [[bench]]\nname = \"b\"\n",
        );
        for file in [
            "need/src/lib.rs",
            "need/src/bin/tool.rs",
            "need/src/bin/extra.rs",
            "need/code/placed.rs",
            "need/examples/ex.rs",
            "need/examples/extra.rs",
            "need/tests/x.rs",
            "need/tests/other.rs",
            "need/benches/b.rs",
        ] {
            write(&root, file, "\n");
        }
        write(
            &root,
            "need-loop/Cargo.toml",
            "[package]\nname = \"need-loop\"\nedition = \"2024\"\nautotests = false\n\n\
             [[test]]\nname = \"x\"\n",
        );
        write(&root, "need-loop/src/lib.rs", "\n");
        self_loop(&root, "need-loop/tests");
        write(
            &root,
            "nameless/Cargo.toml",
            "[package]\nname = \"nameless\"\nedition = \"2024\"\nautotests = false\n\n\
             [[test]]\npath = \"t/t.rs\"\n",
        );
        write(&root, "nameless/src/lib.rs", "\n");
        write(&root, "nameless/t/t.rs", "\n");
        self_loop(&root, "nameless/tests");
        let plan = plan_roots(&root, &[]).unwrap();
        assert_eq!(
            roots(&plan),
            [
                want24("need/src/lib.rs", "lib", "need"),
                want24("need/src/bin/tool.rs", "bin", "tool"),
                want24("need/code/placed.rs", "bin", "placed"),
                want24("need/examples/ex.rs", "example", "ex"),
                want24("need/tests/x.rs", "test", "x"),
                want24("need/benches/b.rs", "bench", "b"),
                want24("need-loop/src/lib.rs", "lib", "need_loop"),
                want24("nameless/src/lib.rs", "lib", "nameless"),
            ]
        );
        let failures = plan.failures.join("\n");
        for (named, errno) in [
            (
                "member need-loop: need-loop/tests cannot be listed to discover targets",
                true,
            ),
            ("member need-loop: can't find `x` test", false),
            (
                "member nameless: nameless/tests cannot be listed to discover targets",
                true,
            ),
            ("member nameless: a [[test]] target has no name", false),
        ] {
            assert!(
                plan.failures.iter().any(|failure| failure.contains(named)
                    && (!errno || failure.contains("os error 40"))),
                "missing {named:?} in:\n{failures}"
            );
        }
        assert_eq!(plan.failures.len(), 4, "{failures}");
    }

    /// merge_targets() is Cargo's merge for every input, not only for what
    /// member_roots() passes it now that a switched-off kind is never
    /// discovered: with no explicit targets, a switched-off kind merges to
    /// nothing even when discovered files are offered, and an enabled kind (or
    /// the default) merges to exactly those files.
    #[test]
    fn a_switched_off_kind_without_explicit_targets_merges_to_nothing() {
        let inferred = [("x".to_string(), "tests/x.rs".to_string())];
        let merged = merge_targets(None, &inferred, Some(false), "2024");
        assert!(merged.is_empty(), "{merged:?}");
        for autodiscover in [Some(true), None] {
            assert_eq!(
                merge_targets(None, &inferred, autodiscover, "2024"),
                [TomlTarget {
                    name: Some("x".to_string()),
                    path: Some("tests/x.rs".to_string()),
                    edition: None,
                }],
                "{autodiscover:?}"
            );
        }
    }

    #[test]
    fn the_root_manifest_is_refused_when_it_cannot_scope_the_check() {
        for (manifest, problem) in [
            ("[package]\nname = \"x\"\n", "no [workspace] table"),
            ("[workspace]\n", "no [workspace] members array"),
            ("[workspace]\nmembers = [\"crates/*\"]\n", "is a glob"),
            ("[workspace]\nmembers = []\n", "members is empty"),
            (
                "[workspace]\nmembers = [\"../x\"]\n",
                "leaves the repository",
            ),
            ("[workspace\n", "Cargo.toml:"),
        ] {
            let root = repo_with(manifest);
            let error = plan_roots(&root, &[]).unwrap_err();
            assert!(error.contains(problem), "{manifest:?}: {error}");
        }
    }

    #[test]
    fn a_path_with_two_editions_is_refused_by_name() {
        let root = repo_with("[workspace]\nmembers = [\"a\", \"b\"]\n");
        write(
            &root,
            "a/Cargo.toml",
            "[package]\nname = \"a\"\nedition = \"2024\"\n\n[[bin]]\nname = \"s\"\npath = \"../shared.rs\"\n",
        );
        write(
            &root,
            "b/Cargo.toml",
            "[package]\nname = \"b\"\nedition = \"2021\"\n\n[[bin]]\nname = \"s\"\npath = \"../shared.rs\"\n",
        );
        write(&root, "shared.rs", "\n");
        let plan = plan_roots(&root, &[]).unwrap();
        assert_eq!(plan.roots.len(), 1);
        assert_eq!(plan.failures.len(), 1, "{:?}", plan.failures);
        assert!(
            plan.failures[0].contains("refusing to pick an edition"),
            "{:?}",
            plan.failures
        );
    }

    #[test]
    fn run_output_names_what_was_reached_and_what_is_unformatted() {
        let repo = Path::new("/r");
        let stdout = "Formatting /r/a/src/lib.rs\nFormatting /r/a/src/../../b/x.rs\n\
                      Using rustfmt config file /r/.tmp\nDiff in /r/a/src/lib.rs:3:\n\
                      -fn f( ) {}⏎\n+fn f() {}⏎\nDiff in /r/a/src/lib.rs:9:\n-x⏎\n+y⏎\n\
                      Spent 0.000 secs in the parsing phase\n";
        let read = read_run_output(stdout, repo);
        assert_eq!(read.reached, ["a/src/lib.rs", "b/x.rs"]);
        assert_eq!(read.diffs.get("a/src/lib.rs"), Some(&vec![3, 9]));
        assert_eq!(
            read.shown,
            "Diff in /r/a/src/lib.rs:3:\n-fn f( ) {}\n+fn f() {}\nDiff in /r/a/src/lib.rs:9:\n-x\n+y\n"
        );
        let lines = describe_failure("root", 1, &read);
        assert_eq!(lines, ["a/src/lib.rs: not formatted at lines 3, 9 (root)"]);
        let lines = describe_failure("root", 1, &RunOutput::default());
        assert!(lines[0].contains("exited 1 without a diff"), "{lines:?}");
    }

    #[test]
    fn the_per_file_pass_takes_what_the_roots_left() {
        let tracked: Vec<String> = ["a.rs", "b.rs", "c.rs", "d.rs"].map(String::from).to_vec();
        let reached: BTreeSet<String> = ["b.rs", "outside/z.rs"].map(String::from).into();
        assert_eq!(
            per_file_targets(&tracked, &reached, &["c.rs".to_string()]),
            ["a.rs", "d.rs"]
        );
    }

    #[test]
    fn a_formatter_killed_by_a_signal_never_reads_as_success() {
        let status = |script: &str| Command::new("sh").args(["-c", script]).status().unwrap();
        assert_eq!(exit_code(status("exit 0"), Path::new("x")), 0);
        assert_eq!(exit_code(status("exit 1"), Path::new("x")), 1);
        assert_eq!(exit_code(status("kill -9 $$"), Path::new("x")), 128 + 9);
    }

    #[test]
    fn the_arguments_are_parsed_strictly() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(
            parse_args(&args(&[]))
                .unwrap_err()
                .contains("--rustfmt PATH is required")
        );
        assert!(
            parse_args(&args(&["--rustfmt"]))
                .unwrap_err()
                .contains("needs a value")
        );
        assert!(
            parse_args(&args(&["--rustfmt", "a", "--rustfmt", "b"]))
                .unwrap_err()
                .contains("twice")
        );
        assert!(
            parse_args(&args(&["--rustfmt", "a", "--bogus"]))
                .unwrap_err()
                .contains("unknown argument")
        );
        assert!(parse_args(&args(&["--list-roots", "--rustfmt", "a"])).is_err());
        assert!(parse_args(&args(&["--list-roots", "--fix"])).is_err());
        assert!(!parse_args(&args(&["--rustfmt", "a"])).unwrap().fix);
        assert!(parse_args(&args(&["--rustfmt", "a", "--fix"])).unwrap().fix);
        let options = parse_args(&args(&[
            "--rustfmt",
            "r",
            "--repo",
            "d",
            "--tracked-list",
            "t",
            "--left-out",
            "l",
        ]))
        .unwrap();
        assert_eq!(options.rustfmt.as_deref(), Some(Path::new("r")));
        assert_eq!(options.left_out.as_deref(), Some(Path::new("l")));
        assert!(parse_args(&args(&["--help"])).unwrap().help);
    }

    #[test]
    fn a_tracked_list_must_name_files_of_the_tree() {
        let root = repo_with("[workspace]\nmembers = []\n");
        write(&root, "a/x.rs", "\n");
        let list = root.join("list.txt");
        for (text, problem) in [
            ("", "no tracked .rs file"),
            ("a/x.rs\na/x.rs\n", "listed twice"),
            ("a/missing.rs\n", "is not a file"),
            ("./a/x.rs\n", "not a normalized"),
            ("a/x.txt\n", "not a normalized"),
            ("../x.rs\n", "not a normalized"),
        ] {
            fs::write(&list, text).unwrap();
            let error = tracked_files(&root, Some(&list)).unwrap_err();
            assert!(error.contains(problem), "{text:?}: {error}");
        }
        fs::write(&list, "a/x.rs\n").unwrap();
        assert_eq!(tracked_files(&root, Some(&list)).unwrap(), ["a/x.rs"]);
    }

    /// A stand-in rustfmt: prints the pinned identity (or `$FAKE_IDENTITY`),
    /// logs its arguments, prints `Formatting` for each `.rs` argument and
    /// each `FAKE_CHILD path` line inside it (its module tree, roughly), and
    /// for each such file that contains `UNFORMATTED` prints a diff under
    /// `--check`, or rewrites it without one, as rustfmt does.
    fn fake_rustfmt(dir: &Path, identity: &str) -> PathBuf {
        let path = dir.join("fake-rustfmt");
        executable(
            &path,
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = --version ]; then echo '{identity}'; exit 0; fi\n\
                 echo \"$*\" >> \"{log}\"\n\
                 status=0; check=0; for arg; do [ \"$arg\" = --check ] && check=1; done\n\
                 for arg; do\n\
                 case \"$arg\" in *.rs)\n\
                 for file in \"$arg\" $(sed -n 's/^FAKE_CHILD //p' \"$arg\"); do\n\
                 echo \"Formatting $PWD/$file\"\n\
                 if grep -q UNFORMATTED \"$file\"; then if [ $check = 1 ]; then echo \"Diff in $PWD/$file:2:\"; echo '-bad⏎'; echo '+good⏎'; status=1; else sed -i s/UNFORMATTED/formatted/ \"$file\"; fi; fi\n\
                 done;;\n\
                 esac\n\
                 done\n\
                 exit $status\n",
                log = dir.join("argv.log").display()
            ),
        );
        path
    }

    /// A workspace of one member whose library includes one child, a
    /// rust-script outside every module tree, and one excluded file.
    fn small_tree() -> (PathBuf, PathBuf) {
        let root = repo_with("[workspace]\nmembers = [\"m\"]\n");
        write(
            &root,
            "m/Cargo.toml",
            "[package]\nname = \"m\"\nedition = \"2021\"\n",
        );
        write(&root, "m/src/lib.rs", "FAKE_CHILD m/src/child.rs\n");
        write(&root, "m/src/child.rs", "fine\n");
        write(&root, "scripts/tool.rs", "fine\n");
        write(&root, "pinned/frozen.rs", "UNFORMATTED but excluded\n");
        let digest = sha256_hex(b"UNFORMATTED but excluded\n");
        write(&root, "pinned/pins.json", &format!("{digest}\n"));
        write(
            &root,
            EXCLUSIONS_FILE,
            "pinned/frozen.rs sha256-pinned in pinned/pins.json\n",
        );
        let list = root.join("tracked.txt");
        fs::write(
            &list,
            "m/src/child.rs\nm/src/lib.rs\npinned/frozen.rs\nscripts/tool.rs\n",
        )
        .unwrap();
        (root, list)
    }

    #[test]
    fn a_formatted_tree_passes_with_the_lint_steps_arguments() {
        let (root, list) = small_tree();
        let tools = scratch("tools");
        let rustfmt = fake_rustfmt(&tools, IDENTITY);
        assert_eq!(check(&rustfmt, &root, Some(&list), &[], false), Ok(true));
        let log = fs::read_to_string(tools.join("argv.log")).unwrap();
        let config = format!(
            "{}/{GATE_CONFIG_PREFIX}{}.toml",
            root.display(),
            std::process::id()
        );
        assert_eq!(
            log,
            format!(
                "m/src/lib.rs --edition 2021 --config-path {config} --check -v\n\
                 --check --config-path {config} --unstable-features --skip-children scripts/tool.rs\n"
            ),
            "the root run, then the per-file pass over only the unreached, unlisted file"
        );
        assert!(!Path::new(&config).exists());
    }

    #[test]
    fn an_unformatted_child_or_file_fails_and_every_root_still_runs() {
        let (root, list) = small_tree();
        write(&root, "m/src/child.rs", "UNFORMATTED\n");
        write(&root, "scripts/tool.rs", "UNFORMATTED\n");
        let tools = scratch("tools");
        let rustfmt = fake_rustfmt(&tools, IDENTITY);
        assert_eq!(check(&rustfmt, &root, Some(&list), &[], false), Ok(false));
        let log = fs::read_to_string(tools.join("argv.log")).unwrap();
        assert_eq!(log.lines().count(), 2, "{log}");
        // Each alone fails too: a module child reached only through its
        // crate root, and a file only the per-file pass checks.
        for (child, tool) in [("UNFORMATTED\n", "fine\n"), ("fine\n", "UNFORMATTED\n")] {
            write(&root, "m/src/child.rs", child);
            write(&root, "scripts/tool.rs", tool);
            assert_eq!(
                check(&rustfmt, &root, Some(&list), &[], false),
                Ok(false),
                "{child:?} {tool:?}"
            );
        }
        write(&root, "m/src/child.rs", "fine\n");
        write(&root, "scripts/tool.rs", "fine\n");
        assert_eq!(check(&rustfmt, &root, Some(&list), &[], false), Ok(true));
    }

    #[test]
    fn another_formatter_is_refused_before_anything_is_checked() {
        let (root, list) = small_tree();
        let tools = scratch("tools");
        let rustfmt = fake_rustfmt(&tools, "rustfmt 1.9.0-stable (other 2026-07-01)");
        let Err(Stop::Identity(message)) = check(&rustfmt, &root, Some(&list), &[], false) else {
            panic!("a formatter with another identity must be refused");
        };
        assert!(
            message.contains("rustfmt 1.9.0-stable (other 2026-07-01)"),
            "{message}"
        );
        assert!(
            !tools.join("argv.log").exists(),
            "the formatter ran before its identity was checked"
        );
    }

    #[test]
    fn a_refused_exclusion_list_stops_the_check() {
        let (root, list) = small_tree();
        write(&root, "pinned/pins.json", "no digest\n");
        let tools = scratch("tools");
        let rustfmt = fake_rustfmt(&tools, IDENTITY);
        let Err(Stop::Refused(message)) = check(&rustfmt, &root, Some(&list), &[], false) else {
            panic!("an exclusion whose pin does not hold must refuse");
        };
        assert!(
            message.contains("is not in `pinned/pins.json`"),
            "{message}"
        );
        assert!(!tools.join("argv.log").exists());
    }

    #[test]
    fn an_unmappable_member_fails_but_the_others_are_checked() {
        let (root, list) = small_tree();
        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"m\", \"gone\"]\n",
        );
        let tools = scratch("tools");
        let rustfmt = fake_rustfmt(&tools, IDENTITY);
        assert_eq!(check(&rustfmt, &root, Some(&list), &[], false), Ok(false));
        assert!(
            fs::read_to_string(tools.join("argv.log"))
                .unwrap()
                .contains("m/src/lib.rs")
        );
        // The same member, left out by design, passes.
        assert_eq!(
            check(
                &rustfmt,
                &root,
                Some(&list),
                &["gone/**".to_string()],
                false
            ),
            Ok(true)
        );
    }

    #[test]
    fn fix_runs_the_checks_own_arguments_without_check_and_then_it_passes() {
        let (root, list) = small_tree();
        write(&root, "m/src/child.rs", "UNFORMATTED\n");
        write(&root, "scripts/tool.rs", "UNFORMATTED\n");
        let tools = scratch("tools");
        let rustfmt = fake_rustfmt(&tools, IDENTITY);
        assert_eq!(check(&rustfmt, &root, Some(&list), &[], true), Ok(true));
        let config = format!(
            "{}/{GATE_CONFIG_PREFIX}{}.toml",
            root.display(),
            std::process::id()
        );
        assert_eq!(
            fs::read_to_string(tools.join("argv.log")).unwrap(),
            format!(
                "m/src/lib.rs --edition 2021 --config-path {config} -v\n\
                 --config-path {config} --unstable-features --skip-children scripts/tool.rs\n"
            ),
            "the check's runs, editions and configuration included, only --check gone"
        );
        // The crate root's child and the per-file file were both rewritten,
        // the excluded file was not touched, and the check now passes.
        assert_eq!(
            fs::read_to_string(root.join("m/src/child.rs")).unwrap(),
            "formatted\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("scripts/tool.rs")).unwrap(),
            "formatted\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("pinned/frozen.rs")).unwrap(),
            "UNFORMATTED but excluded\n"
        );
        assert_eq!(check(&rustfmt, &root, Some(&list), &[], false), Ok(true));
        // Another formatter is refused before --fix writes anything, exactly
        // as the check refuses it.
        write(&root, "m/src/child.rs", "UNFORMATTED\n");
        let other = scratch("other");
        let rustfmt = fake_rustfmt(&other, "rustfmt 1.9.0-stable (other 2026-07-01)");
        assert!(matches!(
            check(&rustfmt, &root, Some(&list), &[], true),
            Err(Stop::Identity(_))
        ));
        assert!(!other.join("argv.log").exists());
        assert_eq!(
            fs::read_to_string(root.join("m/src/child.rs")).unwrap(),
            "UNFORMATTED\n"
        );
    }
}
