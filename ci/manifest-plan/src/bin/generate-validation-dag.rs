// Copyright (c) Meta Platforms, Inc. and affiliates.
// All rights reserved.
//
// This source code is licensed under the BSD-style license found in the
// LICENSE file in the root directory of this source tree.

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use hermit_manifest_plan::validation_dag::OUTPUT;
use hermit_manifest_plan::validation_dag::canonical_text;
use hermit_manifest_plan::validation_dag::generate;
use hermit_manifest_plan::validation_dag::product_root;
use hermit_manifest_plan::validation_dag::require_fresh;

fn usage() -> &'static str {
    "usage: generate-validation-dag [--check | --write] [--root DIR] [PATH]\n\
     Build the canonical quick/portable/full/super/privileged DAG.\n\
     --check is the default; PATH defaults to ci/dag/validate.json, and a\n\
     relative PATH is taken from the root.\n\
     --root DIR names the Hermit product root, the directory holding Hermit's\n\
     root Cargo.toml, ci/manifest-plan/Cargo.toml and ci/dag/; it is required\n\
     where Hermit is not its own Git checkout, as in Meta's\n\
     internal monorepo. Without it the root is the Git checkout's\n\
     top level, which must hold the same files."
}

fn run() -> Result<(), String> {
    let mut write = false;
    let mut path = None;
    let mut root = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" if !write => {}
            "--write" if path.is_none() => write = true,
            "--root" if root.is_none() => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("--root needs a directory\n{}", usage()))?;
                root = Some(PathBuf::from(value));
            }
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            value if !value.starts_with('-') && path.is_none() => path = Some(PathBuf::from(value)),
            _ => {
                return Err(format!(
                    "unrecognized or conflicting argument {arg:?}\n{}",
                    usage()
                ));
            }
        }
    }
    let root = product_root(root.as_deref())?;
    let path = path.map_or_else(
        || root.join(OUTPUT),
        |value| {
            if value.is_absolute() {
                value
            } else {
                root.join(value)
            }
        },
    );
    let generated = canonical_text(&generate(&root)?);
    if write {
        fs::write(&path, &generated)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        println!("wrote {}", path.display());
    } else {
        let committed = fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        require_fresh(&committed, &generated)?;
        println!("{} is canonical and fresh", path.display());
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("generate-validation-dag: {error}");
            ExitCode::from(2)
        }
    }
}
