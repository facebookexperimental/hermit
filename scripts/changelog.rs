#!/usr/bin/env -S rust-script --force
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */
//! Keep the next release's changelog entries in one file per change, and
//! move them into `CHANGELOG.md` at release time.
//!
//! Concurrent changes used to insert their entries at the same place, the
//! top of the Unreleased section, so any two of them conflicted there
//! whatever their code did. The conflict cost more than a manual merge:
//! when the target determinator could not rebase a diff onto master it
//! produced no test signals at all, and when the same thing happened
//! during landing the patch simply did not apply, in both cases with
//! `CHANGELOG.md` as the only conflicted file. An entry now lives in its
//! own file under `changelog.d/`, named for the change, so two diffs
//! touch the changelog in the same place only when they pick the same
//! name for different entries. That is a real collision and version
//! control reports it as one.
//!
//! One source of truth, in two places by age rather than by copy:
//! `changelog.d/` holds what has not been released, and `CHANGELOG.md`
//! holds what has. Nothing here regenerates a checked-in Unreleased
//! section from the fragments, because a diff that regenerated one would
//! edit the shared file again and bring the conflict straight back. For
//! the same reason the Unreleased section must stay exactly the pointer
//! this script knows, and the check refuses a hand-written entry there
//! instead of letting both places carry entries that then drift.
//!
//! The invariant the check enforces, over every state the two paths can
//! be in: each unreleased entry is one well-formed fragment in
//! `changelog.d/` and appears nowhere else, everything in that directory
//! is either its README or such a fragment, and `CHANGELOG.md` carries
//! the pointer followed by release sections whose versions strictly
//! descend. The check reports every violation it finds, by name, in one
//! run, because stopping at the first would make an author fix a
//! directory one round trip at a time. Zero fragments passes, with the
//! count printed, since a tree just after a release holds none; assembly
//! is where zero is a refusal, because there is nothing to release.
//!
//! A fragment is deliberately the text it will be in the release, not a
//! record with fields. Releases here are curated by topic and the
//! version moves only at a release, so a type or bump field would be
//! policy this change invented and nothing else enforces. The shape the
//! check does hold a fragment to is the shape an entry already has: one
//! top-level bullet, everything after it indented under that bullet.
//! Prose style stays a review matter, so line length goes unchecked.
//!
//! Usage:
//!
//! - `scripts/changelog.rs check [--root DIR]` checks the tree at DIR,
//!   which defaults to the current directory.
//! - `scripts/changelog.rs assemble VERSION [--root DIR]` moves the
//!   fragments into a new `## VERSION` section and deletes exactly the
//!   files it moved. It checks first and changes nothing when the check
//!   fails, and VERSION must be a plain `X.Y.Z` above the newest release
//!   already in the file. Assembly is the mechanical first step of a
//!   release only: entries arrive in file-name order, which is
//!   deterministic and means nothing, and the release change still adds
//!   its date and availability prose and puts the entries in the order it
//!   wants readers to meet them.
//!
//! Assembly writes `CHANGELOG.md` before it deletes any fragment. A run
//! stopped between the two therefore leaves entries in both places, which
//! the check names as duplicates, rather than in neither.

#[path = "lib/rust_script_prelude.rs"]
mod rust_script_prelude;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

/// Where the unreleased entries live, relative to the repository root.
const FRAGMENT_DIR: &str = "changelog.d";

/// The file in `FRAGMENT_DIR` that explains the rest, and the only one
/// that is not an entry.
const README: &str = "README.md";

/// The whole body of the Unreleased section. The check holds the section
/// to this exact text, so changing the pointer means changing it here and
/// in `CHANGELOG.md` in the same change, where a reviewer sees both.
const UNRELEASED_POINTER: &str = "\
The next release's entries are the files in `changelog.d/`, one file per
change, so concurrent changes never edit the same file. Don't add entries
here; `changelog.d/README.md` says how to write one, and
`scripts/changelog.rs assemble VERSION` moves them into a release section
below at release time.";

/// One unreleased entry: the file that holds it and the text that will go
/// into the release, trailing newline included.
#[derive(Debug)]
struct Fragment {
    name: String,
    text: String,
}

/// What a check found. `fragments` holds the well-formed entries in
/// file-name order and `problems` every violation, so a caller can report
/// the second without losing the count of the first.
#[derive(Debug, Default)]
struct Report {
    fragments: Vec<Fragment>,
    problems: Vec<String>,
}

impl Report {
    fn problem(&mut self, text: String) {
        self.problems.push(text);
    }
}

/// A release version, compared as numbers rather than as text so that
/// 0.5.10 sorts after 0.5.9.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version(u64, u64, u64);

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// Read a plain `X.Y.Z`. Anything else is refused rather than guessed at:
/// a pre-release suffix, a missing part, and a part with a leading zero
/// all name something this changelog has never held, and assembly is not
/// the place to invent a spelling for them.
fn parse_version(text: &str) -> Option<Version> {
    let mut parts = text.split('.');
    let mut number = || {
        let part = parts.next()?;
        if part.is_empty()
            || !part.bytes().all(|byte| byte.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        part.parse().ok()
    };
    let version = Version(number()?, number()?, number()?);
    parts.next().is_none().then_some(version)
}

/// What `CHANGELOG.md` turned out to hold, when it could be read at all.
struct Changelog {
    text: String,
    /// Byte offset where a new release section goes: the start of the
    /// first release heading, or the end of the file when there is none.
    insert_at: usize,
    /// The newest release already in the file, if any.
    newest: Option<Version>,
}

/// Read a text file the changelog depends on. A file that is missing,
/// unreadable, not UTF-8, or written with carriage returns is a named
/// problem rather than something to skip, because skipping it would
/// report a tree as checked when part of it was never read.
fn read_text(path: &Path, shown: &str, report: &mut Report) -> Option<String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            report.problem(format!("{shown}: cannot read it ({error})"));
            return None;
        }
    };
    match String::from_utf8(bytes) {
        Ok(text) if text.contains('\0') => {
            report.problem(format!("{shown}: it holds a NUL byte"));
            None
        }
        Ok(text) if text.contains('\r') => {
            report.problem(format!(
                "{shown}: it holds carriage returns; write it with plain newlines"
            ));
            None
        }
        Ok(text) => Some(text),
        Err(_) => {
            report.problem(format!("{shown}: it is not UTF-8 text"));
            None
        }
    }
}

/// Check the structure of `CHANGELOG.md`: the Unreleased pointer first,
/// then releases in strictly descending version order. The prose of a
/// release section is not checked, because a release curates it and this
/// script has nothing to say about how.
fn check_changelog(root: &Path, report: &mut Report) -> Option<Changelog> {
    let text = read_text(&root.join("CHANGELOG.md"), "CHANGELOG.md", report)?;
    // Second-level headings with their byte offsets. A heading inside a
    // fenced block in release prose would count here too; none exists, and
    // the refusal names the line, so adding one is a visible decision
    // rather than a silent misread.
    let mut headings: Vec<(usize, &str)> = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let bare = line.strip_suffix('\n').unwrap_or(line);
        if let Some(rest) = bare.strip_prefix("## ") {
            headings.push((offset, rest));
        } else if bare == "##" || bare.starts_with("##\t") {
            report.problem(format!(
                "CHANGELOG.md: {bare:?} is not a section heading this script can read; \
                 write `## Unreleased` or `## X.Y.Z`"
            ));
        }
        offset += line.len();
    }
    if !text.ends_with('\n') || text.ends_with("\n\n") {
        report.problem("CHANGELOG.md: it must end with exactly one newline".to_owned());
    }
    let Some((&(unreleased_at, first), rest)) = headings.split_first() else {
        report.problem("CHANGELOG.md: it has no `## Unreleased` section".to_owned());
        return None;
    };
    if first != "Unreleased" {
        report.problem(format!(
            "CHANGELOG.md: its first section is `## {first}`, not `## Unreleased`"
        ));
        return None;
    }
    let insert_at = rest.first().map_or(text.len(), |&(at, _)| at);
    let section = &text[unreleased_at..insert_at];
    let expected = format!("## Unreleased\n\n{UNRELEASED_POINTER}\n\n");
    // With no release below it the pointer ends the file, so it carries
    // one newline there rather than the blank line a heading needs.
    let expected = if rest.is_empty() {
        expected.trim_end_matches("\n\n").to_owned() + "\n"
    } else {
        expected
    };
    if section != expected {
        report.problem(format!(
            "CHANGELOG.md: the Unreleased section is not the pointer to \
             {FRAGMENT_DIR}/, so entries may be living in both places. Move any \
             entry there into its own {FRAGMENT_DIR}/<slug>.md (see \
             {FRAGMENT_DIR}/{README}) and leave the section as:\n{expected}"
        ));
    }
    let mut newest = None;
    let mut previous: Option<Version> = None;
    for &(_, heading) in rest {
        // `## 0.5.3 (Development snapshot)` is how the file already spells
        // a release that was not one, so a parenthesised note may follow
        // the version and nothing else may.
        let (spelled, note) = match heading.split_once(' ') {
            Some((spelled, note)) => (spelled, Some(note)),
            None => (heading, None),
        };
        if note.is_some_and(|note| !(note.starts_with('(') && note.ends_with(')'))) {
            report.problem(format!(
                "CHANGELOG.md: `## {heading}` carries more than a version and a \
                 parenthesised note"
            ));
            continue;
        }
        let Some(version) = parse_version(spelled) else {
            report.problem(format!(
                "CHANGELOG.md: `## {heading}` does not name a plain X.Y.Z version"
            ));
            continue;
        };
        match previous {
            None => newest = Some(version),
            Some(above) if version >= above => report.problem(format!(
                "CHANGELOG.md: `## {heading}` does not come below {above}; release \
                 versions must strictly descend, with no version twice"
            )),
            Some(_) => {}
        }
        previous = Some(version);
    }
    Some(Changelog {
        text,
        insert_at,
        newest,
    })
}

/// Whether a file name is a fragment's: a slug of lowercase letters and
/// digits joined by single hyphens, then `.md`. The name carries no date,
/// type or diff number on purpose. A diff has no number when its author
/// writes the entry, and the date a change was written is not the date it
/// lands, so either would record something that looks like a fact and is
/// not one.
fn is_slug(name: &str) -> bool {
    let Some(slug) = name.strip_suffix(".md") else {
        return false;
    };
    slug != "readme"
        && !slug.is_empty()
        && slug.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

/// Check one fragment's text, reporting every way it is malformed rather
/// than the first. Returns whether it is an entry assembly may move.
fn check_fragment_text(name: &str, text: &str, report: &mut Report) -> bool {
    let shown = format!("{FRAGMENT_DIR}/{name}");
    let before = report.problems.len();
    if text.is_empty() {
        report.problem(format!("{shown}: it is empty"));
        return false;
    }
    if !text.ends_with('\n') || text.ends_with("\n\n") {
        report.problem(format!("{shown}: it must end with exactly one newline"));
    }
    let lines: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
    match lines.first() {
        Some(line) if line.starts_with("- ") && !line[2..].trim().is_empty() => {}
        _ => report.problem(format!(
            "{shown}: its first line must start the entry with `- ` and some text, \
             with no heading or blank line above it"
        )),
    }
    let mut blank = false;
    for (index, line) in lines.iter().enumerate() {
        let number = index + 1;
        if line.trim_end() != *line {
            report.problem(format!("{shown}:{number}: trailing whitespace"));
        }
        if line.is_empty() {
            if blank {
                report.problem(format!("{shown}:{number}: a second blank line in a row"));
            }
            blank = true;
            continue;
        }
        blank = false;
        if index == 0 {
            continue;
        }
        if line.starts_with("- ") || *line == "-" {
            report.problem(format!(
                "{shown}:{number}: a second top-level bullet; a fragment holds one \
                 entry, so give this one its own file in {FRAGMENT_DIR}/"
            ));
        } else if !line.starts_with("  ") {
            report.problem(format!(
                "{shown}:{number}: this line is not indented under the entry's bullet \
                 (continuations take two spaces, sub-bullets `  - `)"
            ));
        }
    }
    report.problems.len() == before
}

/// An entry's identity, with its layout taken out. Line breaks,
/// indentation and blank lines are how an entry is wrapped rather than
/// what it says, and release curation reflows entries as a matter of
/// course, so byte equality would let a reflowed copy through beside its
/// original. Spacing inside a line stays, since that can be code.
fn identity(entry: &str) -> String {
    entry
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The entries the release sections already hold, parsed as the column-0
/// bullet blocks they are. A block runs until a line that isn't indented
/// under it, which is the real boundary: a short entry that happens to
/// match the head of a longer released one is a different entry, whether
/// that one's continuation follows at once or after a blank line. Prose
/// around the bullets isn't an entry and doesn't count here.
fn released_entries(changelog: &str) -> Vec<String> {
    let mut entries = Vec::new();
    let mut block: Vec<&str> = Vec::new();
    for line in changelog.lines().chain([""]) {
        if (line.starts_with("- ") || !(line.is_empty() || line.starts_with(' ')))
            && !block.is_empty()
        {
            entries.push(identity(&block.join("\n")));
            block.clear();
        }
        if line.starts_with("- ")
            || (!block.is_empty() && (line.is_empty() || line.starts_with(' ')))
        {
            block.push(line);
        }
    }
    entries
}

/// Check everything in `changelog.d/` against itself and against
/// `CHANGELOG.md`. A directory, a link, a hidden file or a name that is
/// not a slug is an unplaced file: somebody meant it to be an entry and
/// assembly would not have moved it, which is exactly the silent loss
/// worth refusing.
fn check_fragments(root: &Path, changelog: Option<&Changelog>, report: &mut Report) {
    let dir = root.join(FRAGMENT_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) => {
            report.problem(format!(
                "{FRAGMENT_DIR}/: cannot list it ({error}); the next release's \
                 entries belong there, one file per change"
            ));
            return;
        }
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => match entry.file_name().into_string() {
                Ok(name) => names.push(name),
                Err(name) => report.problem(format!(
                    "{FRAGMENT_DIR}/{name:?}: its name is not UTF-8, so it cannot be \
                     an entry"
                )),
            },
            Err(error) => {
                report.problem(format!("{FRAGMENT_DIR}/: cannot read an entry ({error})"));
            }
        }
    }
    names.sort();
    if !names.iter().any(|name| name == README) {
        report.problem(format!(
            "{FRAGMENT_DIR}/{README}: it is missing, and it is what tells an author \
             how to write an entry"
        ));
    }
    for name in &names {
        let shown = format!("{FRAGMENT_DIR}/{name}");
        let path = dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                report.problem(format!(
                    "{shown}: it is not a plain file, so assembly would not move it"
                ));
                continue;
            }
            Err(error) => {
                report.problem(format!("{shown}: cannot inspect it ({error})"));
                continue;
            }
        }
        if name == README {
            if read_text(&path, &shown, report).is_some_and(|text| text.trim().is_empty()) {
                report.problem(format!(
                    "{shown}: it is empty, and it is what tells an author how to \
                     write an entry"
                ));
            }
            continue;
        }
        if !is_slug(name) {
            report.problem(format!(
                "{shown}: its name is not <slug>.md, where a slug is lowercase \
                 letters and digits joined by single hyphens and names the change, \
                 as in kvm-waitid-stopped.md"
            ));
            continue;
        }
        let Some(text) = read_text(&path, &shown, report) else {
            continue;
        };
        if check_fragment_text(name, &text, report) {
            report.fragments.push(Fragment {
                name: name.clone(),
                text,
            });
        }
    }
    // One entry, one place. Two fragments with the same entry, or a
    // fragment a release already holds, are the shapes a
    // rebase or a stopped assembly leaves behind; releasing either would
    // print the entry twice.
    let released: Vec<String> = changelog
        .map(|changelog| released_entries(&changelog.text))
        .unwrap_or_default();
    let mut by_identity: BTreeMap<String, &str> = BTreeMap::new();
    let mut duplicates = Vec::new();
    for fragment in &report.fragments {
        let identity = identity(&fragment.text);
        if let Some(first) = by_identity.insert(identity.clone(), &fragment.name) {
            duplicates.push(format!(
                "{FRAGMENT_DIR}/{}: it holds the same entry as \
                 {FRAGMENT_DIR}/{first}, however the two are wrapped; keep one \
                 of them",
                fragment.name
            ));
        }
        if released.contains(&identity) {
            duplicates.push(format!(
                "{FRAGMENT_DIR}/{}: CHANGELOG.md already holds this entry, so it \
                 has been released; delete the fragment rather than releasing it \
                 again",
                fragment.name
            ));
        }
    }
    report.problems.extend(duplicates);
}

/// Run the whole check over a tree.
fn check(root: &Path) -> (Report, Option<Changelog>) {
    let mut report = Report::default();
    let changelog = check_changelog(root, &mut report);
    check_fragments(root, changelog.as_ref(), &mut report);
    (report, changelog)
}

/// Print a report's problems, all of them, and say how much was checked
/// either way. A count is part of the answer: a check that looked at
/// nothing and passed should not read like one that looked at everything.
fn print_problems(report: &Report) {
    for problem in &report.problems {
        eprintln!("changelog: {problem}");
    }
    if !report.problems.is_empty() {
        eprintln!(
            "changelog: FAILED -- {} problem(s), {} well-formed fragment(s) in \
             {FRAGMENT_DIR}/",
            report.problems.len(),
            report.fragments.len()
        );
    }
}

/// Move the fragments into a new release section. Nothing changes unless
/// the check passes, there is something to move, and the version moves
/// forward, because a half-assembled tree is the state the check then has
/// to explain to whoever meets it next.
fn assemble(root: &Path, spelled: &str) -> ExitCode {
    let Some(version) = parse_version(spelled) else {
        eprintln!(
            "changelog: {spelled:?} is not a plain X.Y.Z version, so nothing was \
             assembled"
        );
        return ExitCode::from(2);
    };
    let (report, changelog) = check(root);
    if !report.problems.is_empty() {
        print_problems(&report);
        eprintln!("changelog: nothing was assembled; fix the problems above first");
        return ExitCode::from(1);
    }
    let Some(changelog) = changelog else {
        eprintln!("changelog: CHANGELOG.md could not be read, so nothing was assembled");
        return ExitCode::from(1);
    };
    if report.fragments.is_empty() {
        eprintln!(
            "changelog: {FRAGMENT_DIR}/ holds no entries, so there is nothing to \
             release as {version}"
        );
        return ExitCode::from(1);
    }
    // No let-chain: rust-script compiles this file at edition 2021 in the
    // exported tree, whatever edition Buck gives it here.
    if changelog.newest.is_some_and(|newest| version <= newest) {
        let newest = changelog.newest.expect("checked just above");
        eprintln!(
            "changelog: {version} does not come after {newest}, the newest release \
             in CHANGELOG.md, so nothing was assembled"
        );
        return ExitCode::from(1);
    }
    let entries: Vec<&str> = report
        .fragments
        .iter()
        .map(|fragment| fragment.text.trim_end_matches('\n'))
        .collect();
    let section = format!("## {version}\n\n{}\n\n", entries.join("\n\n"));
    let mut text = changelog.text;
    // A changelog with no release yet ends at the pointer with one
    // newline, so the first section needs its blank line supplied here.
    if changelog.newest.is_none() {
        text.push('\n');
    }
    text.insert_str(
        changelog.insert_at + usize::from(changelog.newest.is_none()),
        &section,
    );
    if changelog.newest.is_none() {
        text = text.trim_end_matches("\n\n").to_owned() + "\n";
    }
    // Write beside the file and rename, so a stopped run leaves either
    // the old changelog or the new one and never half of each.
    let temporary = root.join(format!(".CHANGELOG.md.changelog-rs-{}", std::process::id()));
    if let Err(error) = fs::write(&temporary, &text)
        .and_then(|()| fs::rename(&temporary, root.join("CHANGELOG.md")))
    {
        let _ = fs::remove_file(&temporary);
        eprintln!(
            "changelog: cannot write CHANGELOG.md ({error}); the fragments are \
             still in {FRAGMENT_DIR}/"
        );
        return ExitCode::from(1);
    }
    let mut left = Vec::new();
    for fragment in &report.fragments {
        if let Err(error) = fs::remove_file(root.join(FRAGMENT_DIR).join(&fragment.name)) {
            left.push(format!("{FRAGMENT_DIR}/{} ({error})", fragment.name));
        }
    }
    if !left.is_empty() {
        eprintln!(
            "changelog: CHANGELOG.md now holds {version}, but these fragments \
             could not be deleted, so their entries are in both places until you \
             remove them: {}",
            left.join(", ")
        );
        return ExitCode::from(1);
    }
    println!(
        "changelog: assembled {} entries into ## {version} and deleted the files \
         that held them:",
        report.fragments.len()
    );
    for fragment in &report.fragments {
        println!("  {FRAGMENT_DIR}/{}", fragment.name);
    }
    println!(
        "changelog: they are in file-name order, which is deterministic and means \
         nothing. The release change still adds the date and availability prose \
         and puts the entries in the order readers should meet them."
    );
    ExitCode::SUCCESS
}

fn usage(status: u8) -> ExitCode {
    eprintln!(
        "usage: scripts/changelog.rs check [--root DIR]\n       \
         scripts/changelog.rs assemble VERSION [--root DIR]\n\
         \n\
         check holds changelog.d/ (one file per unreleased entry) and \
         CHANGELOG.md\n(released versions only) to the invariant at the top of \
         this script, and names\nevery violation in one run. assemble moves the \
         fragments into a new\n## VERSION section and deletes exactly the files \
         it moved; it changes nothing\nwhen the check fails. DIR defaults to the \
         current directory."
    );
    ExitCode::from(status)
}

fn main() -> ExitCode {
    rust_script_prelude::init();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let mut root = PathBuf::from(".");
    let mut words: Vec<&str> = Vec::new();
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "--root" => match rest.next() {
                Some(dir) => root = PathBuf::from(dir),
                None => return usage(2),
            },
            "--help" | "-h" => return usage(0),
            other if other.starts_with('-') => return usage(2),
            other => words.push(other),
        }
    }
    match words.as_slice() {
        ["check"] => {
            let (report, _) = check(&root);
            if report.problems.is_empty() {
                println!(
                    "changelog: OK -- {} fragment(s) in {FRAGMENT_DIR}/, and \
                     CHANGELOG.md holds released versions only",
                    report.fragments.len()
                );
                ExitCode::SUCCESS
            } else {
                print_problems(&report);
                ExitCode::from(1)
            }
        }
        ["assemble", version] => assemble(&root, version),
        _ => usage(2),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;

    /// A tree shaped like the real one: a pointer, two releases where the
    /// older carries a parenthesised note, and whatever fragments a test
    /// plants.
    fn tree(fragments: &[(&str, &str)]) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "hermit-changelog-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(FRAGMENT_DIR)).expect("create the test tree");
        fs::write(
            root.join("CHANGELOG.md"),
            format!(
                "# Hermit\n\nNotable changes for users.\n\n## Unreleased\n\n\
                 {UNRELEASED_POINTER}\n\n## 0.5.8\n\nReleased 2026-12-04.\n\n\
                 - An older entry.\n\n## 0.5.3 (Development snapshot)\n\n- Older still.\n"
            ),
        )
        .expect("write CHANGELOG.md");
        fs::write(root.join(FRAGMENT_DIR).join(README), "# Entries\n").expect("write the README");
        for (name, text) in fragments {
            fs::write(root.join(FRAGMENT_DIR).join(name), text).expect("write a fragment");
        }
        root
    }

    fn problems(root: &Path) -> String {
        check(root).0.problems.join("\n")
    }

    #[test]
    fn a_clean_tree_passes_and_counts_its_entries() {
        let root = tree(&[
            (
                "kvm-waitid.md",
                "- A wait works now.\n  - Even a broad one.\n",
            ),
            ("truncate.md", "- A truncate stays bound\n  to its file.\n"),
        ]);
        let (report, changelog) = check(&root);
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert_eq!(report.fragments.len(), 2);
        assert_eq!(
            changelog.expect("a changelog").newest,
            Some(Version(0, 5, 8))
        );
    }

    #[test]
    fn no_entries_passes_the_check_but_releases_nothing() {
        let root = tree(&[]);
        assert!(check(&root).0.problems.is_empty());
        let before = fs::read_to_string(root.join("CHANGELOG.md")).expect("read");
        assert_eq!(assemble(&root, "0.5.9"), ExitCode::from(1));
        assert_eq!(
            fs::read_to_string(root.join("CHANGELOG.md")).expect("read"),
            before,
            "a refused assembly changes nothing"
        );
    }

    #[test]
    fn every_bad_file_is_named_in_one_run() {
        let root = tree(&[
            ("good.md", "- Fine.\n"),
            ("Two Bullets.md", "- One.\n"),
            ("two-bullets.md", "- One.\n- Two.\n"),
            ("loose.txt", "- Meant to be an entry.\n"),
            (".hidden.md", "- Hidden.\n"),
            ("unindented.md", "- One.\nstill going.\n"),
            ("no-newline.md", "- One."),
            ("empty.md", ""),
            ("heading.md", "## Mine\n\n- One.\n"),
        ]);
        fs::create_dir(root.join(FRAGMENT_DIR).join("nested")).expect("a directory");
        let found = problems(&root);
        for name in [
            "Two Bullets.md",
            "two-bullets.md",
            "loose.txt",
            ".hidden.md",
            "unindented.md",
            "no-newline.md",
            "empty.md",
            "heading.md",
            "nested",
        ] {
            assert!(found.contains(name), "{name} should be named in:\n{found}");
        }
    }

    #[test]
    fn an_entry_in_two_places_is_refused_by_name() {
        let root = tree(&[
            ("a-wait.md", "- A wait works now.\n"),
            ("b-wait.md", "- A wait works now.\n"),
            ("released.md", "- An older entry.\n"),
        ]);
        let found = problems(&root);
        assert!(found.contains("changelog.d/b-wait.md"), "{found}");
        assert!(found.contains("changelog.d/a-wait.md"), "{found}");
        assert!(
            found.contains("changelog.d/released.md: CHANGELOG.md already holds"),
            "{found}"
        );
    }

    #[test]
    fn a_hand_written_unreleased_entry_is_refused() {
        let root = tree(&[("good.md", "- Fine.\n")]);
        let path = root.join("CHANGELOG.md");
        let text = fs::read_to_string(&path).expect("read");
        fs::write(
            &path,
            text.replace("## 0.5.8", "- Sneaked in by hand.\n\n## 0.5.8"),
        )
        .expect("write");
        assert!(
            problems(&root).contains("entries may be living in both places"),
            "the pointer check should name the drift"
        );
    }

    #[test]
    fn release_history_must_descend_without_repeating() {
        for bad in [
            "## 0.5.8\n\n- Again.\n",
            "## 0.6.0\n\n- Later.\n",
            "## next\n",
        ] {
            let root = tree(&[]);
            let path = root.join("CHANGELOG.md");
            let text = fs::read_to_string(&path).expect("read");
            fs::write(&path, format!("{text}\n{bad}")).expect("write");
            assert!(!problems(&root).is_empty(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn assembly_moves_exactly_the_fragments() {
        let root = tree(&[
            ("truncate.md", "- A truncate stays bound\n  to its file.\n"),
            (
                "kvm-waitid.md",
                "- A wait works now.\n  - Even a broad one.\n",
            ),
        ]);
        assert_eq!(assemble(&root, "0.5.9"), ExitCode::SUCCESS);
        let text = fs::read_to_string(root.join("CHANGELOG.md")).expect("read");
        let expected = format!(
            "## Unreleased\n\n{UNRELEASED_POINTER}\n\n## 0.5.9\n\n\
             - A wait works now.\n  - Even a broad one.\n\n\
             - A truncate stays bound\n  to its file.\n\n## 0.5.8\n"
        );
        assert!(text.contains(&expected), "got:\n{text}");
        assert!(!root.join(FRAGMENT_DIR).join("truncate.md").exists());
        assert!(!root.join(FRAGMENT_DIR).join("kvm-waitid.md").exists());
        assert!(root.join(FRAGMENT_DIR).join(README).exists());
        assert!(
            check(&root).0.problems.is_empty(),
            "the assembled tree should check clean"
        );
    }

    #[test]
    fn assembly_refuses_a_version_that_does_not_move_forward() {
        for version in ["0.5.8", "0.5.7", "0.4.99"] {
            let root = tree(&[("good.md", "- Fine.\n")]);
            assert_eq!(assemble(&root, version), ExitCode::from(1), "{version}");
            assert!(root.join(FRAGMENT_DIR).join("good.md").exists());
        }
        // Versions compare as numbers, so this one does move forward.
        let root = tree(&[("good.md", "- Fine.\n")]);
        assert_eq!(assemble(&root, "0.5.10"), ExitCode::SUCCESS);
    }

    #[test]
    fn assembly_changes_nothing_when_a_fragment_is_malformed() {
        let root = tree(&[("good.md", "- Fine.\n"), ("bad.md", "no bullet\n")]);
        let before = fs::read_to_string(root.join("CHANGELOG.md")).expect("read");
        assert_eq!(assemble(&root, "0.5.9"), ExitCode::from(1));
        assert_eq!(
            fs::read_to_string(root.join("CHANGELOG.md")).expect("read"),
            before
        );
        assert!(root.join(FRAGMENT_DIR).join("good.md").exists());
    }

    #[test]
    fn versions_are_plain_and_slugs_are_slugs() {
        assert_eq!(parse_version("0.5.9"), Some(Version(0, 5, 9)));
        for bad in ["0.5", "0.5.9.1", "v0.5.9", "0.05.9", "0.5.9-rc1", ""] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
        assert!(is_slug("kvm-waitid-stopped.md"));
        assert!(is_slug("x86-64-v3.md"));
        for bad in [
            "README.md",
            "readme.md",
            "-lead.md",
            "a--b.md",
            "a_b.md",
            "a.mdx",
            ".md",
        ] {
            assert!(!is_slug(bad), "{bad}");
        }
    }

    #[test]
    fn a_missing_directory_or_readme_is_a_named_failure() {
        let root = tree(&[]);
        fs::remove_file(root.join(FRAGMENT_DIR).join(README)).expect("remove README");
        assert!(problems(&root).contains("changelog.d/README.md"));
        fs::remove_dir_all(root.join(FRAGMENT_DIR)).expect("remove the directory");
        assert!(problems(&root).contains("changelog.d/: cannot list it"));
    }

    #[test]
    fn the_first_release_needs_no_earlier_one() {
        let root = tree(&[("good.md", "- Fine.\n")]);
        fs::write(
            root.join("CHANGELOG.md"),
            format!("# Hermit\n\n## Unreleased\n\n{UNRELEASED_POINTER}\n"),
        )
        .expect("write");
        assert!(check(&root).0.problems.is_empty());
        assert_eq!(assemble(&root, "0.1.0"), ExitCode::SUCCESS);
        let text = fs::read_to_string(root.join("CHANGELOG.md")).expect("read");
        assert!(text.ends_with("## 0.1.0\n\n- Fine.\n"), "got:\n{text}");
        assert!(check(&root).0.problems.is_empty());
    }

    #[test]
    fn a_short_entry_is_not_a_duplicate_of_a_longer_released_line() {
        // The released section holds "- An older entry." whole, so this
        // fragment is a different entry and must not be refused.
        let root = tree(&[("short.md", "- An older entry. Now faster.\n")]);
        assert!(check(&root).0.problems.is_empty());
    }

    #[test]
    fn an_entry_matching_a_released_first_line_is_not_a_duplicate() {
        let root = tree(&[("short.md", "- An older entry.\n")]);
        let path = root.join("CHANGELOG.md");
        let text = fs::read_to_string(&path).expect("read");
        fs::write(
            &path,
            text.replace(
                "- An older entry.\n",
                "- An older entry.\n  Under KVM only.\n",
            ),
        )
        .expect("write");
        assert!(
            check(&root).0.problems.is_empty(),
            "a distinct short entry should pass: {:?}",
            check(&root).0.problems
        );
    }

    #[test]
    fn a_reflowed_copy_is_still_the_same_entry() {
        let root = tree(&[
            ("a-wait.md", "- A wait works now,\n  even a broad one.\n"),
            ("b-wait.md", "- A wait works now, even a broad one.\n"),
            // The released section wraps this one across a blank line and
            // a continuation, as curation after a stopped assembly would.
            ("released.md", "- An older entry, under KVM only.\n"),
        ]);
        let path = root.join("CHANGELOG.md");
        let text = fs::read_to_string(&path).expect("read");
        fs::write(
            &path,
            text.replace(
                "- An older entry.\n",
                "- An older entry,\n\n  under KVM only.\n",
            ),
        )
        .expect("write");
        let found = problems(&root);
        assert!(found.contains("changelog.d/b-wait.md"), "{found}");
        assert!(
            found.contains("changelog.d/released.md: CHANGELOG.md already holds"),
            "{found}"
        );
    }

    #[test]
    fn a_blank_line_before_a_released_continuation_keeps_entries_distinct() {
        let root = tree(&[("short.md", "- An older entry.\n")]);
        let path = root.join("CHANGELOG.md");
        let text = fs::read_to_string(&path).expect("read");
        fs::write(
            &path,
            text.replace(
                "- An older entry.\n",
                "- An older entry.\n\n  Under KVM only.\n",
            ),
        )
        .expect("write");
        assert!(
            check(&root).0.problems.is_empty(),
            "{:?}",
            check(&root).0.problems
        );
    }

    #[test]
    fn a_nul_byte_and_an_empty_readme_are_named() {
        let root = tree(&[("nul.md", "- Fine\0here.\n")]);
        fs::write(root.join(FRAGMENT_DIR).join(README), "").expect("empty README");
        let found = problems(&root);
        assert!(found.contains("nul.md: it holds a NUL"), "{found}");
        assert!(found.contains("README.md: it is empty"), "{found}");
    }
}
