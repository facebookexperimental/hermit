#!/usr/bin/env -S rust-script --force
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Refuse an x86-64 binary that contains instructions above x86-64-v2.
//!
//! Hermit presents an x86-64-v2 CPU to its guests by default and must
//! itself still start on a real v2 host. A build tuned for its own host
//! (`-C target-cpu=native`, an x86-64-v3 `target-cpu`, or a C compiler's
//! `-march=native` in a build script — the default on CentOS 10
//! toolchains) can emit v3 instructions, which a v2 host answers with
//! SIGILL. This is the x86 counterpart of `scripts/check-no-sve.rs`,
//! with the same exit-status contract.
//!
//! The check reads `objdump -d` and classifies every instruction by
//! its encoded bytes, not by trusting the mnemonic, so an older
//! objdump printing an unknown form as `.byte` soup cannot hide a VEX
//! or EVEX instruction. Three classes:
//!
//! - **Above v2** (a failure): after any legacy prefixes and a REX
//!   byte, a first opcode byte of `C5`/`C4` is VEX (AVX, AVX2, FMA,
//!   BMI1/2, F16C forms) and `62` is EVEX (AVX-512); `0F 38 F0`/`F1`
//!   without an F2 prefix is MOVBE. As a backstop, a mnemonic
//!   beginning with `v` also counts: every VEX/EVEX mnemonic does,
//!   and the only legacy v-initial mnemonics, `verr`/`verw`, are
//!   exempted. (`F2 0F 38 F1` is CRC32 — SSE4.2, v2 — and is not
//!   flagged.)
//! - **BSF-alias encodings** (counted, not a failure): only
//!   `F3 0F BC` (TZCNT). On a CPU without BMI1 it decodes as
//!   `REP BSF`, which returns the same value as TZCNT for every
//!   nonzero input; only the zero-input result differs, and the
//!   compiler idioms that emit it (Rust core's `trailing_zeros`,
//!   glibc's string functions) compensate for exactly that case.
//!   It cannot SIGILL, so it is reported as a count for visibility
//!   and never fails the check. `F3 0F BD` (LZCNT) is *not* in this
//!   class: without LZCNT it executes as BSR, which returns the
//!   highest set bit's index rather than the leading-zero count on
//!   every nonzero input, so an LZCNT-only creep would silently
//!   miscompute on a v2 host instead of faulting. LZCNT is above
//!   v2. `F3 0F B8` (POPCNT) is v2 proper and is not counted
//!   either.
//! - **Reported** (counted per symbol, not a failure): legacy
//!   PCLMULQDQ (`66 0F 3A 44`) and AES-NI (`66 0F 38 DB`-`DF`,
//!   `66 0F 3A DF`), with a mnemonic backstop that names the six
//!   AES-NI mnemonics exactly, so Key Locker's `aes*kl` forms aren't
//!   counted as AES-NI. No psABI level includes them, so a CPU that
//!   implements exactly
//!   x86-64-v2 (Nehalem; QEMU's `x86-64-v2` model) can lack them
//!   and would SIGILL on an unconditional one. The fbsource build
//!   still enables PCLMULQDQ everywhere (its compat platform passes
//!   `-mpclmul` and `+pclmulqdq`), so these are printed with
//!   per-symbol counts and never change the exit status. They become
//!   failures once the build pins exactly x86-64-v2; at that point a
//!   runtime-dispatched kernel gets an exact allowlist entry. Their
//!   VEX and EVEX forms are above v2 already.
//!
//! A hit in code that only runs after a runtime feature check — the
//! AVX2 variants inside `memchr` or `aho-corasick`, reached through
//! `is_x86_feature_detected!("avx2")` — is still an above-v2 hit: a
//! scan cannot tell it from code that runs everywhere, and silently
//! passing a binary whose *unconditional* code crept to v3 is the
//! failure this script exists to prevent. Disposition known dispatch
//! code explicitly with `--allow-symbol <exact demangled symbol>`
//! (repeatable) or `--allow-symbol-file <path>` (one exact symbol
//! per line, `#` comments): hits inside an exactly named symbol
//! are tallied as allowlisted and do not fail. Matching is exact
//! on purpose — a substring entry would silently allowlist the
//! next symbol that happens to share it. The allowlist lives
//! where the check is wired in, reviewed like any other
//! exception; growing it is a visible act. `--hit-symbols` prints
//! the per-symbol counts the allowlist is maintained from.
//! Symbols are named as `objdump --demangle` prints them, so a name
//! depends on that objdump's binutils version. C++ names are
//! demangled by objdump alone, and binutils versions differ on some
//! of them: 2.35.2 leaves some decltype and template-expression names
//! mangled that 2.37 decodes, and prints some lambda-typed parameter
//! lists differently. Rust v0 names (`_R...`), which binutils before
//! 2.36 prints mangled, the script decodes itself. So an allowlist or
//! residual entry matches the same symbol only under the objdump the
//! list was made with: name it with `--objdump PATH` (the Buck scan
//! pins fbcode's binutils 2.37); each run prints that objdump's
//! version line to stderr, and a `--objdump` path that is not an
//! executable file is refused by name. A run that matches names
//! (an allowlist, or `--fail-owned` with its residual list and owned
//! prefixes) or prints them for list upkeep (`--hit-symbols`) also
//! refuses, exit 2, an objdump that is not GNU binutils 2.37 or
//! later: an older demangler moved 235 residual instructions to
//! unnamed on one CI host, because it left the C++ names the
//! residual list holds demangled still mangled. A v0 name the script cannot
//! decode stays as objdump printed it; each such name goes to stderr,
//! then the count of headers left mangled. An allowlist or residual
//! entry that is itself a mangled v0 name is refused by name:
//! ownership cannot be checked on a mangled name. AMD XOP/3DNow!
//! encodings are not classified; no supported toolchain emits them.
//!
//! Scope (owner rulings 6488/6489, 2026-11-15): this check is
//! NIGHTLY ONLY, never land-blocking. The zero-hit gate binds the
//! generic (OSS Cargo) build — what a user on an old machine
//! runs. The Buck-built binary is scanned in `--fail-owned`
//! mode: Hermit-owned Rust crates are compiled at x86-64-v2 and
//! must contribute zero hits, while non-owned code (the sysroot,
//! third-party Rust, and C/C++ objects the cxx toolchain builds)
//! must be named exactly in a separate residual file. A residual
//! entry is not a bare name: it is `<count> <exact symbol>`, the
//! per-symbol ceiling in `--hit-symbols` form. A named symbol
//! whose hit count grows past its ceiling fails by name. An
//! owned hit cannot be hidden by putting its name in that
//! residual file; ownership is checked before the residual list.
//! `--baseline-count` remains for legacy counted scans. A count
//! is a growth alarm only: it CANNOT detect swaps — one v3
//! instruction added and one removed, at equal count, passes
//! it. The precise parts of this gate are therefore the
//! exact-symbol dispatch allowlist, the per-symbol residual
//! ceilings, and the owned-prefix classification, not a
//! whole-binary number. Neither names nor ceilings carry a
//! build hash, so an unrelated rebuild does not churn them.
//! The exact-symbol allowlist shared by both scans is
//! `scripts/check-no-v3-allowlist.txt`; in words it covers
//! aho-corasick's Teddy AVX2 searchers, memchr's and chacha20's
//! AVX2 kernels, `core::arch` AVX intrinsic wrappers at
//! dispatched call sites (all reached only after runtime
//! feature detection), and
//! `hermit_xinuse_*` — the x86-64-v3 startup qualification probe
//! (`hermit-cli/src/xstate_probe/`), whose EVEX/AVX-512 arms are
//! reachable only after `cpu_profile_admission::check_host_cpuid`
//!   has verified every advertised v3 bit including OSXSAVE and
//!   `xstate_probe::check_xcr0` has required AVX (and, for the
//!   AVX-512 cases, every AVX-512 XCR0 component); the assembly
//!   branches on the same admission flags before any EVEX
//!   instruction. On a v2 host an explicit v3 run is refused by
//!   name before the probe starts, and default v2 runs never probe.
//!
//! Scheduling, stated plainly: the Buck-built scan is wired as a
//! nightly-scheduled target in fb-only/contract_checks. The
//! Cargo-built scan has NO validate-DAG node yet: adding the
//! super-profile (nightly super validate) node that runs this
//! script over the Cargo-built hermit is a follow-up, recorded
//! here so the claim is not mistaken for coverage that exists.
//! In fail-owned mode, a hit is owned when its demangled symbol
//! starts with an `--owned-prefix`, after stripping a leading
//! `<`, or names an owned type in its generic arguments; the
//! latter catches core/alloc/std instantiations compiled into
//! Hermit-owned callers. This is intentionally conservative.
//!
//! Usage: `scripts/check-no-v3.rs [--objdump PATH]
//! [--allow-symbol SYMBOL]... [--allow-symbol-file PATH]
//! [--residual-symbol-file PATH] [--owned-prefix PREFIX]...
//! [--fail-owned] [--baseline-count N] [--hit-symbols] BINARY...`
//!
//! Exit status:
//! - 0: no binary has an unnamed above-v2 instruction (in a
//!   legacy counted scan: its count is within
//!   `--baseline-count`; that flag cannot be combined with
//!   `--fail-owned`);
//! - 1: a binary exceeds that (its first hits are printed, with symbols);
//! - 2: bad arguments, an objdump refused by the demangler gate (not
//!   GNU binutils 2.37 or later, in a run that matches names), or
//!   objdump could not disassemble a binary, which says nothing
//!   either way.

#[path = "lib/rust_script_prelude.rs"]
mod rust_script_prelude;

use std::borrow::Cow;
use std::process::Command;
use std::process::ExitCode;

/// How many hits to print per binary.
const SHOWN: usize = 5;

/// The oldest GNU binutils whose `objdump --demangle` spells C++
/// names as the allowlist and residual list do: they were generated
/// with binutils 2.37's demangler.
const MIN_BINUTILS: (u32, u32) = (2, 37);

fn usage() -> ExitCode {
    eprintln!(
        "usage: scripts/check-no-v3.rs [--objdump PATH] [--allow-symbol SYMBOL]... \
         [--allow-symbol-file PATH] [--residual-symbol-file PATH] \
         [--owned-prefix PREFIX]... [--fail-owned] [--baseline-count N] \
         [--hit-symbols] BINARY..."
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    rust_script_prelude::init();
    let mut allow: Vec<String> = Vec::new();
    let mut residual: Vec<(String, usize)> = Vec::new();
    let mut owned_prefixes: Vec<String> = Vec::new();
    let mut binaries: Vec<String> = Vec::new();
    let mut baseline: Option<usize> = None;
    let mut fail_owned = false;
    let mut hit_symbols = false;
    let mut objdump = String::from("objdump");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--objdump" {
            match value_arg(&mut args, &arg) {
                Some(path) => objdump = path,
                None => return ExitCode::from(2),
            }
        } else if let Some(path) = arg.strip_prefix("--objdump=") {
            objdump = path.to_string();
        } else if arg == "--allow-symbol" {
            match value_arg(&mut args, &arg) {
                Some(symbol) => allow.push(symbol),
                None => return ExitCode::from(2),
            }
        } else if let Some(symbol) = arg.strip_prefix("--allow-symbol=") {
            allow.push(symbol.to_string());
        } else if arg == "--allow-symbol-file" {
            let Some(path) = value_arg(&mut args, &arg) else {
                return ExitCode::from(2);
            };
            match read_allowlist_file(&path) {
                Ok(symbols) => allow.extend(symbols),
                Err(message) => {
                    eprintln!("check-no-v3: {message}");
                    return ExitCode::from(2);
                }
            }
        } else if arg == "--residual-symbol-file" {
            let Some(path) = value_arg(&mut args, &arg) else {
                return ExitCode::from(2);
            };
            match read_residual_file(&path) {
                Ok(entries) => residual.extend(entries),
                Err(message) => {
                    eprintln!("check-no-v3: {message}");
                    return ExitCode::from(2);
                }
            }
        } else if let Some(path) = arg.strip_prefix("--residual-symbol-file=") {
            match read_residual_file(path) {
                Ok(entries) => residual.extend(entries),
                Err(message) => {
                    eprintln!("check-no-v3: {message}");
                    return ExitCode::from(2);
                }
            }
        } else if arg == "--owned-prefix" {
            match value_arg(&mut args, &arg) {
                Some(prefix) => owned_prefixes.push(prefix),
                None => return ExitCode::from(2),
            }
        } else if let Some(prefix) = arg.strip_prefix("--owned-prefix=") {
            owned_prefixes.push(prefix.to_string());
        } else if arg == "--fail-owned" {
            fail_owned = true;
        } else if arg == "--baseline-count" {
            let Some(value) = value_arg(&mut args, &arg) else {
                return ExitCode::from(2);
            };
            let Some(parsed) = parse_baseline(&value) else {
                eprintln!("check-no-v3: --baseline-count needs a count, got `{value}`");
                return ExitCode::from(2);
            };
            baseline = Some(parsed);
        } else if let Some(value) = arg.strip_prefix("--baseline-count=") {
            let Some(parsed) = parse_baseline(value) else {
                eprintln!("check-no-v3: --baseline-count needs a count, got `{value}`");
                return ExitCode::from(2);
            };
            baseline = Some(parsed);
        } else if arg == "--hit-symbols" {
            hit_symbols = true;
        } else if arg.starts_with("--") {
            eprintln!("check-no-v3: unknown flag `{arg}`");
            return usage();
        } else {
            binaries.push(arg);
        }
    }
    if binaries.is_empty() {
        return usage();
    }
    if fail_owned && owned_prefixes.is_empty() {
        eprintln!("check-no-v3: --fail-owned needs at least one --owned-prefix");
        return ExitCode::from(2);
    }
    if !residual.is_empty() && !fail_owned {
        eprintln!("check-no-v3: --residual-symbol-file needs --fail-owned");
        return ExitCode::from(2);
    }
    if !owned_prefixes.is_empty() && !fail_owned {
        eprintln!("check-no-v3: --owned-prefix needs --fail-owned");
        return ExitCode::from(2);
    }
    if let Err(message) = check_fail_owned_baseline(fail_owned, baseline) {
        eprintln!("check-no-v3: {message}");
        return ExitCode::from(2);
    }
    if let Err(message) = check_named_entries(&allow, &residual) {
        eprintln!("check-no-v3: {message}");
        return ExitCode::from(2);
    }
    if let Err(message) = check_objdump(&objdump) {
        eprintln!("check-no-v3: {message}");
        return ExitCode::from(2);
    }
    let version = match objdump_version(&objdump) {
        Ok(version) => {
            eprintln!("check-no-v3: objdump {objdump}: {version}");
            version
        }
        Err(message) => {
            eprintln!("check-no-v3: COULD NOT DETERMINE -- {message}");
            return ExitCode::from(2);
        }
    };
    // A run that matches or prints names reads C++ names exactly as
    // this objdump's demangler spells them: refuse one that cannot
    // spell them as the lists do. The residual list and owned
    // prefixes both need --fail-owned, so those three conditions
    // cover every name-matching run; a plain counted scan matches
    // no names and keeps working under any objdump.
    if fail_owned || hit_symbols || !allow.is_empty() {
        if let Err(message) = objdump_version_check(&version) {
            eprintln!("check-no-v3: {objdump}: {message}");
            return ExitCode::from(2);
        }
    }
    let allow: std::collections::BTreeSet<&str> = allow.iter().map(String::as_str).collect();
    let mut residual_map: std::collections::BTreeMap<&str, usize> = Default::default();
    for (symbol, ceiling) in &residual {
        if residual_map.insert(symbol.as_str(), *ceiling).is_some() {
            eprintln!("check-no-v3: duplicate residual entry for `{symbol}`");
            return ExitCode::from(2);
        }
    }
    let residual = residual_map;
    let owned_prefixes: Vec<&str> = owned_prefixes.iter().map(String::as_str).collect();
    let mut status = 0;
    for binary in &binaries {
        match scan(binary, &objdump) {
            Ok(report) => {
                for name in &report.undecoded_names {
                    eprintln!("check-no-v3: {binary}: undecoded Rust v0 name: {name}");
                }
                if report.undecoded > 0 {
                    eprintln!(
                        "check-no-v3: {binary}: {} Rust v0 symbol names stayed mangled; \
                         no allowlist entry can match them",
                        report.undecoded
                    );
                }
                if hit_symbols {
                    for (count, symbol) in hit_symbol_counts(&report) {
                        println!("{count} {symbol}");
                    }
                    continue;
                }
                print_reported(binary, &report);
                if fail_owned {
                    let classes = classify_hits(&report, &allow, &residual, &owned_prefixes);
                    let non_owned = classes.residual.len()
                        + classes.over_residual.len()
                        + classes.unnamed.len();
                    if fail_owned_pass(
                        classes.owned.len(),
                        classes.unnamed.len(),
                        classes.over_residual.len(),
                    ) {
                        println!(
                            "check-no-v3: {binary}: Hermit-owned code clean; \
                             {non_owned} non-owned instructions above x86-64-v2 \
                             ({} allowlisted, {} residual, {} tzcnt alias encodings)",
                            classes.allowed.len(),
                            classes.residual.len(),
                            report.alias
                        );
                    } else {
                        println!(
                            "check-no-v3: {binary}: FAILED -- {} Hermit-owned instructions \
                             above x86-64-v2, {} unnamed non-owned instructions, \
                             {} over-residual-ceiling instructions \
                             ({} allowlisted, {} residual, {} tzcnt alias encodings), first:",
                            classes.owned.len(),
                            classes.unnamed.len(),
                            classes.over_residual.len(),
                            classes.allowed.len(),
                            classes.residual.len(),
                            report.alias
                        );
                        for (symbol, actual, ceiling) in &classes.residual_overages {
                            println!("  over residual ceiling: {symbol}: {actual} > {ceiling}");
                        }
                        for line in classes
                            .owned
                            .iter()
                            .chain(classes.unnamed.iter())
                            .chain(classes.over_residual.iter())
                            .take(SHOWN)
                        {
                            println!("  {}", line.text);
                        }
                        status = status.max(1);
                    }
                    continue;
                }
                let (hits, allowed) = partition_hits(&report, &allow);
                if within_baseline(hits.len(), baseline) {
                    if baseline.is_none() {
                        println!(
                            "check-no-v3: {binary}: no instructions above x86-64-v2 \
                             ({} allowlisted, {} tzcnt alias encodings)",
                            allowed.len(),
                            report.alias
                        );
                    } else {
                        println!(
                            "check-no-v3: {binary}: {} instructions above x86-64-v2, \
                             within baseline {} \
                             ({} allowlisted, {} tzcnt alias encodings)",
                            hits.len(),
                            baseline.unwrap_or(0),
                            allowed.len(),
                            report.alias
                        );
                    }
                } else {
                    println!(
                        "check-no-v3: {binary}: FAILED -- {} instructions above x86-64-v2{} \
                         ({} allowlisted, {} tzcnt alias encodings), first:",
                        hits.len(),
                        baseline.map_or(String::new(), |b| format!(", baseline is {b}")),
                        allowed.len(),
                        report.alias
                    );
                    for line in hits.iter().take(SHOWN) {
                        println!("  {}", line.text);
                    }
                    status = status.max(1);
                }
            }
            Err(message) => {
                eprintln!("check-no-v3: {binary}: COULD NOT DETERMINE -- {message}");
                status = 2;
            }
        }
    }
    ExitCode::from(status)
}

fn value_arg<I: Iterator<Item = String>>(args: &mut I, flag: &str) -> Option<String> {
    let value = args.next();
    if value.is_none() {
        eprintln!("check-no-v3: {flag} needs a value");
    }
    value
}

fn parse_baseline(value: &str) -> Option<usize> {
    value.replace('_', "").parse().ok()
}

/// Whether `count` passes under `baseline` (no baseline: only zero).
fn within_baseline(count: usize, baseline: Option<usize>) -> bool {
    count <= baseline.unwrap_or(0)
}

/// The legacy aggregate baseline cannot be combined with
/// fail-owned mode: it would let unnamed hits pass in aggregate,
/// contradicting the owned-zero plus per-symbol-ceiling rule.
fn check_fail_owned_baseline(
    fail_owned: bool,
    baseline: Option<usize>,
) -> Result<(), &'static str> {
    if fail_owned && baseline.is_some() {
        Err("--baseline-count cannot be combined with --fail-owned")
    } else {
        Ok(())
    }
}

/// Refuse an allowlist or residual entry that is a mangled Rust v0
/// name (`_R...`), by name: ownership is classified on demangled
/// paths, so a mangled entry could name owned code unseen.
fn check_named_entries(allow: &[String], residual: &[(String, usize)]) -> Result<(), String> {
    let named = allow
        .iter()
        .map(|symbol| ("allowlist", symbol.as_str()))
        .chain(
            residual
                .iter()
                .map(|(symbol, _)| ("residual", symbol.as_str())),
        );
    for (kind, symbol) in named {
        if symbol.starts_with("_R") {
            return Err(format!(
                "{kind} entry `{symbol}` is a mangled Rust v0 name; \
                 ownership cannot be checked on it"
            ));
        }
    }
    Ok(())
}

/// An `--objdump` given as a path (it holds a `/`) must be an
/// executable regular file; it is refused by name otherwise. A bare
/// name is looked up on PATH when the scan runs.
fn check_objdump(objdump: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if !objdump.contains('/') {
        return Ok(());
    }
    match std::fs::metadata(objdump) {
        Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o111 != 0 => Ok(()),
        _ => Err(format!("--objdump {objdump}: not an executable file")),
    }
}

/// The first line of `<objdump> --version`, which names its binutils.
fn objdump_version(objdump: &str) -> Result<String, String> {
    let output = Command::new(objdump)
        .arg("--version")
        .output()
        .map_err(|error| format!("objdump {objdump} could not run: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "objdump {objdump} --version exited with {}",
            output.status
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string())
}

/// The binutils (major, minor) a GNU `objdump --version` first line
/// names, such as `GNU objdump (GNU Binutils) 2.37` or
/// `GNU objdump version 2.35.2-72.el9`; `None` for any other line,
/// LLVM's objdump included (its demangler spells `>>` where GNU's
/// spells `> >`).
fn objdump_binutils_version(first_line: &str) -> Option<(u32, u32)> {
    if !first_line.starts_with("GNU objdump ") {
        return None;
    }
    let version = first_line.split_whitespace().last()?;
    let mut numbers = version.split(|c: char| !c.is_ascii_digit());
    let major = numbers.next()?.parse().ok()?;
    let minor = numbers.next()?.parse().ok()?;
    Some((major, minor))
}

/// The demangler gate on an objdump's `--version` first line: GNU
/// binutils `MIN_BINUTILS` or later passes; anything else is refused
/// by name, since its demangler does not spell C++ names as the
/// allowlist and residual list do.
fn objdump_version_check(first_line: &str) -> Result<(), String> {
    let (want_major, want_minor) = MIN_BINUTILS;
    match objdump_binutils_version(first_line) {
        Some(version) if version >= MIN_BINUTILS => Ok(()),
        Some((major, minor)) => Err(format!(
            "objdump is GNU binutils {major}.{minor}, older than \
             {want_major}.{want_minor}: its demangler leaves some C++ names mangled \
             (std::swap<gflags::CommandLineFlagInfo>, for one), which the allowlist \
             and residual list name demangled; pass --objdump naming GNU binutils \
             {want_major}.{want_minor} or later"
        )),
        None => Err(format!(
            "objdump --version reads `{first_line}`, not GNU objdump: its demangler \
             does not spell C++ names as the allowlist and residual list do; pass \
             --objdump naming GNU binutils {want_major}.{want_minor} or later"
        )),
    }
}

/// The fail-owned verdict, stating the whole invariant in one
/// place: no owned hits, no unnamed hits, and no hits past a
/// per-symbol residual ceiling. (The aggregate baseline is
/// refused with --fail-owned before any scan; it is not part of
/// this predicate.)
fn fail_owned_pass(owned: usize, unnamed: usize, over_residual: usize) -> bool {
    owned == 0 && unnamed == 0 && over_residual == 0
}

/// The exact symbols of an allowlist file: one per line, blank
/// lines and `#` comments skipped, surrounding space trimmed.
fn read_allowlist_file(path: &str) -> Result<Vec<String>, String> {
    read_symbol_file(path, "allowlist file")
}

fn read_symbol_file(path: &str, kind: &str) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {kind} {path}: {error}"))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect())
}

/// The residual ceilings of a residual file: one
/// `<count> <exact symbol>` entry per line (the `--hit-symbols`
/// form), blank lines and `#` comments skipped. A bare symbol,
/// a missing count, or a duplicate symbol is refused: an entry
/// without a ceiling would let that symbol grow unseen.
fn read_residual_file(path: &str) -> Result<Vec<(String, usize)>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read residual symbol file {path}: {error}"))?;
    parse_residual_text(&text).map_err(|message| format!("residual symbol file {path}: {message}"))
}

fn parse_residual_text(text: &str) -> Result<Vec<(String, usize)>, String> {
    let mut entries: Vec<(String, usize)> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = Default::default();
    for (index, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((count, symbol)) = line.split_once(char::is_whitespace) else {
            return Err(format!(
                "line {}: expected \"<count> <symbol>\", got `{line}`",
                index + 1
            ));
        };
        let symbol = symbol.trim();
        let Some(ceiling) = parse_baseline(count) else {
            return Err(format!(
                "line {}: expected \"<count> <symbol>\", got `{line}`",
                index + 1
            ));
        };
        if symbol.is_empty() {
            return Err(format!(
                "line {}: expected \"<count> <symbol>\", got `{line}`",
                index + 1
            ));
        }
        if !seen.insert(symbol.to_string()) {
            return Err(format!(
                "line {}: duplicate residual entry for `{symbol}`",
                index + 1
            ));
        }
        entries.push((symbol.to_string(), ceiling));
    }
    Ok(entries)
}

/// Above-v2 hits per symbol, most first, for allowlist upkeep.
fn hit_symbol_counts(report: &Report) -> Vec<(usize, String)> {
    let mut by_symbol: std::collections::BTreeMap<&str, usize> = Default::default();
    for hit in &report.hits {
        *by_symbol.entry(hit.symbol.as_str()).or_default() += 1;
    }
    let mut counts: Vec<(usize, String)> = by_symbol
        .into_iter()
        .map(|(symbol, count)| {
            (
                count,
                if symbol.is_empty() {
                    "<no symbol>".to_string()
                } else {
                    symbol.to_string()
                },
            )
        })
        .collect();
    counts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    counts
}

/// A legacy-encoded instruction outside x86-64-v2 that the check
/// reports per symbol but never fails on (see the module docs).
#[derive(PartialEq, Eq, PartialOrd, Ord, Debug, Clone, Copy)]
enum Reported {
    Pclmulqdq,
    AesNi,
}

impl Reported {
    fn name(self) -> &'static str {
        match self {
            Reported::Pclmulqdq => "PCLMULQDQ",
            Reported::AesNi => "AES-NI",
        }
    }
}

/// Print the reported classes: their totals, then one
/// `reported <class>: <count> <symbol>` line per symbol and class.
/// The totals line is printed even when both counts are 0, so a
/// reader can tell "none found" from "not scanned". The reported
/// classes never change the exit status.
fn print_reported(binary: &str, report: &Report) {
    let mut by_symbol: std::collections::BTreeMap<(Reported, &str), usize> = Default::default();
    for (kind, symbol) in &report.reported {
        *by_symbol.entry((*kind, symbol.as_str())).or_default() += 1;
    }
    let symbols: std::collections::BTreeSet<&str> =
        by_symbol.keys().map(|(_, symbol)| *symbol).collect();
    let total = |want: Reported| {
        report
            .reported
            .iter()
            .filter(|(kind, _)| *kind == want)
            .count()
    };
    println!(
        "check-no-v3: {binary}: reported, not failing: {} PCLMULQDQ and {} AES-NI \
         instructions outside x86-64-v2 in {} symbols",
        total(Reported::Pclmulqdq),
        total(Reported::AesNi),
        symbols.len()
    );
    for ((kind, symbol), count) in &by_symbol {
        let symbol = if symbol.is_empty() {
            "<no symbol>"
        } else {
            *symbol
        };
        println!("  reported {}: {count} {symbol}", kind.name());
    }
}

/// One above-v2 hit: its disassembly line and the symbol it sits in
/// (empty when objdump shows none, e.g. a stripped binary).
struct Hit {
    symbol: String,
    text: String,
}

struct Report {
    hits: Vec<Hit>,
    alias: usize,
    /// Reported instructions (class and symbol); never hits.
    reported: Vec<(Reported, String)>,
    /// Rust v0 symbol names left mangled (see `header_symbol`).
    undecoded: usize,
    /// The distinct names of those headers, printed to stderr.
    undecoded_names: std::collections::BTreeSet<String>,
}

/// The hits outside the allowlist, then the allowlisted ones.
fn partition_hits<'r>(
    report: &'r Report,
    allow: &std::collections::BTreeSet<&str>,
) -> (Vec<&'r Hit>, Vec<&'r Hit>) {
    report
        .hits
        .iter()
        .partition(|hit| !allow.contains(hit.symbol.as_str()))
}

struct HitClasses<'r> {
    allowed: Vec<&'r Hit>,
    owned: Vec<&'r Hit>,
    residual: Vec<&'r Hit>,
    over_residual: Vec<&'r Hit>,
    residual_overages: Vec<(String, usize, usize)>,
    unnamed: Vec<&'r Hit>,
}

/// Classify a hit first by dispatched allowlist, then ownership,
/// then the exact residual ceilings. Ownership precedes residual
/// so a residual entry can never hide Hermit-owned code. A named
/// symbol's hits past its ceiling are over-residual and fail.
fn classify_hits<'r>(
    report: &'r Report,
    allow: &std::collections::BTreeSet<&str>,
    residual: &std::collections::BTreeMap<&str, usize>,
    owned_prefixes: &[&str],
) -> HitClasses<'r> {
    let (not_allowed, allowed) = partition_hits(report, allow);
    let (owned, non_owned): (Vec<&Hit>, Vec<&Hit>) = not_allowed
        .into_iter()
        .partition(|hit| is_owned_symbol(&hit.symbol, owned_prefixes));
    let mut residual_counts: std::collections::BTreeMap<&str, usize> = Default::default();
    for hit in &non_owned {
        if residual.contains_key(hit.symbol.as_str()) {
            *residual_counts.entry(hit.symbol.as_str()).or_default() += 1;
        }
    }
    let residual_overages: Vec<(String, usize, usize)> = residual_counts
        .iter()
        .filter_map(|(symbol, actual)| {
            let ceiling = residual[symbol];
            (*actual > ceiling).then(|| (symbol.to_string(), *actual, ceiling))
        })
        .collect();
    let mut residual_hits: Vec<&Hit> = Vec::new();
    let mut over_residual: Vec<&Hit> = Vec::new();
    let mut unnamed: Vec<&Hit> = Vec::new();
    let mut seen: std::collections::BTreeMap<&str, usize> = Default::default();
    for hit in non_owned {
        let Some(ceiling) = residual.get(hit.symbol.as_str()) else {
            unnamed.push(hit);
            continue;
        };
        let count = seen.entry(hit.symbol.as_str()).or_default();
        *count += 1;
        if *count <= *ceiling {
            residual_hits.push(hit);
        } else {
            over_residual.push(hit);
        }
    }
    HitClasses {
        allowed,
        owned,
        residual: residual_hits,
        over_residual,
        residual_overages,
        unnamed,
    }
}

/// Whether a demangled symbol names an owned crate at a path
/// boundary: directly, under an impl `<...>` head, or in a
/// generic argument (classifying a monomorphization compiled
/// into an owned caller as owned).
fn is_owned_symbol(symbol: &str, owned_prefixes: &[&str]) -> bool {
    let stripped = symbol.trim_start_matches('<');
    owned_prefixes.iter().any(|prefix| {
        stripped.starts_with(*prefix)
            || symbol.match_indices(*prefix).any(|(at, _)| {
                at == 0
                    || symbol
                        .as_bytes()
                        .get(at - 1)
                        .is_some_and(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
            })
    })
}

fn scan(binary: &str, objdump: &str) -> Result<Report, String> {
    let output = Command::new(objdump)
        .args(["-d", "--demangle", binary])
        .output()
        .map_err(|error| format!("objdump could not run: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "objdump exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(report_from_disassembly(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Classify every instruction of `objdump -d --demangle` output.
fn report_from_disassembly(text: &str) -> Report {
    let mut symbol = String::new();
    let mut report = Report {
        hits: Vec::new(),
        alias: 0,
        reported: Vec::new(),
        undecoded: 0,
        undecoded_names: Default::default(),
    };
    for line in text.lines() {
        if let Some(name) = symbol_header(line) {
            symbol = match header_symbol(name) {
                Some(symbol) => symbol,
                None => {
                    report.undecoded += 1;
                    report.undecoded_names.insert(name.to_string());
                    name.to_string()
                }
            };
            continue;
        }
        match classify(line) {
            Class::AboveV2 => report.hits.push(Hit {
                symbol: symbol.clone(),
                text: format!("{symbol} {}", line.trim()),
            }),
            Class::Alias => report.alias += 1,
            Class::Reported(kind) => report.reported.push((kind, symbol.clone())),
            Class::Clean => {}
        }
    }
    report
}

/// The symbol a header names, as a v0-aware objdump prints it:
/// `None` for a Rust v0 name (`_R...`) that `demangle_v0` cannot
/// decode. Every other name is kept as objdump printed it.
fn header_symbol(name: &str) -> Option<String> {
    if !name.starts_with("_R") {
        return Some(name.to_string());
    }
    demangle_v0(name)
}

/// Demangle a Rust v0 symbol name (`_R...`) the way binutils 2.36
/// and later print it with `objdump --demangle`: no crate
/// disambiguator hashes, no type suffix on const generic values,
/// and any `.suffix` (`.llvm.N`, `.cold`) dropped. `None` for a
/// name that is not v0 or uses a form decoded here only partly:
/// Punycode that does not decode, a Punycode ABI name (binutils
/// refuses it too), consts other than integers, bool, char and the
/// placeholder `_`, unsigned integer consts of more than 16 hex digits
/// and char consts of more than 8 (binutils leaves the char consts
/// mangled too), more than 200 levels of nesting (binutils allows
/// about 1024), and names whose demangling exceeds
/// `MAX_DEMANGLED_BYTES` or `MAX_DEMANGLE_STEPS`.
fn demangle_v0(symbol: &str) -> Option<String> {
    let mangled = symbol.strip_prefix("_R")?;
    let mangled = mangled.split('.').next().unwrap_or(mangled);
    let sym = mangled.as_bytes();
    // A leading decimal is an encoding version other than v0.
    if sym.first()?.is_ascii_digit()
        || !sym
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
    {
        return None;
    }
    let mut demangler = V0 {
        sym,
        at: 0,
        out: String::new(),
        depth: 0,
        steps: 0,
        bound: 0,
    };
    demangler.path(true)?;
    if demangler.at < sym.len() {
        // The instantiating crate, which objdump does not print.
        demangler.skip(|d| d.path(false))?;
    }
    (demangler.at == sym.len() && demangler.out.len() <= MAX_DEMANGLED_BYTES)
        .then_some(demangler.out)
}

/// Demangling gives `None` when the output passes this many bytes:
/// checked at each nested parse step and once more at the end.
/// Backrefs let a short name expand exponentially: a chain of
/// tuples whose two elements both refer back to the previous tuple
/// doubles the output at each link. Real symbols stay far below.
const MAX_DEMANGLED_BYTES: usize = 1 << 20;

/// Demangling gives `None` after this many nested parse steps, which
/// bounds the number of steps even where a step prints nothing (as in
/// a skipped impl path, which is parsed and then discarded). Each
/// step does work proportional to at most the symbol's length.
const MAX_DEMANGLE_STEPS: u32 = 1 << 20;

/// A v0 demangler over the bytes after `_R`, following the v0
/// grammar of the Rust symbol-mangling RFC (2603). Every method
/// returns `None` on input it does not decode.
struct V0<'a> {
    sym: &'a [u8],
    at: usize,
    out: String,
    /// Nesting depth, bounded so that recursion stays shallow. The
    /// depth bound does not bound the work: see `steps`.
    depth: u32,
    /// Nested parse steps so far, bounded by `MAX_DEMANGLE_STEPS`;
    /// every recursion, backrefs included, goes through `nest`.
    steps: u32,
    /// Lifetimes bound by the enclosing `for<...>` binders.
    bound: u64,
}

impl<'a> V0<'a> {
    fn peek(&self) -> Option<u8> {
        self.sym.get(self.at).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.at += 1;
        Some(byte)
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        if found {
            self.at += 1;
        }
        found
    }

    fn nest(&mut self, f: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        if self.depth >= 200
            || self.steps >= MAX_DEMANGLE_STEPS
            || self.out.len() > MAX_DEMANGLED_BYTES
        {
            return None;
        }
        self.steps += 1;
        self.depth += 1;
        let result = f(self);
        self.depth -= 1;
        result
    }

    /// Parse with `f` but discard what it prints.
    fn skip(&mut self, f: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        let printed = self.out.len();
        f(self)?;
        self.out.truncate(printed);
        Some(())
    }

    /// `_` is 0; otherwise base-62 digits then `_`, one more than
    /// their value.
    fn base62(&mut self) -> Option<u64> {
        if self.eat(b'_') {
            return Some(0);
        }
        let mut value: u64 = 0;
        loop {
            let digit = match self.bump()? {
                byte @ b'0'..=b'9' => byte - b'0',
                byte @ b'a'..=b'z' => byte - b'a' + 10,
                byte @ b'A'..=b'Z' => byte - b'A' + 36,
                b'_' => return value.checked_add(1),
                _ => return None,
            };
            value = value.checked_mul(62)?.checked_add(u64::from(digit))?;
        }
    }

    /// An optional `tag` base-62 number: 0 when absent, else one
    /// more than its value.
    fn tagged_base62(&mut self, tag: u8) -> Option<u64> {
        if self.eat(tag) {
            self.base62()?.checked_add(1)
        } else {
            Some(0)
        }
    }

    fn decimal(&mut self) -> Option<usize> {
        let start = self.at;
        if self.eat(b'0') {
            return Some(0);
        }
        while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
            self.at += 1;
        }
        let sym = self.sym;
        std::str::from_utf8(&sym[start..self.at]).ok()?.parse().ok()
    }

    /// An undisambiguated identifier: an optional `u` (Punycode), the
    /// length, an optional `_` separator, then the bytes. A Punycode
    /// identifier is decoded to the Unicode name binutils prints.
    fn ident(&mut self) -> Option<Cow<'a, str>> {
        let punycode = self.eat(b'u');
        let len = self.decimal()?;
        self.eat(b'_');
        let end = self.at.checked_add(len)?;
        let sym = self.sym;
        let bytes = sym.get(self.at..end)?;
        self.at = end;
        let text = std::str::from_utf8(bytes).ok()?;
        if punycode {
            decode_punycode(text).map(Cow::Owned)
        } else {
            Some(Cow::Borrowed(text))
        }
    }

    /// Run `f` at an earlier position (`B` already eaten), then
    /// resume after the backref.
    fn backref(&mut self, f: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        let start = self.at - 1;
        let target = usize::try_from(self.base62()?).ok()?;
        if target >= start {
            return None;
        }
        let resume = self.at;
        self.at = target;
        self.nest(f)?;
        self.at = resume;
        Some(())
    }

    /// Print `item`s until `E`, separated by `separator`.
    fn list(
        &mut self,
        separator: &str,
        mut item: impl FnMut(&mut Self) -> Option<()>,
    ) -> Option<usize> {
        let mut count = 0;
        while !self.eat(b'E') {
            if count > 0 {
                self.out.push_str(separator);
            }
            item(self)?;
            count += 1;
        }
        Some(count)
    }

    /// A path; `in_value` paths spell generic arguments `::<...>`.
    fn path(&mut self, in_value: bool) -> Option<()> {
        self.nest(|d| {
            let tag = d.bump()?;
            match tag {
                b'C' => {
                    d.tagged_base62(b's')?;
                    let name = d.ident()?;
                    d.out.push_str(&name);
                }
                b'N' => {
                    let namespace = d.bump()?;
                    if !namespace.is_ascii_alphabetic() {
                        return None;
                    }
                    d.path(in_value)?;
                    let disambiguator = d.tagged_base62(b's')?;
                    let name = d.ident()?;
                    if namespace.is_ascii_uppercase() {
                        d.out.push_str("::{");
                        match namespace {
                            b'C' => d.out.push_str("closure"),
                            b'S' => d.out.push_str("shim"),
                            other => d.out.push(char::from(other)),
                        }
                        if !name.is_empty() {
                            d.out.push(':');
                            d.out.push_str(&name);
                        }
                        d.out.push_str(&format!("#{disambiguator}}}"));
                    } else if !name.is_empty() {
                        d.out.push_str("::");
                        d.out.push_str(&name);
                    }
                }
                b'M' | b'X' | b'Y' => {
                    if tag != b'Y' {
                        // The impl's own path, which is not printed.
                        d.tagged_base62(b's')?;
                        d.skip(|d| d.path(false))?;
                    }
                    d.out.push('<');
                    d.ty()?;
                    if tag != b'M' {
                        d.out.push_str(" as ");
                        d.path(false)?;
                    }
                    d.out.push('>');
                }
                b'I' => {
                    d.path(in_value)?;
                    if in_value {
                        d.out.push_str("::");
                    }
                    d.out.push('<');
                    d.list(", ", |d| d.generic_arg())?;
                    d.out.push('>');
                }
                b'B' => d.backref(|d| d.path(in_value))?,
                _ => return None,
            }
            Some(())
        })
    }

    fn generic_arg(&mut self) -> Option<()> {
        if self.eat(b'L') {
            let lifetime = self.base62()?;
            self.lifetime(lifetime)
        } else if self.eat(b'K') {
            self.konst()
        } else {
            self.ty()
        }
    }

    /// Lifetime 0 is erased (`'_`); the rest count back through the
    /// enclosing binders, named `'a`, `'b`, ...
    fn lifetime(&mut self, index: u64) -> Option<()> {
        if index == 0 {
            self.out.push_str("'_");
            return Some(());
        }
        let depth = self.bound.checked_sub(index)?;
        match u8::try_from(depth) {
            Ok(depth) if depth < 26 => {
                self.out.push('\'');
                self.out.push(char::from(b'a' + depth));
            }
            _ => self.out.push_str(&format!("'_{depth}")),
        }
        Some(())
    }

    /// An optional `for<...>` binder (`G`), then `f` inside it.
    fn binder(&mut self, f: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        let count = self.tagged_base62(b'G')?;
        if count > 64 {
            return None;
        }
        if count > 0 {
            self.out.push_str("for<");
            for i in 0..count {
                if i > 0 {
                    self.out.push_str(", ");
                }
                self.bound += 1;
                self.lifetime(1)?;
            }
            self.out.push_str("> ");
        }
        let result = f(self);
        self.bound -= count;
        result
    }

    fn ty(&mut self) -> Option<()> {
        self.nest(|d| {
            let tag = d.bump()?;
            if let Some(name) = basic_type(tag) {
                d.out.push_str(name);
                return Some(());
            }
            match tag {
                b'R' | b'Q' => {
                    d.out.push('&');
                    if d.eat(b'L') {
                        let lifetime = d.base62()?;
                        if lifetime != 0 {
                            d.lifetime(lifetime)?;
                            d.out.push(' ');
                        }
                    }
                    if tag == b'Q' {
                        d.out.push_str("mut ");
                    }
                    d.ty()?;
                }
                b'P' => {
                    d.out.push_str("*const ");
                    d.ty()?;
                }
                b'O' => {
                    d.out.push_str("*mut ");
                    d.ty()?;
                }
                b'A' => {
                    d.out.push('[');
                    d.ty()?;
                    d.out.push_str("; ");
                    d.konst()?;
                    d.out.push(']');
                }
                b'S' => {
                    d.out.push('[');
                    d.ty()?;
                    d.out.push(']');
                }
                b'T' => {
                    d.out.push('(');
                    if d.list(", ", |d| d.ty())? == 1 {
                        d.out.push(',');
                    }
                    d.out.push(')');
                }
                b'F' => d.binder(|d| d.fn_sig())?,
                b'D' => {
                    d.out.push_str("dyn ");
                    d.binder(|d| d.list(" + ", |d| d.dyn_trait()).map(|_| ()))?;
                    if !d.eat(b'L') {
                        return None;
                    }
                    let lifetime = d.base62()?;
                    if lifetime != 0 {
                        d.out.push_str(" + ");
                        d.lifetime(lifetime)?;
                    }
                }
                b'B' => d.backref(|d| d.ty())?,
                _ => {
                    d.at -= 1;
                    d.path(false)?;
                }
            }
            Some(())
        })
    }

    fn fn_sig(&mut self) -> Option<()> {
        let is_unsafe = self.eat(b'U');
        let abi = if !self.eat(b'K') {
            None
        } else if self.eat(b'C') {
            Some("C".to_string())
        } else if self.peek() == Some(b'u') {
            // binutils refuses a Punycode ABI name (rust-demangle.c, lines 961-975).
            return None;
        } else {
            Some(self.ident()?.replace('_', "-"))
        };
        if is_unsafe {
            self.out.push_str("unsafe ");
        }
        if let Some(abi) = abi {
            self.out.push_str(&format!("extern \"{abi}\" "));
        }
        self.out.push_str("fn(");
        self.list(", ", |d| d.ty())?;
        self.out.push(')');
        if !self.eat(b'u') {
            self.out.push_str(" -> ");
            self.ty()?;
        }
        Some(())
    }

    /// One trait of a `dyn` type, with its associated-type bindings.
    fn dyn_trait(&mut self) -> Option<()> {
        let mut open = self.path_maybe_open_generics()?;
        while self.eat(b'p') {
            self.out.push_str(if open { ", " } else { "<" });
            open = true;
            let name = self.ident()?;
            self.out.push_str(&name);
            self.out.push_str(" = ");
            self.ty()?;
        }
        if open {
            self.out.push('>');
        }
        Some(())
    }

    /// A path whose generic arguments stay open for bindings: true
    /// when a `<` was printed and is still unclosed.
    fn path_maybe_open_generics(&mut self) -> Option<bool> {
        if self.eat(b'B') {
            let mut open = false;
            self.backref(|d| {
                open = d.path_maybe_open_generics()?;
                Some(())
            })?;
            Some(open)
        } else if self.eat(b'I') {
            self.path(false)?;
            self.out.push('<');
            self.list(", ", |d| d.generic_arg())?;
            Some(true)
        } else {
            self.path(false)?;
            Some(false)
        }
    }

    /// A const generic value: integers as binutils prints them (see
    /// `const_uint`), bool, char escaped as binutils escapes it, and
    /// the placeholder `_`. Other const kinds, unsigned integers of
    /// more than 16 hex digits, and chars of more than 8 are not
    /// decoded.
    fn konst(&mut self) -> Option<()> {
        if self.eat(b'B') {
            return self.backref(|d| d.konst());
        }
        match self.bump()? {
            b'p' => self.out.push('_'),
            b'h' | b't' | b'm' | b'y' | b'o' | b'j' => self.const_uint(false)?,
            b'a' | b's' | b'l' | b'x' | b'n' | b'i' => {
                let negative = self.eat(b'n');
                if negative {
                    self.out.push('-');
                }
                self.const_uint(true)?;
            }
            b'b' => match self.hex_nibbles()? {
                "0" => self.out.push_str("false"),
                "1" => self.out.push_str("true"),
                _ => return None,
            },
            b'c' => {
                // binutils refuses a char of more than 8 hex digits,
                // leading zeros included.
                let nibbles = self.hex_nibbles()?;
                if nibbles.len() > 8 {
                    return None;
                }
                let code = u32::from_str_radix(nibbles, 16).ok()?;
                self.out.push('\'');
                push_escaped_char(&mut self.out, code);
                self.out.push('\'');
            }
            _ => return None,
        }
        Some(())
    }

    /// Lowercase hex nibbles up to `_`; at least one.
    fn hex_nibbles(&mut self) -> Option<&'a str> {
        let start = self.at;
        while self
            .peek()
            .is_some_and(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            self.at += 1;
        }
        let sym = self.sym;
        let nibbles = std::str::from_utf8(&sym[start..self.at]).ok()?;
        (!nibbles.is_empty() && self.eat(b'_')).then_some(nibbles)
    }

    /// An integer const's digits as binutils 2.37 prints them: at
    /// most 16 hex nibbles as a decimal value; more as binutils'
    /// altered hex form, `0x`, the nibbles without the first one, and
    /// `_`, after the `-` of a negative value. That form is on record
    /// only for signed values (40 real zerocopy `i128` symbols, 37
    /// positive and 3 negative, captured from the pinned objdump), so
    /// `long_form_on_record` is true only for signed ones; an unsigned
    /// integer of more than 16 nibbles is not decoded.
    fn const_uint(&mut self, long_form_on_record: bool) -> Option<()> {
        let nibbles = self.hex_nibbles()?;
        if nibbles.len() > 16 {
            if !long_form_on_record {
                return None;
            }
            self.out.push_str("0x");
            self.out.push_str(nibbles.get(1..)?);
            self.out.push('_');
        } else {
            let value = u64::from_str_radix(nibbles, 16).ok()?;
            self.out.push_str(&value.to_string());
        }
        Some(())
    }
}

/// A char const's code point as binutils 2.37 prints it between the
/// quotes: `\t`, `\r` and `\n` escaped, `!` through `}` as
/// themselves (the quote and backslash included), and every other
/// value, invalid ones included, as `\u{hex}`.
fn push_escaped_char(out: &mut String, code: u32) {
    match code {
        0x09 => out.push_str("\\t"),
        0x0d => out.push_str("\\r"),
        0x0a => out.push_str("\\n"),
        0x21..=0x7d => out.extend(char::from_u32(code)),
        _ => out.push_str(&format!("\\u{{{code:x}}}")),
    }
}

/// A v0 Punycode identifier's bytes decoded to its Unicode name:
/// RFC 3492's bootstring decoding (base 36, tmin 1, tmax 26, skew
/// 38, damp 700, initial bias 72, initial code point 128), with v0's
/// `_` in place of `-` as the delimiter. The basic code points are
/// the ASCII bytes before the last `_` (none without one); the rest
/// are lowercase delta digits. Anything else, an overflow, or a code
/// point that is not a char gives `None`, so the name stays as
/// objdump printed it and is counted as undecoded.
fn decode_punycode(encoded: &str) -> Option<String> {
    const BASE: u32 = 36;
    const TMIN: u32 = 1;
    const TMAX: u32 = 26;
    let (basic, deltas) = match encoded.rfind('_') {
        Some(at) => (&encoded[..at], &encoded[at + 1..]),
        None => ("", encoded),
    };
    if !basic.is_ascii() || deltas.is_empty() {
        return None;
    }
    let mut out: Vec<char> = basic.chars().collect();
    let (mut code, mut index, mut bias) = (128u32, 0u32, 72u32);
    let mut digits = deltas.bytes();
    let mut next = digits.next();
    while next.is_some() {
        let old_index = index;
        let mut weight = 1u32;
        let mut k = BASE;
        loop {
            let digit = match next? {
                byte @ b'a'..=b'z' => u32::from(byte - b'a'),
                byte @ b'0'..=b'9' => u32::from(byte - b'0') + 26,
                _ => return None,
            };
            next = digits.next();
            index = index.checked_add(digit.checked_mul(weight)?)?;
            let threshold = if k <= bias {
                TMIN
            } else if k >= bias + TMAX {
                TMAX
            } else {
                k - bias
            };
            if digit < threshold {
                break;
            }
            weight = weight.checked_mul(BASE - threshold)?;
            k = k.checked_add(BASE)?;
        }
        let points = u32::try_from(out.len()).ok()?.checked_add(1)?;
        bias = punycode_adapt(index - old_index, points, old_index == 0);
        code = code.checked_add(index / points)?;
        index %= points;
        out.insert(usize::try_from(index).ok()?, char::from_u32(code)?);
        index += 1;
    }
    Some(out.into_iter().collect())
}

/// RFC 3492's bias adaptation.
fn punycode_adapt(delta: u32, points: u32, first: bool) -> u32 {
    const BASE: u32 = 36;
    const TMIN: u32 = 1;
    const TMAX: u32 = 26;
    let mut delta = delta / if first { 700 } else { 2 };
    delta += delta / points;
    let mut k = 0;
    while delta > ((BASE - TMIN) * TMAX) / 2 {
        delta /= BASE - TMIN;
        k += BASE;
    }
    k + (BASE - TMIN + 1) * delta / (delta + 38)
}

/// The basic types of the v0 grammar.
fn basic_type(tag: u8) -> Option<&'static str> {
    Some(match tag {
        b'a' => "i8",
        b'b' => "bool",
        b'c' => "char",
        b'd' => "f64",
        b'e' => "str",
        b'f' => "f32",
        b'h' => "u8",
        b'i' => "isize",
        b'j' => "usize",
        b'l' => "i32",
        b'm' => "u32",
        b'n' => "i128",
        b'o' => "u128",
        b'p' => "_",
        b's' => "i16",
        b't' => "u16",
        b'u' => "()",
        b'v' => "...",
        b'x' => "i64",
        b'y' => "u64",
        b'z' => "!",
        _ => return None,
    })
}

/// `0000000000401000 <main>:` → `main`.
fn symbol_header(line: &str) -> Option<&str> {
    let line = line.trim_end();
    let (_, rest) = line.split_once(" <")?;
    let name = rest.strip_suffix(">:")?;
    if line
        .split_whitespace()
        .next()
        .is_some_and(|addr| !addr.is_empty() && addr.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        Some(name)
    } else {
        None
    }
}

#[derive(PartialEq, Debug)]
enum Class {
    AboveV2,
    Alias,
    Reported(Reported),
    Clean,
}

/// Classify one objdump line (`  401000:\tc5 f8 77   \tvzeroupper`).
fn classify(line: &str) -> Class {
    let Some((bytes, text)) = instruction(line) else {
        return Class::Clean;
    };
    // The alias encodings never carry a VEX/EVEX form, so checking
    // them first cannot mask an above-v2 instruction.
    if is_alias_encoding(&bytes) || is_alias_mnemonic(text) {
        return Class::Alias;
    }
    if encoding_above_v2(&bytes) || mnemonic_above_v2(text) {
        return Class::AboveV2;
    }
    // Checked after above-v2, so a VEX or EVEX form is never reported.
    if let Some(kind) = reported_encoding(&bytes).or_else(|| reported_mnemonic(text)) {
        return Class::Reported(kind);
    }
    Class::Clean
}

/// One objdump instruction line: the encoded bytes and the mnemonic
/// text; `None` for any other line. Bytes of an instruction too long
/// for one line continue on following lines with no mnemonic; those
/// are dropped, as the first line already classified the instruction.
fn instruction(line: &str) -> Option<(Vec<u8>, &str)> {
    let (address, rest) = line.split_once(':')?;
    let address = address.trim();
    if address.is_empty() || !address.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = Vec::new();
    let mut text = rest;
    for token in rest.split_whitespace() {
        if token.len() == 2 && token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bytes.push(u8::from_str_radix(token, 16).ok()?);
            text = &text[text.find(token)? + token.len()..];
        } else {
            break;
        }
    }
    if bytes.is_empty() {
        return None;
    }
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some((bytes, text))
}

/// Split encoded bytes into (saw F2, saw F3, opcode start), skipping
/// legacy prefixes and at most one REX byte.
fn opcode_start(bytes: &[u8]) -> (bool, bool, usize) {
    let mut at = 0;
    let (mut f2, mut f3) = (false, false);
    while at < bytes.len() {
        match bytes[at] {
            0xf0 | 0x2e | 0x36 | 0x3e | 0x26 | 0x64 | 0x65 | 0x66 | 0x67 => at += 1,
            0xf2 => {
                f2 = true;
                at += 1;
            }
            0xf3 => {
                f3 = true;
                at += 1;
            }
            0x40..=0x4f => {
                at += 1; // REX: opcode proper follows.
                break;
            }
            _ => break,
        }
    }
    (f2, f3, at)
}

/// `F3 0F BC` only (TZCNT, executing as BSF without BMI1; equal on
/// every nonzero input). `F3 0F BD` (LZCNT) is not an alias: as BSR
/// it returns a different value on every nonzero input.
fn is_alias_encoding(bytes: &[u8]) -> bool {
    let (_, f3, at) = opcode_start(bytes);
    f3 && bytes.get(at) == Some(&0x0f) && bytes.get(at + 1) == Some(&0xbc)
}

fn is_alias_mnemonic(text: &str) -> bool {
    let Some(mnemonic) = text.split_whitespace().next() else {
        return false;
    };
    mnemonic.starts_with("tzcnt")
}

/// Whether the encoded instruction exceeds x86-64-v2, by the byte
/// rules in the module documentation.
fn encoding_above_v2(bytes: &[u8]) -> bool {
    let (f2, f3, at) = opcode_start(bytes);
    let opcode = &bytes[at.min(bytes.len())..];
    match opcode.first() {
        Some(0xc4) | Some(0xc5) => true, // VEX
        Some(0x62) => true,              // EVEX
        Some(0x0f) => {
            // MOVBE 0F 38 F0/F1; CRC32 carries F2 and is v2.
            // LZCNT F3 0F BD; without F3 it is BSR, and F3 0F BC
            // (TZCNT) is the alias class above.
            (opcode.get(1) == Some(&0x38)
                && !f2
                && matches!(opcode.get(2), Some(0xf0) | Some(0xf1)))
                || (f3 && opcode.get(1) == Some(&0xbd))
        }
        _ => false,
    }
}

/// Whether objdump's mnemonic alone marks an above-v2 instruction.
fn mnemonic_above_v2(text: &str) -> bool {
    let Some(mnemonic) = text.split_whitespace().next() else {
        return false;
    };
    let mnemonic = mnemonic.trim_end_matches(|c: char| !c.is_ascii_alphabetic());
    if mnemonic.starts_with("movbe") || mnemonic.starts_with("lzcnt") {
        return true;
    }
    mnemonic.starts_with('v') && !mnemonic.starts_with("verr") && !mnemonic.starts_with("verw")
}

/// Legacy PCLMULQDQ (`66 0F 3A 44`) and AES-NI (`66 0F 38 DB`-`DF`,
/// `66 0F 3A DF`): the mandatory `66` prefix, then the opcode. Their
/// VEX and EVEX forms are above v2 and classified before this.
fn reported_encoding(bytes: &[u8]) -> Option<Reported> {
    let (_, _, at) = opcode_start(bytes);
    if !bytes[..at].contains(&0x66) {
        return None;
    }
    match bytes.get(at..at + 3)? {
        [0x0f, 0x3a, 0x44] => Some(Reported::Pclmulqdq),
        [0x0f, 0x38, 0xdb..=0xdf] | [0x0f, 0x3a, 0xdf] => Some(Reported::AesNi),
        _ => None,
    }
}

/// The mnemonic backstop for the reported classes. AES-NI is the six
/// mnemonics below and no more: a bare `aes` prefix also catches Key
/// Locker (`aesenc128kl`, `aesencwide128kl` and their kin, `F3 0F 38`
/// with no `66`), which is a different extension and would skew the
/// per-symbol report if it landed in this class.
fn reported_mnemonic(text: &str) -> Option<Reported> {
    let mnemonic = text.split_whitespace().next()?;
    if mnemonic.starts_with("pclmul") {
        Some(Reported::Pclmulqdq)
    } else if matches!(
        mnemonic,
        "aesenc" | "aesenclast" | "aesdec" | "aesdeclast" | "aesimc" | "aeskeygenassist"
    ) {
        Some(Reported::AesNi)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn above_v2_instructions_are_found() {
        for line in [
            "  401000:\tc5 f8 77             \tvzeroupper",
            "  401003:\tc5 fc 58 c0          \tvaddps %ymm0,%ymm0,%ymm0",
            "  401007:\tc4 e2 6d f5 c0       \tpdep %rax,%rax,%rax",
            "  40100c:\t62 f1 7c 48 58 c0    \tvaddps %zmm0,%zmm0,%zmm0",
            "  401012:\t0f 38 f0 00          \tmovbe (%rax),%eax",
            // LZCNT is not a BSR alias: BSR returns the index, not the count.
            "  401016:\tf3 48 0f bd c0       \tlzcnt %rax,%rax",
            // An objdump too old for the mnemonic: bytes still classify.
            "  40101f:\tc5 fc 58 c0          \t.byte 0xc5,0xfc,0x58,0xc0",
        ] {
            assert_eq!(classify(line), Class::AboveV2, "missed: {line}");
        }
    }

    #[test]
    fn alias_encodings_are_counted_not_failed() {
        {
            let line = "  40101b:\tf3 0f bc c0          \ttzcnt %eax,%eax";
            assert_eq!(classify(line), Class::Alias, "misclassified: {line}");
        }
    }

    #[test]
    fn pclmulqdq_and_aes_ni_are_reported_not_failed() {
        for (line, kind) in [
            (
                "  401020:\t66 0f 3a 44 c1 00    \tpclmullqlqdq $0x0,%xmm1,%xmm0",
                Reported::Pclmulqdq,
            ),
            (
                "  401026:\t66 41 0f 3a 44 c0 11 \tpclmulhqhqdq $0x11,%xmm8,%xmm0",
                Reported::Pclmulqdq,
            ),
            (
                "  40102d:\t66 0f 38 dc c1       \taesenc %xmm1,%xmm0",
                Reported::AesNi,
            ),
            (
                "  401032:\t66 0f 38 dd c1       \taesenclast %xmm1,%xmm0",
                Reported::AesNi,
            ),
            (
                "  401037:\t66 0f 38 de c1       \taesdec %xmm1,%xmm0",
                Reported::AesNi,
            ),
            (
                "  40103c:\t66 0f 38 df c1       \taesdeclast %xmm1,%xmm0",
                Reported::AesNi,
            ),
            (
                "  401041:\t66 0f 38 db c1       \taesimc %xmm1,%xmm0",
                Reported::AesNi,
            ),
            (
                "  401046:\t66 0f 3a df c1 01    \taeskeygenassist $0x1,%xmm1,%xmm0",
                Reported::AesNi,
            ),
            // An objdump too old for the mnemonic: bytes still classify.
            (
                "  40104c:\t66 0f 3a 44 c1 00    \t.byte 0x66,0xf,0x3a,0x44,0xc1,0x0",
                Reported::Pclmulqdq,
            ),
        ] {
            assert_eq!(
                classify(line),
                Class::Reported(kind),
                "misclassified: {line}"
            );
        }
        // Their VEX forms stay above v2, a failure, as before.
        for line in [
            "  401052:\tc4 e3 79 44 c1 00    \tvpclmullqlqdq $0x0,%xmm1,%xmm0,%xmm0",
            "  401058:\tc4 e2 79 dc c1       \tvaesenc %xmm1,%xmm0,%xmm0",
        ] {
            assert_eq!(classify(line), Class::AboveV2, "missed: {line}");
        }
    }

    #[test]
    fn vex_and_evex_forms_never_take_the_reported_backstop() {
        // A pclmul or aes mnemonic on VEX or EVEX bytes (an objdump that
        // prints the legacy name) is still above v2, never Reported.
        for line in [
            "  401060:\tc4 e3 79 44 c1 00    \tpclmullqlqdq $0x0,%xmm1,%xmm0",
            "  401066:\tc4 e3 7d 44 c1 00    \tpclmulqdq $0x0,%ymm1,%ymm0,%ymm0",
            "  40106c:\tc4 e2 79 dc c1       \taesenc %xmm1,%xmm0",
            "  401071:\t62 f2 7d 48 dc c1    \taesenc %zmm1,%zmm0,%zmm0",
        ] {
            assert_eq!(classify(line), Class::AboveV2, "missed: {line}");
        }
    }

    #[test]
    fn key_locker_is_never_reported_as_aes_ni() {
        // F3 0F 38 with no 66: the encoding check returns None, so only
        // the mnemonic backstop could claim these, and it mustn't. Key
        // Locker is deliberately unreported here, not a missed AES-NI
        // hit, and the checker doesn't fail it either.
        // The tab and parse assertions keep Clean honest. A doubled
        // backslash before each t would leave no tab at all, so
        // instruction() would return None and Clean would only mean
        // "not an instruction line", which is how this test first
        // passed without testing the backstop.
        for line in [
            "  401080:\tf3 0f 38 d8 c1       \taesenc128kl %xmm1,%xmm0",
            "  401085:\tf3 0f 38 d9 c1       \taesenc256kl %xmm1,%xmm0",
            "  40108a:\tf3 0f 38 d8 c0       \taesencwide128kl",
            "  40108f:\tf3 0f 38 da c1       \taesdec128kl %xmm1,%xmm0",
        ] {
            assert_eq!(
                line.bytes().filter(|byte| *byte == b'\t').count(),
                2,
                "no real tabs in the test line: {line:?}"
            );
            assert!(
                instruction(line).is_some(),
                "Key Locker line didn't parse as an instruction: {line}"
            );
            assert_eq!(
                classify(line),
                Class::Clean,
                "Key Locker reported as AES-NI: {line}"
            );
        }
    }

    #[test]
    fn reported_classes_are_counted_per_symbol_and_are_never_hits() {
        let text = "0000000000401000 <crc_kernel>:\n\
                    \x20 401000:\t66 0f 3a 44 c1 00    \tpclmullqlqdq $0x0,%xmm1,%xmm0\n\
                    \x20 401006:\t66 0f 3a 44 c1 11    \tpclmulhqhqdq $0x11,%xmm1,%xmm0\n\
                    \n\
                    0000000000401010 <aes_kernel>:\n\
                    \x20 401010:\t66 0f 38 dc c1       \taesenc %xmm1,%xmm0\n";
        let report = report_from_disassembly(text);
        assert!(report.hits.is_empty(), "a reported class became a hit");
        let count = |want: Reported, name: &str| {
            report
                .reported
                .iter()
                .filter(|(kind, symbol)| *kind == want && symbol == name)
                .count()
        };
        assert_eq!(count(Reported::Pclmulqdq, "crc_kernel"), 2);
        assert_eq!(count(Reported::AesNi, "aes_kernel"), 1);
        assert_eq!(report.reported.len(), 3);
    }

    #[test]
    fn baseline_counts_bound_the_verdict() {
        assert!(within_baseline(0, None));
        assert!(!within_baseline(1, None));
        assert!(within_baseline(1_000, Some(1_000)));
        assert!(!within_baseline(1_001, Some(1_000)));
        assert_eq!(parse_baseline("1_000"), Some(1_000));
        assert_eq!(parse_baseline("many"), None);
    }

    #[test]
    fn fail_owned_pass_requires_owned_unnamed_and_over_ceiling_zero() {
        assert!(
            fail_owned_pass(0, 0, 0),
            "named residual within ceilings may pass"
        );
        assert!(!fail_owned_pass(1, 0, 0), "one owned hit fails");
        assert!(!fail_owned_pass(0, 1, 0), "one unnamed hit fails");
        assert!(
            !fail_owned_pass(0, 0, 1),
            "one hit past its residual ceiling fails"
        );
    }

    #[test]
    fn baseline_count_cannot_be_combined_with_fail_owned() {
        assert_eq!(
            check_fail_owned_baseline(true, Some(776_080)),
            Err("--baseline-count cannot be combined with --fail-owned"),
            "the aggregate baseline would let unnamed hits pass in fail-owned mode"
        );
        assert_eq!(check_fail_owned_baseline(true, None), Ok(()));
        assert_eq!(check_fail_owned_baseline(false, Some(776_080)), Ok(()));
        assert_eq!(check_fail_owned_baseline(false, None), Ok(()));
    }

    #[test]
    fn owned_prefixes_classify_direct_impl_and_generic_symbols() {
        let prefixes = ["detcore::", "hermit::", "reverie_ptrace::"];
        for symbol in [
            "detcore::tool_local::Detcore::handle_event",
            "<detcore::tool_local::Detcore as reverie::Tool>::handle_event",
            "core::slice::sort::<detcore::procfs::locks::HeldLock>",
            "alloc::vec::Vec::<hermit::config::Entry>::push",
            "<reverie_ptrace::task::TracedTask>::resume",
            "<&detcore::tool_local::Detcore>::handle_event",
            "foo::bar::<&detcore::tool_local::Detcore>",
        ] {
            assert!(is_owned_symbol(symbol, &prefixes), "owned: {symbol}");
        }
        for symbol in [
            "",
            "core::num::imp::flt2dec::strategy::dragon::format_exact",
            "folly::symbolizer::Symbolizer::symbolize",
            "memchr::arch::x86_64::avx2::memchr::One::find_raw_avx2",
            "nondetcore::not_an_owned_crate::run",
        ] {
            assert!(!is_owned_symbol(symbol, &prefixes), "not owned: {symbol}");
        }
    }

    #[test]
    fn residual_names_cannot_hide_owned_symbols() {
        let report = report_from_disassembly(
            "\
0000000000401000 <detcore::tool_local::run>:
  401000:\tc5 f8 77             \tvzeroupper
0000000000401003 <folly::symbolizer::run>:
  401003:\tc5 f8 77             \tvzeroupper
0000000000401006 <serde_json::run>:
  401006:\tc5 f8 77             \tvzeroupper
0000000000401009 <core::core_arch::x86::avx2::_mm256_slli_epi64::<42>>:
  401009:\tc5 fd 73 f0 2a       \tvpsllq $0x2a,%ymm0,%ymm0
000000000040100c <detcore::tool_local::dispatched>:
  40100c:\tc5 f8 77             \tvzeroupper
",
        );
        let allow = std::collections::BTreeSet::from([
            "core::core_arch::x86::avx2::_mm256_slli_epi64::<42>",
            // An owned symbol may pass only as a proven dispatch entry:
            // allowlist partition precedes ownership.
            "detcore::tool_local::dispatched",
        ]);
        // The detcore symbol is deliberately also in residual: ownership wins.
        let residual = std::collections::BTreeMap::from([
            ("detcore::tool_local::run", 1),
            ("folly::symbolizer::run", 1),
        ]);
        let classes = classify_hits(&report, &allow, &residual, &["detcore::"]);
        assert_eq!(
            classes
                .owned
                .iter()
                .map(|hit| hit.symbol.as_str())
                .collect::<Vec<_>>(),
            ["detcore::tool_local::run"]
        );
        assert_eq!(
            classes
                .residual
                .iter()
                .map(|hit| hit.symbol.as_str())
                .collect::<Vec<_>>(),
            ["folly::symbolizer::run"]
        );
        assert_eq!(
            classes
                .unnamed
                .iter()
                .map(|hit| hit.symbol.as_str())
                .collect::<Vec<_>>(),
            ["serde_json::run"]
        );
        assert_eq!(
            classes
                .allowed
                .iter()
                .map(|hit| hit.symbol.as_str())
                .collect::<Vec<_>>(),
            [
                "core::core_arch::x86::avx2::_mm256_slli_epi64::<42>",
                "detcore::tool_local::dispatched",
            ],
            "an allowlisted owned symbol classifies allowed, not owned"
        );
        assert!(
            classes.over_residual.is_empty(),
            "no symbol is over its ceiling"
        );
        assert!(classes.residual_overages.is_empty());
    }

    #[test]
    fn residual_ceilings_bound_each_symbol() {
        let report = report_from_disassembly(
            "\
0000000000401000 <folly::symbolizer::run>:
  401000:\tc5 f8 77             \tvzeroupper
  401003:\tc5 f8 77             \tvzeroupper
  401006:\tc5 f8 77             \tvzeroupper
0000000000401009 <serde_json::run>:
  401009:\tc5 f8 77             \tvzeroupper
",
        );
        let allow = std::collections::BTreeSet::new();
        let residual = std::collections::BTreeMap::from([("folly::symbolizer::run", 2)]);
        let classes = classify_hits(&report, &allow, &residual, &["detcore::"]);
        assert_eq!(
            classes.residual.len(),
            2,
            "hits at the ceiling pass by name"
        );
        assert_eq!(
            classes.over_residual.len(),
            1,
            "the hit past the ceiling is classified separately"
        );
        assert_eq!(
            classes.residual_overages,
            [("folly::symbolizer::run".to_string(), 3, 2)],
            "the grown symbol is named with its actual count and ceiling"
        );
        assert!(
            !fail_owned_pass(
                classes.owned.len(),
                classes.unnamed.len(),
                classes.over_residual.len(),
            ),
            "growth past a residual ceiling fails even with no owned hits"
        );

        let residual = std::collections::BTreeMap::from([("folly::symbolizer::run", 3)]);
        let classes = classify_hits(&report, &allow, &residual, &["detcore::"]);
        assert_eq!(
            classes.residual.len(),
            3,
            "the same hits pass at a 3 ceiling"
        );
        assert!(classes.over_residual.is_empty());
        assert!(classes.residual_overages.is_empty());
    }

    #[test]
    fn residual_entries_need_a_count_ceiling() {
        assert_eq!(
            parse_residual_text("# group\n2 folly::symbolizer::run\n1 serde_json::run\n"),
            Ok(vec![
                ("folly::symbolizer::run".to_string(), 2),
                ("serde_json::run".to_string(), 1),
            ]),
            "counted entries parse in hit-symbols form, spaces in symbols preserved"
        );
        let bare = parse_residual_text("folly::symbolizer::run\n");
        assert!(
            bare.is_err(),
            "a bare residual name without a ceiling is refused: {bare:?}"
        );
        let non_numeric = parse_residual_text("many folly::run\n");
        assert!(
            non_numeric.is_err(),
            "a non-numeric residual count is refused: {non_numeric:?}"
        );
        let duplicate = parse_residual_text("1 folly::run\n2 folly::run\n");
        assert!(
            duplicate.is_err(),
            "a duplicate residual symbol is refused: {duplicate:?}"
        );
    }

    #[test]
    fn v2_and_baseline_instructions_are_not() {
        for line in [
            "  401000:\tf3 0f b8 c0          \tpopcnt %eax,%eax",
            "  401004:\tf2 0f 38 f1 c0       \tcrc32 %eax,%eax",
            "  401009:\t0f bd c0             \tbsr %eax,%eax",
            "  40100c:\t0f 28 c1             \tmovaps %xmm1,%xmm0",
            "  40100f:\t66 0f 38 41 c0       \tphminposuw %xmm0,%xmm0",
            "  401014:\t0f 00 e0             \tverr %ax",
            "  401017:\t48 89 d8             \tmov %rbx,%rax",
            "  40101a:\tc3                   \tret",
            "0000000000401000 <main>:",
            "",
        ] {
            assert_eq!(classify(line), Class::Clean, "false hit: {line}");
        }
    }

    #[test]
    fn symbol_headers_parse() {
        assert_eq!(symbol_header("0000000000401000 <main>:"), Some("main"));
        assert_eq!(symbol_header("  401000:\tc3\tret"), None);
    }

    /// An objdump without v0 demangling (binutils before 2.36)
    /// prints Rust names mangled; the allowlist names them
    /// demangled, and must still match.
    #[test]
    fn allowlist_matches_rust_symbols_objdump_left_mangled() {
        let text = "\
0000000000401000 <_RINvNtNtNtCs8o9Cfoj3Yfu_4core9core_arch3x864avx217__mm256_slli_epi64Kl2a_E>:
  401000:\tc5 fd 73 f0 2a       \tvpsllq $0x2a,%ymm0,%ymm0
0000000000401010 <_RNvNtNtNtNtNtCs8o9Cfoj3Yfu_4core3num3imp7flt2dec8strategy6dragon12format_exact>:
  401010:\tc5 f8 57 c0          \tvxorps %xmm0,%xmm0,%xmm0
";
        let report = report_from_disassembly(text);
        let symbols: Vec<&str> = report.hits.iter().map(|hit| hit.symbol.as_str()).collect();
        assert_eq!(
            symbols,
            [
                "core::core_arch::x86::avx2::_mm256_slli_epi64::<42>",
                "core::num::imp::flt2dec::strategy::dragon::format_exact",
            ],
            "each hit is named as a v0-aware objdump names it"
        );
        assert_eq!(report.undecoded, 0);
        let allow = std::collections::BTreeSet::from([
            "core::core_arch::x86::avx2::_mm256_slli_epi64::<42>",
        ]);
        let (hits, allowed) = partition_hits(&report, &allow);
        assert_eq!(
            (hits.len(), allowed.len()),
            (1, 1),
            "the allowlisted intrinsic is allowlisted; the formatting code still counts"
        );
    }

    /// Each expected string is byte-identical to what binutils 2.37
    /// `c++filt -i` prints for the mangled name; it demangles as
    /// `objdump --demangle` does. LLVM's `llvm-cxxfilt` agrees except
    /// that it keeps a `.llvm.N` suffix, escapes chars differently,
    /// rejects leading zeros in a const value and leaves some large
    /// char values (such as 0xffffffff) mangled.
    #[test]
    fn v0_names_demangle_as_objdump_prints_them() {
        for (mangled, expected) in [
            (
                "_RNvNtNtNtNtNtCs8o9Cfoj3Yfu_4core3num3imp7flt2dec8strategy6dragon12format_exact",
                "core::num::imp::flt2dec::strategy::dragon::format_exact",
            ),
            (
                "_RINvNtNtNtCs8o9Cfoj3Yfu_4core9core_arch3x864avx217__mm256_slli_epi64Kl2a_E",
                "core::core_arch::x86::avx2::_mm256_slli_epi64::<42>",
            ),
            (
                "_RNvMNtNtNtNtCsaB12_6memchr4arch6x86_644avx26memchrNtNtNtNtNtCsaB12_6memchr4arch6x86_644avx26memchr3One13find_raw_avx2",
                "<memchr::arch::x86_64::avx2::memchr::One>::find_raw_avx2",
            ),
            // The same impl path, reached through a backref.
            (
                "_RNvMNtNtNtNtCsaB12_6memchr4arch6x86_644avx26memchrNtB2_3One13new_unchecked",
                "<memchr::arch::x86_64::avx2::memchr::One>::new_unchecked",
            ),
            (
                "_RNvXNtNtNtNtCs5x_12aho_corasick6packed5teddy7builder6x86_64INtNtNtNtNtCs5x_12aho_corasick6packed5teddy7builder6x86_647FatAVX2Kj1_ENtNtNtNtCs5x_12aho_corasick6packed5teddy7builder9SearcherT4find",
                "<aho_corasick::packed::teddy::builder::x86_64::FatAVX2<1> as aho_corasick::packed::teddy::builder::SearcherT>::find",
            ),
            (
                "_RINvNtNtCs7_8chacha208backends4avx29rng_innerNtCs7_8chacha203R12NtNtCs7_8chacha208variants6LegacyE",
                "chacha20::backends::avx2::rng_inner::<chacha20::R12, chacha20::variants::Legacy>",
            ),
            ("_RNCNvCs1_6hermit3foo0", "hermit::foo::{closure#0}"),
            ("_RNCNvCs1_6hermit3foos_0", "hermit::foo::{closure#1}"),
            // binutils drops a `.suffix`.
            (
                "_RNvNtNtNtNtNtCs8o9Cfoj3Yfu_4core3num3imp7flt2dec8strategy6dragon12format_exact.llvm.12345",
                "core::num::imp::flt2dec::strategy::dragon::format_exact",
            ),
            ("_RINvCs1_6hermit3fooRShE", "hermit::foo::<&[u8]>"),
            ("_RINvCs1_6hermit3fooQReE", "hermit::foo::<&mut &str>"),
            ("_RINvCs1_6hermit3fooTlmEE", "hermit::foo::<(i32, u32)>"),
            ("_RINvCs1_6hermit3fooKb1_E", "hermit::foo::<true>"),
            ("_RINvCs1_6hermit3fooKln2a_E", "hermit::foo::<-42>"),
            ("_RINvCs1_6hermit3fooKc61_E", "hermit::foo::<'a'>"),
            // binutils escapes a char const its own way.
            ("_RINvCs1_6hermit3fooKc20_E", "hermit::foo::<'\\u{20}'>"),
            ("_RINvCs1_6hermit3fooKc7e_E", "hermit::foo::<'\\u{7e}'>"),
            ("_RINvCs1_6hermit3fooKc27_E", "hermit::foo::<'''>"),
            ("_RINvCs1_6hermit3fooKc5c_E", "hermit::foo::<'\\'>"),
            ("_RINvCs1_6hermit3fooKca_E", "hermit::foo::<'\\n'>"),
            ("_RINvCs1_6hermit3fooKc0_E", "hermit::foo::<'\\u{0}'>"),
            ("_RINvCs1_6hermit3fooKce9_E", "hermit::foo::<'\\u{e9}'>"),
            ("_RINvCs1_6hermit3fooKcd800_E", "hermit::foo::<'\\u{d800}'>"),
            ("_RINvCs1_6hermit3fooKc0061_E", "hermit::foo::<'a'>"),
            ("_RINvCs1_6hermit3fooKc00000061_E", "hermit::foo::<'a'>"),
            (
                "_RINvCs1_6hermit3fooKcffffffff_E",
                "hermit::foo::<'\\u{ffffffff}'>",
            ),
            ("_RINvCs1_6hermit3fooKj00_E", "hermit::foo::<0>"),
            ("_RINvCs1_6hermit3fooKln0_E", "hermit::foo::<-0>"),
            (
                "_RINvCs1_6hermit3fooKjffffffffffffffff_E",
                "hermit::foo::<18446744073709551615>",
            ),
            ("_RINvCs1_6hermit3fooKb0_E", "hermit::foo::<false>"),
            (
                "_RINvCs1_6hermit3fooPAhj10_E",
                "hermit::foo::<*const [u8; 16]>",
            ),
            ("_RINvCs1_6hermit3fooOShE", "hermit::foo::<*mut [u8]>"),
            ("_RINvCs1_6hermit3fooFmEuE", "hermit::foo::<fn(u32)>"),
            (
                "_RINvCs1_6hermit3fooFUKCmEhE",
                "hermit::foo::<unsafe extern \"C\" fn(u32) -> u8>",
            ),
            (
                "_RINvCs1_6hermit3fooDNtCs1_6hermit5TraitEL_E",
                "hermit::foo::<dyn hermit::Trait>",
            ),
        ] {
            assert_eq!(demangle_v0(mangled).as_deref(), Some(expected), "{mangled}");
        }
    }

    /// A name this cannot decode is left alone (and counted), never
    /// renamed to something it might wrongly match.
    #[test]
    fn names_that_do_not_decode_stay_as_printed() {
        for name in [
            "_RNvC",                      // truncated
            "_RNvCs1_6hermit3fooX",       // trailing junk
            "_RNvCs1_6hermitu3FOO",       // punycode with uppercase digits: not decoded
            "_R1NvCs1_6hermit3foo",       // a later encoding version
            "_RNvB1_3foo",                // a backref to itself
            "_RINvCs1_6hermit3fooKeE",    // a str const, not decoded here
            "_RINvCs1_6hermit3fooKj_E",   // an integer const with no digits
            "_RINvCs1_6hermit3fooKb00_E", // a bool const other than 0 or 1
            // 9 hex digits: binutils leaves a char of more than 8 mangled
            "_RINvCs1_6hermit3fooKc100000000_E",
            "_RINvCs1_6hermit3fooKc000000061_E",
            // an UNSIGNED integer of 17 hex digits: binutils prints an
            // altered hex form, reproduced here only for signed ones
            "_RINvCs1_6hermit3fooKj10000000000000000_E",
            // a Punycode ABI name, which binutils refuses (rust-demangle.c 961-975)
            "_RINvCs1_6hermit3fooFUKu30____7hkackfecea1cbdathfdh9hlq6ymEhE",
        ] {
            assert_eq!(demangle_v0(name), None, "{name}");
            assert_eq!(header_symbol(name), None, "{name}");
        }
        assert_eq!(
            header_symbol("hermit_xinuse_arm").as_deref(),
            Some("hermit_xinuse_arm"),
            "a C symbol is kept as printed"
        );
        let report = report_from_disassembly(
            "0000000000401000 <_RNvC>:\n  401000:\tc5 f8 77             \tvzeroupper\n",
        );
        assert_eq!(report.undecoded, 1);
        assert_eq!(report.hits[0].symbol, "_RNvC");
    }

    /// `value` as a v0 backref target: `_` for 0, else the base-62
    /// digits of one less, then `_`.
    fn base62(value: usize) -> String {
        const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let Some(mut rest) = value.checked_sub(1) else {
            return "_".to_string();
        };
        let mut digits = Vec::new();
        loop {
            digits.push(DIGITS[rest % 62]);
            rest /= 62;
            if rest == 0 {
                break;
            }
        }
        digits.reverse();
        format!(
            "{}_",
            String::from_utf8(digits).expect("base-62 digits are ASCII")
        )
    }

    /// `hermit::foo::<LEAF, (LEAF, LEAF), ...>` with `links` tuples,
    /// each of whose two elements is a backref to the previous
    /// argument, so the demangled output doubles at each link.
    fn tuple_chain(leaf: &str, links: usize) -> String {
        let mut mangled = String::from("INvCs1_6hermit3foo");
        let mut previous = mangled.len();
        mangled.push_str(leaf);
        for _ in 0..links {
            let backref = format!("B{}", base62(previous));
            previous = mangled.len();
            mangled.push_str(&format!("T{backref}{backref}E"));
        }
        format!("_R{mangled}E")
    }

    /// A backref chain decodes in full while it is short, and is
    /// stopped by the output cap or the step cap, without expanding,
    /// when it is not.
    #[test]
    fn backref_chains_stop_at_the_work_caps() {
        let types = (0..8).fold(vec!["u8".to_string()], |mut types, _| {
            let last = types.last().expect("the chain starts with u8");
            let next = format!("({last}, {last})");
            types.push(next);
            types
        });
        assert_eq!(
            demangle_v0(&tuple_chain("h", 8)),
            Some(format!("hermit::foo::<{}>", types.join(", "))),
            "8 links: the last argument has 256 elements, as binutils 2.37 prints it"
        );
        assert_eq!(
            demangle_v0(&tuple_chain("h", 40)),
            None,
            "40 links would print 2^40 elements"
        );

        // A 200-byte identifier as the leaf: 12 links print about
        // 1.7 MB in about 60,000 steps, so only the output cap stops it.
        let wide = format!("C200{}", "a".repeat(200));
        assert!(
            demangle_v0(&tuple_chain(&wide, 4)).is_some(),
            "4 links decode in full"
        );
        assert_eq!(
            demangle_v0(&tuple_chain(&wide, 12)),
            None,
            "12 links: more than MAX_DEMANGLED_BYTES of output"
        );

        // A leaf of 50 nested paths that print nothing: 14 links take
        // about 1.9 million steps but print only about 130 kB, so only
        // the step cap stops it.
        let silent = format!("{}C0{}", "Nv".repeat(50), "0".repeat(50));
        assert!(
            demangle_v0(&tuple_chain(&silent, 4)).is_some(),
            "4 links decode in full"
        );
        assert_eq!(
            demangle_v0(&tuple_chain(&silent, 14)),
            None,
            "14 links: more than MAX_DEMANGLE_STEPS parse steps"
        );
    }

    /// `--objdump` given as a path must be an executable file; an
    /// absent one is refused by name. A bare name is left to PATH.
    #[test]
    fn objdump_path_must_be_an_executable_file() {
        assert_eq!(
            check_objdump("objdump"),
            Ok(()),
            "a bare name is left to PATH"
        );
        let exe = std::env::current_exe().expect("the test binary has a path");
        let exe = exe.to_str().expect("the test binary's path is UTF-8");
        assert_eq!(check_objdump(exe), Ok(()), "an executable file passes");
        let missing = check_objdump("/nonexistent/check-no-v3/objdump");
        assert_eq!(
            missing,
            Err("--objdump /nonexistent/check-no-v3/objdump: not an executable file".to_string()),
            "an absent objdump is refused by name"
        );
        let dir = std::path::Path::new(exe)
            .parent()
            .and_then(|dir| dir.to_str())
            .expect("the test binary has a UTF-8 directory");
        assert!(check_objdump(dir).is_err(), "a directory is refused");
        // A regular file without an execute bit (procfs reports mode 0444).
        assert_eq!(
            check_objdump("/proc/self/status"),
            Err("--objdump /proc/self/status: not an executable file".to_string()),
            "a non-executable regular file is refused by name"
        );
    }

    /// A mangled v0 name cannot be classified for ownership, so an
    /// allowlist or residual entry naming one is refused by name.
    #[test]
    fn mangled_v0_entries_are_refused_by_name() {
        let residual =
            parse_residual_text("1 _RNvCs1_6hermit3foo\n").expect("the line itself is well formed");
        assert_eq!(
            check_named_entries(&[], &residual),
            Err(
                "residual entry `_RNvCs1_6hermit3foo` is a mangled Rust v0 name; \
                 ownership cannot be checked on it"
                    .to_string()
            )
        );
        assert_eq!(
            check_named_entries(&["_RNvCs1_6hermit3foo".to_string()], &[]),
            Err(
                "allowlist entry `_RNvCs1_6hermit3foo` is a mangled Rust v0 name; \
                 ownership cannot be checked on it"
                    .to_string()
            )
        );
        assert_eq!(
            check_named_entries(
                &[
                    "core::core_arch::x86::avx2::_mm256_slli_epi64::<42>".to_string(),
                    "hermit_xinuse_arm".to_string(),
                ],
                &[("folly::symbolizer::run".to_string(), 2)],
            ),
            Ok(()),
            "demangled names and C symbols pass"
        );
    }

    /// Every header left mangled is still counted, and each distinct
    /// name is kept once (sorted) for stderr.
    #[test]
    fn undecoded_names_are_kept_once_each() {
        let report = report_from_disassembly(
            "\
0000000000401000 <_RNvC>:
  401000:\tc5 f8 77             \tvzeroupper
0000000000401010 <_RNvCs1_6hermitu3FOO>:
  401010:\tc3                   \tret
0000000000401020 <_RNvC>:
  401020:\tc3                   \tret
",
        );
        assert_eq!(
            report.undecoded, 3,
            "each header left mangled counts, as before"
        );
        assert_eq!(
            report
                .undecoded_names
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["_RNvC", "_RNvCs1_6hermitu3FOO"]
        );
    }

    /// Four REAL undecoded names, captured from the hermit binary (F3
    /// r7's records), each with the name the pinned binutils 2.37
    /// objdump printed for it (`-d -C` for the first three, `-t -C` for
    /// the fourth). They hold Punycode identifiers (zerocopy's `ẕ` field
    /// types) and, in the third and fourth, a positive and a negative
    /// integer const of more than 16 hex digits, which binutils prints
    /// in its altered hex form.
    #[test]
    fn punycode_names_and_long_consts_decode_as_binutils_prints_them() {
        for (mangled, expected) in [
            (
                "_RNvXNvNvNvNvNtNtCsjx8jjGltwKf_12kvm_bindings6x86_6412fam_wrapperss0_1__1__1__s3_1__NtBa_10kvm_xsave2INtCs8EqEWJ1pLRN_8zerocopy8HasFieldNtNtB1D_15project_clients18TryFromBytesDeriveNtB4_u10xsave_gz1bKnn1_Kn6576617378_E46only_derive_is_allowed_to_implement_this_trait",
                "<kvm_bindings::x86_64::fam_wrappers::kvm_xsave2 as zerocopy::HasField<zerocopy::project_clients::TryFromBytesDerive, kvm_bindings::x86_64::fam_wrappers::_::_::_::ẕxsave, -1, 435777794936>>::only_derive_is_allowed_to_implement_this_trait",
            ),
            (
                "_RNvXNvNvNvNvNtNtCsjx8jjGltwKf_12kvm_bindings6x86_6412fam_wrapperss0_1__1__1__s_1__NtBa_10kvm_xsave2INtCs8EqEWJ1pLRN_8zerocopy8HasFieldNtNtB1C_15project_clients18TryFromBytesDeriveNtB4_u7len_efzKnn1_Kn6e656c_E46only_derive_is_allowed_to_implement_this_trait",
                "<kvm_bindings::x86_64::fam_wrappers::kvm_xsave2 as zerocopy::HasField<zerocopy::project_clients::TryFromBytesDerive, kvm_bindings::x86_64::fam_wrappers::_::_::_::ẕlen, -1, 7234924>>::only_derive_is_allowed_to_implement_this_trait",
            ),
            (
                "_RNvXNvNvNvNvNtNtCsjx8jjGltwKf_12kvm_bindings6x86_646nesteds2_1__1__1__s3_1__NtBa_25kvm_vmx_nested_state_dataINtCs8EqEWJ1pLRN_8zerocopy8HasFieldNtNtB1L_15project_clients18TryFromBytesDeriveNtB4_u18shadow_vmcs12_o91gKnn1_Kn323173636d765f776f64616873_E46only_derive_is_allowed_to_implement_this_trait",
                "<kvm_bindings::x86_64::nested::kvm_vmx_nested_state_data as zerocopy::HasField<zerocopy::project_clients::TryFromBytesDerive, kvm_bindings::x86_64::nested::_::_::_::ẕshadow_vmcs12, -1, 0x23173636d765f776f64616873_>>::only_derive_is_allowed_to_implement_this_trait",
            ),
            (
                "_RNvXNvNvNvNvNtNtCsjx8jjGltwKf_12kvm_bindings6x86_648bindingss2W_1__1__1__sH_1__NtBa_13kvm_pic_stateINtCs8EqEWJ1pLRN_8zerocopy8HasFieldNtNtB1C_15project_clients18TryFromBytesDeriveNtB4_u23rotate_on_auto_eoi_tp3jKnn1_Knn7038b141a60bebea1ed93a4b10c1efec_E46only_derive_is_allowed_to_implement_this_trait",
                "<kvm_bindings::x86_64::bindings::kvm_pic_state as zerocopy::HasField<zerocopy::project_clients::TryFromBytesDerive, kvm_bindings::x86_64::bindings::_::_::_::ẕrotate_on_auto_eoi, -1, -0x038b141a60bebea1ed93a4b10c1efec_>>::only_derive_is_allowed_to_implement_this_trait",
            ),
        ] {
            assert_eq!(demangle_v0(mangled).as_deref(), Some(expected), "{mangled}");
            assert_eq!(
                header_symbol(mangled).as_deref(),
                Some(expected),
                "{mangled}"
            );
        }
    }

    /// binutils 2.37's own test pair for a Punycode identifier of many
    /// characters, copied byte for byte from its
    /// `libiberty/testsuite/rust-demangle-expected` (lines 181-182). It
    /// needs the adapted bias, insertions away from position 0 and a
    /// basic part of only `_`, which the four real names above do not.
    #[test]
    fn punycode_identifier_of_many_characters_decodes_as_binutils_tests_it() {
        let mangled = "_RNqCs4fqI2P2rA04_11utf8_identsu30____7hkackfecea1cbdathfdh9hlq6y";
        let expected = "utf8_idents::საჭმელად_გემრიელი_სადილი";
        assert_eq!(demangle_v0(mangled).as_deref(), Some(expected), "{mangled}");
        assert_eq!(
            header_symbol(mangled).as_deref(),
            Some(expected),
            "{mangled}"
        );
    }

    /// The C++ name that moved 235 residual instructions to unnamed on
    /// a CI host on its first continuous run: GNU
    /// binutils 2.35.2's objdump prints it mangled, exactly as below
    /// (181 bytes), while 2.37's prints SWAP_AS_237_DEMANGLES, which is
    /// check_no_v3_residual.txt's entry for it.
    const SWAP_AS_2352_PRINTS: &str = "_ZSt4swapIN6gflags19CommandLineFlagInfoEENSt9enable_ifIXsr6__and_ISt6__not_ISt15__is_tuple_likeIT_EESt21is_move_constructibleIS5_ESt18is_move_assignableIS5_EEE5valueEvE4typeERS5_SE_";
    const SWAP_AS_237_DEMANGLES: &str = "std::enable_if<__and_<std::__not_<std::__is_tuple_like<gflags::CommandLineFlagInfo> >, std::is_move_constructible<gflags::CommandLineFlagInfo>, std::is_move_assignable<gflags::CommandLineFlagInfo> >::value, void>::type std::swap<gflags::CommandLineFlagInfo>(gflags::CommandLineFlagInfo&, gflags::CommandLineFlagInfo&)";

    #[test]
    fn the_demangler_gate_refuses_binutils_older_than_2_37() {
        let old = "GNU objdump version 2.35.2-72.el9";
        let new = "GNU objdump (GNU Binutils) 2.37";
        assert_eq!(objdump_binutils_version(old), Some((2, 35)));
        assert_eq!(objdump_binutils_version(new), Some((2, 37)));
        let refusal = objdump_version_check(old).unwrap_err();
        assert!(refusal.contains("older than 2.37"), "{refusal}");
        assert_eq!(objdump_version_check(new), Ok(()));
        assert_eq!(
            objdump_version_check("GNU objdump (GNU Binutils) 2.40"),
            Ok(())
        );
        for line in [
            "LLVM (http://llvm.org/):",
            "",
            "GNU objdump",
            "objdump 2.37",
        ] {
            assert!(objdump_version_check(line).is_err(), "refused: `{line}`");
        }
    }

    #[test]
    fn the_swap_name_as_binutils_2_35_2_prints_it_fails_the_residual_match() {
        assert_eq!(SWAP_AS_2352_PRINTS.len(), 181);
        let disassembly = |symbol: &str| {
            format!(
                "0000000000401000 <{symbol}>:\n  401000:\tc5 fc 11 07          \tvmovups %ymm0,(%rdi)\n"
            )
        };
        let allow = std::collections::BTreeSet::new();
        let residual = std::collections::BTreeMap::from([(SWAP_AS_237_DEMANGLES, 14)]);
        // binutils 2.37's form: the residual entry names the hit, and the
        // check passes.
        let report = report_from_disassembly(&disassembly(SWAP_AS_237_DEMANGLES));
        let classes = classify_hits(&report, &allow, &residual, &["detcore::"]);
        assert_eq!(classes.residual.len(), 1);
        assert!(fail_owned_pass(
            classes.owned.len(),
            classes.unnamed.len(),
            classes.over_residual.len()
        ));
        // binutils 2.35.2's form: the same instruction is unnamed, and the
        // check FAILS. The demangler gate exists so that no run reaches
        // this point with that objdump.
        let report = report_from_disassembly(&disassembly(SWAP_AS_2352_PRINTS));
        let classes = classify_hits(&report, &allow, &residual, &["detcore::"]);
        assert_eq!(
            classes
                .unnamed
                .iter()
                .map(|hit| hit.symbol.as_str())
                .collect::<Vec<_>>(),
            [SWAP_AS_2352_PRINTS]
        );
        assert!(!fail_owned_pass(
            classes.owned.len(),
            classes.unnamed.len(),
            classes.over_residual.len()
        ));
    }
}
