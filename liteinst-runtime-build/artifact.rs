/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs;
use std::path::Path;
use std::path::PathBuf;

#[cfg(not(test))]
use reverie_liteinst_artifact as qualifier;
use serde_json::Value;

/// The one named Reverie repository this build's compiled-source
/// qualification expects: Hermit's Cargo manifests and locks spell
/// their Reverie git dependencies with this URL, so the qualifier
/// derives its expected Cargo source string from it. It is an
/// explicit constant of this build, not an environment default.
pub(crate) const REVERIE_GIT_REPOSITORY: &str =
    "https://github.com/facebookexperimental/reverie.git";

/// The compiled-source repository selection for this build.
#[cfg(not(test))]
/// This consumer's declared workspace facts for the compiled-source
/// factories: the Reverie tree's relative path, the leaf package, the
/// producer packages and their lockfile, and both workspace
/// inventories, spelled exactly as this tree's manifests name them.
pub(crate) fn consumer_source_declaration() -> qualifier::ConsumerSourceDeclaration<'static> {
    qualifier::ConsumerSourceDeclaration {
        reverie_relative: Path::new("reverie"),
        leaf: Some(qualifier::DeclaredLeafPackage {
            name: "detcore-liteinst",
            target: "detcore_liteinst",
            manifest_relative: "detcore-liteinst/Cargo.toml",
            version: "0.5.8",
        }),
        runtime_packages: &[
            qualifier::DeclaredRuntimePackage {
                name: "hermit-liteinst-runtime-build",
                manifest_relative: "liteinst-runtime-build/Cargo.toml",
                reverie_dependency: "reverie-liteinst-artifact",
                dependency_kind: Some("build"),
                target: None,
                version: None,
            },
            qualifier::DeclaredRuntimePackage {
                name: "hermit-liteinst-runtime-artifact",
                manifest_relative: "liteinst-runtime-build/runtime/Cargo.toml",
                reverie_dependency: "reverie-liteinst-preload",
                dependency_kind: None,
                target: Some("hermit_liteinst_runtime_artifact"),
                version: Some("0.5.1"),
            },
        ],
        runtime_lock_relative: "liteinst-runtime-build/Cargo.lock",
        standalone_workspace_files: &[
            "liteinst-runtime-build/Cargo.toml",
            "liteinst-runtime-build/Cargo.lock",
            "liteinst-runtime-build/runtime/Cargo.toml",
            "liteinst-runtime-build/runtime/src/lib.rs",
            "liteinst-runtime-build/build.rs",
            "liteinst-runtime-build/artifact.rs",
        ],
        leaf_workspace_files: &[
            "liteinst-runtime-build/Cargo.toml",
            "liteinst-runtime-build/Cargo.lock",
            "liteinst-runtime-build/runtime/Cargo.toml",
            "liteinst-runtime-build/runtime/src/lib.rs",
            "liteinst-runtime-build/build.rs",
            "liteinst-runtime-build/artifact.rs",
            "Cargo.toml",
            "Cargo.lock",
            "detcore-liteinst/Cargo.toml",
            "detcore-liteinst/src/lib.rs",
        ],
    }
}

#[cfg(not(test))]
pub(crate) fn reverie_repository() -> qualifier::private_static::CargoGitRepository<'static> {
    qualifier::private_static::CargoGitRepository::new(REVERIE_GIT_REPOSITORY)
        .expect("the named Reverie repository is a valid https URL")
}

/// Whether the Reverie root carries its own Git metadata: a `.git`
/// directory or file at the Reverie root itself, the same test the
/// content factory's pin proof uses for its canonical root.
/// Parent-directory Git discovery is deliberately not used: a gitless
/// copy nested inside an unrelated checkout must not inherit that
/// checkout's metadata, and a checkout must not lose its own.
pub(crate) fn reverie_root_has_git_metadata(reverie_root: &Path) -> bool {
    reverie_root.join(".git").exists()
}

/// Whether a manifest spells its Reverie dependencies by path (`true`),
/// by git revision (`false`), or neither/both (refused). Only non-comment
/// lines naming a Reverie package vote, every vote must agree, and the
/// selected shape is then bound exactly by the content factory, which
/// observes the same spelling from fresh metadata: this vote only
/// routes the layout below, it never downgrades a refusal.
/// The gitless content-only layout is selected only when this vote is
/// path AND [`reverie_root_has_git_metadata`] is false for the Reverie
/// root; a path-spelled Git checkout takes the Git layout so its HEAD
/// and the Hermit gitlink are checked against the pin.
pub(crate) fn reverie_is_path_sourced(manifest_text: &str) -> Result<bool, String> {
    let mut path_sourced: Option<bool> = None;
    for line in manifest_text.lines() {
        let line = line.trim_start();
        if line.starts_with('#') || !line.contains("reverie") {
            continue;
        }
        let vote = if line.contains("git =") && line.contains("reverie") {
            Some(false)
        } else if line.contains("path =") && line.contains("reverie/") {
            Some(true)
        } else {
            None
        };
        if let Some(vote) = vote {
            match path_sourced {
                Some(seen) if seen != vote => {
                    return Err("manifest mixes git and path Reverie dependencies".into());
                }
                Some(_) => {}
                None => path_sourced = Some(vote),
            }
        }
    }
    path_sourced.ok_or_else(|| "manifest names no Reverie git or path dependency".into())
}

/// Bind the host proof implementation to the same Cargo-resolved checkout as
/// the preload. No populated Hermit gitlink or installed helper is consulted.
pub(crate) fn constructor_qualifier_source(
    metadata: &Value,
    preload_manifest: &Path,
    revision: &str,
) -> Result<PathBuf, String> {
    let packages = metadata["packages"]
        .as_array()
        .ok_or("Cargo metadata has no packages")?;
    let helpers: Vec<_> = packages
        .iter()
        .filter(|package| package["name"] == "reverie-liteinst-artifact")
        .collect();
    if helpers.len() != 1 {
        return Err("expected one resolved standalone constructor qualifier".into());
    }
    let helper = helpers[0];
    let version = helper["version"]
        .as_str()
        .ok_or("constructor qualifier has no version")?;
    // Three spellings name the same checkout, and no fourth: the git
    // form carries the revision; the path form (since the
    // path-dependency migration) is bound by the verified constructor
    // sources above — to the pin (clean HEAD and Hermit gitlink equal
    // to it) only when the build routed this checkout through the Git
    // layout, which is every Reverie root carrying Git metadata; a
    // gitless root takes the path layout and is bound by declared
    // content alone, with the pin staying a label. The path-sourced
    // form carries a path+file package id at this version naming its
    // own manifest directory and is bound by the canonical checkout
    // checks below.
    let git_form = helper["source"]
        == format!("git+{REVERIE_GIT_REPOSITORY}?rev={revision}#{revision}")
        && helper["id"]
            == format!(
                "git+{REVERIE_GIT_REPOSITORY}?rev={revision}#reverie-liteinst-artifact@{version}"
            );
    let path_form = helper["source"].is_null()
        && helper["id"]
            == format!(
                "path+file://{}#{}",
                preload_manifest
                    .parent()
                    .and_then(Path::parent)
                    .ok_or("preload manifest has no checkout root")?
                    .join("reverie-liteinst-artifact")
                    .display(),
                version
            );
    let path_sourced = helper["source"].is_null()
        && helper["id"].as_str().is_some_and(|id| {
            let helper_manifest = helper["manifest_path"].as_str();
            id.strip_prefix("path+file://").is_some_and(|rest| {
                let directory = rest.strip_suffix(&format!("#{version}")).or_else(|| {
                    rest.strip_suffix(&format!("#reverie-liteinst-artifact@{version}"))
                });
                directory.is_some_and(|dir| {
                    dir.ends_with("/reverie-liteinst-artifact")
                        && helper_manifest == Some(format!("{dir}/Cargo.toml").as_str())
                })
            })
        });
    if !git_form && !path_form && !path_sourced {
        return Err("constructor qualifier differs from the exact preload Git source".into());
    }
    let preload_manifest = fs::canonicalize(preload_manifest)
        .map_err(|error| format!("canonicalize preload manifest: {error}"))?;
    let checkout = preload_manifest
        .parent()
        .and_then(Path::parent)
        .ok_or("preload manifest has no checkout root")?;
    if preload_manifest != checkout.join("reverie-liteinst-preload/Cargo.toml") {
        return Err("preload manifest is outside its expected checkout location".into());
    }
    let helper_manifest = helper["manifest_path"]
        .as_str()
        .ok_or("constructor qualifier has no manifest")?;
    let helper_manifest = fs::canonicalize(helper_manifest)
        .map_err(|error| format!("canonicalize qualifier manifest: {error}"))?;
    if helper_manifest != checkout.join("reverie-liteinst-artifact/Cargo.toml") {
        return Err("constructor qualifier is not in the preload's canonical checkout".into());
    }
    let targets = helper["targets"]
        .as_array()
        .ok_or("constructor qualifier has no targets")?;
    let libraries: Vec<_> = targets
        .iter()
        .enumerate()
        .filter(|(_, target)| {
            target["kind"] == serde_json::json!(["lib"])
                && target["crate_types"] == serde_json::json!(["lib"])
        })
        .collect();
    if libraries.len() != 1 || libraries[0].1["name"] != "reverie_liteinst_artifact" {
        return Err("constructor qualifier is not the exact host-only library target".into());
    }
    let (library_index, library) = libraries[0];
    let package = helper_manifest
        .parent()
        .ok_or("constructor qualifier manifest has no package directory")?;
    // Cargo metadata also lists integration tests, even when the producer's
    // explicit --lib selection does not build them. Admit only those targets
    // and prove their real files stay inside this package's own tests tree.
    for (index, target) in targets.iter().enumerate() {
        if index == library_index {
            continue;
        }
        if target["kind"] != serde_json::json!(["test"])
            || target["crate_types"] != serde_json::json!(["bin"])
        {
            return Err("constructor qualifier has a non-integration-test extra target".into());
        }
        let tests = fs::canonicalize(package.join("tests"))
            .map_err(|error| format!("canonicalize qualifier tests directory: {error}"))?;
        if !tests.is_dir() || tests == package || !tests.starts_with(package) {
            return Err("constructor qualifier tests directory escapes its package".into());
        }
        let test_source = target["src_path"]
            .as_str()
            .ok_or("constructor qualifier integration test has no source")?;
        let test_source = fs::canonicalize(test_source)
            .map_err(|error| format!("canonicalize qualifier test source: {error}"))?;
        if !test_source.is_file() || test_source == tests || !test_source.starts_with(&tests) {
            return Err("constructor qualifier integration test is outside its tests tree".into());
        }
    }
    let source = library["src_path"]
        .as_str()
        .ok_or("constructor qualifier library has no source")?;
    let source = fs::canonicalize(source)
        .map_err(|error| format!("canonicalize qualifier source: {error}"))?;
    if source != checkout.join("reverie-liteinst-artifact/src/lib.rs") || !source.is_file() {
        return Err("constructor qualifier does not compile the shared proof source".into());
    }
    Ok(source)
}

pub(crate) fn liteinst_cdylib_from_cargo_messages(
    messages: &str,
    package_id: &str,
    manifest: &Path,
    allocator_fixture: bool,
) -> Result<PathBuf, String> {
    let mut artifacts = Vec::new();
    for (index, line) in messages.lines().filter(|line| !line.is_empty()).enumerate() {
        let message: Value = serde_json::from_str(line)
            .map_err(|error| format!("invalid Cargo JSON on line {}: {error}", index + 1))?;
        let target = &message["target"];
        let is_preload = message["reason"] == "compiler-artifact"
            && target["name"] == "reverie_liteinst_preload";
        if !is_preload {
            continue;
        }
        if message["package_id"] != package_id
            || message["manifest_path"].as_str().map(Path::new) != Some(manifest)
            || target["kind"] != serde_json::json!(["cdylib"])
            || target["crate_types"] != serde_json::json!(["cdylib"])
        {
            return Err(format!(
                "LiteInst preload artifact on line {} has the wrong package, manifest or cdylib-only target",
                index + 1
            ));
        }
        // Since https://github.com/rrnewton/reverie/pull/1375, liteinst is the
        // preload's own feature. This is the FULL site-patching artifact on
        // x86_64; dh-md601 replaces it with selectable FULL/TRAP. Without
        // `liteinst` the staged runtime is trap-only.
        let expected_features = if allocator_fixture {
            serde_json::json!(["allocator-fixture", "liteinst"])
        } else {
            serde_json::json!(["liteinst"])
        };
        if message["features"] != expected_features {
            return Err(format!(
                "LiteInst preload artifact on line {} has unexpected features",
                index + 1
            ));
        }
        let filenames = message["filenames"].as_array().ok_or_else(|| {
            format!(
                "LiteInst compiler-artifact on line {} has no filenames",
                index + 1
            )
        })?;
        if filenames.len() != 1 {
            return Err("LiteInst preload must report exactly one current cdylib output".into());
        }
        let filename = filenames[0]
            .as_str()
            .ok_or("LiteInst preload filename is not a string")?;
        let path = PathBuf::from(filename);
        if path.file_name().and_then(|name| name.to_str()) != Some("libreverie_liteinst_preload.so")
        {
            return Err("LiteInst preload output does not have the leaf's exact filename".into());
        }
        artifacts.push(path);
    }
    if artifacts.len() != 1 {
        return Err(format!(
            "expected exactly one LiteInst preload cdylib in current Cargo output, found {artifacts:?}"
        ));
    }
    Ok(artifacts.remove(0))
}

/// Actual native artifact selection is separate from the ordinary preload.
#[cfg(any(feature = "native-exec", test))]
pub(crate) fn native_cdylib_from_cargo_messages(
    messages: &str,
    package_id: &str,
    manifest: &Path,
) -> Result<PathBuf, String> {
    let mut selected = None;
    let mut finished = false;
    for line in messages.lines().filter(|line| !line.is_empty()) {
        let value: Value =
            serde_json::from_str(line).map_err(|e| format!("native Cargo JSON: {e}"))?;
        if finished {
            return Err("native Cargo stream has trailing messages after build-finished".into());
        }
        if value["reason"] == "build-finished" {
            if value["success"] != true {
                return Err("native Cargo build did not finish successfully".into());
            }
            finished = true;
        } else if value["reason"] == "compiler-artifact"
            && value["target"]["name"] == "detcore_liteinst"
        {
            if selected.is_some()
                || value["package_id"] != package_id
                || value["manifest_path"].as_str().map(Path::new) != Some(manifest)
                || value["target"]["kind"] != serde_json::json!(["cdylib"])
                || value["target"]["crate_types"] != serde_json::json!(["cdylib"])
                || value["features"]
                    != serde_json::json!(["exec-native-injection", "exec-private-init"])
            {
                return Err("native Detcore artifact has ambiguous package/target/features".into());
            }
            // Native Detcore uses the same checked validate code generation
            // as the maintained allocator producer, independent of the host
            // CLI/producer profile. Authenticate the actual Cargo artifact.
            if value["profile"]
                != serde_json::json!({"opt_level": "3", "debuginfo": 0,
                    "debug_assertions": true, "overflow_checks": true, "test": false})
            {
                return Err(
                    "native Detcore artifact differs from the exact validate profile".into(),
                );
            }
            let filenames = value["filenames"]
                .as_array()
                .ok_or("native artifact filenames absent")?;
            if filenames.len() != 1 {
                return Err("native Detcore must emit one current cdylib".into());
            }
            let path = PathBuf::from(filenames[0].as_str().ok_or("native filename is not text")?);
            if path.file_name().and_then(|s| s.to_str()) != Some("libdetcore_liteinst.so") {
                return Err("native Detcore filename differs".into());
            }
            selected = Some(path);
        }
    }
    if !finished {
        return Err("native Cargo stream lacks actual successful build-finished".into());
    }
    selected.ok_or_else(|| "current native Detcore artifact absent".into())
}

/// The stream bound for qualifying one native runtime, derived from the
/// tables the qualifier's tools can print for that runtime.
///
/// The qualifier retains `readelf` evidence for the artifact, and a
/// qualifier that dumps every symbol, relocation and dynamic table emits
/// one line per table entry plus the names those entries carry. That is
/// what `entries` and `name_bytes` count here, with `name_bytes`
/// pricing every place readelf prints a name rather than each distinct
/// string once; [`qualifier_stream_cap`] lists those places, and
/// version names are why the distinction matters. The per-entry
/// allowance covers the fixed columns and the newline. GNU readelf's widest fixed part measured on this
/// artifact is 64 bytes for a symbol line and about 90 for a relocation
/// line (2026-12-22, binutils 2.35.2, both the pinned 1.97.1 and the
/// fbsource 1.100.0 builds), so 256 leaves room for a binutils that
/// widens its columns without letting the bound depend on which one
/// runs. The heading allowance covers the section titles and column
/// headers, which the caller also counts as entries.
///
/// A fixed cap can't do this job, because the dump scales with the
/// runtime rather than with anything this producer chose: the same
/// source emitted 16,230,638 bytes under rustc 1.97.1 and 16,925,811
/// under 1.100.0, which straddles the old 16 MiB cap, and the static
/// symbol table alone grew by 5,029 entries between those builds.
///
/// This bound is derived for the qualifier's two `readelf` streams,
/// and that's the whole of its claim. The call site applies it to the
/// whole qualification call, where the other streams keep the room
/// they already had: the floor there is the producer's old cap, the
/// qualifier's objdump aggregate keeps its own 64 MiB ceiling, and the
/// source checks run before and inside the call on a tree whose size
/// this artifact says nothing about. A readelf stream longer than the
/// artifact's own tables can explain isn't evidence for that artifact,
/// and the runner stops the command and refuses it by name.
#[cfg(any(feature = "native-exec", test))]
pub(crate) fn qualifier_stream_bound(entries: usize, name_bytes: usize) -> Result<usize, String> {
    const HEADING_BYTES: usize = 64 * 1024;
    const BYTES_PER_ENTRY: usize = 256;
    entries
        .checked_mul(BYTES_PER_ENTRY)
        .and_then(|lines| lines.checked_add(name_bytes))
        .and_then(|body| body.checked_add(HEADING_BYTES))
        .ok_or_else(|| {
            format!(
                "native runtime tables ({entries} entries, {name_bytes} name bytes) \
                 overflow the qualifier stream bound"
            )
        })
}

/// [`qualifier_stream_bound`] for the runtime at `path`.
///
/// The counts cover every place `readelf` prints a name in the two
/// streams the qualifier retains, summed across both so the result
/// bounds either one:
///
/// - every section as an entry, plus its name for its heading and,
///   for a version section, the name of the table its heading links;
/// - the static and dynamic symbols, each with its name, and a
///   versioned dynamic symbol with its version name too, since the
///   suffix carries it;
/// - the version symbols, each with its version name twice, because
///   readelf pads that field to about twice the name before the next
///   entry (a 601-character version takes a 1,196-byte field);
/// - the version definitions and needs, with every auxiliary name and
///   the file names;
/// - every relocation, with the referenced symbol's name and, for a
///   versioned dynamic symbol, its version name;
/// - the dynamic entries and their provider and path strings, which
///   are the only string tags the qualifier's loader contract admits.
///
/// Version names are the reason this counts places rather than
/// distinct strings. Nothing bounds their length, and readelf repeats
/// one on every symbol that carries it: 3,000 exports under a
/// 601-character version emit 2,204,520 bytes of symbols and
/// 3,595,743 bytes of version info, which an earlier version of this
/// counter priced at 1,661,270 because it never counted a version
/// name at all. Section names have the same shape in headings.
///
/// A shape this can't count exactly refuses by name instead of
/// undercounting it: a second symbol or version table, a name outside
/// its string table, a version index no record defines, version
/// symbols that don't line up with the dynamic symbols, or a
/// relocation naming an absent symbol. The qualifier's own loader
/// checks refuse most of those before any tool runs, but this counter
/// runs first and doesn't lean on them.
#[cfg(any(feature = "native-exec", test))]
pub(crate) fn qualifier_stream_cap(path: &Path) -> Result<usize, String> {
    use std::collections::BTreeMap;

    use goblin::elf::Elf;
    use goblin::elf::section_header;

    let bytes = fs::read(path).map_err(|e| {
        format!(
            "read native runtime to bound its qualification {}: {e}",
            path.display()
        )
    })?;
    let elf = Elf::parse(&bytes).map_err(|e| {
        format!(
            "parse native runtime to bound its qualification {}: {e}",
            path.display()
        )
    })?;
    let mut entries = 0usize;
    let mut name_bytes = 0usize;
    // Counts only ever grow, and an overflow refuses rather than
    // wrapping into a small bound.
    fn add(total: &mut usize, amount: usize, what: &str) -> Result<(), String> {
        *total = total
            .checked_add(amount)
            .ok_or_else(|| format!("native runtime {what} overflow the qualifier stream bound"))?;
        Ok(())
    }
    fn name<'a>(
        strings: &goblin::strtab::Strtab<'a>,
        offset: usize,
        what: &str,
    ) -> Result<&'a str, String> {
        strings.get_at(offset).ok_or_else(|| {
            format!("native runtime {what} name at {offset} isn't in its string table")
        })
    }
    // One table of each kind, or the counts below wouldn't be the
    // artifact's counts.
    for kind in [
        section_header::SHT_SYMTAB,
        section_header::SHT_DYNSYM,
        section_header::SHT_GNU_VERSYM,
        section_header::SHT_GNU_VERDEF,
        section_header::SHT_GNU_VERNEED,
        section_header::SHT_DYNAMIC,
    ] {
        let count = elf
            .section_headers
            .iter()
            .filter(|section| section.sh_type == kind)
            .count();
        if count > 1 {
            return Err(format!(
                "native runtime has {count} sections of type {kind}; \
                 the qualifier stream bound counts one of each"
            ));
        }
    }
    for section in &elf.section_headers {
        add(&mut entries, 1, "sections")?;
        add(
            &mut name_bytes,
            name(&elf.shdr_strtab, section.sh_name, "section")?.len(),
            "section names",
        )?;
        if matches!(
            section.sh_type,
            section_header::SHT_GNU_VERSYM
                | section_header::SHT_GNU_VERDEF
                | section_header::SHT_GNU_VERNEED
        ) {
            let linked = elf
                .section_headers
                .get(section.sh_link as usize)
                .ok_or_else(|| {
                    format!(
                        "native runtime version section links absent section {}",
                        section.sh_link
                    )
                })?;
            add(
                &mut name_bytes,
                name(&elf.shdr_strtab, linked.sh_name, "linked section")?.len(),
                "section names",
            )?;
        }
    }
    // Version names by index, from the records that define them. The
    // records themselves are entries with their own names, which is
    // what `--version-info` prints for them.
    let mut versions: BTreeMap<u16, &str> = BTreeMap::new();
    if let Some(definitions) = &elf.verdef {
        for definition in definitions {
            add(&mut entries, 1, "version definitions")?;
            for (index, auxiliary) in definition.iter().enumerate() {
                let version = name(&elf.dynstrtab, auxiliary.vda_name, "version definition")?;
                add(&mut name_bytes, version.len(), "version names")?;
                if index == 0 && definition.vd_ndx > 1 {
                    versions.insert(definition.vd_ndx, version);
                }
            }
        }
    }
    if let Some(needs) = &elf.verneed {
        for need in needs {
            add(&mut entries, 1, "version needs")?;
            add(
                &mut name_bytes,
                name(&elf.dynstrtab, need.vn_file, "version need file")?.len(),
                "version names",
            )?;
            for auxiliary in need.iter() {
                add(&mut entries, 1, "version needs")?;
                let version = name(&elf.dynstrtab, auxiliary.vna_name, "version need")?;
                add(&mut name_bytes, version.len(), "version names")?;
                versions.insert(auxiliary.vna_other & 0x7fff, version);
            }
        }
    }
    // The version each dynamic symbol carries, or none. Version
    // symbols that don't line up with the dynamic symbols can't be
    // priced, so they refuse here.
    let mut symbol_versions: Vec<Option<&str>> = vec![None; elf.dynsyms.len()];
    if let Some(version_symbols) = &elf.versym {
        if version_symbols.len() != elf.dynsyms.len() {
            return Err(format!(
                "native runtime has {} version symbols for {} dynamic symbols; \
                 the qualifier stream bound can't pair them",
                version_symbols.len(),
                elf.dynsyms.len()
            ));
        }
        for (index, entry) in version_symbols.iter().enumerate() {
            add(&mut entries, 1, "version symbols")?;
            let version = match entry.version() {
                0 | 1 => None,
                index => Some(*versions.get(&index).ok_or_else(|| {
                    format!("native runtime version index {index} has no defining record")
                })?),
            };
            if let Some(version) = version {
                // Twice: readelf pads the version-symbol field to about
                // twice the name, as this function's comment measures.
                add(&mut name_bytes, version.len() * 2, "version names")?;
                symbol_versions[index] = Some(version);
            }
        }
    }
    for (kind, symbols, strings) in [
        (section_header::SHT_SYMTAB, &elf.syms, &elf.strtab),
        (section_header::SHT_DYNSYM, &elf.dynsyms, &elf.dynstrtab),
    ] {
        if let Some(section) = elf
            .section_headers
            .iter()
            .find(|section| section.sh_type == kind)
        {
            let declared =
                usize::try_from(section.sh_size.checked_div(section.sh_entsize).unwrap_or(0))
                    .map_err(|_| "native runtime symbol count doesn't fit in memory")?;
            if symbols.len() != declared {
                return Err(format!(
                    "native runtime symbol table of type {kind} declares {declared} \
                     entries and parses as {}",
                    symbols.len()
                ));
            }
        }
        for (index, symbol) in symbols.iter().enumerate() {
            add(&mut entries, 1, "symbols")?;
            add(
                &mut name_bytes,
                name(strings, symbol.st_name, "symbol")?.len(),
                "symbol names",
            )?;
            if kind == section_header::SHT_DYNSYM {
                if let Some(version) = symbol_versions.get(index).copied().flatten() {
                    add(&mut name_bytes, version.len(), "version names")?;
                }
            }
        }
    }
    for (index, relocations) in &elf.shdr_relocs {
        let section = elf
            .section_headers
            .get(*index)
            .ok_or_else(|| format!("native runtime relocation section {index} has no header"))?;
        let linked = elf
            .section_headers
            .get(section.sh_link as usize)
            .map(|section| section.sh_type);
        let (symbols, strings) = match linked {
            Some(section_header::SHT_SYMTAB) => (&elf.syms, &elf.strtab),
            Some(section_header::SHT_DYNSYM) => (&elf.dynsyms, &elf.dynstrtab),
            other => {
                return Err(format!(
                    "native runtime relocation section {index} links table type {other:?}; \
                     the qualifier stream bound can't name its symbols"
                ));
            }
        };
        for relocation in relocations {
            add(&mut entries, 1, "relocations")?;
            if relocation.r_sym != 0 {
                let symbol = symbols.get(relocation.r_sym).ok_or_else(|| {
                    format!(
                        "native runtime relocation names symbol {} of {}",
                        relocation.r_sym,
                        symbols.len()
                    )
                })?;
                add(
                    &mut name_bytes,
                    name(strings, symbol.st_name, "relocated symbol")?.len(),
                    "relocated names",
                )?;
                if linked == Some(section_header::SHT_DYNSYM) {
                    if let Some(version) = symbol_versions.get(relocation.r_sym).copied().flatten()
                    {
                        add(&mut name_bytes, version.len(), "version names")?;
                    }
                }
            }
        }
    }
    if let Some(dynamic) = &elf.dynamic {
        add(&mut entries, dynamic.dyns.len(), "dynamic entries")?;
        for library in elf
            .libraries
            .iter()
            .chain(&elf.rpaths)
            .chain(&elf.runpaths)
            .chain(&elf.soname)
        {
            add(&mut name_bytes, library.len(), "dynamic names")?;
        }
    }
    qualifier_stream_bound(entries, name_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    static PACKAGE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "git+{REVERIE_GIT_REPOSITORY}?rev=0123456789012345678901234567890123456789#reverie-liteinst-preload@0.4.1"
        )
    });
    const MANIFEST: &str = "/git/reverie/reverie-liteinst-preload/Cargo.toml";

    #[test]
    fn qualifier_bound_follows_the_artifact_tables() {
        // The native runtime as Sandcastle builds it, measured
        // 2026-12-22 by running the producer's exact nested Cargo
        // command with fbsource rustc 1.100.0: 37 sections, 69,444
        // static and 114 dynamic symbols, 41,275 relocations and 28
        // dynamic entries, carrying 9,263,973 bytes of names between
        // them. `readelf --symbols --relocs --dynamic --wide` emitted
        // 16,925,811 bytes for it, which the old 16 MiB cap refused.
        // The bound has to admit that stream while staying a bound on
        // it, so it may not drift into an allowance several times the
        // dump it exists to contain. These are the symbol, relocation
        // and dynamic counts alone; the counter adds version records,
        // version names and section names on top, and the fixture test
        // below runs the counter itself.
        let measured = qualifier_stream_bound(110_898, 9_263_973).unwrap();
        assert_eq!(measured, 37_719_397);
        assert!(measured > 16_925_811 && measured < 3 * 16_925_811);
        // The same source under the pinned 1.97.1 toolchain, whose
        // smaller symbol table emitted 16,230,638 bytes, gets a
        // smaller bound from its own tables rather than the same one.
        let pinned = qualifier_stream_bound(105_844, 8_872_501).unwrap();
        assert!(pinned > 16_230_638 && pinned < measured);
        // An artifact with no tables still gets its headings, and
        // growing either input can only grow the bound.
        assert_eq!(qualifier_stream_bound(0, 0), Ok(64 * 1024));
        assert!(
            qualifier_stream_bound(1, 0).unwrap() > qualifier_stream_bound(0, 0).unwrap()
                && qualifier_stream_bound(0, 1).unwrap() > qualifier_stream_bound(0, 0).unwrap()
        );
        // Counts no artifact in memory can carry refuse by name
        // instead of wrapping into a small bound that would pass.
        for (entries, names) in [(usize::MAX, 0), (0, usize::MAX), (usize::MAX / 256, 1)] {
            let error = qualifier_stream_bound(entries, names).unwrap_err();
            assert!(
                error.contains("overflow the qualifier stream bound"),
                "{error}"
            );
        }
    }

    /// The counter itself, on real ELFs whose readelf streams the test
    /// measures rather than trusts. The versioned case is the one that
    /// broke an earlier counter in review: nothing bounds a version
    /// name's length, and readelf repeats it on every symbol, every
    /// version symbol (padded to about twice the name) and every
    /// relocation that carries it, so pricing distinct strings wasn't
    /// enough. A long section name covers the heading side of the same
    /// shape.
    #[test]
    fn qualifier_cap_bounds_real_readelf_streams() {
        use std::process::Command;

        let root = std::env::temp_dir().join(format!(
            "hermit-qualifier-cap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let version = format!("V{}", "x".repeat(600));
        let section = format!(".probe_{}", "s".repeat(400));
        let mut source = format!(
            "int probe_marker __attribute__((section(\"{section}\"), used)) = 7;\n\
             extern int probe_absent(void);\n\
             int (*probe_pointer)(void) = probe_absent;\n"
        );
        for index in 0..300 {
            source.push_str(&format!("int probe_{index}(void) {{ return {index}; }}\n"));
        }
        fs::write(root.join("probe.c"), &source).unwrap();
        fs::write(
            root.join("probe.map"),
            format!("{version} {{ global: probe_*; }};\n"),
        )
        .unwrap();
        let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
        let mut artifacts = Vec::new();
        for (shape, versioned) in [("plain", false), ("versioned", true)] {
            let artifact = root.join(format!("{shape}.so"));
            let mut command = Command::new(&cc);
            command
                .args(["-shared", "-fPIC", "-o"])
                .arg(&artifact)
                .arg(root.join("probe.c"))
                .arg(format!("-Wl,-soname,{shape}.so"));
            if versioned {
                command.arg(format!(
                    "-Wl,--version-script={}",
                    root.join("probe.map").display()
                ));
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{shape}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let cap = qualifier_stream_cap(&artifact).unwrap();
            let mut largest = 0usize;
            for args in [
                vec!["--symbols", "--relocs", "--dynamic", "--wide"],
                vec!["--dyn-syms", "--relocs", "--dynamic", "--wide"],
                vec!["--version-info", "--wide"],
            ] {
                let readelf = Command::new("readelf")
                    .args(&args)
                    .arg(&artifact)
                    .output()
                    .unwrap();
                assert!(readelf.status.success(), "{shape} {args:?}");
                assert!(
                    readelf.stdout.len() <= cap,
                    "{shape} {args:?} emitted {} bytes past the {cap} byte bound",
                    readelf.stdout.len()
                );
                largest = largest.max(readelf.stdout.len());
            }
            eprintln!("{shape}: bound {cap}, largest stream {largest}");
            artifacts.push((shape, artifact, cap));
        }
        // The versioned artifact's own tables explain a much larger
        // bound, which is the counter noticing the version names at all.
        assert!(
            artifacts[1].2 > 2 * artifacts[0].2,
            "plain {} against versioned {}",
            artifacts[0].2,
            artifacts[1].2
        );
        // A planted version index no record defines refuses by name
        // instead of pricing the artifact without that version.
        let mut bytes = fs::read(&artifacts[1].1).unwrap();
        let versym = {
            let elf = goblin::elf::Elf::parse(&bytes).unwrap();
            elf.section_headers
                .iter()
                .find(|section| section.sh_type == goblin::elf::section_header::SHT_GNU_VERSYM)
                .map(|section| section.sh_offset as usize)
                .unwrap()
        };
        bytes[versym + 2..versym + 4].copy_from_slice(&99u16.to_le_bytes());
        let planted = root.join("planted.so");
        fs::write(&planted, bytes).unwrap();
        let error = qualifier_stream_cap(&planted).unwrap_err();
        assert!(
            error.contains("version index 99 has no defining record"),
            "{error}"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reverie_layout_selection_requires_one_agreeing_shape() {
        assert_eq!(
            reverie_is_path_sourced(
                "reverie-inguest = { path = \"../reverie/reverie-inguest\", version = \"0.5.7\" }\n"
            ),
            Ok(true)
        );
        assert_eq!(
            reverie_is_path_sourced(&format!(
                "reverie-inguest = {{ git = \"{REVERIE_GIT_REPOSITORY}\", rev = \"0123456789012345678901234567890123456789\" }}\n"
            )),
            Ok(false)
        );
        // A commented-out opposite spelling does not vote.
        assert_eq!(
            reverie_is_path_sourced(&format!(
                "# reverie-inguest = {{ git = \"{REVERIE_GIT_REPOSITORY}\" }}\nreverie-inguest = {{ path = \"reverie/reverie-inguest\" }}\n"
            )),
            Ok(true)
        );
        assert!(reverie_is_path_sourced(&format!(
            "reverie-inguest = {{ path = \"../reverie/reverie-inguest\" }}\nreverie-liteinst = {{ git = \"{REVERIE_GIT_REPOSITORY}\" }}\n"
        ))
        .is_err());
        assert!(reverie_is_path_sourced("[workspace]\n").is_err());
    }

    #[test]
    fn git_metadata_predicate_sees_only_the_reverie_root_itself() {
        let serial = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "hermit-gitless-predicate-{}-{serial}",
            std::process::id()
        ));
        let reverie = root.join("reverie");
        fs::create_dir_all(&reverie).unwrap();
        assert!(!reverie_root_has_git_metadata(&reverie));
        // A parent checkout's metadata does not count: no discovery.
        fs::create_dir(root.join(".git")).unwrap();
        assert!(!reverie_root_has_git_metadata(&reverie));
        // The submodule spelling (a .git file) counts.
        fs::write(reverie.join(".git"), "gitdir: ../.git/modules/reverie\n").unwrap();
        assert!(reverie_root_has_git_metadata(&reverie));
        fs::remove_file(reverie.join(".git")).unwrap();
        // So does a plain checkout's .git directory.
        fs::create_dir(reverie.join(".git")).unwrap();
        assert!(reverie_root_has_git_metadata(&reverie));
        fs::remove_dir_all(&root).unwrap();
    }

    struct QualifierMetadataFixture {
        root: PathBuf,
        helper: Value,
    }

    impl QualifierMetadataFixture {
        fn new() -> Self {
            let serial = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "hermit-qualifier-targets-{}-{serial}",
                std::process::id()
            ));
            for relative in [
                "reverie-liteinst-preload",
                "reverie-liteinst-artifact/src",
                "reverie-liteinst-artifact/tests/nested",
                "reverie-liteinst-artifact/tests-evil",
                "scripts",
            ] {
                fs::create_dir_all(root.join(relative)).unwrap();
            }
            for relative in [
                "reverie-liteinst-preload/Cargo.toml",
                "reverie-liteinst-artifact/Cargo.toml",
                "reverie-liteinst-artifact/src/lib.rs",
                "reverie-liteinst-artifact/tests/tls_sources_self_check.rs",
                "reverie-liteinst-artifact/tests-evil/outside.rs",
                "scripts/outside.rs",
            ] {
                fs::write(root.join(relative), b"qualifier path identity control").unwrap();
            }
            let root = fs::canonicalize(root).unwrap();
            // Captured from real offline Cargo metadata at Reverie b539143d.
            // Only the checkout prefix is normalized; target fields are intact.
            let mut helper: Value =
                serde_json::from_str(include_str!("tests/fixtures/qualifier-package-b539.json"))
                    .unwrap();
            let rebase = |path: &mut Value| {
                let relative = path.as_str().unwrap().strip_prefix("CHECKOUT/").unwrap();
                *path = serde_json::json!(root.join(relative));
            };
            rebase(&mut helper["manifest_path"]);
            for target in helper["targets"].as_array_mut().unwrap() {
                rebase(&mut target["src_path"]);
            }
            Self { root, helper }
        }

        fn bind(&self, helper: Value) -> Result<PathBuf, String> {
            constructor_qualifier_source(
                &serde_json::json!({"packages": [helper]}),
                &self.root.join("reverie-liteinst-preload/Cargo.toml"),
                "b539143dd62aa11aa7dd94969f8509a27551beea",
            )
        }
    }

    impl Drop for QualifierMetadataFixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).expect("remove owned qualifier target fixture");
        }
    }

    #[test]
    fn selects_real_qualifier_library_with_in_tree_integration_tests() {
        let fixture = QualifierMetadataFixture::new();
        let expected = fixture.root.join("reverie-liteinst-artifact/src/lib.rs");
        assert_eq!(fixture.bind(fixture.helper.clone()).unwrap(), expected);
        let mut reordered = fixture.helper.clone();
        reordered["targets"].as_array_mut().unwrap().reverse();
        assert_eq!(fixture.bind(reordered).unwrap(), expected);
        let mut library_only = fixture.helper.clone();
        library_only["targets"].as_array_mut().unwrap().truncate(1);
        assert_eq!(fixture.bind(library_only).unwrap(), expected);
        let mut alias = fixture.helper.clone();
        alias["targets"][1]["src_path"] = serde_json::json!(
            fixture
                .root
                .join("reverie-liteinst-artifact/tests/nested/../tls_sources_self_check.rs")
        );
        assert_eq!(fixture.bind(alias).unwrap(), expected);
    }

    #[test]
    fn refuses_other_qualifier_target_shapes_and_test_paths() {
        let fixture = QualifierMetadataFixture::new();
        let mut duplicate = fixture.helper.clone();
        let second_library = duplicate["targets"][0].clone();
        duplicate["targets"]
            .as_array_mut()
            .unwrap()
            .push(second_library);
        assert!(fixture.bind(duplicate).is_err());
        let mut missing = fixture.helper.clone();
        missing["targets"].as_array_mut().unwrap().remove(0);
        assert!(fixture.bind(missing).is_err());
        for kind in [
            serde_json::json!(["lib"]),
            serde_json::json!(["bin"]),
            serde_json::json!(["example"]),
            serde_json::json!(["bench"]),
            serde_json::json!(["custom-build"]),
            serde_json::json!(["proc-macro"]),
            serde_json::json!(["test", "bin"]),
            serde_json::json!(["unknown"]),
            serde_json::json!([]),
            serde_json::json!(null),
        ] {
            let mut wrong = fixture.helper.clone();
            wrong["targets"][1]["kind"] = kind.clone();
            assert!(fixture.bind(wrong).is_err(), "accepted extra kind {kind}");
        }
        for types in [
            serde_json::json!(["lib"]),
            serde_json::json!(["bin", "rlib"]),
        ] {
            let mut wrong = fixture.helper.clone();
            wrong["targets"][1]["crate_types"] = types;
            assert!(fixture.bind(wrong).is_err());
        }
        for path in [
            "scripts/outside.rs",
            "reverie-liteinst-artifact/tests-evil/outside.rs",
            "reverie-liteinst-artifact/tests/../src/lib.rs",
            "reverie-liteinst-artifact/tests",
            "reverie-liteinst-artifact/tests/missing.rs",
        ] {
            let mut wrong = fixture.helper.clone();
            wrong["targets"][1]["src_path"] = serde_json::json!(fixture.root.join(path));
            assert!(fixture.bind(wrong).is_err(), "accepted test path {path}");
        }
        let mut malformed = fixture.helper.clone();
        malformed["targets"][1]["src_path"] = serde_json::json!(null);
        assert!(fixture.bind(malformed).is_err());
        for target in [
            serde_json::json!(null),
            serde_json::json!("unknown"),
            serde_json::json!({}),
        ] {
            let mut malformed = fixture.helper.clone();
            malformed["targets"][1] = target;
            assert!(fixture.bind(malformed).is_err());
        }
    }

    #[test]
    fn refuses_qualifier_test_file_and_directory_symlink_escapes() {
        let fixture = QualifierMetadataFixture::new();
        let tests = fixture.root.join("reverie-liteinst-artifact/tests");
        std::os::unix::fs::symlink(
            fixture.root.join("scripts/outside.rs"),
            tests.join("escape.rs"),
        )
        .unwrap();
        let mut escaped = fixture.helper.clone();
        escaped["targets"][1]["src_path"] = serde_json::json!(tests.join("escape.rs"));
        assert!(fixture.bind(escaped).is_err());
        fs::rename(&tests, tests.with_file_name("saved-tests")).unwrap();
        std::os::unix::fs::symlink(fixture.root.join("scripts"), &tests).unwrap();
        let mut escaped = fixture.helper.clone();
        escaped["targets"][1]["src_path"] = serde_json::json!(tests.join("outside.rs"));
        assert!(fixture.bind(escaped).is_err());
        fs::remove_file(&tests).unwrap();
        std::os::unix::fs::symlink(tests.parent().unwrap(), &tests).unwrap();
        let mut escaped = fixture.helper.clone();
        escaped["targets"][1]["src_path"] = serde_json::json!(tests.join("src/lib.rs"));
        assert!(fixture.bind(escaped).is_err());
    }

    #[test]
    fn refuses_unbound_constructor_qualifier_packages_and_targets() {
        const REVISION: &str = "0123456789012345678901234567890123456789";
        struct Checkout(PathBuf);
        impl Drop for Checkout {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.0).expect("remove owned qualifier control checkout");
            }
        }
        let serial = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "hermit-constructor-qualifier-{}-{serial}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let owned = Checkout(root);
        for relative in [
            "reverie-liteinst-preload",
            "reverie-liteinst-artifact/src",
            "scripts",
            "other-checkout/reverie-liteinst-artifact/src",
            "other-checkout/scripts",
        ] {
            fs::create_dir_all(owned.0.join(relative)).unwrap();
        }
        for relative in [
            "reverie-liteinst-preload/Cargo.toml",
            "reverie-liteinst-artifact/Cargo.toml",
            "reverie-liteinst-artifact/src/lib.rs",
            "scripts/unrelated.rs",
            "scripts/m1_artifact.rs",
            "other-checkout/reverie-liteinst-artifact/Cargo.toml",
            "other-checkout/reverie-liteinst-artifact/src/lib.rs",
        ] {
            fs::write(owned.0.join(relative), b"source identity control").unwrap();
        }
        let root = fs::canonicalize(&owned.0).unwrap();
        let preload = root.join("reverie-liteinst-preload/Cargo.toml");
        let source = root.join("reverie-liteinst-artifact/src/lib.rs");
        let helper = serde_json::json!({
            "name": "reverie-liteinst-artifact", "version": "0.4.1",
            "source": format!("git+{REVERIE_GIT_REPOSITORY}?rev={REVISION}#{REVISION}"),
            "id": format!("git+{REVERIE_GIT_REPOSITORY}?rev={REVISION}#reverie-liteinst-artifact@0.4.1"),
            "manifest_path": root.join("reverie-liteinst-artifact/Cargo.toml"),
            "targets": [{"name": "reverie_liteinst_artifact", "kind": ["lib"],
                "crate_types": ["lib"], "src_path": source}],
        });
        let bind = |packages| {
            constructor_qualifier_source(
                &serde_json::json!({"packages": packages}),
                &preload,
                REVISION,
            )
        };
        assert_eq!(bind(vec![helper.clone()]).unwrap(), source);
        // Path-sourced shape: source null with the exact path+file id of
        // this checkout's helper directory binds to the same proof source.
        let mut path_helper = helper.clone();
        path_helper["source"] = serde_json::json!(null);
        path_helper["id"] = serde_json::json!(format!(
            "path+file://{}#0.4.1",
            root.join("reverie-liteinst-artifact").display()
        ));
        assert_eq!(bind(vec![path_helper.clone()]).unwrap(), source);
        let mut wrong_path_id = path_helper.clone();
        wrong_path_id["id"] = serde_json::json!(format!(
            "path+file://{}#0.4.1",
            root.join("other-checkout/reverie-liteinst-artifact")
                .display()
        ));
        assert!(bind(vec![wrong_path_id]).is_err());
        let mut alias = helper.clone();
        alias["targets"][0]["src_path"] =
            serde_json::json!(root.join("reverie-liteinst-artifact/src/../src/lib.rs"));
        assert_eq!(bind(vec![alias]).unwrap(), source);
        let mut outside_package = helper.clone();
        outside_package["targets"][0]["src_path"] =
            serde_json::json!(root.join("scripts/m1_artifact.rs"));
        assert!(bind(vec![outside_package]).is_err());
        assert!(bind(Vec::<Value>::new()).is_err());
        assert!(bind(vec![helper.clone(), helper.clone()]).is_err());
        for (field, value) in [
            ("source", serde_json::json!(null)),
            (
                "source",
                serde_json::json!(format!(
                    "git+https://github.com/other/reverie.git?rev={REVISION}#{REVISION}"
                )),
            ),
            (
                "source",
                serde_json::json!(format!(
                    "git+{REVERIE_GIT_REPOSITORY}?rev={REVISION}#aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                )),
            ),
            ("id", serde_json::json!(PACKAGE.as_str())),
            (
                "manifest_path",
                serde_json::json!(root.join("other-checkout/reverie-liteinst-artifact/Cargo.toml")),
            ),
        ] {
            let mut wrong = helper.clone();
            wrong[field] = value;
            assert!(bind(vec![wrong]).is_err(), "accepted wrong {field}");
        }
        for (field, value) in [
            ("name", serde_json::json!("lookalike")),
            ("kind", serde_json::json!(["bin"])),
            ("crate_types", serde_json::json!(["rlib"])),
            (
                "src_path",
                serde_json::json!(root.join("scripts/unrelated.rs")),
            ),
            (
                "src_path",
                serde_json::json!(root.join("other-checkout/reverie-liteinst-artifact/src/lib.rs")),
            ),
        ] {
            let mut wrong = helper.clone();
            wrong["targets"][0][field] = value;
            assert!(bind(vec![wrong]).is_err(), "accepted wrong target {field}");
        }
        let mut duplicate = helper.clone();
        duplicate["targets"] = serde_json::json!([helper["targets"][0], helper["targets"][0]]);
        assert!(bind(vec![duplicate]).is_err());
    }

    fn artifact() -> Value {
        serde_json::json!({
            "reason": "compiler-artifact", "package_id": PACKAGE.as_str(),
            "manifest_path": MANIFEST,
            "target": {"name":"reverie_liteinst_preload", "kind":["cdylib"], "crate_types":["cdylib"]},
            "features": ["liteinst"],
            "filenames": ["/isolated/libreverie_liteinst_preload.so"], "fresh":true
        })
    }

    fn select(messages: &str) -> Result<PathBuf, String> {
        liteinst_cdylib_from_cargo_messages(messages, &PACKAGE, Path::new(MANIFEST), false)
    }

    #[test]
    fn selects_only_the_current_liteinst_cdylib_message() {
        let messages = format!(
            "{}\n{}\n{}\n{}\n",
            serde_json::json!({"reason":"compiler-artifact","target":{"name":"unrelated","kind":["cdylib"]},"filenames":["/warm/libreverie_liteinst-stale.so"]}),
            serde_json::json!({"reason":"compiler-artifact","target":{"name":"reverie_liteinst","kind":["rlib"]},"filenames":["/isolated/libreverie_liteinst.rlib"]}),
            artifact(),
            serde_json::json!({"reason":"build-finished","success":true}),
        );

        assert_eq!(
            select(&messages).unwrap(),
            PathBuf::from("/isolated/libreverie_liteinst_preload.so")
        );
    }

    #[test]
    fn rejects_non_json_output() {
        let error = select("not cargo json").unwrap_err();
        assert!(error.contains("invalid Cargo JSON on line 1"));
        let native = serde_json::json!({
            "reason": "compiler-artifact", "package_id": "actual-local-detcore-package",
            "manifest_path": "/isolated/hermit/detcore-liteinst/Cargo.toml",
            "target": {"name": "detcore_liteinst", "kind": ["cdylib"], "crate_types": ["cdylib"]},
            "features": ["exec-native-injection", "exec-private-init"],
            "profile": {"opt_level": "3", "debuginfo": 0, "debug_assertions": true,
                "overflow_checks": true, "test": false},
            "filenames": ["/isolated/native-target/libdetcore_liteinst.so"]
        });
        let finished = serde_json::json!({"reason":"build-finished", "success":true});
        let select_native = |messages: &str| {
            native_cdylib_from_cargo_messages(
                messages,
                "actual-local-detcore-package",
                Path::new("/isolated/hermit/detcore-liteinst/Cargo.toml"),
            )
        };
        assert_eq!(
            select_native(&format!("{native}\n{finished}\n")).unwrap(),
            PathBuf::from("/isolated/native-target/libdetcore_liteinst.so")
        );
        // This is the canonical Detcore validate tuple, independently spelled
        // in the artifact fixture. Outer dev/release cannot select another ELF.
        for (field, wrong, wrong_type) in [
            ("opt_level", serde_json::json!("0"), serde_json::json!(3)),
            ("debuginfo", serde_json::json!(2), serde_json::json!("0")),
            (
                "debug_assertions",
                serde_json::json!(false),
                serde_json::json!("true"),
            ),
            (
                "overflow_checks",
                serde_json::json!(false),
                serde_json::json!("true"),
            ),
            ("test", serde_json::json!(true), serde_json::json!("false")),
        ] {
            for value in [Some(wrong), Some(wrong_type), None] {
                let mut bad = native.clone();
                if let Some(value) = value {
                    bad["profile"][field] = value;
                } else {
                    bad["profile"].as_object_mut().unwrap().remove(field);
                }
                let error = select_native(&format!("{bad}\n{finished}\n")).unwrap_err();
                assert!(
                    error.contains("validate profile"),
                    "native Cargo profile {field}: {error}"
                );
            }
        }
        for profile in [serde_json::Value::Null, serde_json::json!({})] {
            let mut bad = native.clone();
            bad["profile"] = profile;
            assert!(
                select_native(&format!("{bad}\n{finished}\n"))
                    .unwrap_err()
                    .contains("validate profile")
            );
        }
        let mut bad = native.clone();
        bad.as_object_mut().unwrap().remove("profile");
        assert!(
            select_native(&format!("{bad}\n{finished}\n"))
                .unwrap_err()
                .contains("validate profile")
        );
        let mut bad = native.clone();
        bad["profile"]["unexpected"] = serde_json::json!(true);
        assert!(
            select_native(&format!("{bad}\n{finished}\n"))
                .unwrap_err()
                .contains("validate profile")
        );
        assert!(select_native(&native.to_string()).is_err());
        assert!(select_native(&format!("{native}\n{native}\n{finished}\n")).is_err());
        assert!(select_native(&format!("{native}\n{finished}\n{finished}\n")).is_err());
        assert!(
            select_native(&format!(
                "{native}\n{}",
                serde_json::json!({"reason":"build-finished","success":false})
            ))
            .is_err()
        );
        for (field, value) in [
            ("package_id", serde_json::json!("old-package")),
            (
                "manifest_path",
                serde_json::json!("/old/detcore-liteinst/Cargo.toml"),
            ),
            ("features", serde_json::json!([])),
            ("features", serde_json::json!(["exec-private-init"])),
            (
                "features",
                serde_json::json!([
                    "exec-native-injection",
                    "exec-private-init",
                    "allocator-fixture"
                ]),
            ),
            (
                "filenames",
                serde_json::json!(["/old/libreverie_liteinst.so"]),
            ),
            (
                "filenames",
                serde_json::json!(["/a/libdetcore_liteinst.so", "/b/libdetcore_liteinst.so"]),
            ),
        ] {
            let mut bad = native.clone();
            bad[field] = value;
            assert!(
                select_native(&format!("{bad}\n{finished}\n")).is_err(),
                "native Cargo {field}"
            );
        }
    }

    #[test]
    fn refuses_missing_or_stale_core_artifacts() {
        assert!(select("").is_err());
        let stale = serde_json::json!({
            "reason":"compiler-artifact",
            "target":{"name":"reverie_liteinst","kind":["rlib","cdylib"]},
            "filenames":["/warm/libreverie_liteinst.so"]
        });
        assert!(select(&stale.to_string()).is_err());
    }

    #[test]
    fn refuses_duplicate_current_artifact_messages() {
        let message = artifact();
        assert!(select(&format!("{message}\n{message}\n")).is_err());
    }

    #[test]
    fn refuses_wrong_source_target_features_or_filename() {
        for (field, value) in [
            (
                "package_id",
                serde_json::json!(format!(
                    "git+{REVERIE_GIT_REPOSITORY}?rev=1111111111111111111111111111111111111111#reverie-liteinst-preload@0.4.1"
                )),
            ),
            ("manifest_path", serde_json::json!("/lookalike/Cargo.toml")),
            ("features", serde_json::json!(["allocator-fixture"])),
            // A trap-only preload: built without site patching.
            ("features", serde_json::json!([])),
            ("features", serde_json::json!(["liteinst", "x"])),
            (
                "features",
                serde_json::json!(["allocator-fixture", "liteinst"]),
            ),
            (
                "filenames",
                serde_json::json!(["/warm/libreverie_liteinst.so"]),
            ),
        ] {
            let mut message = artifact();
            message[field] = value;
            assert!(
                select(&message.to_string()).is_err(),
                "accepted wrong {field}"
            );
        }
        for field in ["kind", "crate_types"] {
            let mut message = artifact();
            message["target"][field] = serde_json::json!(["rlib", "cdylib"]);
            assert!(
                select(&message.to_string()).is_err(),
                "accepted wrong {field}"
            );
        }
    }

    #[test]
    fn refuses_missing_malformed_or_multiple_filenames() {
        for value in [
            Value::Null,
            serde_json::json!([]),
            serde_json::json!([42]),
            serde_json::json!([
                "/isolated/libreverie_liteinst_preload.so",
                "/warm/libreverie_liteinst_preload.so"
            ]),
        ] {
            let mut message = artifact();
            message["filenames"] = value;
            assert!(select(&message.to_string()).is_err());
        }
    }

    #[test]
    fn selects_only_the_explicit_allocator_fixture_feature_mode() {
        let select_fixture = |message: &str| {
            liteinst_cdylib_from_cargo_messages(message, &PACKAGE, Path::new(MANIFEST), true)
        };
        assert!(select_fixture(&artifact().to_string()).is_err());
        let mut message = artifact();
        message["features"] = serde_json::json!(["allocator-fixture", "liteinst"]);
        assert!(select(&message.to_string()).is_err());
        assert_eq!(
            select_fixture(&message.to_string()).unwrap(),
            PathBuf::from("/isolated/libreverie_liteinst_preload.so")
        );
        assert!(select_fixture("").is_err());
        assert!(select_fixture(&format!("{message}\n{message}\n")).is_err());
        for features in [
            Value::Null,
            serde_json::json!([]),
            serde_json::json!(["other"]),
            serde_json::json!(["allocator-fixture", "other"]),
            serde_json::json!(["allocator-fixture", "allocator-fixture"]),
            // Trap-only fixture, the non-fixture set, and an extra feature.
            serde_json::json!(["allocator-fixture"]),
            serde_json::json!(["liteinst"]),
            serde_json::json!(["allocator-fixture", "liteinst", "x"]),
        ] {
            let mut wrong = message.clone();
            wrong["features"] = features;
            assert!(select_fixture(&wrong.to_string()).is_err());
        }
        for (field, value) in [
            ("package_id", serde_json::json!("wrong source")),
            ("manifest_path", serde_json::json!("/lookalike/Cargo.toml")),
            ("filenames", Value::Null),
            ("filenames", serde_json::json!([])),
            ("filenames", serde_json::json!([42])),
            (
                "filenames",
                serde_json::json!(["/warm/libreverie_liteinst.so"]),
            ),
            (
                "filenames",
                serde_json::json!([
                    "/isolated/libreverie_liteinst_preload.so",
                    "/warm/libreverie_liteinst_preload.so"
                ]),
            ),
        ] {
            let mut wrong = message.clone();
            wrong[field] = value;
            assert!(
                select_fixture(&wrong.to_string()).is_err(),
                "accepted wrong {field}"
            );
        }
        for field in ["kind", "crate_types"] {
            let mut wrong = message.clone();
            wrong["target"][field] = serde_json::json!(["rlib", "cdylib"]);
            assert!(
                select_fixture(&wrong.to_string()).is_err(),
                "accepted wrong {field}"
            );
        }
    }
}

#[cfg(all(feature = "native-exec", not(test)))]
#[cfg(not(test))]
pub(crate) mod native {
    use std::env;
    use std::time::Duration;
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    use goblin::elf::Elf;
    use goblin::elf::program_header;
    #[cfg(not(test))]
    use reverie_liteinst_artifact as qualifier;
    use sha2::Digest;
    use sha2::Sha256;

    use super::*;

    const GATE: u64 = 0x5000_0000_0000;
    /// The bound for this producer's own commands: Cargo metadata and
    /// build messages, then the compiler and linker for the bootstrap
    /// and runner. Qualifying the runtime takes a bound derived from
    /// the runtime instead (see `qualifier_stream_cap`), because the
    /// evidence the qualifier retains scales with the artifact it
    /// judges rather than with anything this producer chose.
    const STREAM_CAP: usize = 16 * 1024 * 1024;
    fn text(path: &Path) -> String {
        path.to_str()
            .expect("native compiler path is not UTF8")
            .to_owned()
    }
    fn hex_array(hex: &str) -> [u8; 32] {
        assert!(hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
        std::array::from_fn(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
    }
    fn retain(
        runner: &mut qualifier::Runner,
        program: &str,
        args: Vec<String>,
        cwd: &Path,
    ) -> Vec<u8> {
        runner
            .run(program, &args, cwd)
            .unwrap_or_else(|e| panic!("native producer command failed: {e}"))
    }
    // Keep the Nix linker switch local to this runner command and its ledger.
    fn retain_native_link(runner: &mut qualifier::Runner, cc: &str, args: Vec<String>, cwd: &Path) {
        assert!(
            !cc.contains('='),
            "native runner link refuses CC containing '=': env would parse an assignment"
        );
        let target = env::var("TARGET").expect("native runner link requires Cargo TARGET");
        assert!(
            !target.is_empty(),
            "native runner link requires nonempty Cargo TARGET"
        );
        // Retain the compiler's answer and use it only for link-time lookup.
        let query = runner
            .run(cc, &["-print-file-name=libm.so.6".to_owned()], cwd)
            .unwrap_or_else(|e| panic!("native runner libm query failed: {e}"));
        let answer =
            std::str::from_utf8(&query).expect("native runner libm query returned invalid UTF-8");
        let mut lines = answer.lines();
        let filename = lines
            .next()
            .filter(|line| !line.is_empty())
            .expect("native runner libm query returned no path");
        assert!(
            lines.next().is_none(),
            "native runner libm query returned multiple paths"
        );
        let library = Path::new(filename);
        assert!(
            library.is_absolute(),
            "native runner libm query returned an unresolved or relative path: {filename}"
        );
        let metadata = fs::metadata(library).unwrap_or_else(|e| {
            panic!("native runner libm query path is unavailable: {filename}: {e}")
        });
        assert!(
            metadata.is_file(),
            "native runner libm query did not resolve a regular file: {filename}"
        );
        // Preserve the directory containing the queried name if it is a symlink.
        let directory = library
            .parent()
            .expect("native runner libm query path has no parent");
        let directory = fs::canonicalize(directory).unwrap_or_else(|e| {
            panic!("native runner libm query directory is unavailable: {filename}: {e}")
        });
        let directory = directory
            .to_str()
            .expect("native runner libm query directory is not UTF-8");
        assert!(
            !directory.contains([',', ':', '\n', '\r']),
            "native runner libm query directory cannot be represented by -Wl,-rpath-link: {directory}"
        );
        let mut scoped = vec![
            format!("NIX_DONT_SET_RPATH_{}=1", target.replace('-', "_")),
            cc.to_owned(),
        ];
        scoped.extend(args);
        scoped.push(format!("-Wl,-rpath-link={directory}"));
        retain(runner, "env", scoped, cwd);
    }
    // Match the consumer's five forbidden dynamic tags before publication.
    // Inspect the exact bytes bound to the identity that publish_file verifies.
    fn require_no_loader_overrides(role: &str, identity: &qualifier::FileIdentity) {
        use goblin::elf::dynamic;

        let bytes = fs::read(&identity.path).unwrap_or_else(|e| {
            panic!(
                "read produced native {role} {}: {e}",
                identity.path.display()
            )
        });
        assert_eq!(
            qualifier::sha256(&bytes),
            identity.sha256,
            "produced native {role} identity changed before loader validation: {}",
            identity.path.display()
        );
        let elf = Elf::parse(&bytes).unwrap_or_else(|e| {
            panic!(
                "parse produced native {role} {}: {e}",
                identity.path.display()
            )
        });
        if let Some(table) = &elf.dynamic {
            for entry in &table.dyns {
                let tag = match entry.d_tag {
                    dynamic::DT_RPATH => "DT_RPATH",
                    dynamic::DT_RUNPATH => "DT_RUNPATH",
                    dynamic::DT_TEXTREL => "DT_TEXTREL",
                    dynamic::DT_AUDIT => "DT_AUDIT",
                    dynamic::DT_DEPAUDIT => "DT_DEPAUDIT",
                    _ => continue,
                };
                panic!(
                    "produced native {role} requests unsupported loader search or text writes ({tag}): {}",
                    identity.path.display()
                );
            }
        }
    }
    fn gate_digest(path: &Path) -> [u8; 32] {
        let bytes = fs::read(path).expect("read current native bootstrap");
        let elf = Elf::parse(&bytes).expect("parse current native bootstrap");
        let segments: Vec<_> = elf
            .program_headers
            .iter()
            .filter(|p| {
                p.p_type == program_header::PT_LOAD
                    && GATE >= p.p_vaddr
                    && GATE.checked_add(4096).is_some_and(|end| {
                        p.p_vaddr
                            .checked_add(p.p_filesz)
                            .is_some_and(|hi| end <= hi)
                    })
            })
            .collect();
        assert_eq!(segments.len(), 1, "gate page not uniquely file backed");
        let segment = segments[0];
        assert_eq!(segment.p_flags, program_header::PF_R | program_header::PF_X);
        let offset = usize::try_from(
            segment
                .p_offset
                .checked_add(GATE - segment.p_vaddr)
                .unwrap(),
        )
        .unwrap();
        Sha256::digest(
            bytes
                .get(offset..offset + 4096)
                .expect("truncated native gate page"),
        )
        .into()
    }
    fn publish_file(
        name: &str,
        identity: &qualifier::FileIdentity,
        destination: &Path,
        stage_root: &Path,
    ) {
        identity.verify().unwrap();
        let temporary = destination.join(name);
        super::super::copy_into_protected_stage(&identity.path, &temporary).unwrap();
        let copied = qualifier::FileIdentity::read(&temporary).unwrap();
        assert_eq!(copied.sha256, identity.sha256, "native bundle copy differs");
        identity.verify().unwrap();
        let published = stage_root.join(name);
        fs::rename(&temporary, &published).unwrap();
        assert_eq!(
            qualifier::FileIdentity::read(&published).unwrap().sha256,
            identity.sha256,
            "published native bundle copy differs"
        );
    }
    fn publish_digest(name: &str, digest: &[u8; 32], destination: &Path, stage_root: &Path) {
        let temporary = destination.join(name);
        qualifier::write_new(&temporary, digest).unwrap();
        assert_eq!(fs::read(&temporary).unwrap().as_slice(), digest);
        let published = stage_root.join(name);
        fs::rename(&temporary, &published).unwrap();
        qualifier::real_file(&published).unwrap();
        assert_eq!(fs::read(&published).unwrap().as_slice(), digest);
    }
    pub(crate) fn build() {
        println!("cargo:rerun-if-env-changed=HERMIT_NATIVE_EXEC_STAGE");
        println!("cargo:rerun-if-env-changed=HERMIT_LITEINST_REVERIE_PIN");
        println!("cargo:rerun-if-env-changed=PROFILE");
        for file in ["artifact.rs", "build.rs", "Cargo.toml", "Cargo.lock"] {
            println!("cargo:rerun-if-changed={file}");
        }
        let stage_root = PathBuf::from(
            env::var_os("HERMIT_NATIVE_EXEC_STAGE")
                .expect("native stage must be the real host OUT_DIR"),
        );
        assert!(stage_root.is_absolute() && stage_root.is_dir());
        let manifest_dir =
            fs::canonicalize(PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())).unwrap();
        let compiled_manifest = fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap();
        assert_eq!(
            manifest_dir, compiled_manifest,
            "native producer compile/run source roots differ"
        );
        let root = manifest_dir.parent().unwrap();
        let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let evidence = out.join(format!(
            "native-qualification-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&evidence).unwrap();
        let mut runner =
            qualifier::Runner::new(evidence.join("logs"), Duration::from_secs(1200), STREAM_CAP)
                .unwrap();
        let pin =
            env::var("HERMIT_LITEINST_REVERIE_PIN").expect("actual native full RV pin absent");
        assert!(
            pin.len() == 40
                && pin
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        let source_manifest = root.join("detcore-liteinst/Cargo.toml");
        // The Detcore content profile binds the actual root workspace and its
        // lock, then independently selects this exact runtime leaf. The
        // standalone producer has its own manifest/lock and qualifier source.
        let qualification_manifest = root.join("Cargo.toml");
        let path_sourced = reverie_is_path_sourced(
            &fs::read_to_string(&qualification_manifest)
                .expect("failed to read the root workspace manifest"),
        )
        .unwrap_or_else(|e| panic!("native Reverie layout refused: {e}"));
        // Same route as the standalone build: the content-only layout
        // is for gitless Reverie roots alone; a root with its own Git
        // metadata takes the Git layout so the pin proof runs. The
        // factory observes the manifest spelling itself.
        let layout = if path_sourced && !reverie_root_has_git_metadata(&root.join("reverie")) {
            qualifier::CompiledSourceLayout::PathCheckout
        } else {
            qualifier::CompiledSourceLayout::GitlinkCheckout
        };
        let sources = qualifier::VerifiedCompiledSources::resolve_content_with_repository(
            &qualifier::CompiledSourceExpectation {
                layout,
                image_kind: qualifier::FixedImageKind::Detcore,
                workspace_root: root,
                manifest: &qualification_manifest,
                reverie_pin: &pin,
                consumer: Some(consumer_source_declaration()),
            },
            reverie_repository(),
            &mut runner,
        )
        .unwrap_or_else(|e| panic!("native compiled-source qualification refused: {e}"));
        let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let metadata_bytes = retain(
            &mut runner,
            &cargo,
            vec![
                "metadata".into(),
                "--locked".into(),
                "--offline".into(),
                "--manifest-path".into(),
                text(&source_manifest),
                "--format-version=1".into(),
            ],
            root,
        );
        let metadata: Value = serde_json::from_slice(&metadata_bytes).unwrap();
        let packages = metadata["packages"].as_array().unwrap();
        let selected: Vec<_> = packages
            .iter()
            .filter(|p| p["name"] == "detcore-liteinst")
            .collect();
        assert_eq!(selected.len(), 1);
        let package = selected[0];
        let package_manifest = PathBuf::from(package["manifest_path"].as_str().unwrap());
        assert_eq!(
            fs::canonicalize(&package_manifest).unwrap(),
            fs::canonicalize(&source_manifest).unwrap()
        );
        assert_eq!(package["id"].as_str().unwrap(), sources.package().id);
        let rv_packages: Vec<_> = packages
            .iter()
            .filter(|p| p["name"] == "reverie-inguest")
            .collect();
        assert_eq!(rv_packages.len(), 1);
        let rv_package = rv_packages[0];
        // Leaf identity follows the resolved layout: the exact git source
        // string for git-sourced manifests, source-null (bound by the
        // content factory above) for path-sourced ones.
        let expected_source =
            (!path_sourced).then(|| format!("git+{REVERIE_GIT_REPOSITORY}?rev={pin}#{pin}"));
        assert_eq!(rv_package["source"].as_str(), expected_source.as_deref());
        let rv_manifest = fs::canonicalize(rv_package["manifest_path"].as_str().unwrap()).unwrap();
        let rv = rv_manifest.parent().unwrap().parent().unwrap();
        assert_eq!(rv_manifest, rv.join("reverie-inguest/Cargo.toml"));
        let qualifier_manifest = rv.join("reverie-liteinst-artifact/Cargo.toml");
        let proof_source =
            qualifier::FileIdentity::read(&rv.join("reverie-liteinst-artifact/src/lib.rs"))
                .unwrap();
        assert_eq!(
            proof_source.sha256,
            qualifier::qualifier_source_sha256(),
            "native proof source differs from actual shared compiler input"
        );
        let helper: Vec<_> = packages
            .iter()
            .filter(|p| p["name"] == "reverie-liteinst-artifact")
            .collect();
        // The runtime graph need not include the host-only qualifier package.
        // Its independent build dependency still has to be this exact source;
        // compile-time source SHA and actual resolved RV path establish that join.
        if !helper.is_empty() {
            assert_eq!(helper.len(), 1);
            assert_eq!(helper[0]["source"].as_str(), expected_source.as_deref());
            assert_eq!(
                fs::canonicalize(helper[0]["manifest_path"].as_str().unwrap()).unwrap(),
                qualifier_manifest
            );
        }
        let native_sources = rv.join("reverie-inguest/native_exec");
        let source_names = [
            "private-bootstrap.c",
            "private-control.h",
            "private-entry.S",
            "private-fs.S",
            "private-kernel-state.c",
            "private-maps.c",
            "private-bootstrap.ld",
            "private-runner.c",
        ];
        let source_files: Vec<_> = source_names
            .iter()
            .map(|name| {
                let path = native_sources.join(name);
                println!("cargo:rerun-if-changed={}", path.display());
                qualifier::FileIdentity::read(&path).unwrap()
            })
            .collect();
        let nested = out.join("native-runtime-target");
        let build_stdout = retain(
            &mut runner,
            &cargo,
            vec![
                "build".into(),
                "--locked".into(),
                "--offline".into(),
                "--manifest-path".into(),
                text(&qualification_manifest),
                "-p".into(),
                "detcore-liteinst".into(),
                "--lib".into(),
                "--no-default-features".into(),
                "--features".into(),
                "exec-native-injection".into(),
                "--profile".into(),
                "liteinst-runtime".into(),
                "--target-dir".into(),
                text(&nested),
                "--message-format=json-render-diagnostics".into(),
            ],
            root,
        );
        let runtime_path = native_cdylib_from_cargo_messages(
            std::str::from_utf8(&build_stdout).unwrap(),
            package["id"].as_str().unwrap(),
            &package_manifest,
        )
        .unwrap();
        assert!(
            fs::canonicalize(&runtime_path)
                .unwrap()
                .starts_with(fs::canonicalize(&nested).unwrap())
        );
        // This producer always builds the liteinst-off runtime, so bind the
        // actual current build as the no-scope qualification witness.
        let build_command = runner.commands().last().unwrap();
        let sources = sources
            .with_current_build(build_command, &runtime_path, &nested)
            .unwrap_or_else(|error| panic!("actual native compiler evidence refused: {error}"));
        sources.verify_unchanged(&mut runner).unwrap();
        // The qualifier's readelf evidence scales with the runtime it
        // judges, so the runtime sizes the bound for it (see
        // `qualifier_stream_cap`, whose derivation covers those two
        // streams and no others). The runner carries one bound at a
        // time, so this call's other streams share it without being
        // derived from it: the floor keeps them at least STREAM_CAP,
        // the qualifier's objdump aggregate keeps its own 64 MiB
        // ceiling, and the source checks inside the call judge a tree
        // this artifact doesn't size. This producer's own commands keep
        // STREAM_CAP, which is why the bound goes back afterwards.
        runner.max_stream_bytes = STREAM_CAP.max(
            qualifier_stream_cap(&runtime_path)
                .unwrap_or_else(|e| panic!("native runtime qualification refused: {e}")),
        );
        let qualification = qualifier::qualify_detcore_native_entry_with_sources(
            &runtime_path,
            &mut runner,
            &sources,
        )
        .unwrap_or_else(|e| panic!("actual native runtime entry refused: {e}"));
        runner.max_stream_bytes = STREAM_CAP;
        let destination = stage_root.join(format!("native-bundle-{}-{stamp}", std::process::id()));
        fs::create_dir(&destination).unwrap();
        let cc = env::var("CC").unwrap_or_else(|_| "cc".into());
        let ld = env::var("LD").unwrap_or_else(|_| "ld".into());
        let common = [
            "-O2",
            "-g",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fno-stack-protector",
            "-fno-builtin",
            "-ffreestanding",
            "-fno-asynchronous-unwind-tables",
            "-fcf-protection=branch",
        ];
        let mut objects = Vec::new();
        for name in [
            "private-entry.S",
            "private-bootstrap.c",
            "private-fs.S",
            "private-kernel-state.c",
            "private-maps.c",
        ] {
            let object = destination.join(format!("{name}.boot.o"));
            let mut args = common.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            args.extend([
                "-mcmodel=large".into(),
                "-fno-jump-tables".into(),
                "-fno-pic".into(),
                "-fno-pie".into(),
                "-DEXEC_PRIVATE_BOOTSTRAP_IMAGE".into(),
                "-c".into(),
                text(&native_sources.join(name)),
                "-o".into(),
                text(&object),
            ]);
            retain(&mut runner, &cc, args, &native_sources);
            objects.push(object);
        }
        let bootstrap = destination.join("private-bootstrap");
        let mut args = vec![
            "-T".into(),
            text(&native_sources.join("private-bootstrap.ld")),
            "--defsym=GATE_PAGE=0x500000000000".into(),
            "-z".into(),
            "noexecstack".into(),
            "-o".into(),
            text(&bootstrap),
        ];
        args.extend(objects.iter().map(|p| text(p)));
        retain(&mut runner, &ld, args, &native_sources);
        let runtime = destination.join("libdetcore_liteinst.so");
        super::super::copy_into_protected_stage(&runtime_path, &runtime).unwrap();
        let runner_file = destination.join("private-runner");
        let mut args = common.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        args.extend(["-fPIE".into(), "-pie".into(), "-Wl,-z,now,-z,relro".into()]);
        args.extend(
            [
                "private-runner.c",
                "private-fs.S",
                "private-kernel-state.c",
                "private-maps.c",
            ]
            .iter()
            .map(|p| text(&native_sources.join(p))),
        );
        args.extend([
            format!("-L{}", destination.display()),
            "-Wl,--no-as-needed".into(),
            "-ldetcore_liteinst".into(),
            "-Wl,--as-needed".into(),
            "-o".into(),
            text(&runner_file),
        ]);
        retain_native_link(&mut runner, &cc, args, &native_sources);
        for source in &source_files {
            source.verify().unwrap();
        }
        proof_source.verify().unwrap();
        sources.verify_unchanged(&mut runner).unwrap();
        let runtime_identity = qualifier::FileIdentity::read(&runtime)
            .unwrap_or_else(|e| panic!("identify produced native runtime: {e}"));
        assert_eq!(runtime_identity.sha256, qualification.artifact.sha256);
        qualification.artifact.verify().unwrap();
        let bootstrap_identity = qualifier::FileIdentity::read(&bootstrap).unwrap();
        let runner_identity = qualifier::FileIdentity::read(&runner_file)
            .unwrap_or_else(|e| panic!("identify produced native runner: {e}"));
        let source_digest = detcore_model::liteinst_native_exec_sources::digest(
            reverie_inguest::native_exec_sources::digest(),
        );
        assert_ne!(source_digest, [0; 32]);
        let gate_digest = gate_digest(&bootstrap);
        // Join the actual compiled bootstrap page to the complete template
        // authenticated in the actual runtime. A matching entry address alone
        // does not bind the other bytes that runtime adoption will compare.
        qualification
            .generic_bootstrap
            .fixed_native_gate
            .as_ref()
            .expect("native runtime lacks qualified fixed gate evidence")
            .verify_bootstrap_page_digest(&gate_digest)
            .unwrap_or_else(|e| panic!("native bootstrap/runtime gate pages differ: {e}"));
        require_no_loader_overrides("runner", &runner_identity);
        require_no_loader_overrides("runtime", &runtime_identity);
        // Publish only data, after all existing source/entry/gate qualifications.
        // Each temporary is create-new inside this invocation's unique directory.
        for (name, identity) in [
            ("bootstrap", &bootstrap_identity),
            ("runner", &runner_identity),
            ("runtime", &runtime_identity),
        ] {
            publish_file(
                &format!("native_exec_{name}.bin"),
                identity,
                &destination,
                &stage_root,
            );
            publish_digest(
                &format!("native_exec_{name}.sha256"),
                &hex_array(&identity.sha256),
                &destination,
                &stage_root,
            );
        }
        publish_digest(
            "native_exec_source.sha256",
            &source_digest,
            &destination,
            &stage_root,
        );
        publish_digest(
            "native_exec_gate.sha256",
            &gate_digest,
            &destination,
            &stage_root,
        );
        // Cargo rerun triggers are dependency hints, not source authority.
        // The host build script must watch the actual resolved native checkout
        // as well as its local source dirs after this nested producer returns.
        let dependencies = [
            root.join("detcore-model/src"),
            root.join("detcore/src"),
            root.join("detcore-liteinst/src"),
            root.join("Cargo.toml"),
            root.join("Cargo.lock"),
            rv.join("reverie-liteinst-artifact/src/lib.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/selected_initializers.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/tls_sources.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/selected_initializers/view_site.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/selected_initializers/bootstrap_site.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/selected_initializers/bootstrap_descriptor.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/selected_initializers/bootstrap_role.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/selected_initializers/bootstrap_env_aux.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/selected_initializers/view_site/caller.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/selected_initializers/view_table.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/selected_initializers/terminal_observation.rs"),
            rv.join(
                "reverie-liteinst-artifact/src/private_static/selected_initializers/native_leaves.rs",
            ),
            rv.join("reverie-liteinst-artifact/tests/fixtures/musl_memset_member.rs"),
            rv.join("reverie-liteinst-artifact/tests/fixtures/musl_memset_source.txt"),
            rv.join("reverie-liteinst-artifact/tests/fixtures/musl_set_thread_area_member.rs"),
            rv.join("reverie-liteinst-artifact/tests/fixtures/musl_set_thread_area_source.txt"),
            rv.join("reverie-liteinst-artifact/tests/fixtures/musl_libc_common_map.txt"),
            rv.join("reverie-liteinst-artifact/tests/fixtures/musl_libc_common_member.rs"),
            rv.join("reverie-liteinst-artifact/src/private_static/optional-zero-a03.json"),
            rv.join(
                "reverie-liteinst-artifact/src/private_static/selected_initializers/ordinary_gate.rs",
            ),
            rv.join("reverie-liteinst-artifact/tests/fixtures/ordinary_preceding_gate_page.rs"),
            rv.join("reverie-liteinst-artifact/tests/fixtures/selected_init_v12.json"),
            rv.join("reverie-inguest/src"),
            rv.join("reverie/src/tool_configuration.rs"),
            rv.join("reverie/src/tool_process.rs"),
            rv.join("reverie/src/tool_outcome.rs"),
            rv.join("reverie-inguest/native_exec"),
            rv.join("reverie-liteinst/src"),
            rv.join("reverie-loader/src"),
            rv.join("reverie-rpc-transport/src"),
            rv.join("reverie-process/src"),
        ];
        let mut hints = String::new();
        for path in &dependencies {
            let path = text(path);
            assert!(
                !path.contains(['\n', '\r']),
                "native Cargo dependency hint has line breaks"
            );
            println!("cargo:rerun-if-changed={path}");
            hints.push_str(&path);
            hints.push('\n');
        }
        let hints_temporary = destination.join("native_exec_rerun_paths.txt");
        qualifier::write_new(&hints_temporary, hints.as_bytes()).unwrap();
        fs::rename(
            &hints_temporary,
            stage_root.join("native_exec_rerun_paths.txt"),
        )
        .unwrap();
        qualifier::write_new(&evidence.join("native-qualification.json"), &serde_json::to_vec_pretty(&serde_json::json!({
            "source_digest": source_digest, "compiled_sources": sources.record(), "proof_source": proof_source,
            "native_sources": source_files, "qualification": qualification,
            "bootstrap": bootstrap_identity, "runner": runner_identity, "runtime": runtime_identity,
            "gate_digest": gate_digest, "commands": runner.commands(), "executed_tests": 0,
        })).unwrap()).unwrap();
    }
}
