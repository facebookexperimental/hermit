/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::os::unix::prelude::ExitStatusExt;

use colored::Colorize;

use crate::CommonOpts;
use crate::cli_wrapper::build_hermit_cmd;
use crate::cli_wrapper::display_cmd;
use crate::common::RunEnvironment;
use crate::policy_refusal::PolicyRefusal;
use crate::skid::RunOutcome;
use crate::skid::SKID_ATTEMPTS;
use crate::skid::classify;
use crate::skid::record_retry;
use crate::skid::retry_file;

pub fn output_stdout(run: &RunEnvironment) -> anyhow::Result<()> {
    println!(":: ------------------Stdout----------------------");
    println!(
        "{}",
        std::fs::read_to_string(run.std_out_file_path.as_path())?
    );
    println!(":: ----------------End Stdout--------------------");
    println!();
    Ok(())
}

pub fn output_stderr(run: &RunEnvironment) -> anyhow::Result<()> {
    println!(":: ------------------Stderr----------------------");
    println!(
        "{}",
        std::fs::read_to_string(run.std_err_file_path.as_path())?
    );
    println!(":: ----------------End Stderr--------------------");
    println!();
    Ok(())
}

/// Run Hermit once, retrying only a typed PMU skid refusal on the shared
/// budget chaos-stress uses. Such a refusal established no guest-visible
/// result, so the run is measured again in a reset run directory; every
/// retry prints a `SKID-RETRY` line for the harness running this binary to
/// count, guest stdout must match across skid attempts, and exhausting the
/// budget is `SKID-INFRA`, not a test failure.
///
/// A run Hermit refused is a [`PolicyRefusal`], even under
/// `--allow-nonzero-exit`: two refused runs would otherwise compare equal and
/// pass. `run_use_case` relays its stderr.
pub fn run_hermit(
    hermit_cli_args: Vec<String>,
    common_args: &CommonOpts,
    run: &RunEnvironment,
) -> anyhow::Result<()> {
    let hermit_cli_args = common_args.pin_comparison_epoch(hermit_cli_args);
    let mut first_skid_stdout: Option<Vec<u8>> = None;
    for attempt in 1..=SKID_ATTEMPTS {
        let mut command = build_hermit_cmd(&common_args.hermit_bin, hermit_cli_args.clone(), run)?;
        println!("   {}", display_cmd(&command).white().bold());
        let status = command.status()?;
        println!(
            "Executed command with status: {}",
            status.code().unwrap_or(0)
        );
        println!();

        std::fs::write(&run.exit_status_file_path, format!("{}", status.into_raw()))?;
        let stderr = std::fs::read(run.std_err_file_path.as_path())?;
        let mut skid_exhausted = false;
        if retry_file().is_some()
            && let Ok(RunOutcome::SkidRefused(refusal)) =
                classify(status, &String::from_utf8_lossy(&stderr))
        {
            let stdout = std::fs::read(run.std_out_file_path.as_path())?;
            let stdout_stable = match &first_skid_stdout {
                None => {
                    first_skid_stdout = Some(stdout);
                    true
                }
                Some(first) => *first == stdout,
            };
            if !stdout_stable {
                anyhow::bail!(
                    "guest stdout differs across skid attempts of one deterministic \
                     run, so the refusal carries a second outcome: {refusal}"
                );
            }
            if attempt < SKID_ATTEMPTS {
                record_retry(&format!(
                    "SKID-RETRY hermit-verify: attempt {attempt} of at most {SKID_ATTEMPTS} \
                     exited 122 with `{refusal}`; running again"
                ))?;
                reset_run(run)?;
                continue;
            }
            skid_exhausted = true;
        }
        if let Some(refusal) = PolicyRefusal::of_run(status, &stderr) {
            println!("{}", "Failing run because Hermit refused it.".red().bold());
            let _ = output_stdout(run);
            let _ = output_stderr(run);
            let refusal = anyhow::Error::new(refusal);
            // Buck records an exhausted skid budget as a failed case, as
            // chaos-stress's exhaustion does; the verdict names the cause.
            return Err(if skid_exhausted {
                refusal.context(format!(
                    "Hermit refused the run for PMU skid overshoot on all \
                     {SKID_ATTEMPTS} attempts; verdict {}",
                    detcore_model::SKID_INFRA_VERDICT
                ))
            } else {
                refusal
            });
        }
        if status.success() || common_args.allow_nonzero_exit {
            if let Some(first) = &first_skid_stdout
                && *first != std::fs::read(run.std_out_file_path.as_path())?
            {
                anyhow::bail!(
                    "guest stdout of the run that finally succeeded differs from \
                     its skid attempts', so the retry measured another guest"
                );
            }
            return Ok(());
        }
        println!(
            "{}",
            "Failing run because of non-zero exit code.".red().bold()
        );
        println!(
            "{}",
            "Try --allow-nonzero-exit if this is desired."
                .yellow()
                .bold()
        );
        let _ = output_stdout(run);
        let _ = output_stderr(run);
        anyhow::bail!("Nonzero exit not allowed.");
    }
    unreachable!("the last attempt always returns")
}

/// Empty one run's directory back to what TemporaryEnvironment created, so a
/// retry measures the same guest rather than the refused attempt's leftovers.
fn reset_run(run: &RunEnvironment) -> anyhow::Result<()> {
    std::fs::remove_dir_all(&run.temp_dir)?;
    std::fs::create_dir(&run.temp_dir)?;
    std::fs::create_dir(&run.workdir)?;
    for path in [
        &run.log_file_path,
        &run.std_out_file_path,
        &run.std_err_file_path,
        &run.exit_status_file_path,
        &run.schedule_file,
    ] {
        std::fs::File::create(path)?;
    }
    Ok(())
}
