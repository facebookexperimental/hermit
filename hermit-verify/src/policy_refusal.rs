/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::Write as _;
use std::process::ExitStatus;

use detcore_model::HERMIT_POLICY_REFUSAL_EXIT;

/// The start of the line Hermit prints on stderr when it refuses a run
/// (`classify_failure` in hermit-cli/src/bin/hermit/mod.rs).
pub const POLICY_REFUSAL_PREFIX: &str = "HERMIT_POLICY_REFUSAL ";

/// Hermit refused a run under a fail-closed policy, so the run says nothing
/// about the guest and no comparison with it can pass. `main` exits with
/// Hermit's own refusal status for this error, as `hermit run` does.
///
/// Before `main` reports it, the refused run's lines have been written to
/// stderr with [`relay_stderr`], so a caller can classify hermit-verify's
/// status and stderr as it would classify Hermit's.
#[derive(Debug, PartialEq, Eq)]
pub struct PolicyRefusal {
    /// Hermit's first refusal line, from its marker on.
    line: String,
}

impl PolicyRefusal {
    /// The refusal that ended a finished `hermit run`, if one did: the exit
    /// status and Hermit's own line are both required, because a guest may
    /// exit 122 itself. The line counts wherever it starts, because Hermit's
    /// output can continue a line the guest left unfinished. Reading a guest's
    /// own mention of it as a refusal is the safe mistake: a refused run never
    /// passes, and a classifier wants the marker at the start of a line.
    pub fn of_run(status: ExitStatus, stderr: &[u8]) -> Option<Self> {
        if status.code() != Some(HERMIT_POLICY_REFUSAL_EXIT) {
            return None;
        }
        String::from_utf8_lossy(stderr)
            .lines()
            .find_map(|line| line.find(POLICY_REFUSAL_PREFIX).map(|at| &line[at..]))
            .map(|line| Self {
                line: line.trim_end().to_owned(),
            })
    }
}

impl std::fmt::Display for PolicyRefusal {
    // One line that does not start with Hermit's marker: the relayed lines
    // are the only copy of the refusal a classifier may count.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Hermit refused the run: {}", self.line)
    }
}

impl std::error::Error for PolicyRefusal {}

/// Write a refused run's stderr to this process's stderr byte for byte,
/// ending an unfinished last line so that nothing is appended to it.
pub fn relay_stderr(stderr: &[u8]) -> std::io::Result<()> {
    let mut out = std::io::stderr().lock();
    out.write_all(stderr)?;
    if !stderr.is_empty() && !stderr.ends_with(b"\n") {
        out.write_all(b"\n")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;

    use super::*;

    fn exited(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn a_refusal_needs_both_the_status_and_hermit_s_line() {
        let line = "HERMIT_POLICY_REFUSAL class=policy-refusal";
        let stderr = format!("guest output\n{line}\nError: the reason\n");
        let refusal = PolicyRefusal::of_run(exited(122), stderr.as_bytes()).unwrap();
        assert_eq!(refusal.line, line);
        assert_eq!(
            refusal.to_string(),
            format!("Hermit refused the run: {line}")
        );

        // Hermit's line can continue a line the guest did not finish.
        let unfinished = format!("no newline{line}\nError: the reason\n");
        assert_eq!(
            PolicyRefusal::of_run(exited(122), unfinished.as_bytes())
                .unwrap()
                .line,
            line
        );

        // A guest may exit 122 itself, or print the line and exit otherwise.
        assert_eq!(PolicyRefusal::of_run(exited(122), b"guest output\n"), None);
        for code in [0, 1, 121, 123, 125] {
            assert_eq!(PolicyRefusal::of_run(exited(code), stderr.as_bytes()), None);
        }
        // Killed by a signal: there is no exit status.
        assert_eq!(
            PolicyRefusal::of_run(ExitStatus::from_raw(9), stderr.as_bytes()),
            None
        );
    }

    #[test]
    fn a_refusal_is_found_beside_bytes_that_are_not_utf_8() {
        let mut stderr = b"guest \xff\xfe\n".to_vec();
        stderr.extend_from_slice(b"HERMIT_POLICY_REFUSAL class=policy-refusal\n");
        assert!(PolicyRefusal::of_run(exited(122), &stderr).is_some());
    }
}
