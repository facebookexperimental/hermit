/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! What one finished Hermit run showed, shared by chaos-stress and the
//! verification use cases. A typed PMU skid refusal established no
//! guest-visible result, so both retry it on the same budget and say so.

use std::process::ExitStatus;

use detcore_model::HERMIT_GUEST_DEADLOCK_EXIT;
use detcore_model::HERMIT_MODEL_DEADLOCK_LINE;
use detcore_model::HERMIT_POLICY_REFUSAL_EXIT;

use crate::policy_refusal::POLICY_REFUSAL_PREFIX;

/// Attempts at one iteration while Hermit refuses its runs for PMU skid
/// overshoot.
pub const SKID_ATTEMPTS: u32 = detcore_model::SKID_RETRY_MAX_ATTEMPTS;

/// The prefix of the line Hermit prints when it refuses a run for PMU skid
/// overshoot (`classify_failure` in hermit-cli/src/bin/hermit/main.rs).
const SKID_OVERSHOOT_REFUSAL_PREFIX: &str =
    "HERMIT_POLICY_REFUSAL class=policy-refusal cause=skid-overshoot count=";

/// Hermit's own outcomes that no guest produced, each the exit status from the
/// allocation table in hermit-cli/src/lib.rs with the stderr marker that tells
/// it apart from a guest choosing the same status. A run that ends in one of
/// these says nothing certain about the guest. That includes a deadlock under
/// Hermit's model: no wake Detcore models can reach the guest, which is a
/// native hang only when that model is complete for the program. It includes
/// a `--virtual-timeout` stop too (`class=virtual-timeout`, the status of
/// `--timeout`'s `class=run-timeout`): the bound is Hermit's, the guest had
/// not finished, and a gap in the model (a missed wake turned into a spin-poll)
/// can be what ran the clock past it, so it ends the search as a deadlock does
/// instead of counting as the guest failing under that schedule.
const HERMIT_OUTCOMES: [(i32, &str); 7] = [
    (HERMIT_GUEST_DEADLOCK_EXIT, HERMIT_MODEL_DEADLOCK_LINE),
    (HERMIT_POLICY_REFUSAL_EXIT, POLICY_REFUSAL_PREFIX),
    (123, "HERMIT_LOG_CAP "),
    (124, "HERMIT_RUN_TIMEOUT class=run-timeout"),
    (124, "HERMIT_RUN_TIMEOUT class=virtual-timeout "),
    (124, "HERMIT_RUN_TIMEOUT_FALLBACK"),
    (125, "HERMIT_INTERNAL_FAILURE "),
];

/// What one chaos run showed about the guest.
#[derive(Debug, PartialEq, Eq)]
pub enum RunOutcome {
    /// The guest exited 0.
    Passed,
    /// The guest exited nonzero or died of a signal.
    Failed,
    /// Hermit refused the run for PMU skid overshoot, which measures the
    /// host's interrupt latency rather than the guest
    /// (<https://github.com/rrnewton/hermit/issues/1845>). The refusal line.
    SkidRefused(String),
}

/// Classify one finished `hermit run` by its exit status and stderr. Only the
/// guest's own outcome counts: a skid refusal is returned for a retry, and any
/// other outcome of Hermit's own ([`HERMIT_OUTCOMES`]) is an error, because
/// counting it as the guest failing would report a race nobody found
/// (<https://github.com/rrnewton/hermit/issues/4490>).
///
/// Hermit raises a guest's fatal signal on itself, so a signal death is the
/// guest failing.
pub fn classify(status: ExitStatus, stderr: &str) -> anyhow::Result<RunOutcome> {
    let Some(code) = status.code() else {
        return Ok(RunOutcome::Failed);
    };
    let marker = |line: &str| {
        HERMIT_OUTCOMES
            .iter()
            .any(|(status, prefix)| *status == code && line.starts_with(prefix))
    };
    let hermit_lines: Vec<&str> = stderr
        .lines()
        .map(str::trim_end)
        .filter(|line| marker(line))
        .collect();
    match hermit_lines.as_slice() {
        [] if code == 0 => Ok(RunOutcome::Passed),
        [] => Ok(RunOutcome::Failed),
        [refusal] if is_skid_refusal(refusal, stderr) => {
            Ok(RunOutcome::SkidRefused(refusal.to_string()))
        }
        lines => anyhow::bail!(
            "Hermit itself ended the run with status {code}, so it says nothing about the guest:\n{}",
            lines.join("\n")
        ),
    }
}

/// Line prefixes that mark a second outcome beside a skid refusal, as
/// `hermit-cli/tests/common/skid_overshoot.rs` lists them.
const DISQUALIFYING_PREFIXES: [&str; 7] = [
    "HERMIT_POLICY_REFUSAL",
    "HERMIT_INTERNAL_FAILURE",
    "HERMIT_SIGNAL_DEATH",
    "HERMIT_RUN_TIMEOUT",
    "HERMIT_LOG_CAP",
    "HERMIT_MODEL_DEADLOCK",
    "HERMIT_TASK_PANIC",
];

/// Whether REFUSAL is the typed skid-overshoot refusal and nothing else:
/// a positive count, Hermit's `HERMIT_SKID_OVERSHOOT` report beside it, no
/// panic, and no other classification whatever its exit code. This is the
/// strict predicate the test harness and the manifest runner use.
fn is_skid_refusal(refusal: &str, stderr: &str) -> bool {
    let counted = refusal
        .strip_prefix(SKID_OVERSHOOT_REFUSAL_PREFIX)
        .is_some_and(|count| {
            !count.is_empty()
                && count.bytes().all(|byte| byte.is_ascii_digit())
                && count.parse::<u64>().is_ok_and(|count| count > 0)
        });
    counted
        && stderr
            .lines()
            .any(|line| line.trim_end().starts_with("HERMIT_SKID_OVERSHOOT "))
        && stderr.lines().all(|line| {
            let line = line.trim_end();
            line == refusal
                || (!line.contains("panicked at")
                    && !DISQUALIFYING_PREFIXES.iter().any(|p| line.starts_with(p)))
        })
}

/// The file a harness that counts skid retries gives this binary, one typed
/// line a retry. Its presence is what turns the verification use cases'
/// inner retry on: a caller that already retries typed refusals itself,
/// as `replay_modes.rs` does around this binary, sets no such file and
/// keeps its own record, credit and SKID-INFRA path untouched.
pub const SKID_RETRY_FILE_ENV: &str = "HERMIT_SKID_RETRY_FILE";

pub fn retry_file() -> Option<std::path::PathBuf> {
    std::env::var_os(SKID_RETRY_FILE_ENV)
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
}

/// Append one retry line to the harness's file. A line that cannot be
/// written is an error, so the count never under-reports silently.
pub fn record_retry(line: &str) -> anyhow::Result<()> {
    use std::io::Write;
    eprintln!("{line}");
    if let Some(path) = retry_file() {
        let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
        file.write_all(format!("{line}\n").as_bytes())?;
    }
    Ok(())
}
