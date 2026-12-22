/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Where Hermit's own notices go when the run has a host log file.
//!
//! A notice is a line Hermit writes for the user about its own handling of
//! the run (a one-time NOTICE, a fatal-core report) that is neither a tracing
//! record nor the run's final report. Hermit's standard error is also the
//! guest's: a caller that captures the guest's stderr gets every such line
//! mixed into the guest's own bytes. When the binary has a host log file
//! (`--log-file`), it installs a sink here with [`set_sink`], and a notice
//! goes there instead, through [`to_sink`]. Without one, [`to_sink`] declines
//! and each caller writes the line where it always has, so a run without a
//! log file prints exactly what it printed before.
//!
//! Set once, before any fork, by the `hermit` binary, as
//! [`crate::nonwaiting_write::forbid_waiting_diagnostics`] is: a forked child
//! (the container init, where Detcore traces the guest) inherits the sink
//! with the rest of its memory, and the log file's descriptor with it.

use std::sync::OnceLock;

/// What the binary installs: writes one notice line, without its newline.
pub type Sink = Box<dyn Fn(&str) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();

/// Install `sink` as the destination of every notice in this process and in
/// every process it forks afterwards. Only the first call installs; a later
/// one returns its sink unused.
pub fn set_sink(sink: Sink) -> Result<(), Sink> {
    SINK.set(sink)
}

/// Hand `line` (one line, without its newline) to the installed sink.
/// Returns false, writing nothing, when there is none: the caller then writes
/// the line where it writes it without a log file.
///
/// A notice can carry a guest-derived path, and a path can hold a newline.
/// The sink writes one log record per line, so an embedded newline could
/// forge the start of another record. This function therefore escapes
/// backslashes and control characters whenever the line holds one, in this
/// one place rather than at each producer. Tame lines pass through byte for
/// byte.
pub fn to_sink(line: &str) -> bool {
    let escaped;
    let line = if line.chars().any(char::is_control) {
        escaped = line.escape_debug().to_string();
        &escaped
    } else {
        line
    };
    #[cfg(test)]
    if CAPTURED_FOR_TEST.with(|captured| {
        captured
            .borrow_mut()
            .as_mut()
            .map(|lines| lines.push(line.to_owned()))
            .is_some()
    }) {
        return true;
    }
    match SINK.get() {
        Some(sink) => {
            sink(line);
            true
        }
        None => false,
    }
}

#[cfg(test)]
thread_local! {
    /// While a test runs [`capture_for_test`], this thread's notices go here
    /// instead of to the process's sink.
    static CAPTURED_FOR_TEST: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `body` with this thread's notices captured, as a sink would take
/// them, and returns them.
#[cfg(test)]
pub(crate) fn capture_for_test(body: impl FnOnce()) -> Vec<String> {
    CAPTURED_FOR_TEST.with(|captured| *captured.borrow_mut() = Some(Vec::new()));
    body();
    CAPTURED_FOR_TEST
        .with(|captured| captured.borrow_mut().take())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_without_a_sink_is_declined_and_a_captured_one_is_taken() {
        // No test in this crate installs the process's sink.
        assert!(SINK.get().is_none());
        assert!(!to_sink("declined"));
        let lines = capture_for_test(|| assert!(to_sink("taken")));
        assert_eq!(lines, vec!["taken".to_owned()]);
        assert!(!to_sink("declined again"), "capture ends with its body");
    }

    #[test]
    fn a_notice_cannot_forge_another_log_record() {
        let lines = capture_for_test(|| {
            assert!(to_sink("path /tmp/a\n2026 DEBUG forged\\tail\r"));
        });
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].chars().any(char::is_control), "{lines:?}");
        assert!(lines[0].contains(r"/tmp/a\n2026"), "{lines:?}");
    }
}
